//! 工具执行错误类型：分类 + 可重试标记。

use serde::Serialize;

/// 错误分类。`retryable`：是否值得重试同一调用（超时/瞬时网络失败）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorKind {
    /// 权限门禁拒绝（未授权 / 白名单外 / 插件越权 / 重复注册）。
    Denied,
    /// 沙箱路径越界（工作区挂载根之外或非法组件）。
    Sandbox,
    /// 参数校验失败。
    InvalidArgs,
    /// 工具未找到。
    NotFound,
    /// 超时（子进程 / 插件 RPC）。
    Timeout,
    /// HTTP 非 2xx 或请求失败。
    Http,
    /// 子进程 spawn / 等待失败。
    Exec,
    /// 文件 IO 或序列化失败。
    Io,
    /// 插件进程 / 协议失败。
    Plugin,
}

impl ToolErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::Sandbox => "sandbox",
            Self::InvalidArgs => "invalid_args",
            Self::NotFound => "not_found",
            Self::Timeout => "timeout",
            Self::Http => "http",
            Self::Exec => "exec",
            Self::Io => "io",
            Self::Plugin => "plugin",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::Timeout | Self::Http)
    }
}

/// 工具执行错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}: {message}", kind.as_str())]
pub struct ToolError {
    pub kind: ToolErrorKind,
    pub message: String,
}

impl ToolError {
    pub fn new(kind: ToolErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn retryable(&self) -> bool {
        self.kind.retryable()
    }
}

pub type Result<T> = std::result::Result<T, ToolError>;
