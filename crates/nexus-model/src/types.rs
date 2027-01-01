//! 归一化会话请求/响应类型。
//!
//! OpenAI 与 Anthropic 的 wire 格式差异在各自 provider 内反序列化后
//! 归一到这里的类型；本模块不感知任何 wire 细节。
//!
//! T6 function calling：[`ChatRequest`] 携带 [`ToolSpec`] 列表，
//! [`ChatResponse`] 回传模型请求的工具调用（[`ToolCall`]）；
//! 工具结果经 [`ChatMessage::tool_result`] 以 role=`tool` 消息回喂。

use nexus_protocol::{Privacy, ToolCall, ToolSpec};

/// 单条会话消息。`role` 沿用 OpenAI 约定：system / user / assistant / tool。
///
/// function calling 扩展字段（均为空时与纯文本消息等价）：
/// - [`tool_calls`](Self::tool_calls)：role=assistant 时模型本轮请求的工具调用；
/// - [`tool_call_id`](Self::tool_call_id)：role=tool 时对应的调用关联 id。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// assistant 消息携带的工具调用列表（其余角色为空）。
    pub tool_calls: Vec<ToolCall>,
    /// tool 消息对应的调用关联 id（其余角色为 None）。
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new("system", content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new("user", content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new("assistant", content)
    }

    /// assistant 消息携带工具调用（content 为同轮附带的文本，可为空）。
    pub fn with_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            tool_calls,
            tool_call_id: None,
        }
    }

    /// 工具执行结果消息；`content` 为工具结果（通常是序列化后的 JSON）。
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// 归一化模型调用请求。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    /// 隐私级别：Router 据此构建路由链；provider 本身不读取此字段。
    pub privacy: Privacy,
    /// 显式指定模型；`None` 表示用 provider 默认模型。
    pub model: Option<String>,
    /// 会话标识；Router 据此把模型调用审计关联到终端会话（不影响 provider wire）。
    pub session_id: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    /// 可供模型调用的工具（T6 function calling）；空列表 = 纯文本对话。
    ///
    /// `permissions` 字段仅供 runtime 门禁消费，provider 序列化 wire
    /// 时只取 name/description/parameters，绝不外发权限声明。
    pub tools: Vec<ToolSpec>,
}

impl ChatRequest {
    pub fn new(privacy: Privacy, messages: Vec<ChatMessage>) -> Self {
        Self {
            privacy,
            model: None,
            session_id: None,
            messages,
            temperature: None,
            max_tokens: None,
            tools: Vec::new(),
        }
    }

    /// 设置工具列表（builder 风格）。
    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }
}

/// 归一化 token 用量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// 归一化模型调用响应。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatResponse {
    pub model: String,
    pub content: String,
    pub usage: Option<TokenUsage>,
    pub finish_reason: Option<String>,
    /// 模型请求的工具调用（T6 function calling）；空 = 终答文本。
    pub tool_calls: Vec<ToolCall>,
}
