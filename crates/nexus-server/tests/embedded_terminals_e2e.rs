//! 无控制台 GUI 应用 + 内嵌多终端 + 低内存模式的端到端验收。

mod common;

use common::{MockOpenAi, base_args, config_at, http_json, http_text, run_ndjson, spawn_server, wait_for_listening_url, workspace};
use serde_json::{Value, json};

fn pe_subsystem(path: &std::path::Path) -> u16 {
    let data = std::fs::read(path).expect("read PE executable");
    assert_eq!(&data[..2], b"MZ", "not a PE executable: {path:?}");
    let pe = u32::from_le_bytes(data[0x3C..0x40].try_into().unwrap()) as usize;
    assert_eq!(&data[pe..pe + 4], b"PE\0\0", "invalid PE signature");
    let opt = pe + 24;
    let magic = u16::from_le_bytes(data[opt..opt + 2].try_into().unwrap());
    assert!(magic == 0x10B || magic == 0x20B, "unknown PE magic {magic:#x}");
    // PE32 与 PE32+ 的 OptionalHeader.Subsystem 均在偏移 68。
    let off = opt + 68;
    u16::from_le_bytes(data[off..off + 2].try_into().unwrap())
}

#[test]
fn gui_binary_is_windows_gui_subsystem() {
    let gui = std::path::Path::new(env!("CARGO_BIN_EXE_NexusAgent"));
    let cli = std::path::Path::new(env!("CARGO_BIN_EXE_nexus-server"));
    assert_eq!(pe_subsystem(gui), 2, "NexusAgent.exe must be GUI subsystem (no console window)");
    assert_eq!(pe_subsystem(cli), 3, "nexus-server.exe stays CUI for CLI/MCP/IDE");
}

#[test]
fn embedded_terminals_http_ui_compact_sandbox_and_audit() {
    let dir = workspace("embedded-terminals-http");
    let mock = MockOpenAi::start(vec![]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("term.db");
    let mut args = vec![
        "serve".into(),
        "--port".into(),
        "0".into(),
        "--no-open".into(),
        "--compact".into(),
        "--shell-allow".into(),
        "python,cmd,powershell,bash".into(),
    ];
    args.extend(base_args(&dir, &cfg, &db));
    let mut server = spawn_server(&dir, &args);
    let base = wait_for_listening_url(&mut server);

    // 1) 工作台 UI 同时具备多终端面板、代码编辑器与右侧固定对话助手。
    let html = http_text(&format!("{base}/"));
    for marker in [
        "id=\"terminalPane\"",
        "id=\"termTabs\"",
        "id=\"termOutput\"",
        "id=\"termForm\"",
        "id=\"termShell\"",
        "id=\"btnCompact\"",
        "id=\"editorPane\"",
        "id=\"codeArea\"",
        "#assistant{position:fixed",
        "普通模式",
        "计划模式",
        "问答模式",
    ] {
        assert!(html.contains(marker), "missing UI marker: {marker}");
    }

    let (code, doctor) = http_json("GET", &format!("{base}/api/doctor"), None);
    assert_eq!(code, 200);
    assert_eq!(doctor["embedded_terminals"], json!(true));
    assert_eq!(doctor["compact"], json!(true));
    let shells = doctor["terminal_shells"].as_array().unwrap();
    assert_eq!(shells.len(), 5);
    assert!(shells.contains(&json!("powershell")) && shells.contains(&json!("nexus")));

    // 2) 打开终端、执行内置与外部命令。
    let (code, t) = http_json(
        "POST",
        &format!("{base}/api/terminals/open"),
        Some(&json!({"shell": "python"})),
    );
    assert_eq!(code, 200, "open={t}");
    let id = t["id"].as_str().unwrap();
    assert_eq!(t["shell"], "python");

    let (code, out) = http_json(
        "POST",
        &format!("{base}/api/terminals/{id}/exec"),
        Some(&json!({"command": "print('nexus-terminal-ok')"})),
    );
    assert_eq!(code, 200, "exec={out}");
    assert!(out["stdout"].as_str().unwrap().contains("nexus-terminal-ok"), "out={out}");

    // 3) cd 被钉在工作区内；nexus 内置终端 run <goal> 启动自主循环。
    let (code, out) = http_json(
        "POST",
        &format!("{base}/api/terminals/{id}/exec"),
        Some(&json!({"command": "cd Config"})),
    );
    assert_eq!(code, 200);
    assert_eq!(out["cwd"], "Config");
    let (code, err) = http_json(
        "POST",
        &format!("{base}/api/terminals/{id}/exec"),
        Some(&json!({"command": "cd ..\\..\\escape"})),
    );
    assert_eq!(code, 400, "sandbox escape must be rejected: {err}");

    let (code, _) = http_json(
        "POST",
        &format!("{base}/api/terminals/{id}/shell"),
        Some(&json!({"shell": "nexus"})),
    );
    assert_eq!(code, 200);
    let (code, out) = http_json(
        "POST",
        &format!("{base}/api/terminals/{id}/exec"),
        Some(&json!({"command": "run 检查项目规则"})),
    );
    assert_eq!(code, 200, "nexus run={out}");
    assert!(out["stdout"].as_str().unwrap().contains("已启动自主循环会话"), "out={out}");

    // 4) 低内存模式上限：紧凑 4 个、标准 8 个，运行时可切换。
    let (code, state) = http_json(
        "POST",
        &format!("{base}/api/terminals/compact"),
        Some(&json!({"compact": false})),
    );
    assert_eq!(code, 200);
    assert_eq!(state["max_terminals"], 8);
    for _ in 0..7 {
        let (code, _) = http_json("POST", &format!("{base}/api/terminals/open"), None);
        assert_eq!(code, 200);
    }
    let (code, _) = http_json("POST", &format!("{base}/api/terminals/open"), None);
    assert_eq!(code, 400);
    let (code, state) = http_json(
        "POST",
        &format!("{base}/api/terminals/compact"),
        Some(&json!({"compact": true})),
    );
    assert_eq!(code, 200);
    assert_eq!(state["max_terminals"], 4);
    let (code, list) = http_json("GET", &format!("{base}/api/terminals"), None);
    assert_eq!(code, 200);
    assert_eq!(list["items"].as_array().unwrap().len(), 8);
    assert_eq!(list["compact"], json!(true));

    // 5) 只追加审计记录 terminal_exec。
    let sse = http_text(&format!("{base}/api/events/stream?limit=500"));
    let entries: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let execs: Vec<&Value> = entries.iter().filter(|e| e["kind"] == "terminal_exec").collect();
    assert!(execs.len() >= 3, "expected terminal_exec audit entries, got {}", execs.len());
    assert!(execs.iter().any(|e| e["payload"]["command"] == "cd Config"));
    assert!(execs.iter().any(|e| e["payload"]["command"] == "run 检查项目规则"));
    assert_eq!(execs[0]["actor"], json!("web"));

    let (code, closed) = http_json(
        "POST",
        &format!("{base}/api/terminals/{id}/close"),
        None,
    );
    assert_eq!(code, 200);
    assert_eq!(closed["closed"], json!(true));

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn embedded_terminals_ide_bridge_matches_workbench() {
    let dir = workspace("embedded-terminals-ide");
    let mock = MockOpenAi::start(vec![]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("ide-term.db");
    let mut args = vec!["ide".into()];
    args.extend(base_args(&dir, &cfg, &db));
    let frames = vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"workspace":dir}}),
        json!({"jsonrpc":"2.0","id":2,"method":"terminal/open","params":{"shell":"nexus"}}),
        json!({"jsonrpc":"2.0","id":3,"method":"terminal/exec","params":{"terminalId":"t1","command":"pwd"}}),
        json!({"jsonrpc":"2.0","id":4,"method":"terminal/list","params":{}}),
        json!({"jsonrpc":"2.0","id":5,"method":"terminal/close","params":{"terminalId":"t1"}}),
        json!({"jsonrpc":"2.0","id":6,"method":"shutdown","params":{}}),
    ];
    let (code, responses, stderr) = run_ndjson(&dir, &args, &frames);
    assert_eq!(code, 0, "stderr={stderr}");
    let by_id = |id: i64| -> Value {
        responses
            .iter()
            .find(|v| v["id"] == id)
            .unwrap_or_else(|| panic!("missing response for id {id}: {responses:?}"))
            .clone()
    };
    assert_eq!(by_id(1)["result"]["capabilities"]["embeddedTerminals"], json!(true));
    assert_eq!(by_id(2)["result"]["id"], json!("t1"));
    assert_eq!(by_id(3)["result"]["exit_code"], json!(0));
    assert_eq!(by_id(4)["result"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(by_id(5)["result"]["closed"], json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}
