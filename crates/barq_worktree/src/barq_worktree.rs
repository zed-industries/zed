pub mod checkpoint;
pub mod error;
pub mod parallel;

pub use checkpoint::{
    CheckpointBranch, CheckpointNode, CheckpointStore, CheckpointThread, RewindMode, RewindOutcome,
    RewindPreview,
};
pub use error::WorktreeError;
pub use parallel::{ParallelWorktreeManager, PortAllocator, ProvisionedWorktree};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::Stdio;
    use tempfile::TempDir;
    use tokio::process::Command;

    async fn init_git_repo(dir: &Path) {
        let status = Command::new("git")
            .args(["init"])
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .expect("git init runs");
        assert!(status.success());

        for (key, value) in [
            ("user.name", "Barq Test"),
            ("user.email", "barq@example.com"),
        ] {
            let cfg_status = Command::new("git")
                .args(["config", key, value])
                .current_dir(dir)
                .stdin(Stdio::null())
                .status()
                .await
                .expect("git config runs");
            assert!(cfg_status.success());
        }
    }

    #[tokio::test]
    async fn agent_edits_three_files_rewind_restores_exact_sha256_and_preserves_original_branch() {
        let temp_dir = TempDir::new().expect("temp dir");
        init_git_repo(temp_dir.path()).await;

        fs::write(
            temp_dir.path().join("alpha.rs"),
            "pub fn alpha() -> i32 { 1 }\n",
        )
        .expect("write alpha");
        fs::write(
            temp_dir.path().join("beta.rs"),
            "pub fn beta() -> i32 { 2 }\n",
        )
        .expect("write beta");
        fs::create_dir_all(temp_dir.path().join("src")).expect("mkdir src");
        fs::write(
            temp_dir.path().join("src/gamma.rs"),
            "pub fn gamma() -> i32 { 3 }\n",
        )
        .expect("write gamma");

        let store = CheckpointStore::for_repo(temp_dir.path());
        let turn1 = store
            .record_turn("thread-1", "turn-1", Some("Initial baseline".to_string()))
            .await
            .expect("turn 1 checkpoint");
        assert_eq!(turn1.turn_index, 1);

        // Agent edits all 3 files and creates a 4th file in Turn 2.
        fs::write(
            temp_dir.path().join("alpha.rs"),
            "pub fn alpha() -> i32 { 100 }\n",
        )
        .expect("edit alpha");
        fs::write(
            temp_dir.path().join("beta.rs"),
            "pub fn beta() -> i32 { 200 }\n",
        )
        .expect("edit beta");
        fs::write(
            temp_dir.path().join("src/gamma.rs"),
            "pub fn gamma() -> i32 { 300 }\n",
        )
        .expect("edit gamma");
        fs::write(
            temp_dir.path().join("src/delta.rs"),
            "pub fn delta() -> i32 { 400 }\n",
        )
        .expect("create delta");

        let turn2 = store
            .record_turn(
                "thread-1",
                "turn-2",
                Some("Agent modified 3 files + added delta".to_string()),
            )
            .await
            .expect("turn 2 checkpoint");
        assert_eq!(turn2.turn_index, 2);
        assert_ne!(turn1.sha256, turn2.sha256);

        let preview = store
            .preview_rewind("thread-1", &turn1.id)
            .await
            .expect("preview rewind");
        assert_eq!(preview.modified.len(), 3);
        assert_eq!(preview.deleted, vec!["src/delta.rs".to_string()]);

        let outcome = store
            .rewind(
                "thread-1",
                &turn1.id,
                RewindMode::RestoreThreadAndFiles,
                "retry-from-turn-1",
            )
            .await
            .expect("rewind succeeds");
        assert!(outcome.files_restored);
        assert_eq!(outcome.restored_sha256, turn1.sha256);
        assert_ne!(outcome.new_branch_id, "main");
        assert!(outcome.undo_checkpoint_id.is_some());

        // Exact Turn 1 file state is back and delta.rs is gone.
        let current_sha = store
            .current_workspace_sha256()
            .await
            .expect("current workspace sha");
        assert_eq!(current_sha, turn1.sha256);
        assert!(!temp_dir.path().join("src/delta.rs").exists());
        assert_eq!(
            fs::read_to_string(temp_dir.path().join("alpha.rs")).expect("read alpha"),
            "pub fn alpha() -> i32 { 1 }\n"
        );

        // Original 'main' branch remains intact and recoverable (rewind is itself undoable).
        let thread = store
            .load_thread("thread-1")
            .expect("load thread")
            .expect("thread exists");
        assert!(thread.branches.contains_key("main"));
        assert!(thread.checkpoints.contains_key(&turn2.id));

        let switch_back = store
            .switch_branch("thread-1", "main", true)
            .await
            .expect("switch back to main restores pre-rewind state");
        assert_eq!(switch_back.restored_sha256, turn2.sha256);
        assert!(temp_dir.path().join("src/delta.rs").exists());
    }

    #[tokio::test]
    async fn restore_thread_only_branches_without_modifying_files() {
        let temp_dir = TempDir::new().expect("temp dir");
        init_git_repo(temp_dir.path()).await;

        fs::write(temp_dir.path().join("lib.rs"), "v1\n").expect("write v1");
        let store = CheckpointStore::for_repo(temp_dir.path());
        let turn1 = store
            .record_turn("thread-2", "turn-1", None)
            .await
            .expect("turn 1");

        fs::write(temp_dir.path().join("lib.rs"), "v2\n").expect("write v2");
        let turn2 = store
            .record_turn("thread-2", "turn-2", None)
            .await
            .expect("turn 2");

        let outcome = store
            .rewind(
                "thread-2",
                &turn1.id,
                RewindMode::RestoreThreadOnly,
                "thread-only",
            )
            .await
            .expect("thread-only rewind");
        assert!(!outcome.files_restored);
        assert_eq!(outcome.restored_sha256, turn2.sha256);
        assert_eq!(
            fs::read_to_string(temp_dir.path().join("lib.rs")).expect("read lib"),
            "v2\n"
        );

        let thread = store
            .load_thread("thread-2")
            .expect("load thread")
            .expect("thread exists");
        assert_eq!(thread.active_branch_id, outcome.new_branch_id);
        assert_eq!(
            thread.branches[&outcome.new_branch_id]
                .head_checkpoint_id
                .as_deref(),
            Some(turn1.id.as_str())
        );
    }

    #[tokio::test]
    async fn checkpoints_do_not_corrupt_user_staged_git_index() {
        let temp_dir = TempDir::new().expect("temp dir");
        init_git_repo(temp_dir.path()).await;

        fs::write(temp_dir.path().join("staged.txt"), "staged\n").expect("write staged");
        fs::write(temp_dir.path().join("unstaged.txt"), "unstaged\n").expect("write unstaged");

        let add_status = Command::new("git")
            .args(["add", "staged.txt"])
            .current_dir(temp_dir.path())
            .stdin(Stdio::null())
            .status()
            .await
            .expect("git add");
        assert!(add_status.success());

        let store = CheckpointStore::for_repo(temp_dir.path());
        let _checkpoint = store
            .record_turn("thread-3", "turn-1", None)
            .await
            .expect("record checkpoint");

        let cached_output = Command::new("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(temp_dir.path())
            .stdin(Stdio::null())
            .output()
            .await
            .expect("git diff cached");
        assert!(cached_output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&cached_output.stdout).trim(),
            "staged.txt"
        );
    }

    #[tokio::test]
    async fn four_parallel_agents_commit_concurrently_without_git_index_lock_errors() {
        let temp_dir = TempDir::new().expect("temp dir");
        init_git_repo(temp_dir.path()).await;

        fs::write(temp_dir.path().join("README.md"), "base\n").expect("write readme");
        fs::write(
            temp_dir.path().join(".worktreeinclude"),
            "config.local.json\n.env\n",
        )
        .expect("write .worktreeinclude");
        fs::write(
            temp_dir.path().join("config.local.json"),
            "{\"theme\":\"barq\"}\n",
        )
        .expect("write config");
        fs::write(temp_dir.path().join(".env"), "API_KEY=do_not_copy\n").expect("write .env");

        for args in [
            vec!["add", "README.md"],
            vec!["commit", "-m", "initial base"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(temp_dir.path())
                .stdin(Stdio::null())
                .status()
                .await
                .expect("git init commit");
            assert!(status.success());
        }

        let manager = ParallelWorktreeManager::for_repo(temp_dir.path());
        let mut handles = Vec::new();
        for idx in 1..=4 {
            let mgr = manager.clone();
            handles.push(tokio::spawn(async move {
                let wt = mgr
                    .provision(&format!("task-{idx}"), &format!("agent-work-{idx}"))
                    .await
                    .expect("provision worktree");

                assert_eq!(wt.copied_configs, vec!["config.local.json".to_string()]);
                assert_eq!(wt.skipped_secrets, vec![".env".to_string()]);
                assert!(!wt.worktree_path.join(".env").exists());

                fs::write(
                    wt.worktree_path.join(format!("agent_{idx}.rs")),
                    format!("pub fn agent_{idx}() -> u16 {{ {} }}\n", wt.port),
                )
                .expect("write agent file");

                let add_out = Command::new("git")
                    .args(["add", &format!("agent_{idx}.rs")])
                    .current_dir(&wt.worktree_path)
                    .stdin(Stdio::null())
                    .output()
                    .await
                    .expect("git add");
                assert!(
                    add_out.status.success(),
                    "agent {idx} git add failed: {}",
                    String::from_utf8_lossy(&add_out.stderr)
                );

                let commit_out = Command::new("git")
                    .args(["commit", "-m", &format!("agent {idx} commit")])
                    .current_dir(&wt.worktree_path)
                    .stdin(Stdio::null())
                    .output()
                    .await
                    .expect("git commit");
                assert!(
                    commit_out.status.success(),
                    "agent {idx} git commit failed: {}",
                    String::from_utf8_lossy(&commit_out.stderr)
                );
                wt
            }));
        }

        let mut ports = std::collections::BTreeSet::new();
        let mut branches = std::collections::BTreeSet::new();
        for handle in handles {
            let wt = handle.await.expect("worker task joined");
            assert!(ports.insert(wt.port));
            assert!(branches.insert(wt.branch_name.clone()));
            manager.remove(&wt).await.expect("cleanup worktree");
        }
        assert_eq!(ports.len(), 4);
        assert_eq!(branches.len(), 4);
    }
}
