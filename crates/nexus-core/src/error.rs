//! 编排内核错误类型。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("store error: {0}")]
    Store(#[from] nexus_store::StoreError),
    #[error("protocol error: {0}")]
    Protocol(#[from] nexus_protocol::ProtocolError),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("scheduler stuck: {0}")]
    Stuck(String),
    #[error("channel error: {0}")]
    Channel(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;
