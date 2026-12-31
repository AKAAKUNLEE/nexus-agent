//! `submit_result` 产出 RESULT-BLOCK + registry 重名拒绝 + 审计对账（拒绝必留痕）。

mod common;

use std::sync::Arc;

use common::TempWorkspace;
use nexus_protocol::ToolCall;
use nexus_store::Store;
use nexus_tools::tools::fs_read::FsRead;
use nexus_tools::{
    AUDIT_TOOL_CALL, HostConfig, ToolContext, ToolErrorKind, ToolHost, ToolRegistry,
};
use serde_json::json;

#[test]
fn submit_result_produces_result_block() {
    let host = ToolHost::new(HostConfig::default());
    let ws = TempWorkspace::new("misc-submit");
    let store = Arc::new(Store::open_in_memory().unwrap());
    // submit_result 权限集为空：默认空授权即放行。
    let c = ToolContext::new(ws.root.clone(), "MISC-1").with_store(store);
    let call = ToolCall {
        tool: "submit_result".into(),
        args: json!({"status": "done", "summary": "s", "artifacts": ["a.txt", "b.txt"]}),
        call_id: None,
    };
    let out = host
        .execute(&call, &c)
        .expect("submit_result should succeed");
    assert_eq!(out["protocol_version"], "v1");
    assert_eq!(out["code"], "MISC-1");
    assert_eq!(out["status"], "done");
    assert_eq!(out["summary"], "s");
    assert_eq!(out["artifacts"][0], "a.txt");
    assert_eq!(out["artifacts"][1], "b.txt");
    // usage 置零（模型用量由 T6 runtime 合并）。
    assert_eq!(out["usage"]["tokens_in"], 0);
    assert_eq!(out["usage"]["tokens_out"], 0);
    assert_eq!(out["usage"]["cost_micros"], 0);
    assert_eq!(out["usage"]["elapsed_ms"], 0);
}

#[test]
fn submit_result_invalid_status() {
    let host = ToolHost::new(HostConfig::default());
    let ws = TempWorkspace::new("misc-badstatus");
    let c = ToolContext::new(ws.root.clone(), "MISC-2");
    let call = ToolCall {
        tool: "submit_result".into(),
        args: json!({"status": "maybe"}),
        call_id: None,
    };
    let err = host.execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::InvalidArgs);
}

#[test]
fn registry_rejects_duplicate() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(FsRead)).expect("first register");
    let err = reg.register(Arc::new(FsRead)).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
    assert_eq!(reg.len(), 1);
}

#[test]
fn audit_reconciliation() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let host = ToolHost::new(HostConfig::default());
    let ws = TempWorkspace::new("misc-audit");
    let c = ToolContext::new(ws.root.clone(), "MISC-A").with_store(store.clone());
    // 3 次 submit_result（空权限放行）+ 1 次 fs_write（空授权被拒）= 4 条审计。
    for _ in 0..3 {
        let call = ToolCall {
            tool: "submit_result".into(),
            args: json!({"status": "done"}),
            call_id: None,
        };
        host.execute(&call, &c).expect("submit ok");
    }
    let denied = ToolCall {
        tool: "fs_write".into(),
        args: json!({"path": "x.txt", "content": "y"}),
        call_id: None,
    };
    assert!(host.execute(&denied, &c).is_err());

    let audits = store
        .query_audit(Some("MISC-A"), Some(AUDIT_TOOL_CALL), 100)
        .unwrap();
    assert_eq!(audits.len(), 4, "each call must produce exactly one audit");
    for a in &audits {
        assert_eq!(a.actor.as_deref(), Some("tools"));
        assert_eq!(a.task_code.as_deref(), Some("MISC-A"));
        assert_eq!(a.kind, AUDIT_TOOL_CALL);
    }
    // 前 3 条成功、最后 1 条被拒，均留痕。
    assert!(audits[..3].iter().all(|a| a.payload["ok"] == true));
    assert_eq!(audits[3].payload["ok"], false);
}
