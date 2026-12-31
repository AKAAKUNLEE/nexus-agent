//! M3-D 生产化加固端到端测试：订阅到期自动结算、账单 CSV 导出、租户限流与运行态诊断。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{TempWorkspace, card_json, chat_body, scripted, write_config, MockResponse, MockServer};
use nexus_protocol::Usage;
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{
    DAY_MS, EVENT_ACTIVATED, EVENT_RENEWED, ROLE_ADMIN, ROLE_OWNER, Store, Subscription,
    default_price_micros, utc_day_month,
};
use serde_json::{Value, json};

fn now_ms_for_test() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn web_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("apps")
        .join("web")
        .join("dist")
}

/// 返回状态码、全部响应头（小写键）、响应体原文。
fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, Vec<(String, String)>, String) {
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
    let mut parts = raw.split("\r\n\r\n");
    let head = parts.next().unwrap_or("");
    let content = parts.next().unwrap_or("").to_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("http status");
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    (status, headers, content)
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
    let (status, _, content) = http_raw(port, method, path, token, body);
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

fn expired_subscription(store: &Store, tenant_id: &str, cancel_at_period_end: bool) -> Subscription {
    let mut sub = store.get_subscription(tenant_id).unwrap();
    sub.status = "active".into();
    sub.price_micros_per_month = default_price_micros("pro");
    sub.current_period_end_ms = now_ms_for_test() - 1000;
    sub.cancel_at_period_end = cancel_at_period_end;
    store
        .save_subscription(&sub, EVENT_ACTIVATED, "free", "test expired")
        .unwrap();
    sub
}

fn active_future_subscription(store: &Store, tenant_id: &str) {
    let mut sub = store.get_subscription(tenant_id).unwrap();
    sub.status = "active".into();
    sub.price_micros_per_month = default_price_micros("pro");
    sub.cancel_at_period_end = false;
    sub.current_period_end_ms = now_ms_for_test() + 30 * DAY_MS;
    store
        .save_subscription(&sub, EVENT_RENEWED, &sub.plan.clone(), "test renewed")
        .unwrap();
}

#[test]
fn subscription_due_settlement_startup_endpoint_and_request_throttle() {
    let model = MockServer::start(scripted(vec![MockResponse::json(200, chat_body("DONE", 3, 2))]));
    let ws = TempWorkspace::new("md-settlement");
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();

    let store = Store::open(&db).unwrap();
    let due = store.create_tenant("DueCo", "pro").unwrap();
    let owner = store.create_user(&due.id, "owner", ROLE_OWNER).unwrap();
    let admin = store.create_user(&due.id, "admin", ROLE_ADMIN).unwrap();
    let (_, owner_tok) = store.issue_token(&owner.id, "owner").unwrap();
    let (_, admin_tok) = store.issue_token(&admin.id, "admin").unwrap();
    let cancel = store.create_tenant("CancelCo", "pro").unwrap();
    expired_subscription(&store, &due.id, false);
    expired_subscription(&store, &cancel.id, true);
    drop(store);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: EngineOptions {
            db_path: db.clone(),
            config_path: Some(config.clone()),
            workspace_root: ws.root.clone(),
            approval_timeout: Duration::from_secs(10),
        },
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn settlement cloud");
    let port = running.port;

    // 启动即结算：到期活跃 → past_due（降级 free），期末取消到期 → canceled
    {
        let store = Store::open(&db).unwrap();
        assert_eq!(store.get_subscription(&due.id).unwrap().status, "past_due");
        assert_eq!(store.get_subscription(&cancel.id).unwrap().status, "canceled");
        assert_eq!(store.effective_plan(&due.id).unwrap(), "free");
        let kinds: Vec<String> = store
            .billing_events(None, 100)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert!(kinds.iter().any(|k| k == "renewal_due"));
        assert!(kinds.iter().any(|k| k == "canceled"));
    }

    // 显式结算端点：owner 可用，普通 admin 无权
    active_future_subscription(&Store::open(&db).unwrap(), &due.id);
    {
        let store = Store::open(&db).unwrap();
        let mut sub = store.get_subscription(&due.id).unwrap();
        sub.current_period_end_ms = now_ms_for_test() - 1000;
        store.save_subscription(&sub, "", "", "").unwrap();
    }
    assert_eq!(
        http(port, "POST", "/api/admin/subscriptions/settle", Some(&admin_tok), None).0,
        403
    );
    let (status, report) = http(
        port,
        "POST",
        "/api/admin/subscriptions/settle",
        Some(&owner_tok),
        None,
    );
    assert_eq!(status, 200, "body={report}");
    assert_eq!(report["settled"], 1);
    assert_eq!(report["events"][0], format!("{}:renewal_due", due.id));
    assert_eq!(
        http(port, "POST", "/api/admin/subscriptions/settle", Some(&owner_tok), None)
            .1["settled"],
        0,
        "重复结算必须幂等"
    );

    // 请求节流触发：force 后下一次 API 请求即扫描到期订阅
    active_future_subscription(&Store::open(&db).unwrap(), &due.id);
    {
        let store = Store::open(&db).unwrap();
        let mut sub = store.get_subscription(&due.id).unwrap();
        sub.current_period_end_ms = now_ms_for_test() - 1000;
        store.save_subscription(&sub, "", "", "").unwrap();
    }
    running.force_settle_on_next_request();
    assert_eq!(http(port, "GET", "/api/usage", Some(&owner_tok), None).0, 200);
    assert_eq!(
        Store::open(&db).unwrap().get_subscription(&due.id).unwrap().status,
        "past_due"
    );

    // 降级后日配额缩至 free（1 任务/日），提交第二个任务返回 402
    let mut free = nexus_store::default_quota("free");
    free.max_tasks_per_day = 1;
    Store::open(&db).unwrap().set_quota(&free).unwrap();
    assert_eq!(
        http(
            port,
            "POST",
            "/api/tasks",
            Some(&owner_tok),
            Some(&card_json("MD-T1", Default::default()).to_string()),
        )
        .0,
        202
    );
    wait_until(Duration::from_secs(15), || {
        let (_, bill) = http(port, "GET", "/api/admin/billing", Some(&owner_tok), None);
        bill["today"]["tasks"].as_i64() == Some(1)
    });
    assert_eq!(
        http(
            port,
            "POST",
            "/api/tasks",
            Some(&owner_tok),
            Some(&card_json("MD-T2", Default::default()).to_string()),
        )
        .0,
        402
    );

    running.shutdown();
}

#[test]
fn billing_csv_export_bom_scope_and_formula_escaping() {
    let model = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("md-csv");
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let a = store.create_tenant("CsvA", "pro").unwrap();
    let owner = store.create_user(&a.id, "owner", ROLE_OWNER).unwrap();
    let admin = store.create_user(&a.id, "admin", ROLE_ADMIN).unwrap();
    let (_, owner_tok) = store.issue_token(&owner.id, "owner").unwrap();
    let (_, admin_tok) = store.issue_token(&admin.id, "admin").unwrap();
    let b = store.create_tenant("CsvB", "pro").unwrap();
    let b_owner = store.create_user(&b.id, "owner-b", ROLE_OWNER).unwrap();
    let (_, b_tok) = store.issue_token(&b_owner.id, "b-owner").unwrap();
    let (_, month) = utc_day_month();
    let usage = Usage {
        tokens_in: 11,
        tokens_out: 7,
        cost_micros: 300,
        elapsed_ms: 12,
    };
    assert!(store.record_task_usage(&a.id, &format!("{month}-05"), "CSV-1", &usage).unwrap());
    assert!(store
        .record_task_usage(&a.id, &format!("{month}-06"), "=1+1", &usage)
        .unwrap());
    assert!(store.record_task_usage(&b.id, &format!("{month}-07"), "B-ONLY", &usage).unwrap());
    drop(store);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: Some(web_dir()),
        engine: EngineOptions {
            db_path: db,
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
    .expect("spawn csv cloud");
    let port = running.port;

    let path = format!("/api/admin/billing/export?period={month}");
    let (status, headers, body) = http_raw(port, "GET", &path, Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert!(body.starts_with('\u{feff}'), "CSV 必须带 UTF-8 BOM");
    assert!(body.contains("day,task_code,tokens_in,tokens_out,cost_micros,recorded_ms"));
    assert!(body.contains("CSV-1"));
    assert!(body.contains("'=1+1"), "公式注入应前置单引号: {body}");
    assert!(!body.contains("B-ONLY"));
    assert!(headers
        .iter()
        .any(|(k, v)| k == "content-disposition" && v.contains("attachment") && v.contains(&month)));

    // owner 可跨租户导出；普通 admin 仅本租户
    let (status, _, cross) = http_raw(
        port,
        "GET",
        &format!("{path}&tenant_id={}", b.id),
        Some(&owner_tok),
        None,
    );
    assert_eq!(status, 200);
    assert!(cross.contains("B-ONLY"));
    assert_eq!(
        http(
            port,
            "GET",
            &format!("{path}&tenant_id={}", b.id),
            Some(&admin_tok),
            None,
        )
        .0,
        403
    );
    assert_eq!(http(port, "GET", "/api/admin/billing/export?period=2026-13", Some(&owner_tok), None).0, 400);
    let _ = b_tok;
    running.shutdown();
}

#[test]
fn tenant_rate_limit_and_admin_health_diagnostics() {
    let model = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("md-ratelimit");
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let a = store.create_tenant("RateA", "pro").unwrap();
    let owner = store.create_user(&a.id, "owner", ROLE_OWNER).unwrap();
    let (_, a_tok) = store.issue_token(&owner.id, "owner").unwrap();
    let b = store.create_tenant("RateB", "pro").unwrap();
    let b_owner = store.create_user(&b.id, "owner-rate-b", ROLE_OWNER).unwrap();
    let (_, b_tok) = store.issue_token(&b_owner.id, "owner").unwrap();
    let schema_version = store.user_version().unwrap();
    drop(store);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: EngineOptions {
            db_path: db,
            config_path: Some(config),
            workspace_root: ws.root.clone(),
            approval_timeout: Duration::from_secs(10),
        },
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min: 3,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn rate-limited cloud");
    let port = running.port;

    let (status, health) = http(port, "GET", "/healthz", None, None);
    assert_eq!(status, 200);
    assert_eq!(health["schema_version"], schema_version);

    for _ in 0..3 {
        assert_eq!(http(port, "GET", "/api/usage", Some(&a_tok), None).0, 200);
    }
    let (status, headers, body) = http_raw(port, "GET", "/api/usage", Some(&a_tok), None);
    assert_eq!(status, 429, "body={body}");
    assert!(headers.iter().any(|(k, v)| k == "retry-after" && v.parse::<u64>().is_ok()));
    assert!(body.contains("tenant rate limit exceeded"));

    // 诊断端点在限流时仍可用，且报告计数与版本
    let (status, diag) = http(port, "GET", "/api/admin/health", Some(&a_tok), None);
    assert_eq!(status, 200, "body={diag}");
    assert_eq!(diag["schema_version"], schema_version);
    assert_eq!(diag["rate_limit_per_min"], 3);
    assert_eq!(diag["requests_limited"], 1);
    assert_eq!(diag["tenants_total"], 2);
    assert_eq!(diag["subscriptions"]["tenants_total"], 2);

    // 租户 B 拥有独立令牌桶，不受 A 限流影响
    assert_eq!(http(port, "GET", "/api/usage", Some(&b_tok), None).0, 200);

    running.shutdown();
}
