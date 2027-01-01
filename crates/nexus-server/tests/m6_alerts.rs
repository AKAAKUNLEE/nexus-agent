//! M6 端到端测试：告警规则/事件账本、owner 独占管理面、冷却去重、
//! Webhook mock 投递、指标与健康诊断扩展，以及 `doctor` CLI 巡检报告。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use common::{MockResponse, MockServer, TempWorkspace, scripted, write_config};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{ALERT_RATE_LIMITED, ROLE_ADMIN, ROLE_MEMBER, ROLE_OWNER, Store};
use serde_json::{Value, json};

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
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(t) = token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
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
    (status, content.to_owned())
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
    let (status, content) = http_raw(port, method, path, token, body);
    let value = serde_json::from_str(&content).unwrap_or_else(|_| json!({"raw": content}));
    (status, value)
}

fn setup_server(
    tag: &str,
    alert_webhook: String,
) -> (TempWorkspace, std::path::PathBuf, u16) {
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
        token_ttl_days: 0,
        alert_webhook,
    })
    .expect("spawn cloud");
    (ws, db, running.port)
}

fn create_identities(db: &std::path::Path) -> (String, String) {
    let store = Store::open(db).unwrap();
    let tenant = store.create_tenant("AlertCo", "pro").unwrap();
    let owner = store.create_user(&tenant.id, "alert-owner", ROLE_OWNER).unwrap();
    let member = store.create_user(&tenant.id, "alert-member", ROLE_MEMBER).unwrap();
    let admin = store.create_user(&tenant.id, "alert-admin", ROLE_ADMIN).unwrap();
    let (_, owner_tok) = store.issue_token(&owner.id, "owner").unwrap();
    let (_, member_tok) = store.issue_token(&member.id, "member").unwrap();
    let (_, admin_tok) = store.issue_token(&admin.id, "admin").unwrap();
    (owner_tok, format!("{member_tok}|{admin_tok}"))
}

#[test]
fn alert_rules_owner_rbac_validation_metrics_and_audit() {
    let (_ws, db, port) = setup_server("m6-rbac", String::new());
    let (owner_tok, others) = create_identities(&db);
    let other_toks: Vec<&str> = others.split('|').collect();

    // 默认规则已播种；owner 可读，member/admin 均 403。
    let (status, body) = http(port, "GET", "/api/admin/alerts/rules", Some(&owner_tok), None);
    assert_eq!(status, 200, "body={body}");
    assert_eq!(body["count"], 3);
    for tok in &other_toks {
        assert_eq!(http(port, "GET", "/api/admin/alerts/rules", Some(tok), None).0, 403);
        assert_eq!(http(port, "POST", "/api/admin/alerts/evaluate", Some(tok), None).0, 403);
        assert_eq!(http(port, "GET", "/api/admin/alerts/events", Some(tok), None).0, 403);
    }

    // 非法输入校验：id / metric / webhook_url / threshold。
    let invalid = [
        json!({"id": "bad id!", "name": "x", "metric": ALERT_RATE_LIMITED, "threshold": 1.0}),
        json!({"id": "ok-id", "name": "x", "metric": "unknown_metric", "threshold": 1.0}),
        json!({"id": "ok-id", "name": "x", "metric": ALERT_RATE_LIMITED, "threshold": -1.0}),
        json!({"id": "ok-id", "name": "x", "metric": ALERT_RATE_LIMITED, "threshold": 1.0, "webhook_url": "https://example.com/hook"}),
        json!({"id": "ok-id", "name": "x", "metric": ALERT_RATE_LIMITED, "threshold": 1.0, "webhook_url": "http://u:p@127.0.0.1/hook"}),
    ];
    for payload in &invalid {
        let (status, _) = http(
            port,
            "POST",
            "/api/admin/alerts/rules",
            Some(&owner_tok),
            Some(&payload.to_string()),
        );
        assert_eq!(status, 400, "expected 400 for {payload}");
    }

    let rule = json!({
        "id": "custom-rate",
        "name": "自定义限流告警",
        "metric": ALERT_RATE_LIMITED,
        "threshold": 2.0,
        "cooldown_sec": 120,
        "enabled": true,
        "webhook_url": ""
    });
    let (status, body) = http(
        port,
        "POST",
        "/api/admin/alerts/rules",
        Some(&owner_tok),
        Some(&rule.to_string()),
    );
    assert_eq!(status, 200, "body={body}");
    assert_eq!(body["rule"]["id"], "custom-rate");

    // 指标与健康诊断包含告警字段。
    let (status, metrics) = http_raw(port, "GET", "/metrics", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert!(metrics.contains("nexus_server_alert_rules_total 4"), "{metrics}");
    assert!(metrics.contains("nexus_server_alert_events_total"), "{metrics}");
    assert!(metrics.contains("nexus_server_alert_webhook_configured 0"), "{metrics}");

    let (status, health) = http(port, "GET", "/api/admin/health", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(health["schema_version"], 13);
    assert_eq!(health["alert_rules"], 4);
    assert_eq!(health["alert_webhook_configured"], false);

    // 删除规则 + 审计轨迹。
    let (status, _) = http(
        port,
        "POST",
        "/api/admin/alerts/rules/delete",
        Some(&owner_tok),
        Some(&json!({"id": "custom-rate"}).to_string()),
    );
    assert_eq!(status, 200);
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/alerts/rules/delete",
            Some(&owner_tok),
            Some(&json!({"id": "custom-rate"}).to_string()),
        )
        .0,
        404
    );
    let (status, audit) = http(port, "GET", "/api/admin/audit", Some(&owner_tok), None);
    assert_eq!(status, 200);
    let actions: Vec<&str> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str())
        .collect();
    assert!(actions.contains(&"alert_rule.save"), "actions={actions:?}");
    assert!(actions.contains(&"alert_rule.delete"), "actions={actions:?}");
}

#[test]
fn alert_evaluation_cooldown_and_webhook_delivery() {
    let hook = MockServer::start(scripted(vec![MockResponse::json(200, "{\"ok\":true}")]));
    let (_ws, db, port) = setup_server("m6-webhook", format!("{}/global", hook.url));
    let (owner_tok, _) = create_identities(&db);

    // 隔离默认规则，仅保留自定义规则，避免自动评估干扰事件计数。
    let store = Store::open(&db).unwrap();
    for id in [
        "default-rate-limit",
        "default-server-errors",
        "default-expired-tokens",
    ] {
        assert!(store.delete_alert_rule(id).unwrap());
    }
    store
        .save_alert_rule(nexus_store::AlertRuleInput {
            id: "always-fire".into(),
            name: "零阈值测试".into(),
            metric: ALERT_RATE_LIMITED.into(),
            threshold: 0.0,
            cooldown_sec: 3600,
            enabled: true,
            webhook_url: format!("{}/custom", hook.url),
        })
        .unwrap();
    drop(store);

    // 首个请求入口会触发一次节流评估，因此断言账本与 Webhook 结果而非 triggered 次数。
    let (status, body) = http(port, "POST", "/api/admin/alerts/evaluate", Some(&owner_tok), None);
    assert_eq!(status, 200, "body={body}");
    assert_eq!(body["events"].as_array().unwrap().len(), 1, "body={body}");
    assert_eq!(body["events"][0]["rule_id"], "always-fire");
    assert_eq!(body["events"][0]["webhook_status"], 200);
    assert_eq!(hook.request_count(), 1, "webhook should receive one alert");
    let req = hook.requests().remove(0);
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/custom");
    assert_eq!(req.header("x-nexus-event"), Some("nexus.alert"));
    let payload: Value = serde_json::from_str(&req.body).unwrap();
    assert_eq!(payload["type"], "nexus.alert");
    assert_eq!(payload["rule_id"], "always-fire");

    // 冷却期内再次评估不产生新事件也不重复投递。
    let (status, body) = http(port, "POST", "/api/admin/alerts/evaluate", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(body["triggered"], 0);
    assert_eq!(hook.request_count(), 1);
    let (status, events) = http(port, "GET", "/api/admin/alerts/events?rule_id=always-fire", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(events["count"], 1);

    // 测试 Webhook 端点（显式传 URL 与复用全局 URL 两条路径）。
    let (status, body) = http(
        port,
        "POST",
        "/api/admin/alerts/test",
        Some(&owner_tok),
        Some(&json!({"webhook_url": format!("{}/test", hook.url)}).to_string()),
    );
    assert_eq!(status, 200, "body={body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["status"], 200);
    assert_eq!(hook.request_count(), 2);
    assert_eq!(hook.requests()[1].header("x-nexus-event"), Some("nexus.alert.test"));

    let (status, _) = http(port, "POST", "/api/admin/alerts/test", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(hook.request_count(), 3);
    assert_eq!(hook.requests()[2].path, "/global");

    let (status, _) = http(
        port,
        "POST",
        "/api/admin/alerts/test",
        Some(&owner_tok),
        Some(&json!({"webhook_url": "https://127.0.0.1/hook"}).to_string()),
    );
    assert_eq!(status, 400);
}

fn run_doctor(args: &[&str]) -> (i32, Value) {
    let output = common::kernel().args(args).output().expect("run doctor");
    let status = output.status.code().unwrap_or(-1);
    let text = String::from_utf8_lossy(&output.stdout);
    let value = serde_json::from_str(text.trim()).unwrap_or_else(|_| json!({"raw": text}));
    (status, value)
}

#[test]
fn doctor_cli_json_report_and_exit_codes() {
    let ws = TempWorkspace::new("m6-doctor");
    let missing = ws.root.join("missing.db");
    let (code, report) = run_doctor(&["doctor", "--db", missing.to_str().unwrap(), "--json"]);
    assert_eq!(code, 2);
    assert_eq!(report["status"], "error");
    assert_eq!(report["ok"], false);
    assert_eq!(report["schema_version"], 13);

    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    {
        let store = Store::open(&db).unwrap();
        store.seed_default_alert_rules().unwrap();
    }
    let (code, report) = run_doctor(&["doctor", "--db", db.to_str().unwrap(), "--json"]);
    assert_eq!(code, 0, "report={report}");
    assert_eq!(report["status"], "ok");
    let names: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for expected in ["database", "integrity", "schema_version", "journal_mode", "storage", "wal_size", "expired_tokens", "subscriptions", "pending_approvals", "alerts", "alert_silences", "alert_deliveries", "agent_memory", "agent_skills", "agent_cognition", "agent_feedback", "agent_cases", "agent_plan_candidates", "config"] {
        assert!(names.contains(&expected), "missing check {expected}");
    }

    // 制造一个过期令牌 -> 巡检 warn（退出码 1）。
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO tenants(id, name, plan, created_ms, updated_ms) VALUES ('t1', 'T', 'free', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO users(id, tenant_id, username, role, created_ms) VALUES ('u1', 't1', 'u', 'owner', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO api_tokens(id, user_id, tenant_id, token_hash, created_ms, expires_ms) VALUES ('tk1', 'u1', 't1', 'hash', 1, 1)",
            [],
        )
        .unwrap();
    }
    let (code, report) = run_doctor(&["doctor", "--db", db.to_str().unwrap(), "--json"]);
    assert_eq!(code, 1, "report={report}");
    assert_eq!(report["status"], "warn");
    let expired = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "expired_tokens")
        .unwrap();
    assert_eq!(expired["status"], "warn");
}
