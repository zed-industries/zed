use thiserror::Error;

#[derive(Debug, Error)]
pub enum BarqMemoryError {
    #[error("refused to persist credential-like content in {location}")]
    CredentialRejected { location: String },

    #[error("memory is disabled by user control")]
    MemoryDisabled,

    #[error("ledger integrity check failed: {0}")]
    LedgerIntegrity(String),

    #[error("handoff state exceeds maximum size ({max_bytes} bytes) even after trimming")]
    StateLimitExceeded { max_bytes: usize },

    #[error("hikmah kernel error: {0}")]
    Kernel(#[from] hikmah_kernel::KernelError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
