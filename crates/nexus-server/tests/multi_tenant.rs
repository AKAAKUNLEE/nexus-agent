//! 云端多租户与用户级鉴权端到端测试（M3-A）。
//!
//! 覆盖：引导令牌、用户级 Bearer 鉴权、任务/审计/子任务/任务包/SSE 的租户隔离、
//! 管理员端点与角色权限、令牌签发与撤销、按租户用量汇总。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use common::{
    MockResponse, MockServer, TempWorkspace, card_json, chat_body, scripted, write_config,
};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{ROLE_ADMIN, ROLE_MEMBER, ROLE_OWNER, Store};
use serde_json::{Value, json};

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to serve");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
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
    let raw = String::from_utf8_lossy(&raw);
    let (_, content) = raw.split_once("\r\n\r\n").expect("http head/body split");
    let status = http_status(&raw);
    let value = serde_json::from_str(content).unwrap_or_else(|_| json!({"raw": content}));
    (status, value)
}

fn http_status(raw: &str) -> u16 {
    raw.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("http status")
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("condition not met within {timeout:?}");
}

fn engine_options(ws: &TempWorkspace, config: &std::path::Path) -> EngineOptions {
    EngineOptions {
        db_path: ws.root.join("Data").join("nexus.db"),
        config_path: Some(config.to_path_buf()),
        workspace_root: ws.root.clone(),
        approval_timeout: Duration::from_secs(10),
    }
}

#[test]
fn multi_tenant_bootstrap_once_and_restart_reuses_tenant() {
    let ws = TempWorkspace::new("mt-bootstrap");
    let config = write_config(&ws.root, "http://127.0.0.1:1");
    let opts = || ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: engine_options(&ws, &config),
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    };
    let first = spawn(opts()).expect("spawn first");
    let port = first.port;
    let (status, health) = http(port, "GET", "/healthz", None, None);
    assert_eq!(status, 200);
    assert_eq!(health["ok"], true);
    let (status, _) = http(port, "GET", "/api/tasks", None, None);
    assert_eq!(status, 401, "多租户模式禁止免令牌访问");
    first.shutdown();

    let store = Store::open(&ws.root.join("Data").join("nexus.db")).unwrap();
    let tenants = store.list_tenants().unwrap();
    assert_eq!(tenants.len(), 1);
    assert_eq!(tenants[0].name, "default");
    assert_eq!(tenants[0].plan, "pro");
    let users = store.list_users(Some(&tenants[0].id)).unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].username, "admin");
    assert_eq!(users[0].role, ROLE_OWNER);
    let tokens = store.list_tokens(Some(&tenants[0].id)).unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].label, "bootstrap");
    assert!(tokens[0].revoked_ms.is_none());
    drop(store);

    let second = spawn(opts()).expect("spawn second");
    let store = Store::open(&ws.root.join("Data").join("nexus.db")).unwrap();
    assert_eq!(store.list_tenants().unwrap().len(), 1, "重启不应重复引导");
    second.shutdown();
}

#[test]
fn multi_tenant_isolation_admin_api_and_token_revocation() {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("MT OK", 7, 4),
    )]));
    let ws = TempWorkspace::new("mt-isolation");
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();

    // 预先建立两个租户与各自的 owner / member 令牌。
    let store = Store::open(&db).unwrap();
    let ta = store.create_tenant("Alpha", "pro").unwrap();
    let tb = store.create_tenant("Beta", "free").unwrap();
    let a_owner = store.create_user(&ta.id, "a-owner", ROLE_OWNER).unwrap();
    let a_member = store.create_user(&ta.id, "a-member", ROLE_MEMBER).unwrap();
    let b_owner = store.create_user(&tb.id, "b-owner", ROLE_OWNER).unwrap();
    let (_, tok_a) = store.issue_token(&a_owner.id, "a-admin").unwrap();
    let (_, tok_a_member) = store.issue_token(&a_member.id, "a-member").unwrap();
    let (_, tok_b) = store.issue_token(&b_owner.id, "b-admin").unwrap();
    drop(store);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: engine_options(&ws, &config),
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn multi-tenant cloud");
    let port = running.port;

    // 鉴权：无令牌 / 伪造令牌 / 服务级令牌均不可进入多租户面。
    assert_eq!(http(port, "GET", "/api/tasks", None, None).0, 401);
    assert_eq!(http(port, "GET", "/api/tasks", Some("nt_forged"), None).0, 401);
    assert_eq!(
        http(port, "GET", "/api/tasks", Some("service-token"), None).0,
        401
    );

    // Alpha 提交任务并等待执行完成。
    let card = card_json("MT-A", Default::default());
    let (status, body) = http(
        port,
        "POST",
        "/api/tasks",
        Some(&tok_a),
        Some(&card.to_string()),
    );
    assert_eq!(status, 202, "body={body}");
    wait_until(Duration::from_secs(15), || {
        let (_, v) = http(port, "GET", "/api/tasks", Some(&tok_a), None);
        v["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.iter().any(|t| t["code"] == "MT-A" && t["status"] == "done"))
    });

    let (_, a_tasks) = http(port, "GET", "/api/tasks", Some(&tok_a), None);
    assert_eq!(a_tasks["tasks"].as_array().unwrap().len(), 1);
    let (_, b_tasks) = http(port, "GET", "/api/tasks", Some(&tok_b), None);
    assert_eq!(b_tasks["tasks"].as_array().unwrap().len(), 0);

    // Beta 既不能读 Alpha 的任务/审计/子任务/任务包/SSE，也不能抢占同名任务码。
    for path in [
        "/api/tasks/MT-A",
        "/api/audit/MT-A",
        "/api/subtasks/MT-A",
        "/api/bundles?code=MT-A",
        "/api/events/MT-A",
    ] {
        let (status, _) = http(port, "GET", path, Some(&tok_b), None);
        assert_eq!(status, 404, "{path} should be invisible to Beta");
    }
    let (status, _) = http(
        port,
        "POST",
        "/api/tasks",
        Some(&tok_b),
        Some(&card.to_string()),
    );
    assert_eq!(status, 403, "cross-tenant task code collision must fail");

    // 管理员端点：member 403，owner 200；跨租户管理被拒。
    assert_eq!(http(port, "GET", "/api/admin/tenants", Some(&tok_a_member), None).0, 403);
    let (status, admins) = http(port, "GET", "/api/admin/tenants", Some(&tok_a), None);
    assert_eq!(status, 200);
    assert_eq!(admins["tenants"].as_array().unwrap().len(), 2);
    assert_eq!(
        http(
            port,
            "GET",
            "/api/admin/users?tenant_id=tn_other",
            Some(&tok_b),
            None
        )
        .0,
        403
    );
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/users",
            Some(&tok_b),
            Some(&json!({"tenant_id": "tn_other", "username": "x", "role": "member"}).to_string())
        )
        .0,
        403
    );

    // 创建租户 + 签发成员令牌 + 撤销。
    let (status, created) = http(
        port,
        "POST",
        "/api/admin/tenants",
        Some(&tok_a),
        Some(&json!({"name": "Gamma", "plan": "enterprise"}).to_string()),
    );
    assert_eq!(status, 201, "body={created}");
    let gamma_token = created["token"].as_str().unwrap().to_owned();
    assert_eq!(http(port, "GET", "/api/tasks", Some(&gamma_token), None).0, 200);
    // Gamma 是独立租户，看不到 Alpha 的任务
    assert_eq!(http(port, "GET", "/api/tasks/MT-A", Some(&gamma_token), None).0, 404);

    let (status, new_user) = http(
        port,
        "POST",
        "/api/admin/users",
        Some(&tok_a),
        Some(&json!({"username": "a-dev", "role": ROLE_ADMIN}).to_string()),
    );
    assert_eq!(status, 201, "body={new_user}");
    let user_id = new_user["user"]["id"].as_str().unwrap().to_owned();
    let (status, issued) = http(
        port,
        "POST",
        "/api/admin/tokens",
        Some(&tok_a),
        Some(&json!({"user_id": user_id, "label": "ci"}).to_string()),
    );
    assert_eq!(status, 201, "body={issued}");
    let ci_token = issued["raw_token"].as_str().unwrap().to_owned();
    let token_id = issued["token"]["id"].as_str().unwrap().to_owned();
    assert_eq!(http(port, "GET", "/api/admin/tenants", Some(&ci_token), None).0, 200);
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/tokens/revoke",
            Some(&tok_b),
            Some(&json!({"id": token_id}).to_string())
        )
        .0,
        403,
        "Beta 不能撤销 Alpha 的令牌"
    );
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/tokens/revoke",
            Some(&tok_a),
            Some(&json!({"id": token_id}).to_string())
        )
        .0,
        200
    );
    assert_eq!(http(port, "GET", "/api/tasks", Some(&ci_token), None).0, 401);

    // 用量按租户隔离：Alpha 有模型调用，Beta 为 0。
    let (status, usage_a) = http(port, "GET", "/api/admin/usage", Some(&tok_a), None);
    assert_eq!(status, 200);
    assert_eq!(usage_a["scope"], "tenant");
    assert_eq!(usage_a["calls"].as_u64().unwrap(), 1);
    assert_eq!(usage_a["tokens_in"].as_u64().unwrap(), 7);
    let (status, usage_b) = http(port, "GET", "/api/admin/usage", Some(&tok_b), None);
    assert_eq!(status, 200);
    assert_eq!(usage_b["calls"].as_u64().unwrap(), 0);

    running.shutdown();
}

#[test]
fn quota_gate_and_billing_ledger() {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("Q OK", 7, 4),
    )]));
    let ws = TempWorkspace::new("mt-billing");
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();

    let store = Store::open(&db).unwrap();
    let tenant = store.create_tenant("QuotaCo", "free").unwrap();
    let owner = store.create_user(&tenant.id, "owner", ROLE_OWNER).unwrap();
    let member = store.create_user(&tenant.id, "dev", ROLE_MEMBER).unwrap();
    let mut quota = nexus_store::default_quota("free");
    quota.max_tasks_per_day = 1;
    store.set_quota(&quota).unwrap();
    let (_, tok) = store.issue_token(&owner.id, "owner").unwrap();
    let (_, member_tok) = store.issue_token(&member.id, "dev").unwrap();
    drop(store);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: engine_options(&ws, &config),
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn billing cloud");
    let port = running.port;

    let (status, _) = http(
        port,
        "POST",
        "/api/tasks",
        Some(&tok),
        Some(&card_json("MT-Q1", Default::default()).to_string()),
    );
    assert_eq!(status, 202);
    wait_until(Duration::from_secs(15), || {
        let (_, v) = http(port, "GET", "/api/admin/billing", Some(&tok), None);
        v["today"]["tasks"].as_i64() == Some(1)
    });

    let (status, bill) = http(port, "GET", "/api/admin/billing", Some(&tok), None);
    assert_eq!(status, 200);
    assert_eq!(bill["quota"]["max_tasks_per_day"], 1);
    assert_eq!(bill["today"]["tasks"], 1);
    assert_eq!(bill["month"]["tokens_in"], 7);
    assert_eq!(bill["month"]["tokens_out"], 4);
    assert_eq!(bill["entries"].as_array().unwrap().len(), 1);
    assert_eq!(bill["entries"][0]["task_code"], "MT-Q1");

    // 超日任务配额 → 402 Payment Required
    let (status, err) = http(
        port,
        "POST",
        "/api/tasks",
        Some(&tok),
        Some(&card_json("MT-Q2", Default::default()).to_string()),
    );
    assert_eq!(status, 402, "body={err}");
    assert!(err["error"].as_str().unwrap().contains("daily task quota exceeded"));
    // 任务包导入同样受配额门禁（含合法 bundle 时返回 402；此处非法 JSON 先 400）
    let (status, _) = http(port, "POST", "/api/bundles", Some(&tok), Some("{}"));
    assert_eq!(status, 400);

    // 非管理员 403；非法 period 400
    assert_eq!(http(port, "GET", "/api/admin/billing", Some(&member_tok), None).0, 403);
    assert_eq!(
        http(port, "GET", "/api/admin/billing?period=2026-1", Some(&tok), None).0,
        400
    );
    running.shutdown();
}
