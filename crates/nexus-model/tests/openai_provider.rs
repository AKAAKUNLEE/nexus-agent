//! OpenAI 兼容 provider 集成测试①–⑤（mock HTTP 服务器，全离线）。

mod common;

use std::time::Duration;

use common::{MockResponse, MockServer};
use nexus_model::openai::OpenAiProvider;
use nexus_model::provider::{ChatProvider, ProviderErrorKind, Tier};
use nexus_model::{ChatMessage, ChatRequest, TokenUsage};
use nexus_protocol::Privacy;

const COMPLETION_OK: &str = r#"{"model":"test-model","choices":[{"message":{"role":"assistant","content":"Hello!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7}}"#;

fn provider(base_url: &str, timeout: Duration) -> OpenAiProvider {
    OpenAiProvider::new(
        Tier::Byok,
        "test-openai",
        base_url,
        Some("sk-test".to_owned()),
        Some("test-model".to_owned()),
        timeout,
    )
    .expect("build provider")
}

fn request() -> ChatRequest {
    ChatRequest::new(Privacy::Byok, vec![ChatMessage::user("hi")])
}

/// ① 正常 chat：路径 / Authorization / body 字段 / 响应 content+usage 解析。
#[test]
fn test01_openai_chat_ok() {
    let server = MockServer::start(|_| MockResponse::json(200, COMPLETION_OK));
    let p = provider(&format!("{}/v1", server.url), Duration::from_secs(5));

    let resp = p.chat(&request()).expect("chat ok");
    assert_eq!(resp.content, "Hello!");
    assert_eq!(resp.model, "test-model");
    assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
    assert_eq!(
        resp.usage,
        Some(TokenUsage {
            input_tokens: 11,
            output_tokens: 7
        })
    );

    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    let r = &recorded[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/chat/completions");
    assert_eq!(r.header("authorization"), Some("Bearer sk-test"));

    let body: serde_json::Value = serde_json::from_str(&r.body).expect("body json");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"], "hi");
    assert!(body.get("stream").is_none(), "非流式不带 stream 字段");
}

/// ② 500 → Http(500) 可降级错误。
#[test]
fn test02_openai_500_fallbackable() {
    let server = MockServer::start(|_| MockResponse::json(500, r#"{"error":"boom"}"#));
    let p = provider(&server.url, Duration::from_secs(5));

    let err = p.chat(&request()).expect_err("500 must fail");
    assert_eq!(err.kind, ProviderErrorKind::Http(500));
    assert!(err.kind.can_fallback());
    assert!(err.message.contains("500"));
}

/// ③ 400 → Http(400) 不可降级（请求本身错误）。
#[test]
fn test03_openai_400_not_fallbackable() {
    let server = MockServer::start(|_| MockResponse::json(400, r#"{"error":"bad request"}"#));
    let p = provider(&server.url, Duration::from_secs(5));

    let err = p.chat(&request()).expect_err("400 must fail");
    assert_eq!(err.kind, ProviderErrorKind::Http(400));
    assert!(!err.kind.can_fallback());
}

/// ④ 超时：mock 延迟 500ms + client timeout 50ms → Timeout 可降级。
#[test]
fn test04_openai_timeout() {
    let server = MockServer::start(|_| MockResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: "{}".to_owned(),
        delay: Duration::from_millis(500),
    });
    let p = provider(&server.url, Duration::from_millis(50));

    let err = p.chat(&request()).expect_err("timeout must fail");
    assert_eq!(err.kind, ProviderErrorKind::Timeout);
    assert!(err.kind.can_fallback());
    assert!(server.request_count() >= 1, "请求已到达 mock");
}

/// ⑤ SSE 多块 + [DONE] 拼接；请求体带 stream:true。
#[test]
fn test05_openai_sse_stream() {
    let sse = "data: {\"model\":\"test-model\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
               data: {\"model\":\"test-model\",\"choices\":[{\"delta\":{\"content\":\"lo!\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n\
               data: [DONE]\n\n";
    let server = MockServer::start(move |_| MockResponse::sse(200, sse));
    let p = provider(&server.url, Duration::from_secs(5)).with_stream(true);

    let resp = p.chat(&request()).expect("sse chat ok");
    assert_eq!(resp.content, "Hello!");
    assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
    assert_eq!(
        resp.usage,
        Some(TokenUsage {
            input_tokens: 3,
            output_tokens: 2
        })
    );

    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].header("accept"), Some("text/event-stream"));
    let body: serde_json::Value = serde_json::from_str(&recorded[0].body).expect("body json");
    assert_eq!(body["stream"], true);
}
