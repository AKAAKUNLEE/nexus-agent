//! 订阅生命周期、配额降级与转化/续费可观测端到端测试（M3-C）。
//!
//! 覆盖：订阅状态机、欠费/取消自动降级到 free 配额、续费计数与周期顺延、
//! owner/admin 权限边界、指标快照与事件时间线、管理后台静态壳。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use common::{MockResponse, MockServer, TempWorkspace, card_json, chat_body, scripted, write_config};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{ROLE_ADMIN, ROLE_MEMBER, ROLE_OWNER, Store, default_quota};
use serde_json::{Value, json};

fn web_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("apps")
        .join("web")
        .join("dist")
}

fn http_raw(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, String) {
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
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("http status");
    let content = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, content.to_owned())
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
    let (status, content) = http_raw(port, method, path, token, body);
    let value = serde_json::from_str(&content).unwrap_or_else(|_| json!({"raw": content}));
    (status, value)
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

#[test]
fn subscription_lifecycle_quota_downgrade_and_metrics() {
    let model = MockServer::start(scripted(vec![
        MockResponse::json(200, chat_body("SUB OK", 7, 4)),
        MockResponse::json(200, chat_body("SUB OK 2", 7, 4)),
    ]));
    let ws = TempWorkspace::new("mc-subscriptions");
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();

    let store = Store::open(&db).unwrap();
    let tenant = store.create_tenant("PaidCo", "pro").unwrap();
    let owner = store.create_user(&tenant.id, "owner", ROLE_OWNER).unwrap();
    let admin = store.create_user(&tenant.id, "admin", ROLE_ADMIN).unwrap();
    let member = store.create_user(&tenant.id, "dev", ROLE_MEMBER).unwrap();
    let (_, owner_tok) = store.issue_token(&owner.id, "owner").unwrap();
    let (_, admin_tok) = store.issue_token(&admin.id, "admin").unwrap();
    let (_, member_tok) = store.issue_token(&member.id, "dev").unwrap();
    let mut free = default_quota("free");
    free.max_tasks_per_day = 1;
    store.set_quota(&free).unwrap();
    let mut pro = default_quota("pro");
    pro.max_tasks_per_day = 5;
    store.set_quota(&pro).unwrap();
    drop(store);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: Some(web_dir()),
        engine: EngineOptions {
            db_path: db.clone(),
            config_path: Some(config),
            workspace_root: ws.root.clone(),
            approval_timeout: Duration::from_secs(10),
        },
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn subscription cloud");
    let port = running.port;

    // 管理后台静态壳免鉴权；页面本身不含任何业务数据
    let (status, html) = http_raw(port, "GET", "/admin", None, None);
    assert_eq!(status, 200);
    assert!(html.contains("NexusAgent 云端管理后台"));
    assert!(html.contains("/api/admin/subscriptions"));

    // pro 订阅下提交第一个任务并记账
    let (status, _) = http(
        port,
        "POST",
        "/api/tasks",
        Some(&owner_tok),
        Some(&card_json("MC-1", Default::default()).to_string()),
    );
    assert_eq!(status, 202);
    wait_until(Duration::from_secs(15), || {
        let (_, bill) = http(port, "GET", "/api/admin/billing", Some(&owner_tok), None);
        bill["today"]["tasks"].as_i64() == Some(1)
    });
    let (_, bill) = http(port, "GET", "/api/admin/billing", Some(&owner_tok), None);
    assert_eq!(bill["plan"], "pro");
    assert_eq!(bill["effective_plan"], "pro");
    assert_eq!(bill["quota"]["max_tasks_per_day"], 5);

    // 初始订阅为 active，owner 可见平台指标，admin/member 不可见
    let (status, metrics) = http(port, "GET", "/api/admin/metrics", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(metrics["tenants_total"], 1);
    assert_eq!(metrics["active"], 1);
    assert_eq!(metrics["paid_tenants"], 1);
    assert_eq!(metrics["mrr_micros"], 29_000_000);
    assert_eq!(metrics["conversion_rate_permille"], 1000);
    assert_eq!(http(port, "GET", "/api/admin/metrics", Some(&admin_tok), None).0, 403);
    assert_eq!(http(port, "GET", "/api/admin/metrics", Some(&member_tok), None).0, 403);

    // 标记欠费 → 生效套餐降级为 free（日上限 1），第二个任务 402
    let (status, past) = http(
        port,
        "POST",
        "/api/admin/subscriptions/mark-past-due",
        Some(&owner_tok),
        Some(&json!({"detail": "invoice failed"}).to_string()),
    );
    assert_eq!(status, 200);
    assert_eq!(past["subscription"]["status"], "past_due");
    let (_, bill) = http(port, "GET", "/api/admin/billing", Some(&owner_tok), None);
    assert_eq!(bill["plan"], "pro");
    assert_eq!(bill["effective_plan"], "free");
    assert_eq!(bill["quota"]["max_tasks_per_day"], 1);
    let (status, err) = http(
        port,
        "POST",
        "/api/tasks",
        Some(&owner_tok),
        Some(&card_json("MC-2", Default::default()).to_string()),
    );
    assert_eq!(status, 402, "body={err}");

    // 续费 → 恢复 active pro，renewed_count=1，第二个任务放行
    let (status, renewed) = http(
        port,
        "POST",
        "/api/admin/subscriptions/renew",
        Some(&owner_tok),
        Some(&json!({"days": 45}).to_string()),
    );
    assert_eq!(status, 200);
    assert_eq!(renewed["subscription"]["status"], "active");
    assert_eq!(renewed["subscription"]["renewed_count"], 1);
    let (status, _) = http(
        port,
        "POST",
        "/api/tasks",
        Some(&owner_tok),
        Some(&card_json("MC-2", Default::default()).to_string()),
    );
    assert_eq!(status, 202);

    // 期末取消仅打标记；立即取消才计流失并降级
    let (status, scheduled) = http(
        port,
        "POST",
        "/api/admin/subscriptions/cancel",
        Some(&owner_tok),
        Some(&json!({"immediately": false}).to_string()),
    );
    assert_eq!(status, 200);
    assert_eq!(scheduled["event"], "cancel_scheduled");
    assert_eq!(scheduled["subscription"]["status"], "active");
    let (_, metrics) = http(port, "GET", "/api/admin/metrics", Some(&owner_tok), None);
    assert_eq!(metrics["renewals"], 1);
    assert_eq!(metrics["cancellations"], 0);

    let (status, canceled) = http(
        port,
        "POST",
        "/api/admin/subscriptions/cancel",
        Some(&owner_tok),
        Some(&json!({"immediately": true}).to_string()),
    );
    assert_eq!(status, 200);
    assert_eq!(canceled["subscription"]["status"], "canceled");
    let (_, bill) = http(port, "GET", "/api/admin/billing", Some(&owner_tok), None);
    assert_eq!(bill["effective_plan"], "free");
    let (_, metrics) = http(port, "GET", "/api/admin/metrics", Some(&owner_tok), None);
    assert_eq!(metrics["paid_tenants"], 0);
    assert_eq!(metrics["mrr_micros"], 0);
    assert_eq!(metrics["cancellations"], 1);
    assert_eq!(metrics["churn_rate_permille"], 500);

    // 订阅列表与事件时间线（admin 仅本租户，member 无权访问管理面）
    let (status, subs) = http(port, "GET", "/api/admin/subscriptions", Some(&admin_tok), None);
    assert_eq!(status, 200);
    assert_eq!(subs["subscription"]["status"], "canceled");
    let (status, events) = http(port, "GET", "/api/admin/events?limit=50", Some(&owner_tok), None);
    assert_eq!(status, 200);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"past_due"));
    assert!(kinds.contains(&"renewed"));
    assert!(kinds.contains(&"canceled"));
    assert_eq!(http(port, "GET", "/api/admin/events", Some(&member_tok), None).0, 403);

    // 跨租户 owner 管理：创建第二租户并调整订阅，指标随之更新
    let (status, created) = http(
        port,
        "POST",
        "/api/admin/tenants",
        Some(&owner_tok),
        Some(&json!({"name": "BetaCo", "plan": "pro"}).to_string()),
    );
    assert_eq!(status, 201, "body={created}");
    assert!(created["token"].as_str().unwrap().starts_with("nt_"));
    let beta_id = created["tenant"]["id"].as_str().unwrap();
    let (status, _) = http(
        port,
        "GET",
        &format!("/api/admin/billing?tenant_id={beta_id}"),
        Some(&owner_tok),
        None,
    );
    assert_eq!(status, 200, "owner 应可跨租户查询账单");
    assert_eq!(
        http(
            port,
            "GET",
            &format!("/api/admin/billing?tenant_id={beta_id}"),
            Some(&admin_tok),
            None
        )
        .0,
        403,
        "普通 admin 不得跨租户查询账单"
    );
    let (_, metrics) = http(port, "GET", "/api/admin/metrics", Some(&owner_tok), None);
    assert_eq!(metrics["tenants_total"], 2);
    assert_eq!(metrics["paid_tenants"], 1);

    running.shutdown();
}
