use thiserror::Error;

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("invalid path rejected: {0}")]
    InvalidPath(String),

    #[error("limit exceeded: {0}")]
    LimitExceeded(String),

    #[error("TLS / identity error: {0}")]
    Tls(String),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("discovery error: {0}")]
    Discovery(String),

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("integrity mismatch: {0}")]
    IntegrityMismatch(String),

    #[error("source file changed during transfer: {0}")]
    SourceChanged(String),

    #[error("destination conflict: {0}")]
    Conflict(String),

    #[error("transfer cancelled")]
    Cancelled,

    #[error("transfer paused")]
    Paused,
}
