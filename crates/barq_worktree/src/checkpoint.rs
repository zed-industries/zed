use crate::error::WorktreeError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;
use tokio::process::Command;

static TEMP_INDEX_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RewindMode {
    RestoreThreadAndFiles,
    RestoreThreadOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointNode {
    pub id: String,
    pub branch_id: String,
    pub parent_id: Option<String>,
    pub turn_index: u64,
    pub label: String,
    pub prompt_summary: Option<String>,
    pub tree_oid: String,
    pub sha256: String,
    pub created_at: String,
    #[serde(default)]
    pub is_restore_backup: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointBranch {
    pub id: String,
    pub label: String,
    pub base_checkpoint_id: Option<String>,
    pub head_checkpoint_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointThread {
    pub thread_id: String,
    pub active_branch_id: String,
    pub next_checkpoint_seq: u64,
    pub next_branch_seq: u64,
    pub branches: BTreeMap<String, CheckpointBranch>,
    pub checkpoints: BTreeMap<String, CheckpointNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RewindPreview {
    pub target_checkpoint_id: String,
    pub current_sha256: String,
    pub target_sha256: String,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RewindOutcome {
    pub new_branch_id: String,
    pub restored_checkpoint_id: String,
    pub undo_checkpoint_id: Option<String>,
    pub restored_sha256: String,
    pub files_restored: bool,
    pub preview: RewindPreview,
}

struct TempIndexGuard {
    path: PathBuf,
}

impl TempIndexGuard {
    fn new(dir: &Path) -> Result<Self, WorktreeError> {
        fs::create_dir_all(dir)?;
        let seq = TEMP_INDEX_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".tmp-index-{}-{seq}", std::process::id()));
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(Self { path })
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            let _remove_result = fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckpointStore {
    repo_root: PathBuf,
    checkpoints_dir: PathBuf,
}

impl CheckpointStore {
    pub fn for_repo(repo_root: impl AsRef<Path>) -> Self {
        let root = repo_root.as_ref().to_path_buf();
        Self {
            checkpoints_dir: root.join(".barq").join("checkpoints"),
            repo_root: root,
        }
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn checkpoints_dir(&self) -> &Path {
        &self.checkpoints_dir
    }

    pub fn thread_path(&self, thread_id: &str) -> PathBuf {
        let sanitized: String = thread_id
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let file_name = if sanitized.is_empty() {
            "default".to_string()
        } else {
            sanitized
        };
        self.checkpoints_dir.join(format!("{file_name}.json"))
    }

    pub fn load_thread(&self, thread_id: &str) -> Result<Option<CheckpointThread>, WorktreeError> {
        let path = self.thread_path(thread_id);
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let parsed: CheckpointThread = serde_json::from_str(&raw)?;
        Ok(Some(parsed))
    }

    pub async fn current_workspace_sha256(&self) -> Result<String, WorktreeError> {
        let (_tree_oid, sha256) = self.capture_workspace_tree().await?;
        Ok(sha256)
    }

    pub async fn record_turn(
        &self,
        thread_id: &str,
        label: impl Into<String>,
        prompt_summary: Option<String>,
    ) -> Result<CheckpointNode, WorktreeError> {
        self.record_turn_inner(thread_id, label.into(), prompt_summary, false)
            .await
    }

    pub async fn preview_rewind(
        &self,
        thread_id: &str,
        target_checkpoint_id: &str,
    ) -> Result<RewindPreview, WorktreeError> {
        let thread = self
            .load_thread(thread_id)?
            .ok_or_else(|| WorktreeError::CheckpointNotFound(target_checkpoint_id.to_string()))?;
        let target = thread
            .checkpoints
            .get(target_checkpoint_id)
            .ok_or_else(|| WorktreeError::CheckpointNotFound(target_checkpoint_id.to_string()))?;

        let (current_tree, current_sha256) = self.capture_workspace_tree().await?;
        self.diff_trees(&current_tree, &target.tree_oid, current_sha256, target)
            .await
    }

    pub async fn rewind(
        &self,
        thread_id: &str,
        target_checkpoint_id: &str,
        mode: RewindMode,
        branch_label: impl Into<String>,
    ) -> Result<RewindOutcome, WorktreeError> {
        let mut thread = self
            .load_thread(thread_id)?
            .ok_or_else(|| WorktreeError::CheckpointNotFound(target_checkpoint_id.to_string()))?;

        let target = thread
            .checkpoints
            .get(target_checkpoint_id)
            .cloned()
            .ok_or_else(|| WorktreeError::CheckpointNotFound(target_checkpoint_id.to_string()))?;

        let (current_tree, current_sha256) = self.capture_workspace_tree().await?;
        let preview = self
            .diff_trees(
                &current_tree,
                &target.tree_oid,
                current_sha256.clone(),
                &target,
            )
            .await?;

        let mut undo_checkpoint_id = None;
        let files_restored = match mode {
            RewindMode::RestoreThreadAndFiles => {
                // Capture pre-rewind workspace state on the current branch so the restore itself is undoable.
                let backup = self.append_node_to_thread(
                    &mut thread,
                    "pre-rewind backup".to_string(),
                    Some(format!("Before rewind to {}", target.id)),
                    current_tree,
                    current_sha256,
                    true,
                );
                undo_checkpoint_id = Some(backup.id);

                self.apply_tree_to_workspace(&target.tree_oid, &preview.deleted)
                    .await?;
                let (_verified_tree, verified_sha256) = self.capture_workspace_tree().await?;
                if verified_sha256 != target.sha256 {
                    return Err(WorktreeError::RestoreVerificationMismatch {
                        expected: target.sha256.clone(),
                        actual: verified_sha256,
                    });
                }
                true
            }
            RewindMode::RestoreThreadOnly => false,
        };

        let new_branch_seq = thread.next_branch_seq;
        thread.next_branch_seq += 1;
        let new_branch_id = format!("branch-{new_branch_seq}");
        let new_branch = CheckpointBranch {
            id: new_branch_id.clone(),
            label: branch_label.into(),
            base_checkpoint_id: Some(target.id.clone()),
            head_checkpoint_id: Some(target.id.clone()),
            created_at: now_rfc3339(),
        };
        thread.branches.insert(new_branch_id.clone(), new_branch);
        thread.active_branch_id = new_branch_id.clone();

        self.save_thread(&thread)?;

        Ok(RewindOutcome {
            new_branch_id,
            restored_checkpoint_id: target.id,
            undo_checkpoint_id,
            restored_sha256: if files_restored {
                target.sha256
            } else {
                preview.current_sha256.clone()
            },
            files_restored,
            preview,
        })
    }

    pub async fn switch_branch(
        &self,
        thread_id: &str,
        branch_id: &str,
        restore_files: bool,
    ) -> Result<RewindOutcome, WorktreeError> {
        let mut thread = self
            .load_thread(thread_id)?
            .ok_or_else(|| WorktreeError::BranchNotFound(branch_id.to_string()))?;
        let branch = thread
            .branches
            .get(branch_id)
            .cloned()
            .ok_or_else(|| WorktreeError::BranchNotFound(branch_id.to_string()))?;
        let head_id = branch
            .head_checkpoint_id
            .ok_or_else(|| WorktreeError::BranchNotFound(branch_id.to_string()))?;
        let target = thread
            .checkpoints
            .get(&head_id)
            .cloned()
            .ok_or_else(|| WorktreeError::CheckpointNotFound(head_id))?;

        let (current_tree, current_sha256) = self.capture_workspace_tree().await?;
        let preview = self
            .diff_trees(
                &current_tree,
                &target.tree_oid,
                current_sha256.clone(),
                &target,
            )
            .await?;

        if restore_files {
            self.apply_tree_to_workspace(&target.tree_oid, &preview.deleted)
                .await?;
            let (_verified_tree, verified_sha256) = self.capture_workspace_tree().await?;
            if verified_sha256 != target.sha256 {
                return Err(WorktreeError::RestoreVerificationMismatch {
                    expected: target.sha256.clone(),
                    actual: verified_sha256,
                });
            }
        }

        thread.active_branch_id = branch_id.to_string();
        self.save_thread(&thread)?;

        Ok(RewindOutcome {
            new_branch_id: branch_id.to_string(),
            restored_checkpoint_id: target.id,
            undo_checkpoint_id: None,
            restored_sha256: if restore_files {
                target.sha256
            } else {
                current_sha256
            },
            files_restored: restore_files,
            preview,
        })
    }

    async fn record_turn_inner(
        &self,
        thread_id: &str,
        label: String,
        prompt_summary: Option<String>,
        is_restore_backup: bool,
    ) -> Result<CheckpointNode, WorktreeError> {
        let (tree_oid, sha256) = self.capture_workspace_tree().await?;
        let mut thread = match self.load_thread(thread_id)? {
            Some(existing) => existing,
            None => {
                let mut branches = BTreeMap::new();
                branches.insert(
                    "main".to_string(),
                    CheckpointBranch {
                        id: "main".to_string(),
                        label: "main".to_string(),
                        base_checkpoint_id: None,
                        head_checkpoint_id: None,
                        created_at: now_rfc3339(),
                    },
                );
                CheckpointThread {
                    thread_id: thread_id.to_string(),
                    active_branch_id: "main".to_string(),
                    next_checkpoint_seq: 1,
                    next_branch_seq: 1,
                    branches,
                    checkpoints: BTreeMap::new(),
                }
            }
        };

        let node = self.append_node_to_thread(
            &mut thread,
            label,
            prompt_summary,
            tree_oid,
            sha256,
            is_restore_backup,
        );
        self.save_thread(&thread)?;
        Ok(node)
    }

    fn append_node_to_thread(
        &self,
        thread: &mut CheckpointThread,
        label: String,
        prompt_summary: Option<String>,
        tree_oid: String,
        sha256: String,
        is_restore_backup: bool,
    ) -> CheckpointNode {
        let seq = thread.next_checkpoint_seq;
        thread.next_checkpoint_seq += 1;
        let checkpoint_id = format!("cp-{seq}");
        let active_branch_id = thread.active_branch_id.clone();
        let parent_id = thread
            .branches
            .get(&active_branch_id)
            .and_then(|branch| branch.head_checkpoint_id.clone());

        let turn_index = match &parent_id {
            Some(parent_key) => thread
                .checkpoints
                .get(parent_key)
                .map(|parent| parent.turn_index + 1)
                .unwrap_or(1),
            None => 1,
        };

        let node = CheckpointNode {
            id: checkpoint_id.clone(),
            branch_id: active_branch_id.clone(),
            parent_id,
            turn_index,
            label,
            prompt_summary,
            tree_oid,
            sha256,
            created_at: now_rfc3339(),
            is_restore_backup,
        };

        thread
            .checkpoints
            .insert(checkpoint_id.clone(), node.clone());
        if let Some(branch) = thread.branches.get_mut(&active_branch_id) {
            branch.head_checkpoint_id = Some(checkpoint_id);
        }
        node
    }

    async fn capture_workspace_tree(&self) -> Result<(String, String), WorktreeError> {
        self.ensure_git_repo().await?;
        let temp_index = TempIndexGuard::new(&self.checkpoints_dir)?;
        let index_env = temp_index.path.to_string_lossy().to_string();

        self.run_git(&["add", "--all"], Some(&index_env)).await?;
        self.run_git(
            &["rm", "-rf", "--cached", "--ignore-unmatch", "--", ".barq"],
            Some(&index_env),
        )
        .await?;

        let tree_oid = self
            .run_git(&["write-tree"], Some(&index_env))
            .await?
            .trim()
            .to_string();

        let ls_tree_raw = self
            .run_git_bytes(&["ls-tree", "-r", "-z", &tree_oid], None)
            .await?;
        let sha256 = compute_tree_sha256(&ls_tree_raw);
        Ok((tree_oid, sha256))
    }

    async fn diff_trees(
        &self,
        current_tree: &str,
        target_tree: &str,
        current_sha256: String,
        target: &CheckpointNode,
    ) -> Result<RewindPreview, WorktreeError> {
        let output = self
            .run_git(
                &[
                    "diff-tree",
                    "-r",
                    "--no-renames",
                    "--name-status",
                    current_tree,
                    target_tree,
                ],
                None,
            )
            .await?;

        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut deleted = Vec::new();

        for line in output.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((status, path)) = trimmed.split_once('\t') {
                match status.chars().next() {
                    Some('A') => added.push(path.to_string()),
                    Some('M') | Some('T') => modified.push(path.to_string()),
                    Some('D') => deleted.push(path.to_string()),
                    _ => {}
                }
            }
        }

        added.sort();
        modified.sort();
        deleted.sort();

        Ok(RewindPreview {
            target_checkpoint_id: target.id.clone(),
            current_sha256,
            target_sha256: target.sha256.clone(),
            added,
            modified,
            deleted,
        })
    }

    async fn apply_tree_to_workspace(
        &self,
        target_tree: &str,
        files_to_delete: &[String],
    ) -> Result<(), WorktreeError> {
        for relative_path in files_to_delete {
            let full_path = self.repo_root.join(relative_path);
            if full_path.exists() {
                tokio::fs::remove_file(&full_path).await?;
                prune_empty_parents(&self.repo_root, full_path.parent()).await;
            }
        }

        let temp_index = TempIndexGuard::new(&self.checkpoints_dir)?;
        let index_env = temp_index.path.to_string_lossy().to_string();
        self.run_git(&["read-tree", target_tree], Some(&index_env))
            .await?;
        self.run_git(&["checkout-index", "--all", "--force"], Some(&index_env))
            .await?;
        Ok(())
    }

    async fn ensure_git_repo(&self) -> Result<(), WorktreeError> {
        let output = Command::new("git")
            .args(["rev-parse", "--git-dir"])
            .current_dir(&self.repo_root)
            .stdin(Stdio::null())
            .output()
            .await?;
        if !output.status.success() {
            return Err(WorktreeError::NotAGitRepository(
                self.repo_root.display().to_string(),
            ));
        }
        Ok(())
    }

    async fn run_git(
        &self,
        args: &[&str],
        index_file: Option<&str>,
    ) -> Result<String, WorktreeError> {
        let bytes = self.run_git_bytes(args, index_file).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn run_git_bytes(
        &self,
        args: &[&str],
        index_file: Option<&str>,
    ) -> Result<Vec<u8>, WorktreeError> {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(&self.repo_root)
            .stdin(Stdio::null());
        if let Some(index_path) = index_file {
            command.env("GIT_INDEX_FILE", index_path);
        }
        let output = command.output().await?;
        if !output.status.success() {
            return Err(WorktreeError::GitFailed {
                command: format!("git {}", args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(output.stdout)
    }

    fn save_thread(&self, thread: &CheckpointThread) -> Result<(), WorktreeError> {
        fs::create_dir_all(&self.checkpoints_dir)?;
        let target_path = self.thread_path(&thread.thread_id);
        let temp_path = self
            .checkpoints_dir
            .join(format!(".thread-{}.tmp", std::process::id()));
        let encoded = serde_json::to_string_pretty(thread)?;
        let mut temp_file = fs::File::create(&temp_path)?;
        temp_file.write_all(encoded.as_bytes())?;
        temp_file.sync_all()?;
        fs::rename(&temp_path, &target_path)?;
        Ok(())
    }
}

fn compute_tree_sha256(ls_tree_nul_bytes: &[u8]) -> String {
    let mut entries: Vec<&[u8]> = ls_tree_nul_bytes
        .split(|byte| *byte == 0)
        .filter(|slice| !slice.is_empty())
        .collect();
    entries.sort();

    let mut hasher = Sha256::new();
    for entry in entries {
        hasher.update(entry);
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

async fn prune_empty_parents(repo_root: &Path, start: Option<&Path>) {
    let mut current = start.map(Path::to_path_buf);
    while let Some(dir) = current {
        if dir == repo_root || !dir.starts_with(repo_root) {
            break;
        }
        if tokio::fs::remove_dir(&dir).await.is_err() {
            break;
        }
        current = dir.parent().map(Path::to_path_buf);
    }
}

fn now_rfc3339() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339()
}
