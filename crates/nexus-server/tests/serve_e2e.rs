//! 本地 Web / 云端服务壳集成测试（M2-B）：真实 HTTP 请求打到 `serve::spawn`，
//! 覆盖 REST 生命周期、EVENT/v1 SSE、SPA 静态托管、Bearer 鉴权与审批答复。
//!
//! 模型端点由 `common::MockServer` 提供，数据库/静态资源均落临时目录。

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use common::{MockResponse, MockServer, TempWorkspace, card_json, chat_body, scripted, write_config};
use nexus_protocol::{ApprovalPolicy, TaskBundle, bundle_fingerprint};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, RunningServer, spawn};
use nexus_store::Store;
use serde_json::{Value, json};

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, String) {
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
    split_response(&String::from_utf8_lossy(&raw))
}

fn split_response(raw: &str) -> (u16, String) {
    let (head, content) = raw.split_once("\r\n\r\n").expect("http head/body split");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("http status code");
    (status, content.to_owned())
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("invalid json: {e}\nbody={body}"))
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

fn engine_options(ws: &TempWorkspace, config: &Path) -> EngineOptions {
    EngineOptions {
        db_path: ws.root.join("Data").join("nexus.db"),
        config_path: Some(config.to_path_buf()),
        workspace_root: ws.root.clone(),
        approval_timeout: Duration::from_secs(10),
    }
}

fn write_spa(ws: &TempWorkspace) {
    let web = ws.root.join("web");
    std::fs::create_dir_all(web.join("assets")).expect("create web assets");
    std::fs::write(web.join("index.html"), "<html><body>NEXUS-SPA</body></html>")
        .expect("write index");
    std::fs::write(web.join("assets").join("app.js"), "console.log('nexus');")
        .expect("write app.js");
}

#[test]
fn serve_rest_lifecycle_bundle_and_spa() {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("WEB OK", 5, 3),
    )]));
    let ws = TempWorkspace::new("serve-rest");
    let config = write_config(&ws.root, &model.url);
    write_spa(&ws);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: Some(ws.root.join("web")),
        engine: engine_options(&ws, &config),
        service: "local-web",
        multi_tenant: false,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn serve");
    let port = running.port;

    // 健康检查与静态 SPA
    let (status, body) = http(port, "GET", "/healthz", None, None);
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["service"], "local-web");
    assert_eq!(json_body(&body)["kernel_alive"], true);

    let (status, body) = http(port, "GET", "/", None, None);
    assert_eq!(status, 200);
    assert!(body.contains("NEXUS-SPA"));
    let (status, body) = http(port, "GET", "/tasks/T-WEB", None, None);
    assert_eq!(status, 200, "SPA route should fall back to index.html");
    assert!(body.contains("NEXUS-SPA"));
    let (status, body) = http(port, "GET", "/assets/app.js", None, None);
    assert_eq!(status, 200);
    assert!(body.contains("nexus"));
    let (status, body) = http(port, "GET", "/../secret.txt", None, None);
    assert_eq!(status, 200);
    assert!(body.contains("NEXUS-SPA"), "path traversal must not leak files: {body}");

    // 提交任务（Never 策略，自动放行计划审批）
    let card = card_json("T-WEB", ApprovalPolicy::Never);
    let (status, body) = http(
        port,
        "POST",
        "/api/tasks",
        None,
        Some(&card.to_string()),
    );
    assert_eq!(status, 202, "{body}");
    assert_eq!(json_body(&body)["code"], "T-WEB");

    let mut status_value = Value::Null;
    wait_until(Duration::from_secs(15), || {
        let (s, b) = http(port, "GET", "/api/tasks/T-WEB", None, None);
        assert_eq!(s, 200, "{b}");
        status_value = json_body(&b);
        status_value["status"] == "done"
    });
    assert!(
        status_value["subtasks"][0]["result"]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("WEB OK")),
        "unexpected subtask result: {status_value}"
    );
    assert_eq!(model.request_count(), 1);

    let (status, body) = http(port, "GET", "/api/tasks", None, None);
    assert_eq!(status, 200);
    assert!(json_body(&body)["tasks"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|t| t["code"] == "T-WEB")));

    // Router 的模型调用审计按全局账本记录（task_code=None），按 scope=global 汇总
    let (status, body) = http(port, "GET", "/api/usage", None, None);
    assert_eq!(status, 200);
    let usage = json_body(&body);
    assert_eq!(usage["scope"], "global");
    assert_eq!(usage["calls"], 1);
    assert_eq!(usage["tokens_in"], 5);
    assert_eq!(usage["tokens_out"], 3);

    let (status, body) = http(port, "GET", "/api/audit/T-WEB", None, None);
    assert_eq!(status, 200);
    let audit_value = json_body(&body);
    let entries = audit_value["entries"].as_array().expect("audit entries");
    assert!(!entries.is_empty());
    let last_seq = entries.last().expect("last entry")["seq"].as_i64().unwrap();
    let (status, body) = http(
        port,
        "GET",
        &format!("/api/audit/T-WEB?after_seq={last_seq}"),
        None,
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["count"], 0);

    let (status, body) = http(port, "GET", "/api/subtasks/T-WEB", None, None);
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["subtasks"][0]["status"], "done");

    let (status, body) = http(port, "GET", "/api/bundles?code=T-WEB", None, None);
    assert_eq!(status, 200);
    assert!(!validate_bundle_shape(&body).is_empty());

    // 坏任务卡与未知端点
    let (status, _) = http(port, "POST", "/api/tasks", None, Some("{bad"));
    assert_eq!(status, 400);
    let (status, _) = http(port, "GET", "/api/unknown", None, None);
    assert_eq!(status, 404);

    running.shutdown();
}

fn validate_bundle_shape(body: &str) -> String {
    let value: Value = serde_json::from_str(body).expect("bundle value");
    let bundle: TaskBundle = serde_json::from_value(value).expect("bundle decode");
    nexus_protocol::validate_bundle(&bundle).expect("bundle valid");
    bundle_fingerprint(&bundle)
}

#[test]
fn serve_sse_emits_event_v1_frames_and_enforces_bearer() {
    let ws = TempWorkspace::new("serve-sse");
    let config = write_config(&ws.root, "http://127.0.0.1:1");
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().expect("db parent")).expect("create db dir");
    let store = Store::open(&db).expect("open store");
    store
        .append_audit("task_created", Some("T-SSE"), None, Some("test"), &json!({"ok": true}))
        .expect("seed audit");
    drop(store);

    let token = "s3cr3t".to_owned();
    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: Some(token.clone()),
        web_dir: None,
        engine: engine_options(&ws, &config),
        service: "cloud",
        multi_tenant: false,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn serve");
    let port = running.port;

    let (status, _) = http(port, "GET", "/healthz", None, None);
    assert_eq!(status, 200, "healthz is token-free");
    let (status, _) = http(port, "OPTIONS", "/api/tasks", None, None);
    assert_eq!(status, 204);
    let (status, _) = http(port, "GET", "/api/tasks", None, None);
    assert_eq!(status, 401, "missing token must be rejected");
    let (status, _) = http(port, "GET", "/api/tasks", Some("wrong"), None);
    assert_eq!(status, 401);
    let (status, body) = http(port, "GET", "/api/tasks", Some(&token), None);
    assert_eq!(status, 200, "{body}");

    // 读一条 SSE 帧，验证 EVENT/v1 结构
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect sse");
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .expect("read timeout");
    let req = format!(
        "GET /api/events/T-SSE?after_seq=0 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write sse request");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).expect("read sse line") == 0 {
            panic!("sse stream ended before data frame");
        }
        if line.starts_with("data: ") {
            let event: Value = serde_json::from_str(line.trim_start_matches("data: ").trim())
                .expect("sse event json");
            assert_eq!(event["protocol_version"], "v1");
            assert_eq!(event["task_code"], "T-SSE");
            assert_eq!(event["kind"], "task_created");
            assert_eq!(event["payload"]["ok"], true);
            break;
        }
    }
    running.shutdown();
}

#[test]
fn serve_approval_resolve_via_http() {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("APPROVED BY WEB", 9, 4),
    )]));
    let ws = TempWorkspace::new("serve-approval");
    let config = write_config(&ws.root, &model.url);

    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: engine_options(&ws, &config),
        service: "local-web",
        multi_tenant: false,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn serve");
    let port = running.port;

    let card = card_json("T-APPROVE", ApprovalPolicy::Always);
    let (status, body) = http(port, "POST", "/api/tasks", None, Some(&card.to_string()));
    assert_eq!(status, 202, "{body}");

    let mut approvals = Value::Null;
    wait_until(Duration::from_secs(10), || {
        let (s, b) = http(port, "GET", "/api/approvals/pending", None, None);
        assert_eq!(s, 200, "{b}");
        approvals = json_body(&b);
        approvals["approvals"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["task_code"] == "T-APPROVE"))
    });
    let code = approvals["approvals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["task_code"] == "T-APPROVE")
        .unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, body) = http(
        port,
        "POST",
        "/api/approvals/respond",
        None,
        Some(&json!({"code": code, "approved": true}).to_string()),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(json_body(&body)["approved"], true);

    // 重复答复应 404
    let (status, _) = http(
        port,
        "POST",
        "/api/approvals/respond",
        None,
        Some(&json!({"code": code, "approved": false}).to_string()),
    );
    assert_eq!(status, 404);

    let mut status_value = Value::Null;
    wait_until(Duration::from_secs(15), || {
        let (s, b) = http(port, "GET", "/api/tasks/T-APPROVE", None, None);
        assert_eq!(s, 200, "{b}");
        status_value = json_body(&b);
        status_value["status"] == "done"
    });
    assert!(
        status_value["subtasks"][0]["result"]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("APPROVED BY WEB")),
        "unexpected subtask result: {status_value}"
    );
    running.shutdown();
}

#[test]
fn serve_non_loopback_generates_token() {
    let ws = TempWorkspace::new("serve-lan");
    let config = write_config(&ws.root, "http://127.0.0.1:1");
    let running: RunningServer = spawn(ServeOptions {
        host: "0.0.0.0".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: engine_options(&ws, &config),
        service: "cloud",
        multi_tenant: false,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn lan serve");
    let tok = running.token.clone().expect("LAN bind must generate token");
    assert!(!tok.is_empty());
    let (status, _) = http(running.port, "GET", "/api/tasks", None, None);
    assert_eq!(status, 401);
    let (status, _) = http(running.port, "GET", "/api/tasks", Some(&tok), None);
    assert_eq!(status, 200);
    running.shutdown();
}

#[test]
fn serve_cli_entry_exposes_healthz() {
    let ws = TempWorkspace::new("serve-cli");
    let config = write_config(&ws.root, "http://127.0.0.1:1");
    let db = ws.root.join("cli.db");
    let mut child = common::kernel()
        .args([
            "--serve",
            "--port",
            "0",
            "--db",
            &db.to_string_lossy(),
            "--config",
            &config.to_string_lossy(),
            "--workspace",
            &ws.root.to_string_lossy(),
        ])
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn --serve");
    let mut line = String::new();
    {
        let mut stderr = BufReader::new(child.stderr.take().expect("stderr"));
        stderr.read_line(&mut line).expect("read listening line");
    }
    let port: u16 = line
        .split("http://127.0.0.1:")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("cannot parse listening port from: {line}"));
    let (status, body) = http(port, "GET", "/healthz", None, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(json_body(&body)["service"], "local-web");
    let _ = child.kill();
    let _ = child.wait();
}
