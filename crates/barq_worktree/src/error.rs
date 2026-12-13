use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorktreeError {
    #[error("path '{0}' is not inside a git repository")]
    NotAGitRepository(String),

    #[error("git command '{command}' failed: {stderr}")]
    GitFailed { command: String, stderr: String },

    #[error("checkpoint '{0}' not found")]
    CheckpointNotFound(String),

    #[error("branch '{0}' not found")]
    BranchNotFound(String),

    #[error("parallel worktree already exists at '{0}'")]
    WorktreeAlreadyExists(String),

    #[error("workspace verification mismatch after restore: expected {expected}, got {actual}")]
    RestoreVerificationMismatch { expected: String, actual: String },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
