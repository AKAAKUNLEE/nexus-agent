//! 验收①②：路径越界拒绝 + 超权调用拒绝（每条拒绝均断言审计留痕）。

mod common;

use std::sync::Arc;

use common::TempWorkspace;
use nexus_protocol::{PermissionSet, ToolCall};
use nexus_store::Store;
use nexus_tools::{AUDIT_TOOL_CALL, HostConfig, ToolContext, ToolErrorKind, ToolHost};
use serde_json::json;

fn host() -> ToolHost {
    ToolHost::new(HostConfig::default())
}

fn ctx(ws: &TempWorkspace, task: &str, auth: PermissionSet, store: Arc<Store>) -> ToolContext {
    ToolContext::new(ws.root.clone(), task)
        .with_authorized(auth)
        .with_store(store)
}

/// 取最后一条审计，断言 `ok=false` 并返回 payload。
fn last_failed_audit(store: &Store, task: &str) -> serde_json::Value {
    let audits = store
        .query_audit(Some(task), Some(AUDIT_TOOL_CALL), 50)
        .expect("query audit");
    let last = audits
        .last()
        .unwrap_or_else(|| panic!("expected at least one audit entry for {task}"));
    assert_eq!(
        last.payload["ok"], false,
        "rejection must be audited ok=false"
    );
    last.payload.clone()
}

// ---------------------------------------------------------------------------
// 验收①：路径越界拒绝
// ---------------------------------------------------------------------------

#[test]
fn fs_read_relative_escape_rejected() {
    let ws = TempWorkspace::new("esc-rel");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(&ws, "ESC-REL", PermissionSet::ALL, store.clone());
    let call = ToolCall {
        tool: "fs_read".into(),
        args: json!({"path": "../outside.txt"}),
        call_id: None,
    };
    let err = host().execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Sandbox);
    assert_eq!(
        last_failed_audit(&store, "ESC-REL")["error"]["kind"],
        "sandbox"
    );
}

#[test]
fn fs_read_absolute_escape_rejected() {
    let ws = TempWorkspace::new("esc-abs");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(&ws, "ESC-ABS", PermissionSet::ALL, store.clone());
    let outside = ws.root.parent().unwrap().join("outside-abs-target.txt");
    let call = ToolCall {
        tool: "fs_read".into(),
        args: json!({"path": outside.to_str().unwrap()}),
        call_id: None,
    };
    let err = host().execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Sandbox);
    assert_eq!(
        last_failed_audit(&store, "ESC-ABS")["error"]["kind"],
        "sandbox"
    );
}

#[test]
fn fs_write_new_file_escape_rejected() {
    let ws = TempWorkspace::new("esc-write");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(&ws, "ESC-W", PermissionSet::ALL, store.clone());
    let call = ToolCall {
        tool: "fs_write".into(),
        args: json!({"path": "../newfile.txt", "content": "x"}),
        call_id: None,
    };
    let err = host().execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Sandbox);
    assert_eq!(
        last_failed_audit(&store, "ESC-W")["error"]["kind"],
        "sandbox"
    );
    // 越界写被拒：目标文件不得被创建。
    assert!(!ws.root.parent().unwrap().join("newfile.txt").exists());
}

#[cfg(windows)]
#[test]
fn fs_read_junction_escape_rejected() {
    let ws = TempWorkspace::new("esc-junction");
    // root 外（同一 temp 父目录）建目录 + 文件，root 内建 junction 指向它。
    let outside = ws
        .root
        .parent()
        .unwrap()
        .join(format!("outside-junction-{}", std::process::id()));
    std::fs::create_dir_all(&outside).expect("create outside dir");
    std::fs::write(outside.join("secret.txt"), "leak").expect("write secret");

    let link = ws.root.join("link");
    let mklink = std::process::Command::new("cmd")
        .args([
            "/c",
            "mklink",
            "/J",
            link.to_str().unwrap(),
            outside.to_str().unwrap(),
        ])
        .status();
    // junction 创建失败（权限/环境）则优雅跳过。
    if !mklink.map(|s| s.success()).unwrap_or(false) || !link.exists() {
        let _ = std::fs::remove_dir_all(&outside);
        eprintln!("skip junction test: mklink failed or link missing");
        return;
    }

    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(&ws, "ESC-J", PermissionSet::ALL, store.clone());
    let call = ToolCall {
        tool: "fs_read".into(),
        args: json!({"path": "link/secret.txt"}),
        call_id: None,
    };
    let err = host().execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Sandbox);
    assert_eq!(
        last_failed_audit(&store, "ESC-J")["error"]["kind"],
        "sandbox"
    );

    // 清理：rmdir 只删 junction 点、不触目标。
    let _ = std::process::Command::new("cmd")
        .args(["/c", "rmdir", link.to_str().unwrap()])
        .status();
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(windows)]
#[test]
fn fs_read_case_variant_resolves() {
    // Windows 大小写不敏感：canonicalize 归一后大小写变体不应被误拒。
    let ws = TempWorkspace::new("case");
    std::fs::write(ws.root.join("data.txt"), "hello-case").expect("write");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(
        &ws,
        "CASE",
        PermissionSet::from_permissions(&[nexus_protocol::Permission::Read]),
        store,
    );
    let call = ToolCall {
        tool: "fs_read".into(),
        args: json!({"path": "DATA.TXT"}),
        call_id: None,
    };
    let out = host()
        .execute(&call, &c)
        .expect("case variant must resolve");
    assert_eq!(out["content"], "hello-case");
}

// ---------------------------------------------------------------------------
// 验收②：超权调用拒绝
// ---------------------------------------------------------------------------

#[test]
fn fs_write_denied_without_write_permission() {
    let ws = TempWorkspace::new("den-write");
    let store = Arc::new(Store::open_in_memory().unwrap());
    // 仅 Read 授权，调 fs_write（需 Write）→ Denied。
    let c = ctx(
        &ws,
        "DEN-W",
        PermissionSet::from_permissions(&[nexus_protocol::Permission::Read]),
        store.clone(),
    );
    let call = ToolCall {
        tool: "fs_write".into(),
        args: json!({"path": "x.txt", "content": "y"}),
        call_id: None,
    };
    let err = host().execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
    let payload = last_failed_audit(&store, "DEN-W");
    assert_eq!(payload["error"]["kind"], "denied");
    assert!(!ws.root.join("x.txt").exists());
}

#[test]
fn shell_exec_denied_without_exec_permission() {
    let ws = TempWorkspace::new("den-exec");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(&ws, "DEN-E", PermissionSet::ALL, store.clone()).with_authorized(
        PermissionSet::from_permissions(&[nexus_protocol::Permission::Read]),
    );
    let call = ToolCall {
        tool: "shell_exec".into(),
        args: json!({"argv": ["cmd"]}),
        call_id: None,
    };
    let err = host().execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
    assert_eq!(
        last_failed_audit(&store, "DEN-E")["error"]["kind"],
        "denied"
    );
}

#[test]
fn http_fetch_denied_without_network_permission() {
    let ws = TempWorkspace::new("den-net");
    let store = Arc::new(Store::open_in_memory().unwrap());
    // 空授权调 http_fetch（需 Network）→ Denied（在执行前拒绝，不触网）。
    let c = ctx(&ws, "DEN-N", PermissionSet::EMPTY, store.clone());
    let call = ToolCall {
        tool: "http_fetch".into(),
        args: json!({"url": "http://127.0.0.1:1/x"}),
        call_id: None,
    };
    let err = host().execute(&call, &c).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
    assert_eq!(
        last_failed_audit(&store, "DEN-N")["error"]["kind"],
        "denied"
    );
}

#[test]
fn submit_result_allowed_with_empty_permission() {
    // submit_result 权限集为空：任何授权（含空）都放行。
    let ws = TempWorkspace::new("den-none");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(&ws, "DEN-OK", PermissionSet::EMPTY, store);
    let call = ToolCall {
        tool: "submit_result".into(),
        args: json!({"status": "done"}),
        call_id: None,
    };
    let out = host()
        .execute(&call, &c)
        .expect("empty-permission tool must pass");
    assert_eq!(out["status"], "done");
}

#[test]
fn fs_write_allowed_with_full_permission() {
    let ws = TempWorkspace::new("allow-write");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let c = ctx(&ws, "ALLOW-W", PermissionSet::ALL, store);
    let call = ToolCall {
        tool: "fs_write".into(),
        args: json!({"path": "sub/ok.txt", "content": "written"}),
        call_id: None,
    };
    let out = host()
        .execute(&call, &c)
        .expect("authorized write must succeed");
    assert_eq!(out["bytes_written"], 7);
    assert_eq!(
        std::fs::read_to_string(ws.root.join("sub/ok.txt")).unwrap(),
        "written"
    );
}
