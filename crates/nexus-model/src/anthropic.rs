//! Anthropic Messages API 适配器：`POST {base_url}/v1/messages`。
//!
//! 与 OpenAI 协议的归一化差异：
//! - `system` 角色消息提取为顶层 `system` 字段（多条以空行拼接）；
//! - `max_tokens` 为必填（缺省 [`DEFAULT_MAX_TOKENS`]）；
//! - 响应 `content` 为 block 数组：`type == "text"` 块拼接为文本，
//!   `type == "tool_use"` 块归一化为工具调用（T6 function calling）；
//! - 请求消息支持 block 形态：assistant 历史携带 `tool_use` 块、
//!   工具结果以 user 消息的 `tool_result` 块回喂（Anthropic 约定）；
//! - 认证头为 `x-api-key` + `anthropic-version`；
//! - SSE 无 `[DONE]` 标记，以连接关闭（EOF）结束；事件类型在 `data` JSON
//!   的 `type` 字段区分（`message_start` / `content_block_delta` /
//!   `message_delta` / `message_stop`）。

use std::io::BufRead;
use std::time::Duration;

use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};

use nexus_protocol::{ToolCall, ToolSpec};

use crate::error::{ModelError, Result};
use crate::provider::{ChatProvider, ProviderError, ProviderErrorKind, Tier};
use crate::sse::SseStreamParser;
use crate::types::{ChatMessage, ChatRequest, ChatResponse, TokenUsage};

/// 默认请求超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Anthropic 必填 `max_tokens` 的缺省值。
pub const DEFAULT_MAX_TOKENS: u32 = 1024;

/// Anthropic Messages API 版本头。
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic provider（BYOK 层的 `protocol = "anthropic"` 选项）。
pub struct AnthropicProvider {
    tier: Tier,
    name: String,
    base_url: String,
    api_key: Option<String>,
    default_model: Option<String>,
    stream: bool,
    client: Client,
}

impl AnthropicProvider {
    pub fn new(
        tier: Tier,
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<String>,
        default_model: Option<String>,
        timeout: Duration,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| ModelError::Config(format!("build http client: {e}")))?;
        Ok(Self {
            tier,
            name: name.into(),
            base_url: base_url.into(),
            api_key,
            default_model,
            stream: false,
            client,
        })
    }

    /// 开关 SSE 流式模式（T4 默认关闭）。
    pub fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }
}

impl ChatProvider for AnthropicProvider {
    fn tier(&self) -> Tier {
        self.tier
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn default_model(&self) -> &str {
        self.default_model.as_deref().unwrap_or("")
    }

    fn chat(&self, req: &ChatRequest) -> std::result::Result<ChatResponse, ProviderError> {
        let model = req
            .model
            .clone()
            .or_else(|| self.default_model.clone())
            .filter(|m| !m.trim().is_empty())
            .ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::Protocol,
                    "no model specified (request.model and provider default both empty)",
                )
            })?;

        // system 角色消息提取为顶层字段；其余进 messages。
        let mut system_parts: Vec<&str> = Vec::new();
        let mut messages: Vec<WireMessage> = Vec::new();
        for m in &req.messages {
            if m.role == "system" {
                system_parts.push(&m.content);
            } else {
                messages.push(wire_message(m));
            }
        }
        if messages.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "anthropic requires at least one non-system message",
            ));
        }

        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let body = WireRequest {
            model,
            messages,
            tools: wire_tools(&req.tools),
            system: if system_parts.is_empty() {
                None
            } else {
                Some(system_parts.join("\n\n"))
            },
            max_tokens: req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            temperature: req.temperature,
            stream: if self.stream { Some(true) } else { None },
        };

        let mut request = self.client.post(&url);
        if self.stream {
            request = request.header("accept", "text/event-stream");
        }
        if let Some(key) = &self.api_key {
            request = request.header("x-api-key", key);
        }
        request = request.header("anthropic-version", ANTHROPIC_VERSION);

        let response = request.json(&body).send().map_err(map_transport)?;

        let status = response.status();
        if !status.is_success() {
            let body_text = response.text().unwrap_or_default();
            let kind = if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                ProviderErrorKind::RateLimited
            } else {
                ProviderErrorKind::Http(status.as_u16())
            };
            return Err(ProviderError::new(
                kind,
                format!("HTTP {}: {}", status.as_u16(), snippet(&body_text)),
            ));
        }

        if self.stream {
            read_sse(response)
        } else {
            let text = response.text().map_err(map_transport)?;
            parse_messages(&text)
        }
    }
}

// ---------------------------------------------------------------------------
// wire 类型
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct WireRequest {
    model: String,
    messages: Vec<WireMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

/// 消息内容：纯文本或 block 数组（tool_use / tool_result 历史）。
#[derive(Serialize)]
#[serde(untagged)]
enum WireContent {
    Plain(String),
    Blocks(Vec<WireBlockOut>),
}

#[derive(Serialize)]
struct WireMessage {
    role: String,
    content: WireContent,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireBlockOut {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
    },
}

#[derive(Serialize)]
struct WireTool {
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    input_schema: serde_json::Value,
}

#[derive(Deserialize)]
struct WireResponse {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    content: Vec<WireBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    /// tool_use 块：调用关联 id / 工具名 / 入参对象。
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

#[derive(Deserialize)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Option<WireEventDelta>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    message: Option<WireStartMessage>,
}

#[derive(Deserialize)]
struct WireEventDelta {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireStartMessage {
    #[serde(default)]
    usage: Option<WireUsage>,
}

// ---------------------------------------------------------------------------
// 解析
// ---------------------------------------------------------------------------

fn parse_messages(text: &str) -> std::result::Result<ChatResponse, ProviderError> {
    let parsed: WireResponse = serde_json::from_str(text).map_err(|e| {
        ProviderError::new(
            ProviderErrorKind::Protocol,
            format!("parse messages response: {e}"),
        )
    })?;
    let content: String = parsed
        .content
        .iter()
        .filter(|b| b.kind == "text")
        .filter_map(|b| b.text.as_deref())
        .collect();
    // tool_use 块 → 归一化工具调用（T6 function calling）。
    let mut tool_calls = Vec::new();
    for (call_idx, b) in parsed
        .content
        .iter()
        .filter(|b| b.kind == "tool_use")
        .enumerate()
    {
        tool_calls.push(ToolCall {
            tool: b.name.clone().unwrap_or_default(),
            args: b
                .input
                .clone()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| serde_json::json!({})),
            call_id: Some(
                b.id.clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("call_{call_idx}")),
            ),
        });
    }
    Ok(ChatResponse {
        model: parsed.model.unwrap_or_default(),
        content,
        usage: parsed.usage.map(|u| TokenUsage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
        }),
        finish_reason: parsed.stop_reason,
        tool_calls,
    })
}

#[derive(Default)]
struct StreamState {
    model: String,
    content: String,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
}

fn apply_event(payload: &str, state: &mut StreamState) -> std::result::Result<(), ProviderError> {
    let event: WireEvent = serde_json::from_str(payload).map_err(|e| {
        ProviderError::new(
            ProviderErrorKind::Protocol,
            format!("parse stream event: {e}"),
        )
    })?;
    match event.kind.as_str() {
        "message_start" => {
            if let Some(u) = event.message.and_then(|m| m.usage) {
                state.usage = Some(TokenUsage {
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                });
            }
        }
        "content_block_delta" => {
            if let Some(text) = event.delta.and_then(|d| d.text) {
                state.content.push_str(&text);
            }
        }
        "message_delta" => {
            if let Some(reason) = event.delta.and_then(|d| d.stop_reason) {
                state.finish_reason = Some(reason);
            }
            // usage 合并：message_start 给 input，message_delta 给 output，取各字段最大值。
            if let Some(u) = event.usage {
                let merged = TokenUsage {
                    input_tokens: state
                        .usage
                        .map_or(u.input_tokens, |s| s.input_tokens.max(u.input_tokens)),
                    output_tokens: state
                        .usage
                        .map_or(u.output_tokens, |s| s.output_tokens.max(u.output_tokens)),
                };
                state.usage = Some(merged);
            }
        }
        // message_stop 及其他事件类型：忽略。
        _ => {}
    }
    Ok(())
}

fn read_sse(response: Response) -> std::result::Result<ChatResponse, ProviderError> {
    let mut reader = std::io::BufReader::new(response);
    let mut parser = SseStreamParser::new();
    let mut state = StreamState::default();
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(map_io)?;
        if n == 0 {
            break; // EOF（Anthropic 流无 [DONE]，以连接关闭结束）
        }
        if let Some(payload) = parser.push_line(&line) {
            apply_event(&payload, &mut state)?;
        }
        if parser.is_done() {
            break;
        }
    }
    if let Some(tail) = parser.finish() {
        apply_event(&tail, &mut state)?;
    }

    Ok(ChatResponse {
        model: state.model,
        content: state.content,
        usage: state.usage,
        finish_reason: state.finish_reason,
        // 流式 tool_use 增量累积属 T7+；T6 agent 循环走非流式。
        tool_calls: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// 错误映射
// ---------------------------------------------------------------------------

fn map_transport(e: reqwest::Error) -> ProviderError {
    let kind = if e.is_timeout() {
        ProviderErrorKind::Timeout
    } else {
        ProviderErrorKind::Network
    };
    ProviderError::new(kind, e.to_string())
}

fn map_io(e: std::io::Error) -> ProviderError {
    ProviderError::new(ProviderErrorKind::Network, format!("read response: {e}"))
}

/// 错误体摘要（截断到 200 字符）。
fn snippet(body: &str) -> String {
    const MAX: usize = 200;
    let trimmed = body.trim();
    if trimmed.chars().count() <= MAX {
        trimmed.to_owned()
    } else {
        let cut: String = trimmed.chars().take(MAX).collect();
        format!("{cut}…")
    }
}

// ---------------------------------------------------------------------------
// 请求侧归一化转换
// ---------------------------------------------------------------------------

/// 归一化消息 → wire 消息。
///
/// - role=tool → user 消息 + `tool_result` block（Anthropic 约定工具结果归 user）；
/// - assistant 携带 tool_calls → `tool_use` block（前置文本 block 若有）；
/// - 其余 → 纯文本。
fn wire_message(m: &ChatMessage) -> WireMessage {
    if m.role == "tool" {
        return WireMessage {
            role: "user".to_owned(),
            content: WireContent::Blocks(vec![WireBlockOut::ToolResult {
                tool_use_id: m.tool_call_id.clone().unwrap_or_default(),
                content: m.content.clone(),
            }]),
        };
    }
    if !m.tool_calls.is_empty() {
        let mut blocks = Vec::new();
        if !m.content.trim().is_empty() {
            blocks.push(WireBlockOut::Text {
                text: m.content.clone(),
            });
        }
        for (i, c) in m.tool_calls.iter().enumerate() {
            blocks.push(WireBlockOut::ToolUse {
                id: c.call_id.clone().unwrap_or_else(|| format!("call_{i}")),
                name: c.tool.clone(),
                input: if c.args.is_object() {
                    c.args.clone()
                } else {
                    serde_json::json!({})
                },
            });
        }
        return WireMessage {
            role: m.role.clone(),
            content: WireContent::Blocks(blocks),
        };
    }
    WireMessage {
        role: m.role.clone(),
        content: WireContent::Plain(m.content.clone()),
    }
}

/// 工具声明 → wire 格式；permissions 属 runtime 门禁内部信息，绝不外发。
fn wire_tools(tools: &[ToolSpec]) -> Vec<WireTool> {
    tools
        .iter()
        .map(|t| WireTool {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: schema_or_default(&t.parameters),
        })
        .collect()
}

/// 空/非对象 schema 兜底为 `{"type":"object"}`（Anthropic 要求 input_schema 为对象）。
fn schema_or_default(v: &serde_json::Value) -> serde_json::Value {
    if v.is_object() {
        v.clone()
    } else {
        serde_json::json!({"type": "object"})
    }
}
