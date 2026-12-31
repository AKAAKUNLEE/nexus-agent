//! Provider 抽象：层级、wire 协议、错误分类与 [`ChatProvider`] trait。

use std::fmt;

use crate::types::{ChatRequest, ChatResponse};

/// 模型层级：本地 / BYOK / 平台（配置概念，与 wire 协议正交）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tier {
    Local,
    Byok,
    Platform,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Local => "local",
            Tier::Byok => "byok",
            Tier::Platform => "platform",
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// wire 协议适配类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// OpenAI 兼容 `/chat/completions`。
    Openai,
    /// Anthropic Messages API。
    Anthropic,
}

/// 失败分类：决定 Router 能否降级到下一层。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderErrorKind {
    /// 连接失败 / DNS / TLS 等网络层错误。
    Network,
    /// 请求超时。
    Timeout,
    /// 非 2xx HTTP 响应（保留状态码）。
    Http(u16),
    /// 429 限流。
    RateLimited,
    /// 响应体不符合协议（解析失败）。
    Protocol,
}

impl ProviderErrorKind {
    /// 该类失败是否可降级到下一层 provider。
    ///
    /// 规则：网络/超时/限流/5xx/协议解析失败可降级；
    /// 其余 4xx（如 400 坏请求）说明请求本身有误，换层无益，立即失败。
    pub fn can_fallback(&self) -> bool {
        match self {
            Self::Network | Self::Timeout | Self::RateLimited | Self::Protocol => true,
            Self::Http(code) => (500..=599).contains(code),
        }
    }
}

/// Provider 调用错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub message: String,
    pub kind: ProviderErrorKind,
}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind,
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for ProviderError {}

/// 聊天补全 provider（协议实例）。实现须 `Send + Sync`（调度器 worker 线程共享）。
pub trait ChatProvider: Send + Sync {
    fn tier(&self) -> Tier;
    /// Provider 名称（配置 `name` / "local" / "platform"）。
    fn name(&self) -> &str;
    fn base_url(&self) -> &str;
    /// 请求未显式指定模型时的默认模型。
    fn default_model(&self) -> &str;
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, ProviderError>;
}
