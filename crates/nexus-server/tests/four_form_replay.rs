//! 四形态同源回放验收（M2-C，策划案 L187）：同一 TASK-CARD/v1 在
//! CLI / MCP（桌面壳内核）/ 本地 Web `--serve` / 云端 `--cloud` 独立库上执行，
//! 用 TASK-BUNDLE/v1 语义指纹与 EVENT/v1 事件序列验证结果一致；
//! 再把任务包导入全新库回放，验证跨形态可移植性。

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{
    MockResponse, MockServer, TempWorkspace, card_json, chat_body, kernel, scripted, write_config,
};
use nexus_protocol::{ApprovalPolicy, TaskBundle, bundle_fingerprint, validate_bundle};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::Store;
use serde_json::{Value, json};

const CODE: &str = "T-REPLAY";
const TOKEN: &str = "replay-token";

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect serve");
    stream.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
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
    let text = String::from_utf8_lossy(&raw);
    let (head, content) = text.split_once("\r\n\r\n").expect("http split");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .expect("status");
    (status, content.to_owned())
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("bad json: {e}\n{body}"))
}

fn wait_done(port: u16, token: Option<&str>) -> Value {
    let mut last = Value::Null;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        let (status, body) = http(port, "GET", &format!("/api/tasks/{CODE}"), token, None);
        assert_eq!(status, 200, "{body}");
        last = json_body(&body);
        if last["status"] == "done" {
            return last;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("task did not finish in time: {last}");
}

/// 收集已完成任务的 EVENT/v1 SSE 帧（忽略 seq/ts_ms）。
fn collect_events(port: u16, token: Option<&str>) -> Vec<Value> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect sse");
    stream.set_read_timeout(Some(Duration::from_millis(700))).expect("timeout");
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET /api/events/{CODE}?after_seq=0 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write sse request");
    let mut reader = BufReader::new(stream);
    let mut out = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(data) = line.strip_prefix("data: ") {
                    let mut event: Value =
                        serde_json::from_str(data.trim()).expect("EVENT/v1 json");
                    let obj = event.as_object_mut().expect("event object");
                    obj.remove("seq");
                    obj.remove("ts_ms");
                    // 与 bundle_fingerprint 同口径：审批随机码不属业务语义
                    if matches!(
                        obj.get("kind").and_then(Value::as_str),
                        Some("approval_requested" | "approval_decision")
                    ) && let Some(payload) = obj.get_mut("payload").and_then(Value::as_object_mut)
                    {
                        payload.insert("code".to_owned(), Value::from("<approval>"));
                    }
                    out.push(event);
                }
            }
            Err(_) => break, // 空闲超时：事件已全部推送
        }
    }
    out
}

fn bundle_of(db: &Path) -> (TaskBundle, String) {
    let store = Store::open(db).expect("open store");
    let bundle = store.export_bundle(CODE).expect("export bundle");
    validate_bundle(&bundle).expect("validate bundle");
    let fp = bundle_fingerprint(&bundle);
    (bundle, fp)
}

fn engine_for(ws: &TempWorkspace, config: &Path) -> EngineOptions {
    EngineOptions {
        db_path: ws.root.join("Data").join("nexus.db"),
        config_path: Some(config.to_path_buf()),
        workspace_root: ws.root.clone(),
        approval_timeout: Duration::from_secs(10),
    }
}

#[test]
fn four_forms_replay_same_bundle_fingerprint_and_event_sequence() {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("FOUR FORM OK", 7, 3),
    )]));
    let ws = TempWorkspace::new("four-form");
    let config = write_config(&ws.root, &model.url);
    let card = card_json(CODE, ApprovalPolicy::Never);
    let card_file = ws.root.join("card.json");
    std::fs::write(&card_file, serde_json::to_vec_pretty(&card).unwrap()).expect("write card");

    // 1) CLI：`run --card ... --yes`
    let cli_ws = ws.root.join("cli");
    std::fs::create_dir_all(&cli_ws).expect("cli dir");
    let cli_db = cli_ws.join("nexus.db");
    let output = kernel()
        .args([
            "run",
            "--card",
            &card_file.to_string_lossy(),
            "--yes",
            "--db",
            &cli_db.to_string_lossy(),
            "--config",
            &config.to_string_lossy(),
            "--workspace",
            &cli_ws.to_string_lossy(),
        ])
        .output()
        .expect("run cli");
    assert!(
        output.status.success(),
        "cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli_result = json_body(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(cli_result["result"]["status"], "done");

    // 2) MCP（桌面壳常驻内核走的就是 `--mcp` + 环回网关）
    let mcp_ws = ws.root.join("mcp");
    std::fs::create_dir_all(&mcp_ws).expect("mcp dir");
    let mcp_db = mcp_ws.join("nexus.db");
    let mut child = kernel()
        .arg("--mcp")
        .env("NEXUS_CONFIG", &config)
        .env("NEXUS_DB", &mcp_db)
        .env("NEXUS_WORKSPACE", &mcp_ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut rpc = |id: i64, method: &str, params: Value| -> Value {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{line}").expect("write rpc");
        stdin.flush().expect("flush rpc");
        let mut out = String::new();
        assert!(reader.read_line(&mut out).expect("read rpc") > 0);
        serde_json::from_str(out.trim()).expect("rpc json")
    };
    let init = rpc(
        1,
        "initialize",
        json!({"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "replay", "version": "1"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    let run = rpc(
        2,
        "tools/call",
        json!({"name": "task_run", "arguments": {"card": card}}),
    );
    let payload: Value =
        serde_json::from_str(run["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["result"]["status"], "done");
    let shutdown = rpc(3, "shutdown", json!({}));
    assert_eq!(shutdown["result"]["ok"], true);
    drop(reader);
    drop(stdin);
    assert!(child.wait().expect("wait mcp").success());

    // 3) 本地 Web `--serve`
    let web_ws = TempWorkspace::new("four-form-web");
    std::fs::create_dir_all(web_ws.root.join("Data")).expect("web data dir");
    let web = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: engine_for(&web_ws, &config),
        service: "local-web",
        multi_tenant: false,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn local web");
    let (status, body) = http(
        web.port,
        "POST",
        "/api/tasks",
        None,
        Some(&card.to_string()),
    );
    assert_eq!(status, 202, "{body}");
    let web_status = wait_done(web.port, None);
    assert_eq!(web_status["status"], "done");
    let web_events = collect_events(web.port, None);

    // 4) 云端 `--cloud`（服务标签与鉴权同壳；回环地址供确定性本地验收）
    let cloud_ws = TempWorkspace::new("four-form-cloud");
    std::fs::create_dir_all(cloud_ws.root.join("Data")).expect("cloud data dir");
    let cloud = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: Some(TOKEN.into()),
        web_dir: None,
        engine: engine_for(&cloud_ws, &config),
        service: "cloud",
        multi_tenant: false,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn cloud");
    let (status, body) = http(
        cloud.port,
        "POST",
        "/api/tasks",
        Some(TOKEN),
        Some(&card.to_string()),
    );
    assert_eq!(status, 202, "{body}");
    let cloud_status = wait_done(cloud.port, Some(TOKEN));
    assert_eq!(cloud_status["status"], "done");
    let cloud_events = collect_events(cloud.port, Some(TOKEN));

    // EVENT/v1 事件序列完全一致
    assert!(!web_events.is_empty(), "web sse events should not be empty");
    assert_eq!(web_events, cloud_events, "EVENT/v1 sequence diverged");

    // TASK-BUNDLE/v1 语义指纹四形态一致
    let (cli_bundle, cli_fp) = bundle_of(&cli_db);
    let (_, mcp_fp) = bundle_of(&mcp_db);
    let (_, web_fp) = bundle_of(&web_ws.root.join("Data").join("nexus.db"));
    let (_, cloud_fp) = bundle_of(&cloud_ws.root.join("Data").join("nexus.db"));
    assert_eq!(cli_fp, mcp_fp, "CLI vs MCP diverged");
    assert_eq!(cli_fp, web_fp, "CLI vs local-web diverged");
    assert_eq!(cli_fp, cloud_fp, "CLI vs cloud diverged");
    assert_eq!(cli_bundle.task_status, "done");
    assert_eq!(cli_bundle.subtasks.len(), 1);
    assert!(
        cli_bundle.subtasks[0].result.as_ref().unwrap()["summary"]
            .as_str()
            .is_some_and(|s| s.contains("FOUR FORM OK"))
    );

    // 任务包导出 → 导入全新库 → 再导出回放，指纹保持一致
    let exported: PathBuf = ws.root.join("replay.bundle.json");
    let out = kernel()
        .args([
            "bundle",
            "export",
            CODE,
            "--db",
            &cli_db.to_string_lossy(),
            "--out",
            &exported.to_string_lossy(),
        ])
        .output()
        .expect("bundle export");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let target_db = ws.root.join("imported").join("nexus.db");
    let out = kernel()
        .args([
            "bundle",
            "import",
            &exported.to_string_lossy(),
            "--db",
            &target_db.to_string_lossy(),
        ])
        .output()
        .expect("bundle import");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, imported_fp) = bundle_of(&target_db);
    assert_eq!(cli_fp, imported_fp, "imported bundle diverged from source");

    let out = kernel()
        .args(["bundle", "verify", &exported.to_string_lossy()])
        .output()
        .expect("bundle verify");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    web.shutdown();
    cloud.shutdown();
}
