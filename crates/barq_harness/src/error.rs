use thiserror::Error;

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("hashline mismatch at line {line}: expected '{expected}', got '{actual}'")]
    HashMismatch {
        line: usize,
        expected: String,
        actual: String,
    },

    #[error("line {line} is out of bounds (file has {max_line} line(s))")]
    LineOutOfBounds { line: usize, max_line: usize },

    #[error("invalid phase transition from {from:?} to {to:?}")]
    InvalidPhaseTransition { from: String, to: String },

    #[error("verification gate blocked ship phase: {0}")]
    VerificationGateBlocked(String),

    #[error("doom-loop breaker tripped after {strikes} consecutive identical errors: {signature}")]
    DoomLoopTripped { strikes: usize, signature: String },

    #[error("router error: {0}")]
    Router(#[from] barq_router::RouterError),
}
