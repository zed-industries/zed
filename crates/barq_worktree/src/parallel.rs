use crate::error::WorktreeError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvisionedWorktree {
    pub task_id: String,
    pub task_slug: String,
    pub branch_name: String,
    pub worktree_path: PathBuf,
    pub port: u16,
    pub compose_project_name: String,
    pub copied_configs: Vec<String>,
    pub skipped_secrets: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PortAllocator {
    allocated: Arc<Mutex<BTreeSet<u16>>>,
}

impl Default for PortAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl PortAllocator {
    pub fn new() -> Self {
        Self {
            allocated: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    pub fn allocate(&self) -> Result<u16, WorktreeError> {
        let mut guard = self.allocated.lock().map_err(|_| {
            WorktreeError::Io(std::io::Error::other("port allocator mutex poisoned"))
        })?;
        for _ in 0..32 {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            drop(listener);
            if guard.insert(port) {
                return Ok(port);
            }
        }
        Err(WorktreeError::Io(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "failed to allocate unique local port",
        )))
    }

    pub fn release(&self, port: u16) {
        if let Ok(mut guard) = self.allocated.lock() {
            guard.remove(&port);
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParallelWorktreeManager {
    repo_root: PathBuf,
    worktrees_root: PathBuf,
    port_allocator: PortAllocator,
    provision_lock: Arc<tokio::sync::Mutex<()>>,
}

impl ParallelWorktreeManager {
    pub fn for_repo(repo_root: impl AsRef<Path>) -> Self {
        let root = repo_root.as_ref().to_path_buf();
        Self {
            worktrees_root: root.join(".barq").join("worktrees"),
            repo_root: root,
            port_allocator: PortAllocator::new(),
            provision_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn port_allocator(&self) -> &PortAllocator {
        &self.port_allocator
    }

    pub async fn provision(
        &self,
        task_id: &str,
        task_slug: &str,
    ) -> Result<ProvisionedWorktree, WorktreeError> {
        let safe_id = sanitize_slug(task_id);
        let safe_slug = sanitize_slug(task_slug);
        let branch_name = format!("agent/{safe_slug}");
        let worktree_path = self.worktrees_root.join(&safe_id);

        if worktree_path.exists() {
            return Err(WorktreeError::WorktreeAlreadyExists(
                worktree_path.display().to_string(),
            ));
        }

        fs::create_dir_all(&self.worktrees_root)?;

        // Serialize `git worktree add` metadata registration in `.git/worktrees/`,
        // while all subsequent edits and commits inside each worktree run lock-free in parallel.
        {
            let _guard = self.provision_lock.lock().await;
            let wt_str = worktree_path.to_string_lossy().to_string();
            let output = Command::new("git")
                .args(["worktree", "add", "-b", &branch_name, &wt_str, "HEAD"])
                .current_dir(&self.repo_root)
                .stdin(Stdio::null())
                .output()
                .await?;
            if !output.status.success() {
                return Err(WorktreeError::GitFailed {
                    command: format!("git worktree add -b {branch_name} {wt_str} HEAD"),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                });
            }
        }

        let port = self.port_allocator.allocate()?;
        let compose_project_name = format!("barq-{safe_slug}-{port}");
        let (copied_configs, skipped_secrets) =
            copy_worktree_includes(&self.repo_root, &worktree_path)?;

        Ok(ProvisionedWorktree {
            task_id: safe_id,
            task_slug: safe_slug,
            branch_name,
            worktree_path,
            port,
            compose_project_name,
            copied_configs,
            skipped_secrets,
        })
    }

    pub async fn remove(&self, worktree: &ProvisionedWorktree) -> Result<(), WorktreeError> {
        {
            let _guard = self.provision_lock.lock().await;
            let wt_str = worktree.worktree_path.to_string_lossy().to_string();
            let output = Command::new("git")
                .args(["worktree", "remove", "--force", &wt_str])
                .current_dir(&self.repo_root)
                .stdin(Stdio::null())
                .output()
                .await?;
            if !output.status.success() {
                return Err(WorktreeError::GitFailed {
                    command: format!("git worktree remove --force {wt_str}"),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                });
            }
        }
        self.port_allocator.release(worktree.port);
        Ok(())
    }
}

fn copy_worktree_includes(
    repo_root: &Path,
    worktree_path: &Path,
) -> Result<(Vec<String>, Vec<String>), WorktreeError> {
    let include_file = repo_root.join(".worktreeinclude");
    if !include_file.is_file() {
        return Ok((Vec::new(), Vec::new()));
    }

    let raw = fs::read_to_string(&include_file)?;
    let mut copied = Vec::new();
    let mut skipped_secrets = Vec::new();

    for line in raw.lines() {
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        if entry.contains("..") || Path::new(entry).is_absolute() {
            continue;
        }
        if is_secret_include_path(entry) {
            skipped_secrets.push(entry.to_string());
            continue;
        }

        let source = repo_root.join(entry);
        let destination = worktree_path.join(entry);
        if source.is_file() {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&source, &destination)?;
            copied.push(entry.to_string());
        }
    }

    Ok((copied, skipped_secrets))
}

fn is_secret_include_path(relative_path: &str) -> bool {
    let lower = relative_path.to_ascii_lowercase();
    let file_name = Path::new(&lower)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&lower);
    file_name == ".env"
        || file_name.starts_with(".env.")
        || file_name.ends_with(".key")
        || file_name.ends_with(".pem")
        || file_name.ends_with(".p12")
        || file_name.contains("secret")
        || file_name.contains("credential")
        || file_name.contains("id_rsa")
        || file_name.contains("id_ed25519")
}

fn sanitize_slug(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "task".to_string()
    } else {
        cleaned
    }
}
