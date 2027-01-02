use ignore::gitignore::Gitignore;
use std::{ffi::OsStr, path::Path, sync::Arc};

#[derive(Clone, Debug)]
pub struct IgnoreStack {
    pub repo_root: Option<Arc<Path>>,
    /// The repository root, or the worktree root when no repository contains
    /// the worktree.
    /// Global ignore patterns are matched relative to this path.
    pub global_ignore_root: Option<Arc<Path>>,
    pub top: Arc<IgnoreStackEntry>,
    /// The rules of a repository whose work directory is ignored by an outer
    /// repository. Every path in it is ignored as far as the worktree is
    /// concerned, so `top` is `All`, but the repository still tracks the paths
    /// that these rules don't ignore.
    nested_repo_top: Option<Arc<IgnoreStackEntry>>,
}

#[derive(Debug)]
pub enum IgnoreStackEntry {
    None,
    Global {
        ignore: Arc<Gitignore>,
    },
    RepoExclude {
        ignore: Arc<Gitignore>,
        parent: Arc<IgnoreStackEntry>,
    },
    Some {
        abs_base_path: Arc<Path>,
        ignore: Arc<Gitignore>,
        parent: Arc<IgnoreStackEntry>,
    },
    All,
}

#[derive(Clone, Debug)]
pub enum IgnoreKind {
    Gitignore(Arc<Path>),
    RepoExclude,
}

impl IgnoreStack {
    pub fn none() -> Self {
        Self {
            repo_root: None,
            global_ignore_root: None,
            top: Arc::new(IgnoreStackEntry::None),
            nested_repo_top: None,
        }
    }

    pub fn all() -> Self {
        Self {
            repo_root: None,
            global_ignore_root: None,
            top: Arc::new(IgnoreStackEntry::All),
            nested_repo_top: None,
        }
    }

    pub fn global(ignore: Arc<Gitignore>) -> Self {
        Self {
            repo_root: None,
            global_ignore_root: None,
            top: Arc::new(IgnoreStackEntry::Global { ignore }),
            nested_repo_top: None,
        }
    }

    pub fn nested_repo(repo_root: Arc<Path>, global_ignore: Option<Arc<Gitignore>>) -> Self {
        let nested_repo_top = match global_ignore {
            Some(ignore) => IgnoreStackEntry::Global { ignore },
            None => IgnoreStackEntry::None,
        };
        Self {
            repo_root: Some(repo_root.clone()),
            global_ignore_root: Some(repo_root),
            top: Arc::new(IgnoreStackEntry::All),
            nested_repo_top: Some(Arc::new(nested_repo_top)),
        }
    }

    pub fn append(self, kind: IgnoreKind, ignore: Arc<Gitignore>) -> Self {
        Self {
            repo_root: self.repo_root,
            global_ignore_root: self.global_ignore_root,
            nested_repo_top: self
                .nested_repo_top
                .map(|top| top.append(kind.clone(), ignore.clone())),
            top: self.top.append(kind, ignore),
        }
    }

    /// Whether this stack applies to paths that are ignored by an outer
    /// repository, but tracked by the repository that contains them.
    pub fn is_tracked_by_nested_repo(&self) -> bool {
        self.nested_repo_top.is_some()
    }

    pub fn is_all(&self) -> bool {
        matches!(self.top.as_ref(), IgnoreStackEntry::All) && self.nested_repo_top.is_none()
    }

    /// The stack to use for the contents of the given directory, before taking
    /// into account any ignore files or repository inside of it.
    pub fn for_dir(&self, abs_path: &Path) -> Self {
        let is_tracked = !self.is_abs_path_ignored(abs_path, true)
            || self
                .nested_repo_top
                .as_ref()
                .is_some_and(|top| !self.with_top(top).is_abs_path_ignored(abs_path, true));
        if is_tracked {
            self.clone()
        } else {
            Self::all()
        }
    }

    fn with_top(&self, top: &Arc<IgnoreStackEntry>) -> Self {
        Self {
            repo_root: self.repo_root.clone(),
            global_ignore_root: self.global_ignore_root.clone(),
            top: top.clone(),
            nested_repo_top: None,
        }
    }

    pub fn is_abs_path_ignored(&self, abs_path: &Path, is_dir: bool) -> bool {
        if is_dir && abs_path.file_name() == Some(OsStr::new(".git")) {
            return true;
        }

        match self.top.as_ref() {
            IgnoreStackEntry::None => false,
            IgnoreStackEntry::All => true,
            IgnoreStackEntry::Global { ignore } => {
                let combined_path;
                let abs_path = if let Some(global_ignore_root) = self.global_ignore_root.as_ref() {
                    let Ok(relative_path) = abs_path.strip_prefix(global_ignore_root) else {
                        // The provided absolute path is outside of the repository or
                        // worktree and cannot be ignored by this global ignore.
                        return false;
                    };

                    combined_path = ignore.path().join(relative_path);
                    &combined_path
                } else {
                    abs_path
                };
                match ignore.matched(abs_path, is_dir) {
                    ignore::Match::None => false,
                    ignore::Match::Ignore(_) => true,
                    ignore::Match::Whitelist(_) => false,
                }
            }
            IgnoreStackEntry::RepoExclude { ignore, parent } => {
                // Ignore rules from a repository that does not contain this path.
                if !abs_path.starts_with(ignore.path()) {
                    return self.with_top(parent).is_abs_path_ignored(abs_path, is_dir);
                }

                match ignore.matched(abs_path, is_dir) {
                    ignore::Match::None => {
                        self.with_top(parent).is_abs_path_ignored(abs_path, is_dir)
                    }
                    ignore::Match::Ignore(_) => true,
                    ignore::Match::Whitelist(_) => false,
                }
            }
            IgnoreStackEntry::Some {
                abs_base_path,
                ignore,
                parent: prev,
            } => match ignore.matched(abs_path.strip_prefix(abs_base_path).unwrap(), is_dir) {
                ignore::Match::None => self.with_top(prev).is_abs_path_ignored(abs_path, is_dir),
                ignore::Match::Ignore(_) => true,
                ignore::Match::Whitelist(_) => false,
            },
        }
    }
}

impl IgnoreStackEntry {
    fn append(self: Arc<Self>, kind: IgnoreKind, ignore: Arc<Gitignore>) -> Arc<Self> {
        match (self.as_ref(), kind) {
            (Self::All, _) => self,
            (_, IgnoreKind::Gitignore(abs_base_path)) => Arc::new(Self::Some {
                abs_base_path,
                ignore,
                parent: self,
            }),
            (_, IgnoreKind::RepoExclude) => Arc::new(Self::RepoExclude {
                ignore,
                parent: self,
            }),
        }
    }
}
