use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodeGraphError {
    #[error("unsupported source language for path '{0}'")]
    UnsupportedLanguage(String),

    #[error("tree-sitter parse failure: {0}")]
    ParseError(String),

    #[error("sqlite error: {0}")]
    Database(#[from] anyhow::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
