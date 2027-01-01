//! M5 端到端测试：Prometheus 指标、X-Request-Id 请求追踪、
//! 最近请求环形缓冲与数据保留清理 CLI（gc）。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{MockResponse, MockServer, TempWorkspace, scripted, write_config};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{DAY_MS, ROLE_ADMIN, ROLE_MEMBER, ROLE_OWNER, Store};
use serde_json::{Value, json};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    request_id: Option<&str>,
    body: Option<&str>,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to serve");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let body = body.unwrap_or("");
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(t) = token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(id) = request_id {
        head.push_str(&format!("X-Request-Id: {id}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).expect("write head");
    stream.write_all(body.as_bytes()).expect("write body");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (headers, content) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("http status");
    (status, headers.to_owned(), content.to_owned())
}

fn header(headers: &str, name: &str) -> Option<String> {
    headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            (k.eq_ignore_ascii_case(name)).then(|| v.trim().to_owned())
        })
}

fn http(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, Value) {
    let (status, _, content) = http_raw(port, method, path, token, None, body);
    let value = serde_json::from_str(&content).unwrap_or_else(|_| json!({"raw": content}));
    (status, value)
}

fn setup_server(tag: &str, rate_limit_per_min: i64) -> (TempWorkspace, std::path::PathBuf, u16) {
    let model = MockServer::start(scripted(vec![MockResponse::json(200, common::chat_body("DONE", 1, 1))]));
    let ws = TempWorkspace::new(tag);
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: EngineOptions {
            db_path: db.clone(),
            config_path: Some(config),
            workspace_root: ws.root.clone(),
            approval_timeout: Duration::from_secs(10),
        },
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn cloud");
    (ws, db, running.port)
}

#[test]
fn metrics_endpoint_auth_and_request_tracing() {
    let (_ws, db, port) = setup_server("m5-metrics", 0);
    let store = Store::open(&db).unwrap();
    let tenant = store.create_tenant("MetricsCo", "pro").unwrap();
    let owner = store.create_user(&tenant.id, "metrics-owner", ROLE_OWNER).unwrap();
    let member = store.create_user(&tenant.id, "metrics-member", ROLE_MEMBER).unwrap();
    let (_, owner_tok) = store.issue_token(&owner.id, "owner").unwrap();
    let (_, member_tok) = store.issue_token(&member.id, "member").unwrap();
    // 多租户服务启动时引导一个默认租户与管理员令牌
    let tenants_total = store.list_tenants().unwrap().len();
    let tokens_total = store.list_tokens(None).unwrap().len();
    drop(store);

    // 鉴权：匿名 401，普通成员 403
    assert_eq!(http(port, "GET", "/metrics", None, None).0, 401);
    assert_eq!(http(port, "GET", "/metrics", Some(&member_tok), None).0, 403);

    // 显式传入追踪 ID + 管理写操作 -> 审计详情关联 request_id
    let rid = "trace_m5_abc123";
    let (status, headers, body) = http_raw(
        port,
        "POST",
        "/api/admin/users",
        Some(&owner_tok),
        Some(rid),
        Some(&json!({"username": "new-user", "role": "member"}).to_string()),
    );
    assert_eq!(status, 201, "body={body}");
    assert_eq!(header(&headers, "x-request-id").as_deref(), Some(rid));
    assert!(header(&headers, "access-control-allow-headers")
        .unwrap()
        .contains("X-Request-Id"));

    let (status, audit) = http(port, "GET", "/api/admin/audit?action=user.create", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(audit["entries"][0]["detail"]["request_id"], rid);

    // 自动生成请求 ID + Prometheus 文本指标
    let (status, headers, body) = http_raw(port, "GET", "/metrics", Some(&owner_tok), None, None);
    assert_eq!(status, 200);
    let auto_rid = header(&headers, "x-request-id").unwrap();
    assert!(auto_rid.starts_with("req_"), "rid={auto_rid}");
    assert!(header(&headers, "content-type").unwrap().contains("version=0.0.4"));
    for metric in [
        "nexus_server_info{service=\"cloud\",schema_version=\"12\"} 1",
        "nexus_server_uptime_ms",
        "nexus_server_requests_total",
        "nexus_server_requests_limited_total",
        "nexus_server_settled_subscriptions_total",
        "nexus_server_rate_limit_per_min 0",
        "nexus_server_rate_limit_per_min 0",
        "nexus_server_tokens_expired 0",
        "nexus_server_admin_audit_total 1",
        "nexus_server_usage_tasks_today",
        "nexus_server_http_requests_total{status=\"2xx\"}",
        "nexus_server_subscriptions{status=\"trial\"}",
    ] {
        assert!(body.contains(metric), "missing metric {metric}");
    }
    for metric in [
        format!("nexus_server_tenants_total {tenants_total}"),
        format!("nexus_server_tokens_total {tokens_total}"),
        format!("nexus_server_tokens_active {tokens_total}"),
    ] {
        assert!(body.contains(&metric), "missing metric {metric}");
    }

    // 恶意 X-Request-Id 截断净化，不能注入响应头
    let (status, headers, _) = http_raw(
        port,
        "GET",
        "/metrics",
        Some(&owner_tok),
        Some("bad\r\nX-Evil: 1"),
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "x-request-id").as_deref(), Some("bad"));
    assert!(header(&headers, "x-evil").is_none());
}

#[test]
fn recent_requests_scope_status_filter_and_rate_limit_diagnostics() {
    let (_ws, db, port) = setup_server("m5-recent", 2);
    let store = Store::open(&db).unwrap();
    let a = store.create_tenant("RecentA", "pro").unwrap();
    let owner_a = store.create_user(&a.id, "recent-owner-a", ROLE_OWNER).unwrap();
    let admin_a = store.create_user(&a.id, "recent-admin-a", ROLE_ADMIN).unwrap();
    let member_a = store.create_user(&a.id, "recent-member-a", ROLE_MEMBER).unwrap();
    let (_, owner_tok_a) = store.issue_token(&owner_a.id, "owner").unwrap();
    let (_, admin_tok_a) = store.issue_token(&admin_a.id, "admin").unwrap();
    let (_, member_tok_a) = store.issue_token(&member_a.id, "member").unwrap();
    let b = store.create_tenant("RecentB", "pro").unwrap();
    let owner_b = store.create_user(&b.id, "recent-owner-b", ROLE_OWNER).unwrap();
    let (_, owner_tok_b) = store.issue_token(&owner_b.id, "owner").unwrap();
    drop(store);

    assert_eq!(http(port, "GET", "/api/admin/requests", Some(&member_tok_a), None).0, 403);
    assert_eq!(http(port, "GET", "/api/tasks", Some(&owner_tok_a), None).0, 200);
    assert_eq!(http(port, "GET", "/api/tasks", Some(&member_tok_a), None).0, 200);
    assert_eq!(http(port, "GET", "/api/tasks", Some(&owner_tok_b), None).0, 200);

    // A 租户配额耗尽 -> 429
    let (status, headers, _) = http_raw(port, "GET", "/api/tasks", Some(&owner_tok_a), Some("limited-req"), None);
    assert_eq!(status, 429);
    assert_eq!(header(&headers, "x-request-id").as_deref(), Some("limited-req"));
    assert!(header(&headers, "retry-after").is_some());

    // 诊断端点不被限流拦截
    let (status, requests) = http(
        port,
        "GET",
        &format!("/api/admin/requests?tenant_id={}", a.id),
        Some(&owner_tok_a),
        None,
    );
    assert_eq!(status, 200, "body={requests}");
    assert_eq!(requests["buffer_capacity"], 500);
    let entries = requests["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0]["request_id"], "limited-req");
    assert_eq!(entries[0]["status"], 429);
    assert_eq!(entries[0]["limited"], true);
    assert_eq!(entries[0]["tenant_id"], a.id);
    assert_eq!(entries[1]["username"], "recent-member-a");
    assert!(!entries.iter().any(|e| e["tenant_id"] == b.id));

    let (status, limited) = http(
        port,
        "GET",
        "/api/admin/requests?status=429&limit=10",
        Some(&owner_tok_a),
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(limited["count"], 1);

    // admin 仅能查本租户；owner 可跨租户
    assert_eq!(
        http(port, "GET", "/api/admin/requests?tenant_id=x", Some(&admin_tok_a), None).0,
        403
    );
    let (status, own) = http(port, "GET", "/api/admin/requests", Some(&admin_tok_a), None);
    assert_eq!(status, 200);
    assert!(own["entries"].as_array().unwrap().iter().all(|e| e["tenant_id"] == a.id));

    let (status, all) = http(port, "GET", "/api/admin/requests", Some(&owner_tok_a), None);
    assert_eq!(status, 200);
    assert!(all["entries"].as_array().unwrap().iter().any(|e| e["tenant_id"] == b.id));

    let (status, _, metrics) = http_raw(port, "GET", "/metrics", Some(&owner_tok_a), None, None);
    assert_eq!(status, 200);
    assert!(metrics.contains("nexus_server_requests_limited_total 1"));
    assert!(metrics.contains("nexus_server_http_requests_total{status=\"4xx\"}"));
}

#[test]
fn gc_cli_dry_run_and_opt_in_tables() {
    let ws = TempWorkspace::new("m5-gc");
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let tenant = store.create_tenant("GcCliCo", "pro").unwrap();
    let owner = store.create_user(&tenant.id, "gc-cli-owner", ROLE_OWNER).unwrap();
    let (_, raw_token) = store.issue_token(&owner.id, "keep").unwrap();
    let old = now_ms() - 40 * DAY_MS;
    let recent = now_ms() - DAY_MS;
    drop(store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    (|c: &rusqlite::Connection| -> rusqlite::Result<()> {
            c.execute(
                "INSERT INTO checkpoints(task_code, subtask_id, seq, snapshot_json, created_ms) VALUES ('T1','s1',1,'{}',?1)",
                [old],
            )?;
            c.execute(
                "INSERT INTO approvals(code, task_code, kind, risk, status, requested_ms, decided_ms) VALUES ('A1','T1','tool','low','approved',?1,?1)",
                [old],
            )?;
            c.execute(
                "INSERT INTO approvals(code, task_code, kind, risk, status, requested_ms, decided_ms) VALUES ('A2','T1','tool','low','pending',?1,NULL)",
                [recent],
            )?;
            c.execute(
                "INSERT INTO audit_log(ts_ms, kind, task_code, payload_json) VALUES (?1,'old','T1','{}')",
                [old],
            )?;
            c.execute(
                "INSERT INTO audit_log(ts_ms, kind, task_code, payload_json) VALUES (?1,'recent','T1','{}')",
                [recent],
            )?;
            c.execute(
                "INSERT INTO admin_audit(ts_ms, actor_user_id, actor_username, actor_role, tenant_id, action, target_type, detail_json) VALUES (?1,'u','o','owner','tn','token.revoke','token','{}')",
                [old],
            )?;
            c.execute(
                "INSERT INTO tenant_usage_daily(tenant_id, day, task_code, recorded_ms) VALUES (?1,'2025-01-01','T1',?2)",
                rusqlite::params![tenant.id, old],
            )?;
            c.execute(
                "INSERT INTO billing_events(tenant_id, kind, ts_ms) VALUES (?1,'past_due',?2)",
                rusqlite::params![tenant.id, old],
            )?;
            Ok(())
        })(&conn)
        .unwrap();
    drop(conn);

    let bin = env!("CARGO_BIN_EXE_nexus-server");
    let run = |args: &[&str]| -> (bool, String, String) {
        let output = Command::new(bin).args(args).output().unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let db_str = db.to_string_lossy();

    // --dry-run 只统计不删除
    let (ok, stdout, stderr) = run(&["gc", "--older-than-days", "30", "--dry-run", "--db", &db_str]);
    assert!(ok, "stderr={stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["operation"], "gc");
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["deleted"]["checkpoints"], 1);
    assert_eq!(report["deleted"]["approvals"], 1);
    assert_eq!(report["total_deleted"], 2);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM checkpoints", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 1);
    drop(conn);

    // 默认仅清理可再生运行态数据
    let (ok, stdout, stderr) = run(&["gc", "--older-than-days", "30", "--db", &db_str]);
    assert!(ok, "stderr={stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["total_deleted"], 2);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let audit_count: i64 = conn.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0)).unwrap();
    assert_eq!(audit_count, 2);
    let billing_count: i64 = conn.query_row("SELECT COUNT(*) FROM billing_events", [], |r| r.get(0)).unwrap();
    assert_eq!(billing_count, 1);
    drop(conn);

    // 显式 opt-in 清理合规与计费账本，不动租户/用户/令牌/待决审批
    let (ok, stdout, stderr) = run(&[
        "gc",
        "--older-than-days",
        "30",
        "--include-audit",
        "--include-billing",
        "--db",
        &db_str,
    ]);
    assert!(ok, "stderr={stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["deleted"]["audit_log"], 1);
    assert_eq!(report["deleted"]["admin_audit"], 1);
    assert_eq!(report["deleted"]["tenant_usage_daily"], 1);
    assert_eq!(report["deleted"]["billing_events"], 1);
    assert_eq!(report["deleted"]["approvals"], 0, "待决审批不可清理");
    let store = Store::open(&db).unwrap();
    assert_eq!(store.authenticate_token(&raw_token).unwrap().unwrap().username, "gc-cli-owner");
    assert_eq!(store.list_tenants().unwrap().len(), 1);
    assert_eq!(store.list_users(None).unwrap().len(), 1);

    // 参数校验
    assert!(!run(&["gc", "--db", &db_str]).0);
    assert!(!run(&["gc", "--older-than-days", "0", "--db", &db_str]).0);
    assert!(run(&["gc", "--help"]).0);
}
