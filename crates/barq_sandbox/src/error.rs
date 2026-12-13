use thiserror::Error;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error(
        "path escape blocked: requested '{requested}' resolves outside workspace '{workspace}'"
    )]
    PathEscape {
        requested: String,
        workspace: String,
    },

    #[error("write blocked on protected read-only path '{0}'")]
    ReadOnlyProtectedPath(String),

    #[error("outbound network denied by default-deny egress policy for host '{host}'")]
    NetworkDenied { host: String },

    #[error("secret environment variable '{0}' refused inside sandbox")]
    SecretEnvRejected(String),

    #[error("fail-closed sandbox unavailable on {platform}: {remediation}")]
    SandboxUnavailable {
        platform: String,
        remediation: String,
    },

    #[error("sandboxed command timed out after {timeout_ms}ms")]
    CommandTimeout { timeout_ms: u64 },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
