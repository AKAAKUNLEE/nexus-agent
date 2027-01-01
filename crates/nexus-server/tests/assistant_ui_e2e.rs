//! 对话助手右侧固定布局与普通/计划/问答三模式的端到端验收。

mod common;

use std::path::Path;
use std::time::Duration;

use common::{
    CALC_BUGGY, MockOpenAi, base_args, completion, config_at, http_json, http_text, run_cli,
    spawn_server, wait_for_listening_url, wait_until, workspace,
};
use serde_json::{Value, json};

fn timeout() -> Duration {
    Duration::from_secs(20)
}

fn audit_value(dir: &Path, db: &Path, session: &str) -> Vec<Value> {
    let mut args = vec!["audit".into(), "--session".into(), session.to_owned(), "--json".into()];
    args.extend(base_args(dir, &config_at_zero(dir), db));
    let (code, stdout, stderr) = run_cli(dir, &args);
    assert_eq!(code, 0, "audit failed: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("parse audit: {e}; stdout={stdout}"));
    v["entries"].as_array().unwrap().clone()
}

fn config_at_zero(dir: &Path) -> std::path::PathBuf {
    dir.join("Config").join("model.toml")
}

#[test]
fn assistant_ui_fixed_right_and_three_modes() {
    let dir = workspace("assistant-ui");
    let mock = MockOpenAi::start(vec![
        completion("实施计划：\n1. 阅读 calc.py\n2. 修复 add\n3. 运行单元测试\nREVIEW:PASS", None),
        completion("add(a, b) 用于返回两数之和。\nREVIEW:PASS", None),
        completion("普通模式完成\nREVIEW:PASS", None),
    ]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("ui.db");
    let mut args = vec!["serve".into(), "--port".into(), "0".into(), "--no-open".into()];
    args.extend(base_args(&dir, &cfg, &db));
    args.extend(["--approval".into(), "always".into(), "--yes".into()]);
    let mut server = spawn_server(&dir, &args);
    let base = wait_for_listening_url(&mut server);

    // 1) 右侧固定对话助手 + 三种模式切换组件与样式全部就位。
    let html = http_text(&format!("{base}/"));
    for marker in [
        "<aside id=\"assistant\"",
        "#assistant{position:fixed",
        "right:0",
        "普通模式",
        "计划模式",
        "问答模式",
        "id=\"modeTabs\"",
        "data-mode=\"normal\"",
        "localStorage.setItem('nexus.assistant.mode'",
        "@media (max-width:860px)",
        "Bearer token",
    ] {
        assert!(html.contains(marker), "missing UI marker: {marker}");
    }
    assert!(!html.contains(".grid{display:grid;grid-template-columns:300px"), "old layout remains");

    let (code, doctor) = http_json("GET", &format!("{base}/api/doctor"), None);
    assert_eq!(code, 200);
    assert_eq!(doctor["assistant_modes"], json!(["normal", "plan", "ask"]));

    // 2) 计划模式：只读授权、忽略验证命令、审计记录模式。
    let (code, created) = http_json(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({
            "goal": "给出修复 calc.py 的计划",
            "session_id": "plan-1",
            "source": "web",
            "mode": "plan",
            "verify_command": ["python", "-B", "-m", "unittest", "-q"],
        })),
    );
    assert_eq!(code, 200, "created={created}");
    assert!(wait_until(timeout(), || {
        let (_, s) = http_json("GET", &format!("{base}/api/sessions/plan-1"), None);
        s["status"] != "running"
    }));
    let (_, status) = http_json("GET", &format!("{base}/api/sessions/plan-1"), None);
    assert_eq!(status["status"], "done", "status={status}");
    let (_, events) = http_json("GET", &format!("{base}/api/sessions/plan-1/events?limit=500"), None);
    let loop_start = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "loop_start")
        .expect("loop_start event");
    assert_eq!(loop_start["payload"]["verify_command"], json!([]));
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_BUGGY);

    let audit = audit_value(&dir, &db, "plan-1");
    let mode_row = audit
        .iter()
        .find(|e| e["kind"] == "assistant_mode")
        .expect("assistant_mode audit");
    assert_eq!(mode_row["payload"]["mode"], "plan");
    assert_eq!(mode_row["payload"]["label"], "计划模式");
    assert_eq!(
        mode_row["payload"]["authorized"],
        json!({"read": true, "write": false, "exec": false, "network": false})
    );

    // 3) 问答模式：空授权集。
    let (code, created) = http_json(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({"goal": "add 函数做什么？", "session_id": "ask-1", "mode": "ask"})),
    );
    assert_eq!(code, 200, "created={created}");
    assert!(wait_until(timeout(), || {
        let (_, s) = http_json("GET", &format!("{base}/api/sessions/ask-1"), None);
        s["status"] != "running"
    }));
    let ask_audit = audit_value(&dir, &db, "ask-1");
    let ask_mode = ask_audit
        .iter()
        .find(|e| e["kind"] == "assistant_mode")
        .expect("ask assistant_mode audit");
    assert_eq!(ask_mode["payload"]["mode"], "ask");
    assert_eq!(
        ask_mode["payload"]["authorized"],
        json!({"read": false, "write": false, "exec": false, "network": false})
    );

    // 4) 非法模式拒绝。
    let (code, _) = http_json(
        "POST",
        &format!("{base}/api/sessions"),
        Some(&json!({"goal": "invalid", "mode": "bogus"})),
    );
    assert_eq!(code, 400);

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn assistant_modes_enforce_tool_authorization() {
    // 计划模式尝试写入：权限门禁在审批前拒绝，文件不被修改。
    let dir = workspace("assistant-plan-gate");
    let mock = MockOpenAi::start(vec![
        completion("", Some(("fs_write", json!({"path": "calc.py", "content": "hacked"})))),
        completion("计划已给出\nREVIEW:PASS", None),
    ]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("plan.db");
    let mut args = vec!["run".into(), "--mode".into(), "plan".into(), "--yes".into(), "--json".into(), "--goal".into(), "plan".into()];
    args.extend(base_args(&dir, &cfg, &db));
    let (code, stdout, stderr) = run_cli(&dir, &args);
    assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
    assert!(stdout.contains("not authorized"), "expected permission denial: {stdout}");
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_BUGGY);

    let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    let sid = last["outcome"]["session_id"].as_str().unwrap();
    let audit = audit_value(&dir, &db, sid);
    let denied = audit.iter().any(|e| {
        e["kind"] == "tool_call"
            && e["payload"]["error"]["kind"] == "denied"
    });
    assert!(denied, "expected denied tool_call audit: {audit:?}");

    // 问答模式尝试读取：空授权集同样拒绝。
    let dir2 = workspace("assistant-ask-gate");
    let mock2 = MockOpenAi::start(vec![
        completion("", Some(("fs_read", json!({"path": "calc.py"})))),
        completion("已回答\nREVIEW:PASS", None),
    ]);
    let cfg2 = config_at(&dir2, mock2.port);
    let db2 = dir2.join("Data").join("ask.db");
    let mut args2 = vec!["run".into(), "--mode".into(), "ask".into(), "--yes".into(), "--json".into(), "--goal".into(), "ask".into()];
    args2.extend(base_args(&dir2, &cfg2, &db2));
    let (code2, stdout2, _) = run_cli(&dir2, &args2);
    assert_eq!(code2, 0);
    assert!(stdout2.contains("not authorized"), "expected permission denial: {stdout2}");

    // 非法模式参数返回用法错误。
    let mut args3 = vec!["run".into(), "--mode".into(), "bogus".into(), "--goal".into(), "x".into()];
    args3.extend(base_args(&dir2, &cfg2, &db2));
    let (code3, _, stderr3) = run_cli(&dir2, &args3);
    assert_eq!(code3, 2);
    assert!(stderr3.contains("invalid --mode"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}
