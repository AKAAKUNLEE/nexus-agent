//! Anthropic provider 集成测试⑥⑦（mock HTTP 服务器，全离线）。

mod common;

use std::time::Duration;

use common::{MockResponse, MockServer};
use nexus_model::anthropic::AnthropicProvider;
use nexus_model::provider::{ChatProvider, Tier};
use nexus_model::{ChatMessage, ChatRequest, TokenUsage};
use nexus_protocol::Privacy;

const MESSAGES_OK: &str = r#"{"model":"claude-test","content":[{"type":"text","text":"Hello "},{"type":"text","text":"Claude!"},{"type":"tool_use","id":"t1","name":"x","input":{}}],"stop_reason":"end_turn","usage":{"input_tokens":9,"output_tokens":5}}"#;

fn provider(base_url: &str) -> AnthropicProvider {
    AnthropicProvider::new(
        Tier::Byok,
        "test-anthropic",
        base_url,
        Some("sk-ant-test".to_owned()),
        Some("claude-test".to_owned()),
        Duration::from_secs(5),
    )
    .expect("build provider")
}

/// ⑥ 正常 chat：/v1/messages 路径、x-api-key/anthropic-version 头、
/// content blocks 拼接（跳过非 text 块）、usage 映射、system 提取、max_tokens 缺省。
#[test]
fn test06_anthropic_chat_ok() {
    let server = MockServer::start(|_| MockResponse::json(200, MESSAGES_OK));
    let p = provider(&server.url);

    let req = ChatRequest::new(
        Privacy::Byok,
        vec![
            ChatMessage::system("You are helpful."),
            ChatMessage::user("hi"),
        ],
    );
    let resp = p.chat(&req).expect("chat ok");
    assert_eq!(resp.content, "Hello Claude!", "仅拼接 text 块");
    assert_eq!(resp.model, "claude-test");
    assert_eq!(resp.finish_reason.as_deref(), Some("end_turn"));
    assert_eq!(
        resp.usage,
        Some(TokenUsage {
            input_tokens: 9,
            output_tokens: 5
        })
    );

    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    let r = &recorded[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/messages");
    assert_eq!(r.header("x-api-key"), Some("sk-ant-test"));
    assert_eq!(r.header("anthropic-version"), Some("2023-06-01"));
    assert!(r.header("authorization").is_none(), "不用 Bearer 头");

    let body: serde_json::Value = serde_json::from_str(&r.body).expect("body json");
    assert_eq!(body["model"], "claude-test");
    assert_eq!(body["system"], "You are helpful.", "system 提取为顶层字段");
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["max_tokens"], 1024, "缺省 max_tokens");
}

/// ⑦ Anthropic SSE：message_start/content_block_delta/message_delta/message_stop
/// 事件序列（无 [DONE]，以连接关闭结束）。
#[test]
fn test07_anthropic_sse_stream() {
    let sse = "event: message_start\n\
               data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":0}}}\n\n\
               event: content_block_delta\n\
               data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi \"}}\n\n\
               event: content_block_delta\n\
               data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"there\"}}\n\n\
               event: message_delta\n\
               data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n\
               event: message_stop\n\
               data: {\"type\":\"message_stop\"}\n\n";
    let server = MockServer::start(move |_| MockResponse::sse(200, sse));
    let p = provider(&server.url).with_stream(true);

    let resp = p.chat(&request()).expect("sse chat ok");
    assert_eq!(resp.content, "Hi there");
    assert_eq!(resp.finish_reason.as_deref(), Some("end_turn"));
    assert_eq!(
        resp.usage,
        Some(TokenUsage {
            input_tokens: 4,
            output_tokens: 3
        }),
        "input 来自 message_start，output 来自 message_delta"
    );

    let recorded = server.requests();
    let body: serde_json::Value = serde_json::from_str(&recorded[0].body).expect("body json");
    assert_eq!(body["stream"], true);
}

fn request() -> ChatRequest {
    ChatRequest::new(Privacy::Byok, vec![ChatMessage::user("hi")])
}
