//! 阶段三进程级端到端验收：IDE 原生桥、移动云端多租户治理、配额隔离、
//! 在线备份/恢复与合规审计导出。

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use common::*;
use serde_json::{Value, json};

fn cleanup(dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(dir);
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct IdeClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    notices: Vec<Value>,
}

impl IdeClient {
    fn start(dir: &std::path::Path, args: &[String]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nexus-server"))
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ide bridge");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            notices: Vec::new(),
        }
    }

    fn send(&mut self, frame: &Value) {
        writeln!(self.stdin, "{frame}").expect("write ide frame");
        self.stdin.flush().expect("flush ide frame");
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).expect("read ide frame") > 0,
                "ide stdout EOF while waiting for {method}"
            );
            let frame: Value = serde_json::from_str(&line).expect("ide jsonrpc frame");
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
            self.notices.push(frame);
        }
    }

    fn shutdown(mut self) {
        let _ = self.call("shutdown", json!({}));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// 处理审批上行通知并等待会话 `loop_end` 事件。
    fn drive_until_done(&mut self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let mut line = String::new();
            let Ok(n) = self.stdout.read_line(&mut line) else { return false };
            if n == 0 {
                return false;
            }
            let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
            match frame["method"].as_str() {
                Some("notifications/approval_request") => {
                    let code = frame["params"]["code"].as_str().unwrap_or("");
                    self.send(&json!({
                        "jsonrpc": "2.0",
                        "method": "approvals/respond",
                        "params": {"code": code, "approved": true, "actor": "ide"}
                    }));
                    self.notices.push(frame);
                }
                Some("notifications/ide_event")
                    if frame["params"]["event"]["kind"].as_str() == Some("loop_end") =>
                {
                    self.notices.push(frame);
                    return true;
                }
                _ => self.notices.push(frame),
            }
        }
        false
    }
}

/// IDE 原生桥：能力握手、编辑器上下文注入、审批通道与事件流与终端内核同源。
#[test]
fn ide_bridge_native_integration_and_event_stream() {
    let dir = workspace("ide-bridge");
    let mock = MockOpenAi::start(standard_script());
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("ide.db");
    let mut args = vec!["ide".into()];
    args.extend(base_args(&dir, &cfg, &db));
    args.extend([
        "--gate".into(),
        "channel".into(),
        "--approval".into(),
        "always".into(),
        "--approval-timeout".into(),
        "20".into(),
    ]);
    let mut ide = IdeClient::start(&dir, &args);

    let init = ide.call("initialize", json!({"client": "trae", "workspace": dir.to_string_lossy()}));
    assert!(init.get("error").is_none(), "initialize: {init}");
    assert_eq!(init["result"]["protocol"], "nexus-ide/1");
    assert_eq!(init["result"]["capabilities"]["approvalChannel"], true);
    assert_eq!(init["result"]["capabilities"]["editorContext"], true);

    let ctx = ide.call("editor/context", json!({
        "file": "calc.py",
        "language": "python",
        "selection": "def add(a, b):",
        "diagnostics": ["E501: line too long"],
    }));
    assert_eq!(ctx["result"]["stored"], true);

    let started = ide.call("session/start", json!({
        "goal": "fix calc.py so add(1, 2) == 3",
        "verify_command": VERIFY_ARG.split_whitespace().collect::<Vec<_>>(),
    }));
    assert!(started.get("error").is_none(), "session/start: {started}");
    let sid = started["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(started["result"]["source"], "ide");

    let completed = ide.drive_until_done(Duration::from_secs(40));
    assert!(completed, "missing loop_end ide_event notification");
    assert!(
        ide.notices
            .iter()
            .any(|v| v["method"].as_str() == Some("notifications/approval_request")),
        "expected IDE approval notification"
    );
    assert!(
        ide.notices
            .iter()
            .any(|v| v["method"].as_str() == Some("notifications/ide_event")
                && v["params"]["event"]["kind"].as_str() == Some("loop_end"))
    );
    let events = ide.notices.iter().filter(|v| v["method"].as_str() == Some("notifications/ide_event")).count();
    assert!(events >= 5, "expected full event stream, got {events}");

    let status = ide.call("session/status", json!({"session_id": sid}));
    assert_eq!(status["result"]["status"], "done");
    let audit = ide.call("session/audit", json!({"session_id": sid, "limit": 500}));
    assert!(audit["result"].as_array().is_some_and(|a| !a.is_empty()));
    // 编辑器上下文被拼入模型首轮目标（体现在 transcript 中）。
    let transcript = run_cli(&dir, &{
        let mut a = vec!["transcript".into(), "--session".into(), sid.clone()];
        a.extend(base_args(&dir, &cfg, &db));
        a
    });
    assert_eq!(transcript.0, 0);
    assert!(transcript.1.contains("calc.py"), "editor context not injected: {}", transcript.1);
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_FIXED);
    ide.shutdown();
    cleanup(&dir);
}

/// 云端多租户：Bearer 鉴权、租户隔离、日配额、管理员 API、合规 CSV 与移动端 UI。
#[test]
fn cloud_multi_tenant_governance_and_mobile_ui() {
    let dir = workspace("cloud-gov");
    let mock = MockOpenAi::start(vec![
        completion("done\nREVIEW:PASS", None),
        completion("second\nREVIEW:PASS", None),
        completion("third\nREVIEW:PASS", None),
    ]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("cloud.db");
    let common = base_args(&dir, &cfg, &db);

    // 非多租户模式拒绝绑定非回环地址，避免无鉴权暴露。
    let mut unsafe_args = vec!["serve".into(), "--host".into(), "0.0.0.0".into()];
    unsafe_args.extend(common.clone());
    let (code, _, stderr) = run_cli(&dir, &unsafe_args);
    assert_eq!(code, 2, "unauthenticated non-loopback bind must be refused: {stderr}");

    // CLI 引导 root 管理员与 acme/beta 租户。
    let mut tenant_root = vec!["tenant".into(), "create".into(), "--tenant".into(), "root".into(), "--name".into(), "Root".into()];
    tenant_root.extend(common.clone());
    assert_eq!(run_cli(&dir, &tenant_root).0, 0);
    for tid in ["acme", "beta"] {
        let mut a = vec!["tenant".into(), "create".into(), "--tenant".into(), tid.into()];
        a.extend(common.clone());
        assert_eq!(run_cli(&dir, &a).0, 0);
    }
    let issue = |tid: &str, role: &str| -> String {
        let mut a = vec!["token".into(), "issue".into(), "--tenant".into(), tid.into(), "--role".into(), role.into()];
        a.extend(common.clone());
        let (c, out, err) = run_cli(&dir, &a);
        assert_eq!(c, 0, "token issue: {err}");
        serde_json::from_str::<Value>(&out).unwrap()["token"].as_str().unwrap().to_owned()
    };
    let admin = issue("root", "admin");
    let acme = issue("acme", "member");
    let beta = issue("beta", "member");

    let mut full = vec!["serve".into(), "--port".into(), "0".into(), "--multi-tenant".into(), "--approval".into(), "always".into(), "--yes".into()];
    full.extend(common.clone());
    let mut server = ChildGuard(spawn_server(&dir, &full));
    let base = wait_for_listening_url(&mut server.0);

    let (code, health) = http_json("GET", &format!("{base}/api/health"), None);
    assert_eq!(code, 200);
    assert_eq!(health["multi_tenant"], true);
    let (code, _) = http_json("GET", &format!("{base}/api/sessions"), None);
    assert_eq!(code, 401, "unauthenticated API must be rejected");

    // 管理员设置 acme 每日 1 个会话配额。
    let (code, quota) = http_json_with_token(
        "POST",
        &format!("{base}/api/admin/quota"),
        Some(&json!({"tenant_id": "acme", "max_sessions_per_day": 1})),
        Some(&admin),
    );
    assert_eq!(code, 200, "quota={quota}");
    assert_eq!(quota["max_sessions_per_day"], 1);

    let (code, created) = http_json_with_token(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({"goal": "do acme work", "session_id": "acme-1", "source": "cloud"})),
        Some(&acme),
    );
    assert_eq!(code, 200, "created={created}");
    assert!(wait_until(Duration::from_secs(30), || {
        let (_, s) = http_json_with_token("GET", &format!("{base}/api/sessions/acme-1"), None, Some(&acme));
        s["status"] != "running"
    }));

    let (code, me) = http_json_with_token("GET", &format!("{base}/api/me"), None, Some(&acme));
    assert_eq!(code, 200);
    assert_eq!(me["tenant"]["id"], "acme");
    assert_eq!(me["usage_today"]["sessions"], 1);

    // 配额耗尽后拒绝第二个会话。
    let (code, denied) = http_json_with_token(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({"goal": "second", "session_id": "acme-2"})),
        Some(&acme),
    );
    assert_eq!(code, 429, "denied={denied}");

    // 租户隔离：beta 不能读 acme 的会话、审计或事件流。
    let (code, _) = http_json_with_token("GET", &format!("{base}/api/sessions/acme-1"), None, Some(&beta));
    assert_eq!(code, 404);
    let (code, stream) = http_json_with_token("GET", &format!("{base}/api/events/stream"), None, Some(&beta));
    assert_eq!(code, 200);
    assert!(!stream.to_string().contains("acme-1"), "cross-tenant stream leak");
    let (code, _) = http_json_with_token("GET", &format!("{base}/api/compliance.csv"), None, Some(&beta));
    assert_eq!(code, 403);
    let (code, csv) = http_json_with_token("GET", &format!("{base}/api/compliance.csv"), None, Some(&admin));
    assert_eq!(code, 200);
    assert!(csv.as_str().unwrap_or("").contains("governance_quota_set"));

    // 移动端响应式 UI 与 Bearer 输入。
    let html = http_text(&format!("{base}/"));
    assert!(html.contains("@media (max-width:860px)"));
    assert!(html.contains("Bearer token"));
    assert!(html.contains("阶段三"));

    // 在线备份与恢复 API（管理员）。
    let bak = dir.join("Data").join("backup.db");
    let (code, backup) = http_json_with_token(
        "POST",
        &format!("{base}/api/admin/backup"),
        Some(&json!({"tenant_id": "root", "path": bak.to_string_lossy()})),
        Some(&admin),
    );
    assert_eq!(code, 200, "backup={backup}");
    assert!(bak.is_file());
    let (code, restored) = http_json_with_token(
        "POST",
        &format!("{base}/api/admin/restore"),
        Some(&json!({"path": bak.to_string_lossy()})),
        Some(&admin),
    );
    assert_eq!(code, 200, "restore={restored}");
    let _ = server.0.kill();
    let _ = server.0.wait();
    cleanup(&dir);
}

/// 治理 CLI 全流程（不启 Web）：租户/令牌/配额/备份/恢复/合规导出。
#[test]
fn governance_cli_backup_restore_and_compliance() {
    let dir = workspace("gov-cli");
    let mock = MockOpenAi::start(vec![completion("ok", None)]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("gov.db");
    let common = base_args(&dir, &cfg, &db);

    let run = |args: Vec<String>| -> Value {
        let mut a = args;
        a.extend(common.clone());
        let (code, out, err) = run_cli(&dir, &a);
        assert_eq!(code, 0, "cmd failed: {err}");
        serde_json::from_str(&out).unwrap_or(Value::Null)
    };
    let created = run(vec!["tenant".into(), "create".into(), "--tenant".into(), "corp".into()]);
    assert_eq!(created["created"], true);
    let tok = run(vec!["token".into(), "issue".into(), "--tenant".into(), "corp".into(), "--role".into(), "admin".into()]);
    assert!(tok["token"].as_str().unwrap().starts_with("nx_"));
    run(vec!["quota".into(), "set".into(), "--tenant".into(), "corp".into(), "--sessions-per-day".into(), "7".into()]);
    let q = run(vec!["quota".into(), "get".into(), "--tenant".into(), "corp".into()]);
    assert_eq!(q["quota"]["max_sessions_per_day"], 7);

    let bak = dir.join("Data").join("cli-backup.db");
    let b = run(vec!["backup".into(), "create".into(), "--path".into(), bak.to_string_lossy().into_owned(), "--tenant".into(), "corp".into()]);
    assert_eq!(b["tenant_id"], "corp");
    let r = run(vec!["restore".into(), "--path".into(), bak.to_string_lossy().into_owned()]);
    assert_eq!(r["restored"], true);
    let csv_path = dir.join("compliance.csv");
    let c = run(vec!["compliance".into(), "--output".into(), csv_path.to_string_lossy().into_owned()]);
    assert!(c["exported"].as_i64().unwrap() >= 4);
    let text = std::fs::read_to_string(&csv_path).unwrap();
    assert!(text.starts_with("seq,ts_ms,kind,session_id,actor,payload_json\n"));
    assert!(text.contains("governance_token_issue"));
    cleanup(&dir);
}
