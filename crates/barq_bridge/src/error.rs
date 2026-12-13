use thiserror::Error;

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error(
        "MCP tool-list digest mismatch for server '{server_id}': expected {expected}, got {actual}"
    )]
    ToolTamperingDetected {
        server_id: String,
        expected: String,
        actual: String,
    },

    #[error("subprocess '{server_id}' is unavailable: {reason}")]
    ServerUnavailable { server_id: String, reason: String },

    #[error("subprocess '{server_id}' returned protocol error: {message}")]
    Protocol { server_id: String, message: String },

    #[error("subprocess '{server_id}' timed out after {timeout_ms}ms")]
    Timeout { server_id: String, timeout_ms: u64 },

    #[error("unknown managed server '{0}'")]
    UnknownServer(String),

    #[error("memory error: {0}")]
    Memory(#[from] barq_memory::BarqMemoryError),

    #[error("worktree checkpoint error: {0}")]
    Worktree(#[from] barq_worktree::WorktreeError),

    #[error("codegraph error: {0}")]
    CodeGraph(#[from] barq_codegraph::CodeGraphError),

    #[error("harness error: {0}")]
    Harness(#[from] barq_harness::HarnessError),

    #[error("router error: {0}")]
    Router(#[from] barq_router::RouterError),

    #[error("sandbox error: {0}")]
    Sandbox(#[from] barq_sandbox::SandboxError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
