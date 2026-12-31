//! T6 function calling 归一化集成测试（mock HTTP 服务器，全离线）。
//!
//! 覆盖：OpenAI `tools`/`tool_calls` wire 形态与解析、Anthropic
//! `input_schema`/`tool_use`/`tool_result` block 形态与解析、
//! 坏 arguments 协议错误、id 兜底、permissions 不外发。

mod common;

use std::time::Duration;

use common::{MockResponse, MockServer};
use nexus_model::anthropic::AnthropicProvider;
use nexus_model::openai::OpenAiProvider;
use nexus_model::provider::{ChatProvider, ProviderErrorKind, Tier};
use nexus_model::{ChatMessage, ChatRequest};
use nexus_protocol::{Permission, PermissionSet, Privacy, ToolCall, ToolSpec};
use serde_json::{Value, json};

fn openai_provider(base_url: &str) -> OpenAiProvider {
    OpenAiProvider::new(
        Tier::Byok,
        "test-openai",
        base_url,
        Some("sk-test".to_owned()),
        Some("test-model".to_owned()),
        Duration::from_secs(5),
    )
    .expect("build openai provider")
}

fn anthropic_provider(base_url: &str) -> AnthropicProvider {
    AnthropicProvider::new(
        Tier::Byok,
        "test-anthropic",
        base_url,
        Some("sk-ant-test".to_owned()),
        Some("claude-test".to_owned()),
        Duration::from_secs(5),
    )
    .expect("build anthropic provider")
}

fn fs_spec() -> ToolSpec {
    ToolSpec {
        name: "fs_write".to_owned(),
        description: "写入工作区文件".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"}
            }
        }),
        permissions: PermissionSet::from_permissions(&[Permission::Write]),
    }
}

fn read_spec() -> ToolSpec {
    ToolSpec {
        name: "fs_read".to_owned(),
        description: "读取工作区文件".to_owned(),
        parameters: json!({"type": "object"}),
        permissions: PermissionSet::from_permissions(&[Permission::Read]),
    }
}

fn body_of(server: &MockServer) -> Value {
    let recorded = server.requests();
    assert_eq!(recorded.len(), 1, "应恰好一次请求");
    serde_json::from_str(&recorded[0].body).expect("request body json")
}

// ---------------------------------------------------------------------------
// OpenAI 兼容协议
// ---------------------------------------------------------------------------

/// ① 请求携带 tools wire 形态；permissions 声明绝不外发。
#[test]
fn test01_openai_request_carries_tools_without_permissions() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"m","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        )
    });
    let p = openai_provider(&format!("{}/v1", server.url));
    let req = ChatRequest::new(Privacy::Byok, vec![ChatMessage::user("hi")])
        .with_tools(vec![fs_spec(), read_spec()]);

    p.chat(&req).expect("chat ok");

    let body = body_of(&server);
    let tools = body["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["function"]["name"], "fs_write");
    assert_eq!(tools[0]["function"]["description"], "写入工作区文件");
    assert_eq!(tools[0]["function"]["parameters"]["type"], "object");
    // 权限属 runtime 门禁内部信息：wire 上任何位置都不得出现。
    assert!(tools[0].get("permissions").is_none());
    assert!(tools[0]["function"].get("permissions").is_none());
    assert!(
        !body.to_string().contains("\"permissions\""),
        "wire body 不得包含 permissions 字段"
    );
}

/// ② 响应 tool_calls 解析：content=null 容忍、arguments 字符串→Value、id 透传。
#[test]
fn test02_openai_parses_tool_calls_response() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"m","choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"fs_read","arguments":"{\"path\":\"a.txt\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        )
    });
    let p = openai_provider(&format!("{}/v1", server.url));

    let resp = p
        .chat(&ChatRequest::new(
            Privacy::Byok,
            vec![ChatMessage::user("hi")],
        ))
        .expect("chat ok");

    assert_eq!(resp.content, "", "content=null 归一为空串");
    assert_eq!(resp.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].tool, "fs_read");
    assert_eq!(resp.tool_calls[0].args, json!({"path": "a.txt"}));
    assert_eq!(resp.tool_calls[0].call_id.as_deref(), Some("c1"));
    assert_eq!(
        resp.usage,
        Some(nexus_model::TokenUsage {
            input_tokens: 10,
            output_tokens: 5
        })
    );
}

/// ③ arguments 非法 JSON → Protocol 错误（不可降级类别）。
#[test]
fn test03_openai_bad_tool_call_arguments_is_protocol_error() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"m","choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"fs_read","arguments":"{bad json"}}]}}]}"#,
        )
    });
    let p = openai_provider(&format!("{}/v1", server.url));

    let err = p
        .chat(&ChatRequest::new(
            Privacy::Byok,
            vec![ChatMessage::user("hi")],
        ))
        .expect_err("bad arguments must fail");
    assert!(
        matches!(err.kind, ProviderErrorKind::Protocol),
        "expected Protocol kind, got {:?}",
        err.kind
    );
    assert!(err.message.contains("arguments"));
}

/// ④ 工具历史 wire 形态：assistant tool_calls（arguments 为 JSON 字符串）
///    + tool 结果消息（role=tool + tool_call_id）。
#[test]
fn test04_openai_tool_history_wire_shape() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"m","choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}"#,
        )
    });
    let p = openai_provider(&format!("{}/v1", server.url));
    let req = ChatRequest::new(
        Privacy::Byok,
        vec![
            ChatMessage::user("do it"),
            ChatMessage::with_tool_calls(
                "",
                vec![ToolCall {
                    tool: "fs_write".to_owned(),
                    args: json!({"path": "a.txt", "content": "hi"}),
                    call_id: Some("c1".to_owned()),
                }],
            ),
            ChatMessage::tool_result("c1", r#"{"ok":true}"#),
        ],
    );

    p.chat(&req).expect("chat ok");

    let body = body_of(&server);
    let msgs = body["messages"].as_array().expect("messages");
    assert_eq!(msgs.len(), 3);
    // assistant 历史：tool_calls 数组 + arguments JSON 字符串。
    let tc = &msgs[1]["tool_calls"][0];
    assert_eq!(tc["id"], "c1");
    assert_eq!(tc["type"], "function");
    assert_eq!(tc["function"]["name"], "fs_write");
    let args: Value = serde_json::from_str(tc["function"]["arguments"].as_str().expect("args str"))
        .expect("arguments is valid json string");
    assert_eq!(args, json!({"path": "a.txt", "content": "hi"}));
    // tool 结果消息。
    assert_eq!(msgs[2]["role"], "tool");
    assert_eq!(msgs[2]["tool_call_id"], "c1");
    assert_eq!(msgs[2]["content"], r#"{"ok":true}"#);
}

/// ⑤ arguments 空串 → 归一为空对象（宽容本地端点缺省行为）。
#[test]
fn test05_openai_empty_arguments_becomes_empty_object() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"m","choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c9","type":"function","function":{"name":"http_fetch","arguments":""}}]}}]}"#,
        )
    });
    let p = openai_provider(&format!("{}/v1", server.url));

    let resp = p
        .chat(&ChatRequest::new(
            Privacy::Byok,
            vec![ChatMessage::user("hi")],
        ))
        .expect("chat ok");
    assert_eq!(resp.tool_calls[0].args, json!({}));
    assert_eq!(resp.tool_calls[0].call_id.as_deref(), Some("c9"));
}

// ---------------------------------------------------------------------------
// Anthropic Messages API
// ---------------------------------------------------------------------------

/// ⑥ 请求携带 tools wire 形态（input_schema）；permissions 不外发。
#[test]
fn test06_anthropic_request_carries_tools_wire_shape() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"claude-test","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#,
        )
    });
    let p = anthropic_provider(&server.url);
    let req =
        ChatRequest::new(Privacy::Byok, vec![ChatMessage::user("hi")]).with_tools(vec![fs_spec()]);

    p.chat(&req).expect("chat ok");

    let body = body_of(&server);
    let tools = body["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "fs_write");
    assert_eq!(tools[0]["description"], "写入工作区文件");
    assert_eq!(tools[0]["input_schema"]["type"], "object");
    assert!(tools[0].get("permissions").is_none());
    assert!(!body.to_string().contains("\"permissions\""));
}

/// ⑦ 响应 tool_use block 解析：text 拼接 + 工具调用归一 + 缺 id 兜底。
#[test]
fn test07_anthropic_parses_tool_use_blocks() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"claude-test","content":[{"type":"text","text":"calling"},{"type":"tool_use","id":"tu_1","name":"shell_exec","input":{"argv":["echo","hi"]}},{"type":"tool_use","name":"fs_read","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":9,"output_tokens":5}}"#,
        )
    });
    let p = anthropic_provider(&server.url);

    let resp = p
        .chat(&ChatRequest::new(
            Privacy::Byok,
            vec![ChatMessage::user("hi")],
        ))
        .expect("chat ok");

    assert_eq!(resp.content, "calling");
    assert_eq!(resp.finish_reason.as_deref(), Some("tool_use"));
    assert_eq!(resp.tool_calls.len(), 2);
    assert_eq!(resp.tool_calls[0].tool, "shell_exec");
    assert_eq!(resp.tool_calls[0].args, json!({"argv": ["echo", "hi"]}));
    assert_eq!(resp.tool_calls[0].call_id.as_deref(), Some("tu_1"));
    // 第二个 tool_use 缺 id → call_{idx} 兜底。
    assert_eq!(resp.tool_calls[1].tool, "fs_read");
    assert_eq!(resp.tool_calls[1].args, json!({}));
    assert_eq!(resp.tool_calls[1].call_id.as_deref(), Some("call_1"));
}

/// ⑧ 工具历史 wire 形态：assistant tool_use block + tool_result 归 user 消息。
#[test]
fn test08_anthropic_tool_history_wire_shape() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            r#"{"model":"claude-test","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn"}"#,
        )
    });
    let p = anthropic_provider(&server.url);
    let req = ChatRequest::new(
        Privacy::Byok,
        vec![
            ChatMessage::user("do it"),
            ChatMessage::with_tool_calls(
                "let me write",
                vec![ToolCall {
                    tool: "fs_write".to_owned(),
                    args: json!({"path": "a.txt"}),
                    call_id: Some("c1".to_owned()),
                }],
            ),
            ChatMessage::tool_result("c1", r#"{"ok":true}"#),
        ],
    );

    p.chat(&req).expect("chat ok");

    let body = body_of(&server);
    let msgs = body["messages"].as_array().expect("messages");
    assert_eq!(msgs.len(), 3);
    // assistant 历史：文本块 + tool_use 块。
    let blocks = msgs[1]["content"].as_array().expect("assistant blocks");
    assert_eq!(blocks[0], json!({"type": "text", "text": "let me write"}));
    assert_eq!(blocks[1]["type"], "tool_use");
    assert_eq!(blocks[1]["id"], "c1");
    assert_eq!(blocks[1]["name"], "fs_write");
    assert_eq!(blocks[1]["input"], json!({"path": "a.txt"}));
    // tool 结果：user 消息 + tool_result 块（Anthropic 约定）。
    assert_eq!(msgs[2]["role"], "user");
    let rb = msgs[2]["content"].as_array().expect("tool_result blocks");
    assert_eq!(rb[0]["type"], "tool_result");
    assert_eq!(rb[0]["tool_use_id"], "c1");
    assert_eq!(rb[0]["content"], r#"{"ok":true}"#);
}
