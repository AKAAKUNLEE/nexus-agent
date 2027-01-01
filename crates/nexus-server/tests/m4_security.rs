//! M4 端到端测试：令牌过期与轮换、管理操作审计、数据库在线备份与恢复。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{TempWorkspace, MockResponse, MockServer, scripted, write_config};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{DAY_MS, ROLE_ADMIN, ROLE_OWNER, Store};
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
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to serve");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let body = body.unwrap_or("");
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let head = raw.split("\r\n\r\n").next().unwrap_or("");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("http status");
    (status, raw.split("\r\n\r\n").nth(1).unwrap_or("").to_owned())
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
    let (status, content) = http_raw(port, method, path, token, body);
    let value = serde_json::from_str(&content).unwrap_or_else(|_| json!({"raw": content}));
    (status, value)
}

fn setup_server(tag: &str, ttl_days: i64) -> (TempWorkspace, std::path::PathBuf, u16) {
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
        rate_limit_per_min: 0,
        token_ttl_days: ttl_days,
        alert_webhook: String::new(),
    })
    .expect("spawn cloud");
    (ws, db, running.port)
}

#[test]
fn token_ttl_expiry_and_rotation_endpoints() {
    let (_ws, db, port) = setup_server("m4-token-ttl", 7);

    // 建租户时引导令牌继承服务默认 TTL（7 天）
    let (status, _created) = http(
        port,
        "POST",
        "/api/admin/tenants",
        None,
        Some(&json!({"name": "TokenCo", "plan": "pro"}).to_string()),
    );
    assert_eq!(status, 401, "multi-tenant requires bearer token");
    let store = Store::open(&db).unwrap();
    let tenant = store.create_tenant("TokenCo", "pro").unwrap();
    let owner = store.create_user(&tenant.id, "ttl-owner", ROLE_OWNER).unwrap();
    let (_, owner_tok) = store
        .issue_token_with_ttl(&owner.id, "owner", Some(7 * DAY_MS))
        .unwrap();
    let admin = store.create_user(&tenant.id, "ttl-admin", ROLE_ADMIN).unwrap();
    assert_eq!(
        http(port, "GET", "/api/admin/tokens", Some(&owner_tok), None).0,
        200
    );
    assert_eq!(http(port, "GET", "/api/admin/tokens", None, None).0, 401);

    // 签发 1 天令牌，随后模拟过期 -> 401
    let (status, issued) = http(
        port,
        "POST",
        "/api/admin/tokens",
        Some(&owner_tok),
        Some(&json!({"user_id": admin.id, "label": "short", "ttl_days": 1}).to_string()),
    );
    assert_eq!(status, 201, "body={issued}");
    let short_id = issued["token"]["id"].as_str().unwrap().to_owned();
    let short_raw = issued["raw_token"].as_str().unwrap().to_owned();
    assert!(issued["token"]["expires_ms"].as_i64().is_some());
    assert_eq!(http(port, "GET", "/api/tasks", Some(&short_raw), None).0, 200);

    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE api_tokens SET expires_ms = ?2 WHERE id = ?1",
        rusqlite::params![short_id, now_ms() - 1000],
    )
    .unwrap();
    drop(conn);
    assert_eq!(http(port, "GET", "/api/tasks", Some(&short_raw), None).0, 401);
    assert_eq!(
        http(port, "POST", "/api/admin/tokens/rotate", Some(&owner_tok), Some(&json!({"id": short_id}).to_string())).0,
        404,
        "已过期令牌不可轮换"
    );

    // 轮换正常令牌：旧令牌即刻 401，新令牌 200，审计无明文泄露
    let (status, issued2) = http(
        port,
        "POST",
        "/api/admin/tokens",
        Some(&owner_tok),
        Some(&json!({"user_id": admin.id, "label": "rot", "ttl_days": 2}).to_string()),
    );
    assert_eq!(status, 201);
    let old_id = issued2["token"]["id"].as_str().unwrap().to_owned();
    let old_raw = issued2["raw_token"].as_str().unwrap().to_owned();
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/tokens",
            Some(&owner_tok),
            Some(&json!({"user_id": admin.id, "ttl_days": -1}).to_string())
        )
        .0,
        400
    );
    let (status, rotated) = http(
        port,
        "POST",
        "/api/admin/tokens/rotate",
        Some(&owner_tok),
        Some(&json!({"id": old_id, "ttl_days": 3}).to_string()),
    );
    assert_eq!(status, 200, "body={rotated}");
    let new_raw = rotated["raw_token"].as_str().unwrap().to_owned();
    assert_ne!(new_raw, old_raw);
    let expires = rotated["token"]["expires_ms"].as_i64().unwrap();
    assert!(expires > now_ms() + 2 * DAY_MS);
    assert_eq!(http(port, "GET", "/api/tasks", Some(&old_raw), None).0, 401);
    assert_eq!(http(port, "GET", "/api/tasks", Some(&new_raw), None).0, 200);

    let (_, audit) = http(port, "GET", "/api/admin/audit?action=token.rotate", Some(&owner_tok), None);
    assert_eq!(audit["count"], 1);
    assert_eq!(audit["entries"][0]["target_type"], "token");
    assert!(!audit.to_string().contains(&new_raw));
}

#[test]
fn admin_audit_trail_scope_action_and_cursor() {
    let (_ws, db, port) = setup_server("m4-audit", 0);

    let store = Store::open(&db).unwrap();
    let a = store.create_tenant("AuditA", "pro").unwrap();
    let owner_a = store.create_user(&a.id, "owner-a", ROLE_OWNER).unwrap();
    let admin_a = store.create_user(&a.id, "admin-a", ROLE_ADMIN).unwrap();
    let (_, owner_tok) = store.issue_token(&owner_a.id, "owner").unwrap();
    let (_, admin_tok) = store.issue_token(&admin_a.id, "admin").unwrap();
    drop(store);

    // owner 跨租户建租户 B -> 审计落在 B 作用域
    let (status, b_created) = http(
        port,
        "POST",
        "/api/admin/tenants",
        Some(&owner_tok),
        Some(&json!({"name": "AuditB", "plan": "free"}).to_string()),
    );
    assert_eq!(status, 201, "body={b_created}");
    let b_id = b_created["tenant"]["id"].as_str().unwrap();

    // A 租户 admin 写操作
    let (status, user) = http(
        port,
        "POST",
        "/api/admin/users",
        Some(&admin_tok),
        Some(&json!({"username": "new-member", "role": "member"}).to_string()),
    );
    assert_eq!(status, 201, "body={user}");
    let user_id = user["user"]["id"].as_str().unwrap().to_owned();
    let (status, issued) = http(
        port,
        "POST",
        "/api/admin/tokens",
        Some(&admin_tok),
        Some(&json!({"user_id": user_id, "label": "secret", "ttl_days": 0}).to_string()),
    );
    assert_eq!(status, 201);
    let raw_token = issued["raw_token"].as_str().unwrap().to_owned();
    assert!(issued["token"]["expires_ms"].is_null(), "ttl_days=0 永不过期");
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/subscriptions",
            Some(&admin_tok),
            Some(&json!({"plan": "pro", "days": 30}).to_string())
        )
        .0,
        200
    );

    // 普通 admin 仅能查本租户，owner 可跨租户
    assert_eq!(http(port, "GET", "/api/admin/audit?tenant_id=tn_other", Some(&admin_tok), None).0, 403);
    let (status, all) = http(port, "GET", "/api/admin/audit?limit=50", Some(&owner_tok), None);
    assert_eq!(status, 200);
    let text = all.to_string();
    assert!(!text.contains(&raw_token), "审计绝不记录明文令牌");
    let actions: Vec<&str> = all["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    for expected in [
        "tenant.create",
        "user.create",
        "token.issue",
        "subscription.save",
    ] {
        assert!(actions.contains(&expected), "missing {expected} in {actions:?}");
    }
    assert!(all["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["actor_username"] == "admin-a" && e["tenant_id"] == a.id));

    let (status, scoped) = http(
        port,
        "GET",
        &format!("/api/admin/audit?tenant_id={b_id}"),
        Some(&owner_tok),
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(scoped["count"], 1);
    assert_eq!(scoped["entries"][0]["action"], "tenant.create");

    let (_, filtered) = http(port, "GET", "/api/admin/audit?action=token.issue", Some(&owner_tok), None);
    assert_eq!(filtered["count"], 1);
    let last_seq = all["entries"][0]["seq"].as_i64().unwrap();
    let (_, paged) = http(
        port,
        "GET",
        &format!("/api/admin/audit?before_seq={last_seq}&limit=50"),
        Some(&owner_tok),
        None,
    );
    assert_eq!(paged["entries"].as_array().unwrap().len(), all["entries"].as_array().unwrap().len() - 1);
}

#[test]
fn online_backup_and_restore_cli_while_server_running() {
    let (_ws, db, port) = setup_server("m4-backup", 0);
    let store = Store::open(&db).unwrap();
    let tenant = store.create_tenant("BackupLive", "pro").unwrap();
    let owner = store.create_user(&tenant.id, "backup-owner", ROLE_OWNER).unwrap();
    let (_, raw) = store.issue_token(&owner.id, "keep").unwrap();
    drop(store);

    // 服务运行中在线备份
    let out = _ws.root.join("snapshot.db");
    let output = Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(["backup", "--out"])
        .arg(&out)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr={}", String::from_utf8_lossy(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["schema_version"], 13);
    assert_eq!(report["integrity"], "ok");
    assert_eq!(http(port, "GET", "/healthz", None, None).0, 200);

    let snapshot = Store::open(&out).unwrap();
    assert_eq!(snapshot.authenticate_token(&raw).unwrap().unwrap().username, "backup-owner");
    drop(snapshot);

    // 破坏运行中库并在线恢复
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("DELETE FROM api_tokens; DELETE FROM users; DELETE FROM tenants;")
        .unwrap();
    drop(conn);
    assert_eq!(http(port, "GET", "/api/tasks", Some(&raw), None).0, 401);

    let output = Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(["restore", "--from"])
        .arg(&out)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr={}", String::from_utf8_lossy(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operation"], "restore");
    assert_eq!(report["integrity"], "ok");
    assert_eq!(http(port, "GET", "/api/tasks", Some(&raw), None).0, 200);
    assert_eq!(Store::open(&db).unwrap().user_version().unwrap(), 13);

    // 参数校验
    assert!(!Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(["backup", "--db"])
        .arg(&db)
        .output()
        .unwrap()
        .status
        .success());
    assert!(!Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(["restore", "--from"])
        .arg(_ws.root.join("missing.db"))
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap()
        .status
        .success());
}
