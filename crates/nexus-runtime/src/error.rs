//! Runtime 层错误类型。

/// runtime 统一错误。
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// 计划审批被拒绝（任务已置 cancelled，审批双路径审计在案）。
    #[error("plan approval rejected: {0}")]
    PlanRejected(String),
    /// 任务卡协议校验失败。
    #[error("protocol violation: {0}")]
    Protocol(#[from] nexus_protocol::ProtocolError),
    /// 序列化错误。
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// 存储错误。
    #[error("store error: {0}")]
    Store(#[from] nexus_store::StoreError),
    /// 调度器错误。
    #[error("scheduler error: {0}")]
    Core(#[from] nexus_core::CoreError),
    /// 模型调用错误（超时/HTTP 失败等）。
    #[error("model error: {0}")]
    Model(String),
}

pub type Result<T> = std::result::Result<T, RuntimeError>;
