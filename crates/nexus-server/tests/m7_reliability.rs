//! M7 端到端测试：维护静默窗口、失败 Webhook 重试队列、合规 CSV 导出与 doctor 巡检扩展。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use common::{MockResponse, MockServer, TempWorkspace, scripted, write_config};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{
    ALERT_RATE_LIMITED, AlertSilenceInput, DEFAULT_MAX_DELIVERY_ATTEMPTS, ROLE_ADMIN, ROLE_MEMBER,
    ROLE_OWNER, Store,
};
use serde_json::{Value, json};

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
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

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
    let (status, _, content) = http_raw(port, method, path, token, body);
    let value = serde_json::from_str(&content).unwrap_or_else(|_| json!({"raw": content}));
    (status, value)
}

fn setup_server(tag: &str, alert_webhook: String) -> (TempWorkspace, std::path::PathBuf, u16) {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        common::chat_body("DONE", 1, 1),
    )]));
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

fn spawn_on_db(ws: &TempWorkspace, db: &std::path::Path, alert_webhook: String) -> u16 {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        common::chat_body("DONE", 1, 1),
    )]));
    let config = write_config(&ws.root, &model.url);
    spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: EngineOptions {
            db_path: db.to_path_buf(),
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
    .expect("spawn cloud")
    .port
}

fn create_identities(db: &std::path::Path) -> (String, String, String) {
    let store = Store::open(db).unwrap();
    let tenant = store.create_tenant("ReliabilityCo", "pro").unwrap();
    let owner = store.create_user(&tenant.id, "r-owner", ROLE_OWNER).unwrap();
    let admin = store.create_user(&tenant.id, "r-admin", ROLE_ADMIN).unwrap();
    let member = store.create_user(&tenant.id, "r-member", ROLE_MEMBER).unwrap();
    let (_, owner_tok) = store.issue_token(&owner.id, "owner").unwrap();
    let (_, admin_tok) = store.issue_token(&admin.id, "admin").unwrap();
    let (_, member_tok) = store.issue_token(&member.id, "member").unwrap();
    (owner_tok, admin_tok, member_tok)
}

fn isolate_rules(db: &std::path::Path, rule: nexus_store::AlertRuleInput) {
    let store = Store::open(db).unwrap();
    for id in [
        "default-rate-limit",
        "default-server-errors",
        "default-expired-tokens",
    ] {
        store.delete_alert_rule(id).unwrap();
    }
    store.save_alert_rule(rule).unwrap();
}

#[test]
fn m7_silence_windows_owner_rbac_metrics_and_audit() {
    let (_ws, db, port) = setup_server("m7-silence", String::new());
    let (owner_tok, admin_tok, member_tok) = create_identities(&db);
    isolate_rules(
        &db,
        nexus_store::AlertRuleInput {
            id: "m7-rate".into(),
            name: "M7 限流告警".into(),
            metric: ALERT_RATE_LIMITED.into(),
            threshold: 0.0,
            cooldown_sec: 3600,
            enabled: true,
            webhook_url: "".into(),
        },
    );

    let now = now_ms();
    // owner 独占：静默、投递队列、重试、告警事件导出均拒绝 admin/member。
    for tok in [&admin_tok, &member_tok] {
        assert_eq!(http(port, "GET", "/api/admin/alerts/silences", Some(tok), None).0, 403);
        assert_eq!(http(port, "GET", "/api/admin/alerts/deliveries", Some(tok), None).0, 403);
        assert_eq!(http(port, "POST", "/api/admin/alerts/retry", Some(tok), None).0, 403);
        assert_eq!(http(port, "GET", "/api/admin/alerts/events/export", Some(tok), None).0, 403);
    }

    // 非法静默窗口输入校验。
    for bad in [
        json!({"id": "bad id!", "name": "x", "starts_ms": now - 1000, "ends_ms": now + 1000}),
        json!({"id": "s1", "name": "", "starts_ms": now - 1000, "ends_ms": now + 1000}),
        json!({"id": "s1", "name": "x", "starts_ms": now + 2000, "ends_ms": now + 1000}),
    ] {
        let (status, _) = http(
            port,
            "POST",
            "/api/admin/alerts/silences",
            Some(&owner_tok),
            Some(&bad.to_string()),
        );
        assert_eq!(status, 400, "expected 400 for {bad}");
    }

    // 全平台静默窗口命中：不写事件，evaluate 返回 silenced。
    let baseline_events = http(port, "GET", "/api/admin/alerts/events", Some(&owner_tok), None).1["count"]
        .as_i64()
        .unwrap();
    let all = json!({
        "id": "maintenance-all",
        "name": "全平台维护",
        "rule_id": "",
        "starts_ms": now - 1000,
        "ends_ms": now + 600_000,
        "reason": "升级窗口",
        "enabled": true
    });
    let (status, body) = http(
        port,
        "POST",
        "/api/admin/alerts/silences",
        Some(&owner_tok),
        Some(&all.to_string()),
    );
    assert_eq!(status, 200, "body={body}");
    let (status, body) = http(port, "POST", "/api/admin/alerts/evaluate", Some(&owner_tok), None);
    assert_eq!(status, 200, "body={body}");
    assert_eq!(body["silenced"], 1, "body={body}");
    assert_eq!(body["triggered"], 0, "body={body}");
    assert_eq!(
        http(port, "GET", "/api/admin/alerts/events", Some(&owner_tok), None).1["count"],
        baseline_events
    );

    // 指标与健康诊断含静默/投递队列字段。
    let (status, _, metrics) = http_raw(port, "GET", "/metrics", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert!(metrics.contains("nexus_server_alert_silences_total 1"), "{metrics}");
    assert!(metrics.contains("nexus_server_alert_deliveries_pending 0"), "{metrics}");
    assert!(metrics.contains("nexus_server_alert_deliveries_exhausted 0"), "{metrics}");
    let (status, health) = http(port, "GET", "/api/admin/health", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(health["alert_silences"], 1);
    assert_eq!(health["alert_deliveries_pending"], 0);

    // 删除全平台静默后，创建其他规则专属静默：不影响 m7-rate。
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/alerts/silences/delete",
            Some(&owner_tok),
            Some(&json!({"id": "maintenance-all"}).to_string()),
        )
        .0,
        200
    );
    // 新增第二条零阈值规则，规则专属静默只压制 m7-other，不影响 m7-rate。
    {
        let store = Store::open(&db).unwrap();
        store
            .save_alert_rule(nexus_store::AlertRuleInput {
                id: "m7-other".into(),
                name: "M7 其他规则".into(),
                metric: ALERT_RATE_LIMITED.into(),
                threshold: 0.0,
                cooldown_sec: 3600,
                enabled: true,
                webhook_url: "".into(),
            })
            .unwrap();
    }
    let other = json!({
        "id": "other-rule",
        "name": "其他规则静默",
        "rule_id": "m7-other",
        "starts_ms": now - 1000,
        "ends_ms": now + 600_000
    });
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/alerts/silences",
            Some(&owner_tok),
            Some(&other.to_string()),
        )
        .0,
        200
    );
    // 清理冷却账本后显式评估：m7-other 被静默，m7-rate 仍写事件。
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("DELETE FROM alert_events", []).unwrap();
    }
    let (status, body) = http(port, "POST", "/api/admin/alerts/evaluate", Some(&owner_tok), None);
    assert_eq!(status, 200, "body={body}");
    assert!(body["silenced"].as_i64().unwrap() >= 1, "body={body}");
    let event_rules: Vec<&str> = body["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["rule_id"].as_str())
        .collect();
    assert!(event_rules.contains(&"m7-rate"), "events={event_rules:?}");
    assert!(!event_rules.contains(&"m7-other"), "events={event_rules:?}");

    // 本规则专属静默优先，命中后不再产生事件。
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("DELETE FROM alert_events", []).unwrap();
    }
    let specific = json!({
        "id": "m7-rate-silence",
        "name": "规则维护",
        "rule_id": "m7-rate",
        "starts_ms": now - 1000,
        "ends_ms": now + 600_000
    });
    assert_eq!(
        http(
            port,
            "POST",
            "/api/admin/alerts/silences",
            Some(&owner_tok),
            Some(&specific.to_string()),
        )
        .0,
        200
    );
    let events_before = http(port, "GET", "/api/admin/alerts/events", Some(&owner_tok), None).1["count"]
        .as_i64()
        .unwrap();
    let (status, body) = http(port, "POST", "/api/admin/alerts/evaluate", Some(&owner_tok), None);
    assert_eq!(status, 200, "body={body}");
    assert!(body["silenced"].as_i64().unwrap() >= 2, "body={body}");
    assert_eq!(body["triggered"], 0, "body={body}");
    assert_eq!(
        http(port, "GET", "/api/admin/alerts/events", Some(&owner_tok), None).1["count"],
        events_before
    );
    let (status, silences) = http(port, "GET", "/api/admin/alerts/silences", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(silences["count"], 2);

    let (status, audit) = http(port, "GET", "/api/admin/audit", Some(&owner_tok), None);
    assert_eq!(status, 200);
    let actions: Vec<&str> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str())
        .collect();
    assert!(actions.contains(&"alert_silence.save"), "actions={actions:?}");
    assert!(actions.contains(&"alert_silence.delete"), "actions={actions:?}");
}

#[test]
fn m7_failed_webhook_retry_queue_explicit_and_startup_recovery() {
    // 第一次投递 500，之后 200。
    let hook = MockServer::start(scripted(vec![
        MockResponse::json(500, "{\"error\":\"down\"}"),
        MockResponse::json(200, "{\"ok\":true}"),
    ]));
    let (_ws, db, port) = setup_server("m7-retry", format!("{}/hook", hook.url));
    let (owner_tok, _, _) = create_identities(&db);
    isolate_rules(
        &db,
        nexus_store::AlertRuleInput {
            id: "m7-always".into(),
            name: "零阈值测试".into(),
            metric: ALERT_RATE_LIMITED.into(),
            threshold: 0.0,
            cooldown_sec: 3600,
            enabled: true,
            webhook_url: "".into(),
        },
    );

    // 首个请求入口触发评估：Webhook 500 后写入失败投递队列。
    let (status, _) = http(port, "GET", "/api/admin/health", Some(&owner_tok), None);
    assert_eq!(status, 200);
    let (status, queue) = http(port, "GET", "/api/admin/alerts/deliveries", Some(&owner_tok), None);
    assert_eq!(status, 200, "queue={queue}");
    assert_eq!(queue["stats"]["pending"], 1, "queue={queue}");
    assert_eq!(queue["stats"]["exhausted"], 0);
    assert_eq!(queue["deliveries"][0]["attempts"], 0);
    assert_eq!(queue["deliveries"][0]["last_status"], 0);
    let seq = queue["deliveries"][0]["seq"].as_i64().unwrap();
    let (status, _, metrics) = http_raw(port, "GET", "/metrics", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert!(metrics.contains("nexus_server_alert_deliveries_pending 1"), "{metrics}");

    // owner 显式重试并重置退避：补投成功、队列清空、事件状态回填 200。
    let (status, body) = http(
        port,
        "POST",
        "/api/admin/alerts/retry",
        Some(&owner_tok),
        Some(&json!({"seq": seq}).to_string()),
    );
    assert_eq!(status, 200, "body={body}");
    assert_eq!(body["reset"], 1);
    assert_eq!(body["processed"], 1);
    assert_eq!(hook.request_count(), 2);
    let (status, queue) = http(port, "GET", "/api/admin/alerts/deliveries", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(queue["count"], 0);
    let (status, events) = http(port, "GET", "/api/admin/alerts/events", Some(&owner_tok), None);
    assert_eq!(status, 200);
    assert_eq!(events["events"][0]["webhook_status"], 200);

    // 独立数据库模拟重启后遗留的到期失败投递，启动即自动补投。
    let startup_hook = MockServer::start(scripted(vec![MockResponse::json(200, "{\"ok\":true}")]));
    let ws2 = TempWorkspace::new("m7-retry-startup");
    let db2 = ws2.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db2.parent().unwrap()).unwrap();
    {
        let store = Store::open(&db2).unwrap();
        let tenant = store.create_tenant("StartupCo", "pro").unwrap();
        let user = store.create_user(&tenant.id, "s-owner", ROLE_OWNER).unwrap();
        store.issue_token(&user.id, "owner").unwrap();
        store
            .enqueue_alert_delivery(
                7,
                &format!("{}/startup", startup_hook.url),
                &json!({"type": "nexus.alert", "event_seq": 7}),
                -1_000,
                DEFAULT_MAX_DELIVERY_ATTEMPTS,
            )
            .unwrap();
    }
    let startup_port = spawn_on_db(&ws2, &db2, String::new());
    let (startup_tok, _, _) = create_identities(&db2);
    let (status, queue) = http(
        startup_port,
        "GET",
        "/api/admin/alerts/deliveries",
        Some(&startup_tok),
        None,
    );
    assert_eq!(status, 200, "queue={queue}");
    assert_eq!(queue["count"], 0, "startup should drain due delivery");
    assert_eq!(startup_hook.request_count(), 1);
    assert_eq!(startup_hook.requests()[0].path, "/startup");
}

#[test]
fn m7_compliance_csv_export_bom_scope_and_formula_escaping() {
    let (_ws, db, port) = setup_server("m7-csv", String::new());
    let (owner_tok, admin_tok, member_tok) = create_identities(&db);
    let store = Store::open(&db).unwrap();
    let self_tenant = store
        .list_tenants()
        .unwrap()
        .into_iter()
        .find(|t| t.name == "ReliabilityCo")
        .unwrap()
        .id;
    let other_tenant = store.create_tenant("OtherCo", "free").unwrap();
    let other_admin = store.create_user(&other_tenant.id, "other-admin", ROLE_ADMIN).unwrap();
    let (_, other_tok) = store.issue_token(&other_admin.id, "other").unwrap();
    drop(store);

    // 注入两行含公式与逗号/引号的审计记录，验证 CSV 转义与租户隔离。
    let now = now_ms();
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO admin_audit(seq, ts_ms, actor_user_id, actor_username, actor_role, tenant_id, action, target_type, target_id, detail_json) VALUES (9001, ?1, 'u1', '=SUM(1,1)', 'admin', ?2, 'csv.probe', 'probe', '=cmd|\"x\"', '{\"note\":\"=HYPERLINK(\\\"http://evil\\\")\"}')",
        rusqlite::params![now, other_tenant.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO admin_audit(seq, ts_ms, actor_user_id, actor_username, actor_role, tenant_id, action, target_type, target_id, detail_json) VALUES (9002, ?1, 'u2', 'plain', 'admin', ?2, 'csv.probe', 'probe', 'ok', '{}')",
        rusqlite::params![now, self_tenant],
    )
    .unwrap();
    drop(conn);

    // owner 全平台导出：BOM、Content-Disposition、公式前置单引号与 RFC4180 引号。
    let (status, headers, body) = http_raw(port, "GET", "/api/admin/audit/export", Some(&owner_tok), None);
    assert_eq!(status, 200, "body={body}");
    assert!(headers.contains("Content-Disposition: attachment; filename=\"admin-audit-all-"), "{headers}");
    assert!(body.starts_with('\u{feff}'), "missing UTF-8 BOM");
    assert!(body.starts_with("\u{feff}seq,ts_ms,actor_user_id"), "{body}");
    assert!(body.contains("'=SUM(1,1)"), "formula not escaped: {body}");
    assert!(body.contains("\"'=cmd|\"\"x\"\"\""), "quotes not escaped: {body}");
    assert!(body.contains("\"\"note\"\""), "detail quotes not escaped: {body}");
    assert!(body.contains(&other_tenant.id) && body.contains(&self_tenant), "{body}");

    // 普通 admin 仅本租户；跨租户 403；member 403。
    let (status, _, body) = http_raw(port, "GET", "/api/admin/audit/export", Some(&admin_tok), None);
    assert_eq!(status, 200);
    assert!(body.contains(&self_tenant) && !body.contains(&other_tenant.id), "{body}");
    assert_eq!(
        http(
            port,
            "GET",
            &format!("/api/admin/audit/export?tenant_id={}", other_tenant.id),
            Some(&admin_tok),
            None,
        )
        .0,
        403
    );
    assert_eq!(http(port, "GET", "/api/admin/audit/export", Some(&member_tok), None).0, 403);
    let (status, _, body) = http_raw(
        port,
        "GET",
        "/api/admin/audit/export?action=csv.probe",
        Some(&other_tok),
        None,
    );
    assert_eq!(status, 200);
    assert!(body.contains(&other_tenant.id) && !body.contains(&self_tenant), "{body}");

    // 告警事件 CSV 导出仅 owner 可用。
    assert_eq!(http(port, "GET", "/api/admin/alerts/events/export", Some(&admin_tok), None).0, 403);
    let (status, headers, body) = http_raw(
        port,
        "GET",
        "/api/admin/alerts/events/export",
        Some(&owner_tok),
        None,
    );
    assert_eq!(status, 200, "body={body}");
    assert!(headers.contains("Content-Disposition: attachment; filename=\"alert-events-"), "{headers}");
    assert!(body.starts_with("\u{feff}seq,ts_ms,rule_id"), "{body}");

    // 导出动作写审计。
    let (status, audit) = http(
        port,
        "GET",
        "/api/admin/audit?action=audit.export",
        Some(&owner_tok),
        None,
    );
    assert_eq!(status, 200);
    assert!(audit["count"].as_i64().unwrap() >= 1, "audit={audit}");
    assert_eq!(
        http(port, "GET", "/api/admin/audit?action=alerts.events.export", Some(&owner_tok), None)
            .1["count"],
        1
    );
}

#[test]
fn m7_doctor_silences_and_delivery_queue_checks() {
    let ws = TempWorkspace::new("m7-doctor");
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let now = now_ms();
    {
        let store = Store::open(&db).unwrap();
        store.seed_default_alert_rules().unwrap();
        store
            .save_alert_silence(AlertSilenceInput {
                id: "doc-silence".into(),
                name: "维护窗口".into(),
                rule_id: "".into(),
                starts_ms: now - 1000,
                ends_ms: now + 600_000,
                reason: "doctor test".into(),
                enabled: true,
            })
            .unwrap();
        store
            .enqueue_alert_delivery(
                1,
                "http://127.0.0.1:9/hook",
                &json!({"type": "nexus.alert"}),
                now + 60_000,
                DEFAULT_MAX_DELIVERY_ATTEMPTS,
            )
            .unwrap();
        store
            .record_alert_delivery_attempt(1, 500, now + 60_000, "HTTP 500")
            .unwrap();
    }
    // 制造一条已耗尽重试的队列行，应触发 doctor warn。
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO alert_deliveries(event_seq, url, payload_json, attempts, max_attempts, next_try_ms, last_status, last_error, created_ms, updated_ms) VALUES (2, 'http://127.0.0.1:9/hook', '{}', 5, 5, ?1, 500, 'HTTP 500', ?1, ?1)",
            rusqlite::params![now],
        )
        .unwrap();
    }
    let output = common::kernel()
        .args([
            "doctor",
            "--db",
            db.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run doctor");
    assert_eq!(output.status.code(), Some(1), "stdout={}", String::from_utf8_lossy(&output.stdout));
    let report: Value = serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let checks = report["checks"].as_array().unwrap();
    let silence = checks.iter().find(|c| c["name"] == "alert_silences").unwrap();
    assert_eq!(silence["status"], "info");
    assert_eq!(silence["message"], "1 configured, 1 active now");
    let deliveries = checks.iter().find(|c| c["name"] == "alert_deliveries").unwrap();
    assert_eq!(deliveries["status"], "warn");
    assert_eq!(deliveries["message"], "1 pending retry, 1 exhausted");
}
