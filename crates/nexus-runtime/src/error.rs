//! Runtime 层错误类型（阶段一）。

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("store error: {0}")]
    Store(#[from] nexus_store::StoreError),
    #[error("model error: {0}")]
    Model(String),
    #[error("cancelled by request")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, RuntimeError>;
