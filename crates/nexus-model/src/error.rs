//! 模型层错误类型。

/// nexus-model 层统一错误。
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// HTTP 传输错误（provider 内部错误已归一为 `ProviderError`，此 variant 保留给传输层意外）。
    #[error("http error: {0}")]
    Http(String),
    /// 超时。
    #[error("timeout: {0}")]
    Timeout(String),
    /// 协议错误。
    #[error("protocol error: {0}")]
    Protocol(String),
    /// 配置加载/解析失败。
    #[error("config error: {0}")]
    Config(String),
    /// 路由链为空：无可用 provider（消息列出各 provider 的跳过原因）。
    #[error("no available model provider: {0}")]
    NoProvider(String),
}

pub type Result<T> = std::result::Result<T, ModelError>;
