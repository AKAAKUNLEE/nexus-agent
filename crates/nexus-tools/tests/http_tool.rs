//! `http_fetch`：正常路径（审计记最终域名）+ 非 2xx + `file://` 拒绝 + 大 body 截断。

mod common;

use std::sync::Arc;

use common::{MockResponse, MockServer, TempWorkspace};
use nexus_protocol::{PermissionSet, ToolCall};
use nexus_store::Store;
use nexus_tools::{AUDIT_TOOL_CALL, HostConfig, ToolContext, ToolErrorKind, ToolHost};
use serde_json::json;

fn net_ctx(ws: &TempWorkspace, task: &str, store: Arc<Store>) -> ToolContext {
    ToolContext::new(ws.root.clone(), task)
        .with_authorized(PermissionSet::ALL)
        .with_store(store)
}

#[test]
fn http_200_records_domain() {
    let server = MockServer::start(|_req| MockResponse::json(200, r#"{"hello":"world"}"#));
    let ws = TempWorkspace::new("http-ok");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let host = ToolHost::new(HostConfig::default());
    let c = net_ctx(&ws, "HTTP-OK", store.clone());
    let call = ToolCall {
        tool: "http_fetch".into(),
        args: json!({"url": format!("{}/data", server.url)}),
        call_id: None,
    };
    let out = host.execute(&call, &c).expect("200 should succeed");
    assert_eq!(out["status"], 200);
    assert_eq!(out["body"], r#"{"hello":"world"}"#);
    assert_eq!(out["truncated"], false);

    let audits = store
        .query_audit(Some("HTTP-OK"), Some(AUDIT_TOOL_CALL), 10)
        .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].payload["ok"], true);
    // 域名记录为最终响应 URL 的 host。
    assert_eq!(audits[0].payload["domain"], "127.0.0.1");
}

#[test]
fn http_500_is_http_error_and_audited() {
    let server = MockServer::start(|_req| MockResponse::json(500, "boom"));
    let ws = TempWorkspace::new("http-500");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let host = ToolHost::new(HostConfig::default());
    let c = net_ctx(&ws, "HTTP-500", store.clone());
    let call = ToolCall {
        tool: "http_fetch".into(),
        args: json!({"url": format!("{}/fail", server.url)}),
        call_id: None,
    };
    let err = host.execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Http);

    let audits = store
        .query_audit(Some("HTTP-500"), Some(AUDIT_TOOL_CALL), 10)
        .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].payload["ok"], false);
    assert_eq!(audits[0].payload["error"]["kind"], "http");
    // 失败也记域名（退回请求 URL 的 host，至少留痕尝试目标）。
    assert_eq!(audits[0].payload["domain"], "127.0.0.1");
}

#[test]
fn file_url_rejected() {
    let ws = TempWorkspace::new("http-file");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let host = ToolHost::new(HostConfig::default());
    let c = net_ctx(&ws, "HTTP-FILE", store);
    let call = ToolCall {
        tool: "http_fetch".into(),
        args: json!({"url": "file:///etc/passwd"}),
        call_id: None,
    };
    let err = host.execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::InvalidArgs);
}

#[test]
fn http_large_body_truncated() {
    let big = "x".repeat(100_000);
    let server = MockServer::start(move |_req| MockResponse::json(200, big.clone()));
    let ws = TempWorkspace::new("http-trunc");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let host = ToolHost::new(HostConfig::default());
    let c = net_ctx(&ws, "HTTP-TRUNC", store);
    let call = ToolCall {
        tool: "http_fetch".into(),
        args: json!({"url": format!("{}/big", server.url), "max_bytes": 1024}),
        call_id: None,
    };
    let out = host.execute(&call, &c).expect("200 should succeed");
    assert_eq!(out["truncated"], true);
    assert_eq!(out["bytes"], 1024);
}
