//! 阶段二本地 Web 控制台与桌面壳入口（WorkBuddy 式任务工作台）。
//!
//! 零外部 HTTP 依赖：`std::net::TcpListener` + HTTP/1.1，绑定 127.0.0.1，
//! 所有 API 直接调用 [`Workbench`]，与 CLI / MCP 内核同源。
//! `--desktop` 在启动该服务后以浏览器 App 模式打开同一工作台。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::thread;

use nexus_store::audit::AuditEntry;
use nexus_store::{AuthPrincipal, ROLE_ADMIN, Store};
use serde_json::{Value, json};

use crate::workbench::{ApprovalDecisionRequest, StartRequest, Workbench, approval_json};

pub struct WebOptions {
    pub host: String,
    pub port: u16,
    pub desktop: bool,
    pub open_browser: bool,
    /// 企业级多租户模式：/api/* 强制 Bearer 令牌鉴权、租户隔离与日配额门禁。
    pub multi_tenant: bool,
}

impl Default for WebOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 8765,
            desktop: false,
            open_browser: true,
            multi_tenant: false,
        }
    }
}

pub fn serve(workbench: Arc<Workbench>, options: &WebOptions) -> Result<(), String> {
    let addr = format!("{}:{}", options.host, options.port);
    let listener = TcpListener::bind(&addr).map_err(|e| format!("bind {addr}: {e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;
    let url = format!("http://{local}/");
    println!("NexusAgent workbench listening on {url}");
    if options.desktop && options.open_browser {
        open_desktop(&url);
    }
    let multi_tenant = options.multi_tenant;
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let wb = Arc::clone(&workbench);
                let _ = thread::Builder::new()
                    .name("nexus-web-conn".into())
                    .spawn(move || handle_connection(stream, &wb, multi_tenant));
            }
            Err(_) => break,
        }
    }
    Ok(())
}

/// 以桌面 App 窗口形态打开工作台（Edge App 模式优先，回退默认浏览器）。
pub fn open_desktop(url: &str) -> bool {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    for path in candidates {
        if std::path::Path::new(path).is_file()
            && Command::new(path)
                .arg(format!("--app={url}"))
                .spawn()
                .is_ok()
        {
            return true;
        }
    }
    Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn()
        .is_ok()
}

fn handle_connection(
    mut stream: std::net::TcpStream,
    wb: &Workbench,
    multi_tenant: bool,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut head = String::new();
    if reader.read_line(&mut head)? == 0 {
        return Ok(());
    }
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_uppercase();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut content_len = 0usize;
    let mut auth: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_owned());
            }
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }
    let (status, content_type, payload) = route(
        wb,
        &method,
        &path,
        &body,
        auth.as_deref(),
        multi_tenant,
    );
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&payload)?;
    stream.flush()
}

fn route(
    wb: &Workbench,
    method: &str,
    path: &str,
    body: &[u8],
    auth: Option<&str>,
    multi_tenant: bool,
) -> (u16, &'static str, Vec<u8>) {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let segments: Vec<&str> = path_only
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    if method == "GET" && segments == ["api", "health"] {
        return ok_json(json!({"ok": true, "version": crate::VERSION, "multi_tenant": multi_tenant}));
    }

    if method == "GET" && segments.is_empty() {
        return (200, "text/html; charset=utf-8", INDEX_HTML.as_bytes().to_vec());
    }

    // 仅 /api/* 强制 Bearer 鉴权；单页工作台本身可匿名加载，由前端填写令牌。
    let principal: Option<AuthPrincipal> = if multi_tenant && segments.first().is_some_and(|s| *s == "api") {
        match auth.and_then(|a| a.strip_prefix("Bearer ")).and_then(|t| wb.engine().store.verify_token(t).ok().flatten()) {
            Some(p) => Some(p),
            None => return (401, "application/json", json!({"error": "unauthorized"}).to_string().into_bytes()),
        }
    } else {
        None
    };
    let tenant = principal.as_ref().map(|p| p.tenant_id.as_str());
    let is_admin = principal.as_ref().is_some_and(|p| p.role == ROLE_ADMIN);
    let store: &Store = &wb.engine().store;

    let actor = principal
        .as_ref()
        .map(|p| p.token_id.clone())
        .unwrap_or_else(|| "web".to_owned());

    match (method, segments.as_slice()) {
        ("GET", ["api", "doctor"]) => ok_json(wb.doctor()),
        // 内置代码编辑器：与内核共用路径沙箱，写操作写只追加审计。
        ("GET", ["api", "files"]) => bad_result(
            wb.editor()
                .list()
                .map(|v| serde_json::to_value(v).unwrap()),
        ),
        ("GET", ["api", "files", "content"]) => {
            let path = query_param(query, "path")
                .map(url_decode)
                .unwrap_or_default();
            bad_result(
                wb.editor()
                    .read(&path)
                    .map(|v| serde_json::to_value(v).unwrap()),
            )
        }
        ("PUT", ["api", "files", "content"]) => {
            let v: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            let path = v["path"].as_str().unwrap_or("");
            let content = v["content"].as_str().unwrap_or("");
            bad_result(
                wb.editor()
                    .save(path, content, Some(&actor), store)
                    .map(|v| serde_json::to_value(v).unwrap()),
            )
        }
        ("POST", ["api", "files", "new"]) => {
            let v: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            let path = v["path"].as_str().unwrap_or("");
            let content = v["content"].as_str().unwrap_or("");
            bad_result(
                wb.editor()
                    .create(path, content, Some(&actor), store)
                    .map(|v| serde_json::to_value(v).unwrap()),
            )
        }
        // 内嵌多终端：与内核共用命令白名单、路径沙箱与只追加审计。
        ("GET", ["api", "terminals"]) => ok_json(json!({
            "items": wb.terminal().list(),
            "shells": crate::terminal::SHELLS,
            "compact": wb.terminal().compact(),
            "max_terminals": wb.terminal().max_terminals(),
        })),
        ("POST", ["api", "terminals", "compact"]) => {
            let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let compact = v["compact"].as_bool().unwrap_or(false);
            wb.terminal().set_compact(compact);
            ok_json(json!({"compact": compact, "max_terminals": wb.terminal().max_terminals()}))
        }
        ("POST", ["api", "terminals", "open"]) => {
            let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            bad_result(wb.terminal().open(v["shell"].as_str()))
        }
        ("POST", ["api", "terminals", id, "shell"]) => {
            let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            bad_result(wb.terminal().switch_shell(id, v["shell"].as_str().unwrap_or("")))
        }
        ("POST", ["api", "terminals", id, "close"]) => {
            ok_json(json!({"closed": wb.terminal().close(id)}))
        }
        ("POST", ["api", "terminals", id, "exec"]) => {
            let v: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            let command = v["command"].as_str().unwrap_or("");
            let shell = wb
                .terminal()
                .get(id)
                .ok()
                .and_then(|s| s["shell"].as_str().map(str::to_owned))
                .unwrap_or_default();
            if shell == "nexus" {
                let cmd = command.trim();
                if cmd.len() >= 4 && cmd[..4].eq_ignore_ascii_case("run ") && !cmd[4..].trim().is_empty() {
                    let goal = cmd[4..].trim();
                    let (stdout, stderr, exit_code) = match wb.start(StartRequest::new(goal, "terminal")) {
                        Ok(s) => (
                            format!("已启动自主循环会话 {}，可在任务列表与右侧助手查看事件流。\n", s.id),
                            String::new(),
                            0,
                        ),
                        Err(e) => (String::new(), format!("{e}\n"), -1),
                    };
                    return bad_result(wb.terminal().record(
                        id, command, &stdout, &stderr, exit_code, false, store, Some(&actor),
                    ));
                }
            }
            bad_result(wb.terminal().exec(id, command, store, Some(&actor)))
        }
        ("GET", ["api", "me"]) => {
            let p = match &principal {
                Some(p) => p,
                None => return error_json("multi-tenant mode required".to_owned()),
            };
            match (store.get_tenant(&p.tenant_id), store.get_quota(&p.tenant_id), store.usage_today(&p.tenant_id)) {
                (Ok(Some(t)), Ok(q), Ok(u)) => ok_json(json!({
                    "principal": p, "tenant": t, "quota": q, "usage_today": u,
                })),
                _ => error_json("tenant not found".to_owned()),
            }
        }
        ("GET", ["api", "sessions"]) => {
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(200);
            ok_result(wb.list_for_tenant(tenant, limit).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("POST", ["api", "sessions"]) => {
            let mut req: StartRequest = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            if let Some(t) = tenant {
                match store.check_quota(t) {
                    Ok(Ok(())) => {}
                    Ok(Err(msg)) => return (429, "application/json", json!({"error": msg}).to_string().into_bytes()),
                    Err(e) => return error_json(e.to_string()),
                }
                if let Err(e) = store.charge_session_start(t) {
                    return error_json(e.to_string());
                }
                req.tenant_id = Some(t.to_owned());
            }
            ok_result(wb.start(req).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "sessions", id]) => {
            ok_result(wb.get_for_tenant(id, tenant).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("POST", ["api", "sessions", id, "cancel"]) => {
            ok_result(wb.cancel_for_tenant(id, tenant).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "sessions", id, "events"]) => {
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(500);
            ok_result(wb.events_for_tenant(id, tenant, limit).map(Value::Array))
        }
        ("GET", ["api", "sessions", id, "audit"]) => {
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(500);
            ok_result(wb.audit_for_tenant(id, tenant, limit).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "sessions", id, "transcript"]) => {
            ok_result(wb.transcript_for_tenant(id, tenant).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "approvals"]) => {
            let pending: Vec<Value> = match wb.pending_approvals_for_tenant(tenant) {
                Ok(rows) => rows.iter().map(approval_json).collect(),
                Err(e) => return error_json(e),
            };
            ok_json(json!({"items": pending}))
        }
        ("POST", ["api", "approvals", code, "decide"]) => {
            let mut v: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            if let Some(obj) = v.as_object_mut() {
                obj.insert("code".into(), json!(code));
            }
            let req: ApprovalDecisionRequest = match serde_json::from_value(v) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            ok_result(wb.decide_approval_for_tenant(&req, tenant))
        }
        ("GET", ["api", "events", "stream"]) => {
            let session_id = query_param(query, "session_id").unwrap_or("");
            if !session_id.is_empty()
                && let Err(e) = wb.get_for_tenant(session_id, tenant)
            {
                return error_json(e);
            }
            // 多租户模式下无 session_id 的全局流必须按租户会话白名单过滤，避免跨租户审计泄漏。
            let allowed_sessions: Option<std::collections::HashSet<String>> = match tenant {
                Some(t) if session_id.is_empty() => match store.list_sessions_for_tenant(Some(t), 1000) {
                    Ok(rows) => Some(rows.into_iter().map(|r| r.id).collect()),
                    Err(e) => return error_json(e.to_string()),
                },
                _ => None,
            };
            let after: Option<i64> = query_param(query, "after_seq")
                .and_then(|v| v.parse().ok());
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(200);
            let entries = store.query_audit_since(
                if session_id.is_empty() { None } else { Some(session_id) },
                None,
                after,
                limit.max(allowed_sessions.as_ref().map_or(1, std::collections::HashSet::len) as i64),
            );
            match entries {
                Ok(entries) => {
                    let entries: Vec<AuditEntry> = match &allowed_sessions {
                        Some(allowed) => entries
                            .into_iter()
                            .filter(|e| e.session_id.as_deref().is_some_and(|id| allowed.contains(id)))
                            .collect(),
                        None => entries,
                    };
                    let mut sse = String::from("retry: 1000\n");
                    for e in entries {
                        sse.push_str(&format!("data: {}\n\n", audit_sse_json(&e)));
                    }
                    (200, "text/event-stream; charset=utf-8", sse.into_bytes())
                }
                Err(e) => error_json(format!("query stream: {e}")),
            }
        }
        // 企业级合规审计 CSV 导出（仅 admin）。
        ("GET", ["api", "compliance.csv"]) => {
            if !is_admin {
                return (403, "application/json", json!({"error": "admin role required"}).to_string().into_bytes());
            }
            let rows = match store.query_audit(None, None, 50_000) {
                Ok(v) => v,
                Err(e) => return error_json(e.to_string()),
            };
            (200, "text/csv; charset=utf-8", compliance_csv(&rows).into_bytes())
        }
        // 云端管理 API：创建租户、签发/吊销令牌、配置配额（仅 admin）。
        ("GET", ["api", "admin", "tenants"]) => {
            if !is_admin { return forbidden(); }
            ok_result(store.list_tenants().map(|v| serde_json::to_value(v).unwrap()).map_err(|e| e.to_string()))
        }
        ("POST", ["api", "admin", "tenants"]) => {
            if !is_admin { return forbidden(); }
            let v: Value = match serde_json::from_slice(body) { Ok(v) => v, Err(e) => return bad_request(e.to_string()) };
            let id = v["id"].as_str().unwrap_or("");
            let name = v["name"].as_str().unwrap_or(id);
            if id.is_empty() { return bad_request("id required".into()); }
            match store.create_tenant(id, name) {
                Ok(()) => {
                    admin_audit(store, principal.as_ref(), "governance_tenant_create", &json!({"id": id, "name": name}));
                    ok_json(json!({"created": true, "id": id}))
                }
                Err(e) => error_json(e.to_string()),
            }
        }
        ("POST", ["api", "admin", "tenants", id, "status"]) => {
            if !is_admin { return forbidden(); }
            let v: Value = match serde_json::from_slice(body) { Ok(v) => v, Err(e) => return bad_request(e.to_string()) };
            let status = v["status"].as_str().unwrap_or("");
            if status != nexus_store::TENANT_ACTIVE && status != nexus_store::TENANT_SUSPENDED {
                return bad_request("status must be active|suspended".into());
            }
            match store.set_tenant_status(id, status) {
                Ok(true) => {
                    admin_audit(store, principal.as_ref(), "governance_tenant_status", &json!({"id": id, "status": status}));
                    ok_json(json!({"id": id, "status": status}))
                }
                Ok(false) => error_json(format!("tenant not found: {id}")),
                Err(e) => error_json(e.to_string()),
            }
        }
        ("POST", ["api", "admin", "tokens"]) => {
            if !is_admin { return forbidden(); }
            let v: Value = match serde_json::from_slice(body) { Ok(v) => v, Err(e) => return bad_request(e.to_string()) };
            let tid = v["tenant_id"].as_str().unwrap_or("");
            let role = v["role"].as_str().unwrap_or("member");
            if role != nexus_store::ROLE_ADMIN && role != nexus_store::ROLE_MEMBER {
                return bad_request("role must be admin|member".into());
            }
            match store.issue_token(tid, role) {
                Ok((token_id, secret)) => {
                    admin_audit(store, principal.as_ref(), "governance_token_issue", &json!({"id": token_id, "tenant_id": tid, "role": role}));
                    ok_json(json!({"id": token_id, "tenant_id": tid, "role": role, "token": secret}))
                }
                Err(e) => error_json(e.to_string()),
            }
        }
        ("POST", ["api", "admin", "tokens", id, "revoke"]) => {
            if !is_admin { return forbidden(); }
            match store.revoke_token(id) {
                Ok(true) => {
                    admin_audit(store, principal.as_ref(), "governance_token_revoke", &json!({"id": id}));
                    ok_json(json!({"id": id, "revoked": true}))
                }
                Ok(false) => error_json(format!("token not found or already revoked: {id}")),
                Err(e) => error_json(e.to_string()),
            }
        }
        ("GET", ["api", "admin", "quota"]) => {
            if !is_admin { return forbidden(); }
            let tid = query_param(query, "tenant_id").unwrap_or("local");
            match (store.get_quota(tid), store.usage_today(tid)) {
                (Ok(q), Ok(u)) => ok_json(json!({"quota": q, "usage_today": u})),
                (Err(e), _) | (_, Err(e)) => error_json(e.to_string()),
            }
        }
        ("POST", ["api", "admin", "quota"]) => {
            if !is_admin { return forbidden(); }
            let v: Value = match serde_json::from_slice(body) { Ok(v) => v, Err(e) => return bad_request(e.to_string()) };
            let tid = v["tenant_id"].as_str().unwrap_or("");
            let sessions = v["max_sessions_per_day"].as_i64().unwrap_or(100);
            let tokens = v["max_tokens_per_day"].as_i64().unwrap_or(1_000_000);
            let cost = v["max_cost_micros_per_day"].as_i64().unwrap_or(100_000_000);
            if tid.is_empty() || sessions < 0 || tokens < 0 || cost < 0 {
                return bad_request("invalid quota parameters".into());
            }
            match store.set_quota(tid, sessions, tokens, cost) {
                Ok(()) => {
                    admin_audit(store, principal.as_ref(), "governance_quota_set", &json!({"tenant_id": tid, "max_sessions_per_day": sessions, "max_tokens_per_day": tokens, "max_cost_micros_per_day": cost}));
                    ok_json(store.get_quota(tid).map(|q| serde_json::to_value(q).unwrap()).unwrap_or(Value::Null))
                }
                Err(e) => error_json(e.to_string()),
            }
        }
        ("GET", ["api", "admin", "backups"]) => {
            if !is_admin { return forbidden(); }
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(50);
            ok_result(store.list_backups(None, limit).map(|v| serde_json::to_value(v).unwrap()).map_err(|e| e.to_string()))
        }
        ("POST", ["api", "admin", "backup"]) => {
            if !is_admin { return forbidden(); }
            let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let tid = v["tenant_id"].as_str().unwrap_or("local");
            let path = match v["path"].as_str() {
                Some(p) if !p.is_empty() => PathBuf::from(p),
                _ => return bad_request("path required".into()),
            };
            match store.backup_to(&path, tid) {
                Ok(row) => {
                    admin_audit(store, principal.as_ref(), "governance_backup", &serde_json::to_value(&row).unwrap());
                    ok_json(serde_json::to_value(row).unwrap())
                }
                Err(e) => error_json(e.to_string()),
            }
        }
        ("POST", ["api", "admin", "restore"]) => {
            if !is_admin { return forbidden(); }
            let v: Value = match serde_json::from_slice(body) { Ok(v) => v, Err(e) => return bad_request(e.to_string()) };
            let path = match v["path"].as_str() {
                Some(p) if !p.is_empty() => PathBuf::from(p),
                _ => return bad_request("path required".into()),
            };
            match store.restore_from(&path) {
                Ok(()) => ok_json(json!({"restored": true, "path": path.to_string_lossy()})),
                Err(e) => error_json(e.to_string()),
            }
        }
        (_, ["api", ..]) => (405, "application/json", json!({"error": "method not allowed"}).to_string().into_bytes()),
        _ => (404, "application/json", json!({"error": "not found"}).to_string().into_bytes()),
    }
}

fn forbidden() -> (u16, &'static str, Vec<u8>) {
    (403, "application/json", json!({"error": "admin role required"}).to_string().into_bytes())
}

fn admin_audit(store: &Store, principal: Option<&AuthPrincipal>, kind: &str, payload: &Value) {
    let actor = principal.map(|p| p.token_id.clone());
    let _ = store.append_audit(kind, None, actor.as_deref(), payload);
}

fn compliance_csv(rows: &[AuditEntry]) -> String {
    let mut out = String::from("seq,ts_ms,kind,session_id,actor,payload_json\n");
    for e in rows {
        let cells = [
            e.seq.to_string(),
            e.ts_ms.to_string(),
            csv_cell(&e.kind),
            csv_cell(e.session_id.as_deref().unwrap_or("")),
            csv_cell(e.actor.as_deref().unwrap_or("")),
            csv_cell(&e.payload.to_string()),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

fn csv_cell(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

fn audit_sse_json(e: &AuditEntry) -> String {
    json!({
        "seq": e.seq,
        "ts_ms": e.ts_ms,
        "kind": e.kind,
        "session_id": e.session_id,
        "actor": e.actor,
        "payload": e.payload,
    })
    .to_string()
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|part| {
        let (k, v) = part.split_once('=')?;
        if k == key { Some(v) } else { None }
    })
}

fn url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (
                    (bytes[i + 1] as char).to_digit(16),
                    (bytes[i + 2] as char).to_digit(16),
                ) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn ok_json(value: Value) -> (u16, &'static str, Vec<u8>) {
    (200, "application/json; charset=utf-8", value.to_string().into_bytes())
}

fn bad_result(result: Result<Value, String>) -> (u16, &'static str, Vec<u8>) {
    match result {
        Ok(v) => ok_json(v),
        Err(e) => bad_request(e),
    }
}

fn ok_result(result: Result<Value, String>) -> (u16, &'static str, Vec<u8>) {
    match result {
        Ok(v) => ok_json(v),
        Err(e) => error_json(e),
    }
}

fn bad_request(message: String) -> (u16, &'static str, Vec<u8>) {
    (400, "application/json; charset=utf-8", json!({"error": message}).to_string().into_bytes())
}

fn error_json(message: String) -> (u16, &'static str, Vec<u8>) {
    (404, "application/json; charset=utf-8", json!({"error": message}).to_string().into_bytes())
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>NexusAgent Workbench</title>
<style>
:root{--bg:#0f1117;--panel:#171a23;--line:#2a2f3d;--text:#e6e9f2;--muted:#939bb0;--accent:#5b8cff;--ok:#3ddc97;--warn:#ffb454;--err:#ff6b6b;--assistant-w:380px;--header-h:53px;--code-font:12.5px/1.55 ui-monospace,Consolas,"Cascadia Mono",monospace}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--text);font:14px/1.5 system-ui,Segoe UI,sans-serif}
header{display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;min-height:var(--header-h);padding:10px 18px;border-bottom:1px solid var(--line);background:var(--panel)}
header b{font-size:16px}header small{color:var(--muted);margin-left:12px}.head-right{display:flex;align-items:center;gap:8px;flex-wrap:wrap}.meta,.muted{color:var(--muted);font-size:12px}
.main{display:grid;grid-template-columns:264px minmax(0,1fr);height:calc(100vh - var(--header-h));margin-right:var(--assistant-w)}
.col{border-right:1px solid var(--line);padding:14px;overflow:auto}.col.center{display:flex;flex-direction:column;overflow:hidden;padding:0;border-right:0}
#assistant{position:fixed;top:var(--header-h);right:0;bottom:0;width:var(--assistant-w);border-left:1px solid var(--line);background:var(--panel);display:flex;flex-direction:column;padding:14px;z-index:10}
#assistant h2{display:flex;align-items:center;justify-content:space-between;margin:0 0 10px}
h2{margin:0 0 10px;font-size:13px;letter-spacing:.04em;color:var(--muted);text-transform:uppercase}
input,textarea,button{font:inherit;color:var(--text);background:#10131b;border:1px solid var(--line);border-radius:6px;padding:7px 9px}
textarea{width:100%;height:60px;resize:vertical}input{width:100%}
button{cursor:pointer;background:#222838}button:hover{border-color:var(--accent)}
button.primary{background:var(--accent);border-color:var(--accent);color:#fff}
button.danger{background:#3a2028;border-color:#6b3542;color:#ffb3b3}
.modes{display:grid;grid-template-columns:repeat(3,1fr);gap:6px;margin-bottom:8px}
button.mode{padding:6px 4px;font-size:12px;text-align:center;background:#10131b}
button.mode.active{background:var(--accent);border-color:var(--accent);color:#fff;font-weight:600}
.mode-hint{color:var(--muted);font-size:12px;margin-bottom:10px;min-height:36px}
.chat{flex:1;overflow:auto;display:flex;flex-direction:column;gap:8px;padding:10px;background:#10131b;border:1px solid var(--line);border-radius:8px;min-height:120px}
.bubble{max-width:94%;border:1px solid var(--line);border-radius:8px;padding:8px 10px;white-space:pre-wrap;word-break:break-word;font-size:13px}
.bubble.user{align-self:flex-end;background:#1f2a44;border-color:#33508c}
.bubble.assistant{align-self:flex-start;background:#171a23}
.bubble.system{align-self:center;color:var(--muted);text-align:center;border-style:dashed}
.bubble .who{display:block;font-size:11px;color:var(--muted);margin-bottom:3px}
.composer{display:grid;gap:8px;margin-top:10px}
.composer textarea{height:76px}
.row{display:flex;gap:8px}.row>*{flex:1}
.item{border:1px solid var(--line);border-radius:8px;padding:10px;margin-bottom:8px;cursor:pointer;background:#131620}
.item.active{border-color:var(--accent)}.item .meta{color:var(--muted);font-size:12px}
.badge{display:inline-block;padding:1px 7px;border-radius:99px;font-size:11px;border:1px solid var(--line)}
.badge.done{color:var(--ok)}.badge.running{color:var(--accent)}.badge.failed{color:var(--err)}.badge.cancelled{color:var(--warn)}
.log{font:12px/1.5 ui-monospace,Consolas,monospace;white-space:pre-wrap;word-break:break-word;background:#10131b;border:1px solid var(--line);border-radius:8px;padding:10px;overflow:auto;flex:1;min-height:90px}
.empty{color:var(--muted)}
#editorPane{display:flex;flex-direction:column;flex:1 1 40%;min-height:220px;padding:12px 14px;border-bottom:1px solid var(--line)}
#terminalPane{display:flex;flex-direction:column;flex:1 1 40%;min-height:180px;padding:10px 14px;border-bottom:1px solid var(--line)}
#activityPane{flex:0 1 20%;min-height:120px;overflow:auto;padding:10px 14px}
body.compact #editorPane{min-height:180px}body.compact #terminalPane{min-height:140px}body.compact .log{font-size:11px;line-height:1.35}body.compact .pane-head{margin-bottom:5px}body.compact .main{grid-template-columns:220px minmax(0,1fr)}
.term-out{font:12px/1.45 ui-monospace,Consolas,monospace;color:#c9d4ea;background:#0b0e14;border:1px solid var(--line);border-radius:8px;padding:8px 10px;overflow:auto;flex:1;min-height:70px}
.term-composer{display:flex;align-items:center;gap:8px;margin-top:6px}
#termPrompt{flex:0 0 auto;font:12px/1.4 ui-monospace,Consolas,monospace;color:var(--ok);white-space:nowrap}
#termInput{flex:1;font:12.5px/1.4 ui-monospace,Consolas,monospace}
select{font:inherit;color:var(--text);background:#10131b;border:1px solid var(--line);border-radius:6px;padding:5px 8px;font-size:12px}
.pane-head{display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;margin-bottom:8px}
.pane-head h2{margin:0}.tools{flex:0 0 auto;gap:6px}.tools>*{flex:0 0 auto;font-size:12px;padding:5px 9px}
.tree-toolbar{display:flex;gap:6px;margin:6px 0}.tree-toolbar button{font-size:12px;padding:4px 8px;flex:1}
.tree{font:12px/1.6 ui-monospace,Consolas,monospace;max-height:34vh;overflow:auto;border:1px solid var(--line);border-radius:8px;padding:6px;background:#10131b}
.tree-row{display:flex;justify-content:space-between;gap:6px;padding:2px 6px;border-radius:4px;cursor:pointer;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.tree-row:hover{background:#1d2332}.tree-row.active{background:#233257;color:#fff}.tree-row.dir{color:#9bbaff}
.tree-row .sz{color:#5c6580;font-size:11px;flex:0 0 auto}
.tabs{display:flex;gap:4px;overflow-x:auto;margin-bottom:8px;min-height:30px}
button.tab{font:12px/1.4 ui-monospace,Consolas,monospace;padding:4px 9px;background:#10131b;white-space:nowrap;flex:0 0 auto}
button.tab.active{background:#233257;border-color:var(--accent);color:#fff}
button.tab.dirty::after{content:' ●';color:var(--warn)}
.editor-empty{flex:1;display:flex;align-items:center;justify-content:center;color:var(--muted);border:1px dashed var(--line);border-radius:8px;font-size:13px}
.editor-surface{flex:1;display:flex;min-height:0;border:1px solid var(--line);border-radius:8px;background:#0c0f16;overflow:hidden;font:var(--code-font)}
.gutter,.code-layer{margin:0;padding:10px 12px;tab-size:4;white-space:pre;line-height:1.55;font:inherit}
.gutter{flex:0 0 52px;text-align:right;color:#5c6580;background:#0a0d13;border-right:1px solid var(--line);user-select:none;overflow:hidden}
.code-wrap{position:relative;flex:1;min-width:0;overflow:hidden}
.code-layer{position:absolute;inset:0;width:100%;height:100%;border:0;background:transparent}
#highlight{color:var(--text);pointer-events:none;overflow:hidden}
#codeArea{color:transparent;caret-color:var(--text);resize:none;outline:none;overflow:auto;white-space:pre}
#codeArea::selection{background:#2c4a80}
.tok-comment{color:#6b7690;font-style:italic}.tok-str{color:#a5e075}.tok-num{color:#ffb454}.tok-kw{color:#7aa2ff;font-weight:600}
.editor-bar{display:flex;justify-content:space-between;gap:8px;color:var(--muted);font-size:11px;padding-top:6px;flex-wrap:wrap}
@media (max-width:860px){.main{grid-template-columns:1fr;margin-right:0;height:auto}.col{border-right:0;border-bottom:1px solid var(--line)}#editorPane{min-height:360px}#terminalPane{min-height:260px}#activityPane{min-height:220px}body.compact .main{grid-template-columns:1fr}.tree{max-height:24vh}#assistant{position:static;width:auto;height:auto;border-left:0;border-top:1px solid var(--line)}.chat{max-height:50vh}.log{max-height:50vh}}
</style>
</head>
<body>
<header><div><b>NexusAgent Workbench</b><small id="doctor">loading doctor...</small></div><div class="head-right"><small>阶段三 · 内嵌多终端 / 代码编辑器 / IDE / 移动云端 / 企业级治理</small><input id="token" type="password" placeholder="Bearer token（多租户模式）" style="width:190px"></div></header>
<div class="main">
  <div class="col">
    <div id="me" class="meta"></div>
    <h2>任务列表</h2><div id="sessions"></div>
    <h2 style="margin-top:14px">工作区文件</h2>
    <div class="tree-toolbar"><button id="btnNewFile" type="button">新建文件</button><button id="btnRefreshTree" type="button">刷新</button></div>
    <div id="fileTree" class="tree"><span class="empty">加载中…</span></div>
  </div>
  <div class="col center">
    <section id="editorPane" aria-label="代码编辑器">
      <div class="pane-head">
        <h2>代码编辑器 <span id="editorStatus" class="meta"></span></h2>
        <div class="row tools"><button id="btnSave" type="button">保存 (Ctrl+S)</button><button id="btnSendToChat" type="button">发送给助手</button></div>
      </div>
      <div id="tabs" class="tabs"></div>
      <div id="editorEmpty" class="editor-empty">从左侧文件树选择文件开始编辑；Ctrl+S 保存，Tab 插入缩进。</div>
      <div id="editorSurface" class="editor-surface" style="display:none">
        <pre id="gutter" class="gutter" aria-hidden="true"></pre>
        <div class="code-wrap">
          <pre id="highlight" class="code-layer" aria-hidden="true"></pre>
          <textarea id="codeArea" class="code-layer" spellcheck="false" wrap="off" aria-label="代码编辑区"></textarea>
        </div>
      </div>
      <div id="editorBar" class="editor-bar"><span id="editorPos">未打开文件</span><span id="editorInfo">UTF-8 · 工作区沙箱</span></div>
    </section>
    <section id="terminalPane" aria-label="内嵌多终端">
      <div class="pane-head">
        <h2>内嵌终端 <span id="terminalStatus" class="meta"></span></h2>
        <div class="row tools">
          <select id="termShell" aria-label="终端类型"></select>
          <button id="btnTermNew" type="button">新建终端</button>
          <button id="btnTermClose" type="button">关闭</button>
          <button id="btnCompact" type="button">低内存</button>
        </div>
      </div>
      <div id="termTabs" class="tabs"></div>
      <div id="termOutput" class="log term-out"><span class="empty">正在初始化终端…</span></div>
      <form id="termForm" class="term-composer">
        <span id="termPrompt">$ </span>
        <input id="termInput" autocomplete="off" spellcheck="false" placeholder="输入命令，Enter 执行（help 查看内置命令）" aria-label="终端命令输入">
      </form>
    </section>
    <section id="activityPane" aria-label="会话事件与审批">
      <h2>会话事件 / 审计 <span id="selected" class="muted"></span></h2>
      <div id="events" class="log"><span class="empty">选择一个任务查看事件流</span></div>
      <h2 style="margin-top:14px">待决审批</h2><div id="approvals"><span class="empty">暂无待决审批</span></div>
    </section>
  </div>
</div>
<aside id="assistant" data-mode="normal" aria-label="对话助手">
  <h2><span>对话助手</span><span id="modeBadge" class="badge">普通模式</span></h2>
  <div id="modeTabs" class="modes" role="tablist" aria-label="助手模式">
    <button type="button" class="mode active" data-mode="normal" role="tab" aria-selected="true">普通模式</button>
    <button type="button" class="mode" data-mode="plan" role="tab" aria-selected="false">计划模式</button>
    <button type="button" class="mode" data-mode="ask" role="tab" aria-selected="false">问答模式</button>
  </div>
  <div id="modeHint" class="mode-hint">自主读写与执行，按审批门禁与验证证据收口。</div>
  <div id="chat" class="chat" aria-live="polite"><div class="bubble system">选择模式并输入目标，助手对话将在此显示。</div></div>
  <form id="chatForm" class="composer">
    <textarea id="chatInput" placeholder="描述目标或提出问题，Enter 发送 / Shift+Enter 换行" required></textarea>
    <div id="verifyRow" class="row"><input id="chatVerify" placeholder="验证命令（可选，仅普通模式）"></div>
    <button class="primary" type="submit">发送到助手</button>
  </form>
</aside>
<script>
const $ = id => document.getElementById(id);
const MODES = {
  normal: {label:'普通模式', hint:'自主读写与执行，按审批门禁与验证证据收口。'},
  plan:   {label:'计划模式', hint:'只读分析并输出实施计划，不修改工作区、不执行命令。'},
  ask:    {label:'问答模式', hint:'仅基于对话与项目规则答疑，不调用任何工具。'}
};
let selected = null, cursor = 0, mode = localStorage.getItem('nexus.assistant.mode') || 'normal', lastChatSig = '';
const sessionModes = {}, lastStatus = {};
if(!MODES[mode]) mode = 'normal';
const esc = s => String(s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
function setMode(m){
  if(!MODES[m]) return;
  mode = m;
  localStorage.setItem('nexus.assistant.mode', m);
  $('assistant').dataset.mode = m;
  $('modeBadge').textContent = MODES[m].label;
  $('modeHint').textContent = MODES[m].hint;
  $('verifyRow').style.display = m === 'normal' ? '' : 'none';
  document.querySelectorAll('#modeTabs button').forEach(b => {
    const on = b.dataset.mode === m;
    b.classList.toggle('active', on);
    b.setAttribute('aria-selected', on ? 'true' : 'false');
  });
  lastChatSig = '';
  refreshChat();
}
document.querySelectorAll('#modeTabs button').forEach(b => b.addEventListener('click', () => setMode(b.dataset.mode)));
async function api(path, opts){
  opts = opts || {};
  const token = $('token').value.trim();
  const h = Object.assign({}, opts.headers || {});
  if(token) h['Authorization'] = 'Bearer ' + token;
  return fetch(path, Object.assign({}, opts, {headers:h})).then(r => r.json().catch(()=>({})));
}
async function refreshDoctor(){const d = await api('/api/doctor'); $('doctor').textContent = `v${d.version} · schema v${d.schema_version} · gate=${d.gate} · ${d.compact?'compact':'standard'} · ${d.code_editor?'editor on':'editor off'} · ${d.embedded_terminals?'terminals on':'terminals off'} · ${d.provider_ready?'provider ready':'provider unavailable'}`;}
async function refreshMe(){
  const token = $('token').value.trim();
  if(!token){$('me').textContent='';return;}
  const d = await api('/api/me');
  $('me').textContent = d.tenant ? `${d.tenant.name} (${d.principal.role}) · 今日会话 ${d.usage_today.sessions}/${d.quota.max_sessions_per_day} · token ${d.usage_today.tokens_in+d.usage_today.tokens_out}/${d.quota.max_tokens_per_day}` : (d.error || '');
}

/* ========== 内置代码编辑器 ========== */
const KEYWORDS = {
  rust: 'fn let mut pub struct enum impl trait for if else match while loop return use mod crate self super async await const static type dyn where break continue move ref unsafe true false Ok Err Some None'.split(' '),
  python: 'def class import from if elif else for while return try except finally with as pass break continue lambda yield True False None and or not in is global nonlocal assert async await'.split(' '),
  javascript: 'const let var function class import from export default if else for while return try catch finally throw new async await typeof instanceof true false null undefined this switch case break continue'.split(' '),
  json: 'true false null'.split(' '),
  toml: 'true false'.split(' '),
  sql: 'SELECT FROM WHERE INSERT INTO UPDATE DELETE CREATE TABLE DROP ALTER JOIN ON GROUP ORDER BY LIMIT VALUES true false NULL'.split(' '),
  shell: 'if then else fi for in do done function return export set echo true false'.split(' '),
  yaml: 'true false null yes no'.split(' '),
  generic: 'if else for while return function class const let var true false null'.split(' ')
};
const editor = {tabs:[], active:null, dirty:{}, collapsed:new Set(), tree:[], status:''};
function langOf(path){
  const ext = (path.split('.').pop() || '').toLowerCase();
  const map = {rs:'rust',py:'python',js:'javascript',mjs:'javascript',cjs:'javascript',jsx:'typescript',ts:'typescript',tsx:'typescript',json:'json',toml:'toml',md:'markdown',markdown:'markdown',html:'html',htm:'html',css:'css',scss:'css',sql:'sql',sh:'shell',bash:'shell',ps1:'shell',cmd:'shell',bat:'shell',yaml:'yaml',yml:'yaml',go:'go',java:'java',c:'c',h:'c',cpp:'cpp',cc:'cpp',hpp:'cpp',cs:'csharp',xml:'xml'};
  return map[ext] || 'text';
}
function tokenRegex(lang){
  const cmt = ['python','shell','yaml','toml'].includes(lang) ? '#[^\\n]*' : '\\/\\/[^\\n]*';
  return new RegExp('(' + cmt + ')|("(?:\\\\.|[^"\\\\])*"|\'(?:\\\\.|[^\'\\\\])*\'|`(?:\\\\.|[^`\\\\])*`)|(\\b\\d+(?:\\.\\d+)?\\b)|(\\b[A-Za-z_][A-Za-z0-9_]*\\b)', 'g');
}
function highlight(code, lang){
  const kws = new Set(KEYWORDS[lang] || KEYWORDS.generic);
  const re = tokenRegex(lang);
  let out = '', last = 0, m;
  while((m = re.exec(code)) !== null){
    out += esc(code.slice(last, m.index));
    let cls = '';
    if(m[1]) cls = 'tok-comment';
    else if(m[2]) cls = 'tok-str';
    else if(m[3]) cls = 'tok-num';
    else if(kws.has(m[4])) cls = 'tok-kw';
    const text = esc(m[0]);
    out += cls ? '<span class="' + cls + '">' + text + '</span>' : text;
    last = re.lastIndex;
  }
  return out + esc(code.slice(last)) + '\n';
}
function baseName(path){const p = path.split('/');return p[p.length-1];}
function activeTab(){return editor.tabs.find(t => t.path === editor.active) || null;}
function renderEditor(){
  $('tabs').innerHTML = editor.tabs.map(t => `<button type="button" class="tab ${t.path===editor.active?'active':''} ${editor.dirty[t.path]?'dirty':''}" onclick="openFile('${esc(t.path).replace(/'/g, '&#39;')}')">${esc(baseName(t.path))}</button>`).join('');
  const tab = activeTab();
  $('editorEmpty').style.display = tab ? 'none' : 'flex';
  $('editorSurface').style.display = tab ? 'flex' : 'none';
  if(!tab){$('editorPos').textContent='未打开文件';$('editorInfo').textContent='UTF-8 · 工作区沙箱';$('editorStatus').textContent='';return;}
  const code = $('codeArea').value;
  const lines = code.split('\n').length;
  $('gutter').textContent = Array.from({length:lines}, (_,i) => i+1).join('\n');
  $('highlight').innerHTML = highlight(code, langOf(tab.path));
  $('editorPos').textContent = `${tab.path} · ${lines} 行 · ${code.length} 字符`;
  $('editorInfo').textContent = `${langOf(tab.path)} · UTF-8 · ${editor.dirty[tab.path] ? '未保存 ●' : '已保存'} · ${editor.status || '工作区沙箱'}`;
  $('editorStatus').textContent = `[${langOf(tab.path)}] ${tab.path}${editor.dirty[tab.path] ? ' ●' : ''}`;
  syncScroll();
}
function syncScroll(){$('highlight').scrollTop = $('codeArea').scrollTop;$('highlight').scrollLeft = $('codeArea').scrollLeft;$('gutter').scrollTop = $('codeArea').scrollTop;}
async function openFile(path){
  if(!path) return;
  const existing = editor.tabs.find(t => t.path === path);
  if(existing && editor.active === path && $('codeArea').value === existing.content) return;
  const d = await api('/api/files/content?path=' + encodeURIComponent(path));
  if(!d || typeof d.content !== 'string'){editor.status = d && d.error ? d.error : '读取失败';renderEditor();return;}
  if(!existing) editor.tabs.push({path, content:d.content});
  else existing.content = d.content;
  if(editor.active && editor.active !== path && !editor.dirty[editor.active]){
    const prev = editor.tabs.find(t => t.path === editor.active);
    if(prev) prev.content = $('codeArea').value;
  }
  editor.active = path;
  $('codeArea').value = d.content;
  editor.dirty[path] = false;
  editor.status = '';
  renderTree(); renderEditor();
}
async function refreshTree(){
  const d = await api('/api/files');
  editor.tree = Array.isArray(d) ? d : [];
  renderTree();
}
function renderTree(){
  const rows = [];
  for(const e of editor.tree){
    const parts = e.path.split('/');
    if(parts.slice(0,-1).some((_,i) => editor.collapsed.has(parts.slice(0,i+1).join('/')))) continue;
    const indent = (parts.length - 1) * 12;
    const cls = 'tree-row ' + (e.dir ? 'dir' : 'file') + (e.path === editor.active ? ' active' : '');
    const label = e.dir ? (editor.collapsed.has(e.path) ? '▸ ' : '▾ ') + esc(e.name) : esc(e.name);
    const right = e.dir ? '' : `<span class="sz">${e.size || 0}</span>`;
    rows.push(`<div class="${cls}" style="padding-left:${6+indent}px" onclick="${e.dir ? 'toggleDir' : 'openFile'}(${JSON.stringify(e.path).replace(/"/g, '&quot;')})">${label}${right}</div>`);
  }
  $('fileTree').innerHTML = rows.length ? rows.join('') : '<span class="empty">工作区暂无可编辑文件</span>';
}
function toggleDir(path){if(editor.collapsed.has(path)) editor.collapsed.delete(path);else editor.collapsed.add(path);renderTree();}
async function saveActive(){
  const tab = activeTab();
  if(!tab) return;
  const content = $('codeArea').value;
  const d = await api('/api/files/content', {method:'PUT',headers:{'Content-Type':'application/json'},body:JSON.stringify({path:tab.path,content})});
  if(d && d.error){editor.status = d.error;renderEditor();return;}
  tab.content = content; editor.dirty[tab.path] = false; editor.status = '已保存';
  renderEditor(); refreshTree();
}
async function newFile(){
  const path = prompt('新建文件（相对工作区路径，例如 src/demo.py）：');
  if(!path) return;
  const d = await api('/api/files/new', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({path,content:''})});
  if(d && d.error){editor.status = d.error;renderEditor();return;}
  editor.status = '已创建'; await refreshTree(); await openFile(d.path);
}
function sendToChat(){
  const tab = activeTab();
  if(!tab){$('modeHint').textContent='请先打开一个文件';return;}
  const snippet = $('codeArea').value;
  const fence = String.fromCharCode(96).repeat(3);
  const text = '参考文件 ' + tab.path + '：\n' + fence + langOf(tab.path) + '\n' + snippet + '\n' + fence + '\n请基于此继续工作：';
  $('chatInput').value = text;
  $('chatInput').focus();
  $('modeHint').textContent = '已插入文件 ' + tab.path + ' 的内容，可直接发送到助手';
}
async function refreshAfterSession(){
  await refreshTree();
  for(const tab of editor.tabs){
    if(editor.dirty[tab.path]) continue;
    const d = await api('/api/files/content?path=' + encodeURIComponent(tab.path));
    if(d && typeof d.content === 'string' && d.content !== tab.content){
      tab.content = d.content;
      if(editor.active === tab.path) $('codeArea').value = d.content;
    }
  }
  renderEditor();
}
$('codeArea').addEventListener('input', () => {
  const tab = activeTab(); if(!tab) return;
  editor.dirty[tab.path] = $('codeArea').value !== tab.content;
  renderEditor();
});
$('codeArea').addEventListener('scroll', syncScroll);
$('codeArea').addEventListener('keydown', e => {
  if((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's'){e.preventDefault();saveActive();return;}
  if(e.key === 'Tab'){
    e.preventDefault();
    const el = $('codeArea'), start = el.selectionStart, end = el.selectionEnd;
    el.value = el.value.slice(0,start) + '    ' + el.value.slice(end);
    el.selectionStart = el.selectionEnd = start + 4;
    el.dispatchEvent(new Event('input'));
  }
});
$('btnSave').addEventListener('click', saveActive);
$('btnNewFile').addEventListener('click', newFile);
$('btnRefreshTree').addEventListener('click', refreshTree);
$('btnSendToChat').addEventListener('click', sendToChat);

/* ========== 内嵌多终端 ========== */
const term = {items:[], active:null, shells:[], compact:false, max:8, lastOutput:'', opening:false};
function activeTerm(){return term.items.find(t => t.id === term.active) || null;}
function renderTerminals(){
  $('termTabs').innerHTML = term.items.map(t => `<button type="button" class="tab ${t.id===term.active?'active':''}" onclick="selectTerm('${esc(t.id)}')">${esc(t.id)} · ${esc(t.shell)}</button>`).join('');
  const t = activeTerm();
  if(!t){$('termOutput').innerHTML='<span class="empty">暂无终端，点击「新建终端」</span>';$('termPrompt').textContent='$ ';return;}
  if(term.lastOutput !== t.output){
    term.lastOutput = t.output;
    $('termOutput').textContent = t.output || '';
    $('termOutput').scrollTop = $('termOutput').scrollHeight;
  }
  $('termPrompt').textContent = `[${t.shell}] ${t.cwd || '.'}$ `;
  $('termShell').value = t.shell;
  $('terminalStatus').textContent = `${term.items.length}/${term.max} · ${term.compact?'低内存':'标准'}`;
  $('btnCompact').classList.toggle('primary', term.compact);
  $('btnCompact').textContent = term.compact ? '低内存 · 开' : '低内存';
}
async function refreshTerminals(){
  const d = await api('/api/terminals');
  if(!d || !Array.isArray(d.items)) return;
  term.items = d.items;
  term.shells = d.shells || ['powershell','cmd','bash','python','nexus'];
  term.compact = !!d.compact;
  term.max = d.max_terminals || 8;
  document.body.classList.toggle('compact', term.compact);
  const sel = $('termShell');
  if(!sel.options.length){
    sel.innerHTML = term.shells.map(s => '<option value="' + esc(s) + '">' + esc(s) + '</option>').join('');
    sel.value = localStorage.getItem('nexus.terminal.shell') || term.shells[0];
  }
  if(!term.items.length && !term.opening){
    term.opening = true;
    await api('/api/terminals/open', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({shell:sel.value})});
    term.opening = false;
    return refreshTerminals();
  }
  if(term.active && !term.items.some(t => t.id === term.active)) term.active = null;
  if(!term.active && term.items.length){term.active = term.items[0].id;term.lastOutput='';}
  renderTerminals();
}
function selectTerm(id){term.active=id;term.lastOutput='';renderTerminals();$('termInput').focus();}
async function newTerminal(){
  const shell = $('termShell').value;
  localStorage.setItem('nexus.terminal.shell', shell);
  const d = await api('/api/terminals/open', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({shell})});
  if(d && d.error){$('terminalStatus').textContent=d.error;return;}
  term.active = d.id;term.lastOutput='';await refreshTerminals();$('termInput').focus();
}
async function closeTerminal(){
  if(!term.active) return;
  await api('/api/terminals/' + encodeURIComponent(term.active) + '/close', {method:'POST'});
  term.active=null;term.lastOutput='';await refreshTerminals();
}
async function switchShell(){
  if(!term.active) return;
  const shell = $('termShell').value;
  localStorage.setItem('nexus.terminal.shell', shell);
  const d = await api('/api/terminals/' + encodeURIComponent(term.active) + '/shell', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({shell})});
  if(d && d.error){$('terminalStatus').textContent=d.error;return;}
  await refreshTerminals();$('termInput').focus();
}
async function toggleCompact(){
  const next = !term.compact;
  await api('/api/terminals/compact', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({compact:next})});
  localStorage.setItem('nexus.compact', next ? '1' : '0');
  await refreshTerminals();
}
$('termForm').addEventListener('submit', async e => {
  e.preventDefault();
  if(!term.active) return;
  const command = $('termInput').value.trim();
  if(!command) return;
  $('termInput').value='';
  const d = await api('/api/terminals/' + encodeURIComponent(term.active) + '/exec', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({command})});
  if(d && d.error){$('termOutput').textContent = (term.lastOutput || '') + '$ ' + command + '\n' + d.error + '\n';term.lastOutput='';return;}
  await refreshTerminals();
});
$('btnTermNew').addEventListener('click', newTerminal);
$('btnTermClose').addEventListener('click', closeTerminal);
$('btnCompact').addEventListener('click', toggleCompact);
$('termShell').addEventListener('change', switchShell);

/* ========== 任务工作台与对话助手 ========== */
async function refreshSessions(){
  const d = await api('/api/sessions?limit=100');
  const items = Array.isArray(d) ? d : [];
  if(!selected && items.length) selected = items[0].id;
  let finished = false;
  for(const s of items){
    if(lastStatus[s.id] === 'running' && s.status !== 'running') finished = true;
    lastStatus[s.id] = s.status;
  }
  if(finished) refreshAfterSession();
  $('sessions').innerHTML = items.length ? items.map(s => `<div class="item ${s.id===selected?'active':''}" onclick="select('${esc(s.id)}')">
    <div><span class="badge ${esc(s.status)}">${esc(s.status)}</span> <b>${esc(s.id)}</b></div>
    <div class="meta">${esc(s.goal)}</div>
    <div class="meta">来源 ${esc(s.source)} · ${new Date(s.created_ms).toLocaleString()}</div>
    ${s.status==='running'?`<button class="danger" onclick="event.stopPropagation();cancelSession('${esc(s.id)}')">取消</button>`:''}
  </div>`).join('') : '<span class="empty">暂无任务</span>';
}
async function select(id){
  selected = id; cursor = 0; lastChatSig = '';
  $('selected').textContent = id;
  $('events').innerHTML = '';
  await refreshEvents(); await refreshChat(); refreshSessions();
}
async function refreshEvents(){
  if(!selected){return;}
  const d = await api(`/api/events/stream?session_id=${encodeURIComponent(selected)}&after_seq=${cursor}&limit=${document.body.classList.contains('compact') ? 60 : 200}`);
  if(d && d.length){
    cursor = d[d.length-1].seq;
    const box = $('events');
    if(box.querySelector('.empty')) box.innerHTML = '';
    d.forEach(e => {
      if(e.kind === 'assistant_mode' && e.payload && e.payload.mode){
        sessionModes[e.session_id || selected] = e.payload.mode;
        lastChatSig = '';
      }
      box.insertAdjacentHTML('beforeend', `<div>[${esc(e.kind)}] ${esc(JSON.stringify(e.payload))}</div>`);
    });
    box.scrollTop = box.scrollHeight;
  }
}
async function refreshChat(){
  const box = $('chat');
  if(!selected){
    const sig = 'welcome:' + mode;
    if(lastChatSig !== sig){
      box.innerHTML = `<div class="bubble system">当前模式：${esc(MODES[mode].label)}。选择模式并输入目标，助手对话将在此显示。</div>`;
      lastChatSig = sig;
    }
    return;
  }
  const d = await api(`/api/sessions/${encodeURIComponent(selected)}/transcript`);
  const items = Array.isArray(d) ? d : [];
  const last = items.length ? items[items.length-1] : {};
  const sig = [selected, mode, sessionModes[selected] || '', items.length, last.content ? last.content.length : 0].join(':');
  if(sig === lastChatSig) return;
  lastChatSig = sig;
  const sm = sessionModes[selected];
  let html = sm && MODES[sm] ? `<div class="bubble system">当前会话模式：${esc(MODES[sm].label)}</div>` : '';
  const bubbles = items.filter(t => t.role === 'user' || t.role === 'assistant')
    .map(t => `<div class="bubble ${t.role === 'user' ? 'user' : 'assistant'}"><span class="who">${t.role === 'user' ? '你' : '助手'} · ${new Date(t.ts_ms).toLocaleTimeString()}</span>${esc(t.content || '')}</div>`);
  box.innerHTML = bubbles.length ? html + bubbles.join('') : html + '<div class="bubble system">会话已创建，等待助手首轮回复…</div>';
  box.scrollTop = box.scrollHeight;
}
async function refreshApprovals(){
  const d = await api('/api/approvals');
  const items = (d && d.items) || [];
  $('approvals').innerHTML = items.length ? items.map(a => `<div class="item">
    <div><b>${esc(a.code)}</b> <span class="badge">${esc(a.risk)}</span></div>
    <div class="meta">会话 ${esc(a.session_id)} · ${esc(a.kind)} · ${esc(a.tool||'')}</div>
    <div class="row"><button class="primary" onclick="decide('${esc(a.code)}',true)">批准</button><button class="danger" onclick="decide('${esc(a.code)}',false)">拒绝</button></div>
  </div>`).join('') : '<span class="empty">暂无待决审批</span>';
}
async function decide(code, approved){
  await api(`/api/approvals/${encodeURIComponent(code)}/decide`, {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({approved,actor:'web'})});
  refreshApprovals();
}
async function cancelSession(id){
  await api(`/api/sessions/${encodeURIComponent(id)}/cancel`, {method:'POST'});
  refreshSessions();
}
$('chatForm').addEventListener('submit', async e => {
  e.preventDefault();
  const goal = $('chatInput').value.trim();
  if(!goal) return;
  const cmd = mode === 'normal' ? $('chatVerify').value.trim() : '';
  const body = {goal, source:'web', mode, verify_command: cmd ? cmd.split(/\s+/) : []};
  const s = await api('/api/sessions', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
  if(!s || !s.id){ $('modeHint').textContent = (s && s.error) ? s.error : '启动失败，请检查 Bearer token 与配额'; return; }
  $('chatInput').value=''; selected = s.id; cursor=0; lastChatSig='';
  sessionModes[s.id] = mode;
  await refreshSessions(); await refreshEvents(); await refreshChat();
});
$('chatInput').addEventListener('keydown', e => {
  if(e.key === 'Enter' && !e.shiftKey){ e.preventDefault(); $('chatForm').requestSubmit(); }
});
$('token').addEventListener('change', ()=>{selected=null;lastChatSig='';refreshMe();refreshSessions();refreshApprovals();refreshTree();});
setMode(mode);
refreshDoctor(); refreshMe(); refreshSessions(); refreshApprovals(); refreshChat(); refreshTree();
(async () => {
  const savedCompact = localStorage.getItem('nexus.compact') === '1';
  await api('/api/terminals/compact', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({compact:savedCompact})});
  await refreshTerminals();
})();
function schedulePoll(){
  setTimeout(async () => {
    await refreshSessions();await refreshEvents();await refreshChat();await refreshApprovals();await refreshTerminals();
    schedulePoll();
  }, document.body.classList.contains('compact') ? 2400 : 1200);
}
schedulePoll();
</script>
</body>
</html>
"#;
