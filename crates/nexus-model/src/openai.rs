//! OpenAI 兼容协议适配器：`POST {base_url}/chat/completions`。
//!
//! 非流式直解 JSON；流式（`with_stream(true)`）用 [`SseStreamParser`]
//! 逐块拼接 `delta.content`。错误归一为 [`ProviderError`]：
//! 429→RateLimited、5xx→Http(code)、超时→Timeout、其余传输错误→Network、
//! 响应解析失败→Protocol。

use std::io::BufRead;
use std::time::Duration;

use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};

use nexus_protocol::{ToolCall, ToolSpec};

use crate::error::{ModelError, Result};
use crate::provider::{ChatProvider, ProviderError, ProviderErrorKind, Tier};
use crate::sse::SseStreamParser;
use crate::types::{ChatMessage, ChatRequest, ChatResponse, TokenUsage};

/// 默认请求超时（构造时可覆盖）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// OpenAI 兼容 provider（本地 Ollama / BYOK / 平台网关均可用此协议）。
pub struct OpenAiProvider {
    tier: Tier,
    name: String,
    base_url: String,
    api_key: Option<String>,
    default_model: Option<String>,
    stream: bool,
    client: Client,
}

impl OpenAiProvider {
    /// `api_key` 为 `None` 时不发送 Authorization 头（本地端点通常无需 key）。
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

    /// 开关 SSE 流式模式（T4 默认关闭；流式消费端属 T6/T7）。
    pub fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }
}

impl ChatProvider for OpenAiProvider {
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

        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let body = WireRequest {
            model,
            messages: req.messages.iter().map(wire_message).collect(),
            tools: wire_tools(&req.tools),
            temperature: req.temperature,
            max_tokens: req.max_tokens,
            stream: if self.stream { Some(true) } else { None },
        };

        let mut request = self.client.post(&url);
        if self.stream {
            request = request.header("accept", "text/event-stream");
        }
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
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
            parse_completion(&text)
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
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireMessage {
    role: String,
    /// OpenAI 约定 tool_calls 轮次的 content 可为 null；请求侧恒为 Some。
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    /// role=tool 消息的调用关联 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// role=assistant 消息携带的工具调用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<WireToolCall>>,
}

#[derive(Serialize)]
struct WireTool {
    #[serde(rename = "type")]
    kind: String,
    function: WireFunction,
}

#[derive(Debug, Clone, Serialize)]
struct WireFunction {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: WireFunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireFunctionCall {
    name: String,
    /// arguments 为 JSON 字符串（OpenAI 约定）。
    arguments: String,
}

#[derive(Deserialize)]
struct WireCompletion {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireChoice {
    message: WireMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[derive(Deserialize)]
struct WireChunk {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<WireChunkChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireChunkChoice {
    #[serde(default)]
    delta: Option<WireDelta>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireDelta {
    #[serde(default)]
    content: Option<String>,
}

// ---------------------------------------------------------------------------
// 解析
// ---------------------------------------------------------------------------

fn parse_completion(text: &str) -> std::result::Result<ChatResponse, ProviderError> {
    let parsed: WireCompletion = serde_json::from_str(text).map_err(|e| {
        ProviderError::new(
            ProviderErrorKind::Protocol,
            format!("parse completion response: {e}"),
        )
    })?;
    let choice = parsed.choices.first().ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::Protocol,
            "completion returned no choices",
        )
    })?;
    let tool_calls = parse_tool_calls(choice.message.tool_calls.as_deref())?;
    Ok(ChatResponse {
        model: parsed.model.unwrap_or_default(),
        content: choice.message.content.clone().unwrap_or_default(),
        usage: parsed.usage.map(|u| TokenUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
        }),
        finish_reason: choice.finish_reason.clone(),
        tool_calls,
    })
}

/// wire tool_calls → 归一化 [`ToolCall`]；arguments 非法 JSON 视为协议错误。
fn parse_tool_calls(
    calls: Option<&[WireToolCall]>,
) -> std::result::Result<Vec<ToolCall>, ProviderError> {
    let Some(calls) = calls else {
        return Ok(Vec::new());
    };
    calls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let raw = c.function.arguments.trim();
            let args: serde_json::Value =
                serde_json::from_str(if raw.is_empty() { "{}" } else { raw }).map_err(|e| {
                    ProviderError::new(
                        ProviderErrorKind::Protocol,
                        format!("parse tool_call arguments: {e}"),
                    )
                })?;
            Ok(ToolCall {
                tool: c.function.name.clone(),
                args,
                call_id: Some(if c.id.trim().is_empty() {
                    format!("call_{i}")
                } else {
                    c.id.clone()
                }),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 请求侧归一化转换
// ---------------------------------------------------------------------------

/// 归一化消息 → wire 消息（tool_calls / tool_result 按 OpenAI 约定字段携带）。
fn wire_message(m: &ChatMessage) -> WireMessage {
    WireMessage {
        role: m.role.clone(),
        content: Some(m.content.clone()),
        tool_call_id: m.tool_call_id.clone(),
        tool_calls: if m.tool_calls.is_empty() {
            None
        } else {
            Some(
                m.tool_calls
                    .iter()
                    .enumerate()
                    .map(|(i, c)| WireToolCall {
                        id: c.call_id.clone().unwrap_or_else(|| format!("call_{i}")),
                        kind: "function".to_owned(),
                        function: WireFunctionCall {
                            name: c.tool.clone(),
                            arguments: args_to_string(&c.args),
                        },
                    })
                    .collect(),
            )
        },
    }
}

/// 工具声明 → wire 格式；permissions 属 runtime 门禁内部信息，绝不外发。
fn wire_tools(tools: &[ToolSpec]) -> Vec<WireTool> {
    tools
        .iter()
        .map(|t| WireTool {
            kind: "function".to_owned(),
            function: WireFunction {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: schema_or_default(&t.parameters),
            },
        })
        .collect()
}

/// arguments 必须是 JSON 对象字符串（OpenAI 约定）；非对象归一为 `{}`。
fn args_to_string(args: &serde_json::Value) -> String {
    if args.is_object() {
        serde_json::to_string(args).unwrap_or_else(|_| "{}".to_owned())
    } else {
        "{}".to_owned()
    }
}

/// 空/非对象 schema 兜底为 `{"type":"object"}`（OpenAI 要求 parameters 为对象）。
fn schema_or_default(v: &serde_json::Value) -> serde_json::Value {
    if v.is_object() {
        v.clone()
    } else {
        serde_json::json!({"type": "object"})
    }
}

#[derive(Default)]
struct StreamState {
    model: String,
    content: String,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
}

fn apply_chunk(payload: &str, state: &mut StreamState) -> std::result::Result<(), ProviderError> {
    let chunk: WireChunk = serde_json::from_str(payload).map_err(|e| {
        ProviderError::new(
            ProviderErrorKind::Protocol,
            format!("parse stream chunk: {e}"),
        )
    })?;
    if let Some(m) = chunk.model {
        state.model = m;
    }
    for choice in chunk.choices {
        if let Some(delta) = choice.delta
            && let Some(text) = delta.content
        {
            state.content.push_str(&text);
        }
        if choice.finish_reason.is_some() {
            state.finish_reason = choice.finish_reason;
        }
    }
    if let Some(u) = chunk.usage {
        state.usage = Some(TokenUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
        });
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
            break; // EOF
        }
        if let Some(payload) = parser.push_line(&line) {
            apply_chunk(&payload, &mut state)?;
        }
        if parser.is_done() {
            break; // data: [DONE]
        }
    }
    // 尾部事件：流不以空行结尾时仍尝试解析。
    if let Some(tail) = parser.finish() {
        apply_chunk(&tail, &mut state)?;
    }

    Ok(ChatResponse {
        model: state.model,
        content: state.content,
        usage: state.usage,
        finish_reason: state.finish_reason,
        // 流式 tool_calls 增量累积属 T7+；T6 agent 循环走非流式。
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

/// 错误体摘要（截断到 200 字符，避免审计/日志膨胀）。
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
