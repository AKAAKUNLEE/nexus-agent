//! 阶段二进程级端到端验收：CLI / MCP / Web / 桌面壳同源回放、
//! `ChannelGate` 外部审批闭环、工作台取消与审计视图。

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use common::*;
use serde_json::{Value, json};

fn cleanup(dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(dir);
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn start(dir: &std::path::Path, args: &[String]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nexus-server"))
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn mcp server");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout, next_id: 1 }
    }

    fn send(&mut self, frame: &Value) {
        writeln!(self.stdin, "{frame}").expect("write mcp frame");
        self.stdin.flush().expect("flush mcp frame");
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = self.read_line();
            let frame: Value = serde_json::from_str(&line).expect("mcp jsonrpc frame");
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
        }
    }

    fn read_line(&mut self) -> String {
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).expect("read mcp frame") > 0, "mcp stdout EOF");
        line
    }

    fn wait_notice(&mut self, method: &str, timeout: Duration) -> Option<Value> {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let mut line = String::new();
            let Ok(n) = self.stdout.read_line(&mut line) else { return None };
            if n == 0 { return None; }
            if let Ok(frame) = serde_json::from_str::<Value>(&line)
                && frame["method"].as_str() == Some(method)
            {
                return Some(frame);
            }
        }
        None
    }

    fn tool(&mut self, name: &str, args: Value) -> Value {
        let frame = self.call("tools/call", json!({"name": name, "arguments": args}));
        assert!(frame.get("error").is_none(), "mcp error: {frame}");
        let text = frame["result"]["content"][0]["text"].as_str().expect("tool text");
        serde_json::from_str(text).expect("tool json")
    }

    fn shutdown(mut self) {
        let _ = self.call("shutdown", json!({}));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// CLI / MCP / Web 三种形态对同一模型脚本、同一目标与验证命令的事件流逐项一致。
#[test]
fn cli_mcp_http_share_same_kernel_replay() {
    let timeout = Duration::from_secs(30);

    // 1) CLI `--json`
    let dir_cli = workspace("replay-cli");
    let mock_cli = MockOpenAi::start(standard_script());
    let cfg_cli = config_at(&dir_cli, mock_cli.port);
    let db_cli = dir_cli.join("Data").join("cli.db");
    let mut args = vec!["run".into()];
    args.extend(base_args(&dir_cli, &cfg_cli, &db_cli));
    args.extend([
        "--goal".into(),
        "fix calc.py so add(1, 2) == 3".into(),
        "--verify".into(),
        VERIFY_ARG.into(),
        "--approval".into(),
        "always".into(),
        "--yes".into(),
        "--json".into(),
        "--session".into(),
        "replay".into(),
    ]);
    let (code, stdout, stderr) = run_cli(&dir_cli, &args);
    assert_eq!(code, 0, "cli failed: stdout={stdout}\nstderr={stderr}");
    let cli_events: Vec<Value> = stdout
        .lines()
        .filter(|l| l.trim().starts_with('{'))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("outcome").is_none())
        .collect();
    assert!(cli_events.len() > 10);

    // 2) MCP stdio
    let dir_mcp = workspace("replay-mcp");
    let mock_mcp = MockOpenAi::start(standard_script());
    let cfg_mcp = config_at(&dir_mcp, mock_mcp.port);
    let db_mcp = dir_mcp.join("Data").join("mcp.db");
    let args_mcp = base_args(&dir_mcp, &cfg_mcp, &db_mcp);
    let mut full_mcp = vec!["mcp".into()];
    full_mcp.extend(args_mcp.clone());
    full_mcp.extend(["--approval".into(), "always".into(), "--yes".into()]);
    let mut mcp = McpClient::start(&dir_mcp, &full_mcp);
    let init = mcp.call("initialize", json!({}));
    assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
    let tools = mcp.call("tools/list", json!({}));
    assert!(tools["result"]["tools"].as_array().unwrap().len() >= 9);
    let started = mcp.tool(
        "session_start",
        json!({
            "goal": "fix calc.py so add(1, 2) == 3",
            "session_id": "replay",
            "source": "mcp",
            "verify_command": VERIFY_ARG.split_whitespace().collect::<Vec<_>>(),
        }),
    );
    assert_eq!(started["status"], "running");
    assert!(wait_until(timeout, || mcp.tool("session_status", json!({"session_id": "replay"}))["status"] != "running"));
    let status = mcp.tool("session_status", json!({"session_id": "replay"}));
    assert_eq!(status["status"], "done");
    let mcp_events = mcp.tool("session_events", json!({"session_id": "replay", "limit": 500}));
    mcp.shutdown();

    // 3) 本地 Web 工作台
    let dir_web = workspace("replay-web");
    let mock_web = MockOpenAi::start(standard_script());
    let cfg_web = config_at(&dir_web, mock_web.port);
    let db_web = dir_web.join("Data").join("web.db");
    let mut full_web = vec!["serve".into(), "--port".into(), "0".into()];
    full_web.extend(base_args(&dir_web, &cfg_web, &db_web));
    full_web.extend(["--approval".into(), "always".into(), "--yes".into()]);
    let mut web = spawn_server(&dir_web, &full_web);
    let base = wait_for_listening_url(&mut web);
    let (post_code, created) = http_json(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({
            "goal": "fix calc.py so add(1, 2) == 3",
            "session_id": "replay",
            "source": "web",
            "verify_command": VERIFY_ARG.split_whitespace().collect::<Vec<_>>(),
        })),
    );
    assert_eq!(post_code, 200, "created={created}");
    assert!(wait_until(timeout, || {
        let (_, s) = http_json("GET", &format!("{base}/api/sessions/replay"), None);
        s["status"] != "running"
    }));
    let (_, status_web) = http_json("GET", &format!("{base}/api/sessions/replay"), None);
    assert_eq!(status_web["status"], "done");
    let (_, web_events) = http_json("GET", &format!("{base}/api/sessions/replay/events?limit=500"), None);
    let _ = web.kill();
    let _ = web.wait();

    let a = normalize_events(&cli_events);
    let b = normalize_events(mcp_events.as_array().unwrap());
    let c = normalize_events(web_events.as_array().unwrap());
    assert_eq!(a, b, "CLI vs MCP event replay mismatch");
    assert_eq!(a, c, "CLI vs Web event replay mismatch");
    assert_eq!(
        std::fs::read_to_string(dir_cli.join("calc.py")).unwrap(),
        CALC_FIXED
    );
    assert_eq!(
        std::fs::read_to_string(dir_mcp.join("calc.py")).unwrap(),
        CALC_FIXED
    );
    assert_eq!(
        std::fs::read_to_string(dir_web.join("calc.py")).unwrap(),
        CALC_FIXED
    );

    cleanup(&dir_cli);
    cleanup(&dir_mcp);
    cleanup(&dir_web);
}

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Web 与 MCP 通过 `ChannelGate` 在外部审批 UI 批准后才执行高风险评估工具。
#[test]
fn external_approval_via_channel_gate_web_and_mcp() {
    let timeout = Duration::from_secs(30);
    let write_script = || {
        vec![
            completion(
                "",
                Some(("fs_write", json!({"path": "calc.py", "content": CALC_FIXED}))),
            ),
            completion("已通过外部审批完成修改\nREVIEW:PASS", None),
        ]
    };

    // Web 审批
    let dir_web = workspace("approval-web");
    let mock_web = MockOpenAi::start(write_script());
    let cfg_web = config_at(&dir_web, mock_web.port);
    let db_web = dir_web.join("Data").join("web.db");
    let mut full_web = vec![
        "serve".into(),
        "--port".into(),
        "0".into(),
        "--approval".into(),
        "always".into(),
        "--gate".into(),
        "channel".into(),
        "--approval-timeout".into(),
        "25".into(),
    ];
    full_web.extend(base_args(&dir_web, &cfg_web, &db_web));
    let mut web = spawn_server(&dir_web, &full_web);
    let base = wait_for_listening_url(&mut web);
    let (code, _) = http_json(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({"goal": "modify calc.py", "session_id": "web-apr", "source": "web"})),
    );
    assert_eq!(code, 200);
    let mut pending = None;
    assert!(wait_until(timeout, || {
        let (_, v) = http_json("GET", &format!("{base}/api/approvals"), None);
        let items = v["items"].as_array().unwrap();
        if let Some(a) = items.first() {
            pending = Some(a.clone());
            true
        } else {
            false
        }
    }));
    let apr = pending.unwrap();
    assert_eq!(apr["tool"], "fs_write");
    assert_eq!(apr["status"], "pending");
    let (decide_code, decided) = http_json(
        "POST",
        &format!("{base}/api/approvals/{}/decide", apr["code"].as_str().unwrap()),
        Some(&json!({"approved": true, "actor": "web-user"})),
    );
    assert_eq!(decide_code, 200, "decided={decided}");
    assert!(wait_until(timeout, || {
        let (_, s) = http_json("GET", &format!("{base}/api/sessions/web-apr"), None);
        s["status"] != "running"
    }));
    let (_, final_status) = http_json("GET", &format!("{base}/api/sessions/web-apr"), None);
    assert_eq!(final_status["status"], "done");
    assert_eq!(std::fs::read_to_string(dir_web.join("calc.py")).unwrap(), CALC_FIXED);
    let (_, audit) = http_json("GET", &format!("{base}/api/sessions/web-apr/audit"), None);
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["kind"] == "approval_decision"
            && e["actor"] == "web-user"
            && e["payload"]["approved"] == true
    }));
    let _ = web.kill();
    let _ = web.wait();

    // MCP 审批通知 + approval_decide
    let dir_mcp = workspace("approval-mcp");
    let mock_mcp = MockOpenAi::start(write_script());
    let cfg_mcp = config_at(&dir_mcp, mock_mcp.port);
    let db_mcp = dir_mcp.join("Data").join("mcp.db");
    let mut full_mcp = vec![
        "mcp".into(),
        "--approval".into(),
        "always".into(),
        "--gate".into(),
        "channel".into(),
        "--approval-timeout".into(),
        "25".into(),
    ];
    full_mcp.extend(base_args(&dir_mcp, &cfg_mcp, &db_mcp));
    let mut mcp = McpClient::start(&dir_mcp, &full_mcp);
    let _ = mcp.call("initialize", json!({}));
    let _ = mcp.tool(
        "session_start",
        json!({"goal": "modify calc.py", "session_id": "mcp-apr", "source": "mcp"}),
    );
    let notice = mcp.wait_notice("notifications/approval_request", timeout).expect("approval notice");
    let code = notice["params"]["code"].as_str().unwrap();
    let decided = mcp.tool(
        "approval_decide",
        json!({"code": code, "approved": true, "actor": "mcp-user"}),
    );
    assert_eq!(decided["decided"], true);
    assert_eq!(decided["via"], "channel");
    assert!(wait_until(timeout, || mcp.tool("session_status", json!({"session_id": "mcp-apr"}))["status"] != "running"));
    assert_eq!(mcp.tool("session_status", json!({"session_id": "mcp-apr"}))["status"], "done");
    assert_eq!(std::fs::read_to_string(dir_mcp.join("calc.py")).unwrap(), CALC_FIXED);
    mcp.shutdown();

    cleanup(&dir_web);
    cleanup(&dir_mcp);
}

/// 工作台取消请求能中断运行中的自主循环并留下 `cancelled` 终态与审计。
#[test]
fn workbench_cancel_stops_running_session() {
    let dir = workspace("cancel");
    let script: Vec<Value> = (0..12)
        .map(|_| completion("", Some(("fs_read", json!({"path": "calc.py"})))))
        .collect();
    let mock = MockOpenAi::start_with_delay(script, Duration::from_millis(120));
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("cancel.db");
    let mut args = vec!["serve".into(), "--port".into(), "0".into()];
    args.extend(base_args(&dir, &cfg, &db));
    args.extend(["--approval".into(), "always".into(), "--yes".into()]);
    let mut web = spawn_server(&dir, &args);
    let base = wait_for_listening_url(&mut web);
    let (code, _) = http_json(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({"goal": "read calc.py repeatedly", "session_id": "to-cancel", "source": "web"})),
    );
    assert_eq!(code, 200);
    let (cancel_code, cancelled) = http_json(
        "POST",
        &format!("{base}/api/sessions/to-cancel/cancel"),
        None,
    );
    assert_eq!(cancel_code, 200, "cancelled={cancelled}");
    assert!(wait_until(Duration::from_secs(20), || {
        let (_, s) = http_json("GET", &format!("{base}/api/sessions/to-cancel"), None);
        s["status"] == "cancelled"
    }));
    let (_, audit) = http_json("GET", &format!("{base}/api/sessions/to-cancel/audit?limit=200"), None);
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["kind"] == "loop_event" && e["payload"]["kind"] == "loop_end"
            && e["payload"]["payload"]["status"] == "cancelled"
    }));
    let _ = web.kill();
    let _ = web.wait();
    cleanup(&dir);
}

/// 桌面壳入口启动同一任务工作台，返回可离线打开的 HTML 与 schema v2 诊断。
#[test]
fn desktop_shell_serves_workbench_ui() {
    let dir = workspace("desktop");
    let mock = MockOpenAi::start(vec![]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("desktop.db");
    let mut args = vec!["desktop".into(), "--port".into(), "0".into(), "--no-open".into()];
    args.extend(base_args(&dir, &cfg, &db));
    let mut web = spawn_server(&dir, &args);
    let base = wait_for_listening_url(&mut web);
    let html = http_text(&base);
    assert!(html.contains("NexusAgent Workbench"));
    assert!(html.contains("任务列表"));
    assert!(html.contains("待决审批"));
    let (code, doctor) = http_json("GET", &format!("{base}/api/doctor"), None);
    assert_eq!(code, 200);
    assert_eq!(doctor["protocol_version"], "v2");
    assert_eq!(doctor["schema_version"], 2);
    assert_eq!(doctor["provider_ready"], true);
    let _ = web.kill();
    let _ = web.wait();
    cleanup(&dir);
}
