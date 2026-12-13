use crate::error::SandboxError;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Canonicalized filesystem location captured once before tool or sandbox execution
/// so TOCTOU symlink escapes (`~/.ssh/id_rsa`, `GHSA-786m-x2vc-5235`) fail closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFilesystemLocation {
    canonical_workspace: PathBuf,
    canonical_path: PathBuf,
}

impl HostFilesystemLocation {
    pub fn capture(workspace_root: &Path, requested_path: &Path) -> Result<Self, SandboxError> {
        let canonical_workspace = fs::canonicalize(workspace_root)?;
        let candidate = if requested_path.is_absolute() {
            requested_path.to_path_buf()
        } else {
            canonical_workspace.join(requested_path)
        };

        let canonical_path = canonicalize_with_nonexistent_leaf(&candidate)?;
        if !canonical_path.starts_with(&canonical_workspace) {
            return Err(SandboxError::PathEscape {
                requested: requested_path.display().to_string(),
                workspace: canonical_workspace.display().to_string(),
            });
        }

        Ok(Self {
            canonical_workspace,
            canonical_path,
        })
    }

    pub fn capture_write(
        workspace_root: &Path,
        requested_path: &Path,
    ) -> Result<Self, SandboxError> {
        let location = Self::capture(workspace_root, requested_path)?;
        if location.is_protected_control_plane() {
            return Err(SandboxError::ReadOnlyProtectedPath(
                location.canonical_path.display().to_string(),
            ));
        }
        Ok(location)
    }

    pub fn canonical_workspace(&self) -> &Path {
        &self.canonical_workspace
    }

    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub fn is_protected_control_plane(&self) -> bool {
        let Ok(relative) = self.canonical_path.strip_prefix(&self.canonical_workspace) else {
            return true;
        };
        let mut components = relative.components();
        let Some(first) = components.next() else {
            return false;
        };
        match first {
            Component::Normal(name) if name == ".git" => true,
            Component::Normal(name) if name == ".barq" => {
                matches!(
                    components.next(),
                    Some(Component::Normal(second))
                        if second.to_string_lossy().starts_with("sandbox")
                )
            }
            _ => false,
        }
    }
}

fn canonicalize_with_nonexistent_leaf(path: &Path) -> Result<PathBuf, SandboxError> {
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }

    let mut missing_segments = Vec::new();
    let mut cursor = path;
    while !cursor.exists() {
        let Some(file_name) = cursor.file_name() else {
            return Err(SandboxError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no existing ancestor for {}", path.display()),
            )));
        };
        missing_segments.push(file_name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return Err(SandboxError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no existing parent for {}", path.display()),
            )));
        };
        cursor = parent;
    }

    let mut resolved = fs::canonicalize(cursor)?;
    for segment in missing_segments.into_iter().rev() {
        if segment == ".." {
            resolved.pop();
        } else if segment != "." {
            resolved.push(segment);
        }
    }
    Ok(resolved)
}
