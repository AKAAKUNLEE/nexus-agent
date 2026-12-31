//! 仓储层错误类型。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("migration {0} failed: {1}")]
    Migration(i64, String),
    #[error("protocol error: {0}")]
    Protocol(#[from] nexus_protocol::ProtocolError),
    #[error("bundle error: {0}")]
    Bundle(#[from] nexus_protocol::BundleError),
}

pub type Result<T> = std::result::Result<T, StoreError>;
