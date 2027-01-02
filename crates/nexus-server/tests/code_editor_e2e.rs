//! 内置代码编辑器的 HTTP / IDE 端到端验收：文件树、读写、沙箱与审计。

mod common;

use common::{
    CALC_BUGGY, CALC_FIXED, MockOpenAi, base_args, config_at, http_json, http_json_with_token,
    http_text, run_ndjson, spawn_server, wait_for_listening_url, workspace,
};
use serde_json::{Value, json};

#[test]
fn code_editor_http_ui_and_sandbox() {
    let dir = workspace("code-editor-http");
    let mock = MockOpenAi::start(vec![]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("ui.db");
    let mut args = vec!["serve".into(), "--port".into(), "0".into(), "--no-open".into()];
    args.extend(base_args(&dir, &cfg, &db));
    let mut server = spawn_server(&dir, &args);
    let base = wait_for_listening_url(&mut server);

    // 1) 工作台 UI 同时具备编辑器与右侧固定对话助手 / 三模式。
    let html = http_text(&format!("{base}/"));
    for marker in [
        "id=\"editorPane\"",
        "id=\"fileTree\"",
        "id=\"codeArea\"",
        "id=\"highlight\"",
        "id=\"gutter\"",
        "id=\"tabs\"",
        "id=\"btnSave\"",
        "id=\"btnNewFile\"",
        "id=\"btnSendToChat\"",
        "Ctrl+S",
        "tok-kw",
        "#assistant{position:fixed",
        "普通模式",
        "计划模式",
        "问答模式",
    ] {
        assert!(html.contains(marker), "missing UI marker: {marker}");
    }

    let (code, doctor) = http_json("GET", &format!("{base}/api/doctor"), None);
    assert_eq!(code, 200);
    assert_eq!(doctor["code_editor"], json!(true));
    assert_eq!(doctor["editor_max_file_bytes"], json!(2 * 1024 * 1024));

    // 2) 文件树与读取：忽略构建产物与数据目录。
    std::fs::create_dir_all(dir.join("target")).unwrap();
    std::fs::write(dir.join("target").join("skip.o"), "binary").unwrap();
    let (code, files) = http_json("GET", &format!("{base}/api/files"), None);
    assert_eq!(code, 200);
    let paths: Vec<&str> = files
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert!(paths.contains(&"calc.py"));
    assert!(paths.contains(&"CLAUDE.md"));
    assert!(!paths.iter().any(|p| p.starts_with("target/") || p.starts_with("Data/")));

    let (code, content) = http_json(
        "GET",
        &format!("{base}/api/files/content?path=calc.py"),
        None,
    );
    assert_eq!(code, 200, "content={content}");
    assert_eq!(content["content"], json!(CALC_BUGGY));
    assert_eq!(content["language"], json!("python"));

    // 3) 保存与新建：内容落盘且写审计。
    let (code, saved) = http_json(
        "PUT",
        &format!("{base}/api/files/content"),
        Some(&json!({"path": "calc.py", "content": CALC_FIXED})),
    );
    assert_eq!(code, 200, "saved={saved}");
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_FIXED);

    let (code, created) = http_json(
        "POST",
        &format!("{base}/api/files/new"),
        Some(&json!({"path": "src/demo.rs", "content": "fn main() {}\n"})),
    );
    assert_eq!(code, 200, "created={created}");
    assert_eq!(created["language"], json!("rust"));
    assert_eq!(
        std::fs::read_to_string(dir.join("src").join("demo.rs")).unwrap(),
        "fn main() {}\n"
    );
    let (code, dup) = http_json(
        "POST",
        &format!("{base}/api/files/new"),
        Some(&json!({"path": "src/demo.rs", "content": ""})),
    );
    assert_eq!(code, 400, "dup={dup}");

    // 4) 沙箱：越界路径与数据库文件一律拒绝。
    std::fs::write(dir.parent().unwrap().join("nexus-editor-outside.txt"), "secret").ok();
    let (code, _) = http_json(
        "GET",
        &format!("{base}/api/files/content?path=..%2Fnexus-editor-outside.txt"),
        None,
    );
    assert_eq!(code, 400);
    let (code, _) = http_json(
        "PUT",
        &format!("{base}/api/files/content"),
        Some(&json!({"path": "../nexus-editor-outside.txt", "content": "hacked"})),
    );
    assert_eq!(code, 400);
    let (code, _) = http_json(
        "PUT",
        &format!("{base}/api/files/content"),
        Some(&json!({"path": "Data/ui.db", "content": "corrupt"})),
    );
    assert_eq!(code, 400);
    assert_eq!(http_json("GET", &format!("{base}/api/doctor"), None).0, 200);

    // 5) 只追加审计记录人工编辑（SSE 审计事件流）。
    let sse = http_text(&format!("{base}/api/events/stream?limit=500"));
    let entries: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let writes: Vec<&Value> = entries
        .iter()
        .filter(|e| e["kind"] == "editor_write")
        .collect();
    assert!(writes.iter().any(|e| e["payload"]["path"] == "calc.py"));
    assert!(writes.iter().any(|e| e["payload"]["path"] == "src/demo.rs"));
    assert!(writes.iter().all(|e| e["actor"] == "web" || e["actor"].is_null()));

    let _ = std::fs::remove_file(dir.parent().unwrap().join("nexus-editor-outside.txt"));
    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn code_editor_ide_bridge_matches_workbench() {
    let dir = workspace("code-editor-ide");
    let mock = MockOpenAi::start(vec![]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("ide.db");
    let mut args = vec!["ide".into()];
    args.extend(base_args(&dir, &cfg, &db));
    let frames = vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"workspace":dir}}),
        json!({"jsonrpc":"2.0","id":2,"method":"editor/list","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"editor/content","params":{"path":"calc.py"}}),
        json!({"jsonrpc":"2.0","id":4,"method":"editor/save","params":{"path":"calc.py","content":CALC_FIXED}}),
        json!({"jsonrpc":"2.0","id":5,"method":"editor/create","params":{"path":"src/note.py","content":"x = 1\n"}}),
        json!({"jsonrpc":"2.0","id":6,"method":"editor/content","params":{"path":"../escape.txt"}}),
        json!({"jsonrpc":"2.0","id":7,"method":"shutdown","params":{}}),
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
    assert_eq!(by_id(1)["result"]["capabilities"]["codeEditor"], json!(true));
    let list = by_id(2)["result"].as_array().unwrap().clone();
    assert!(list.iter().any(|e| e["path"] == "calc.py"));
    assert_eq!(by_id(3)["result"]["content"], json!(CALC_BUGGY));
    assert_eq!(by_id(4)["result"]["content"], json!(CALC_FIXED));
    assert_eq!(by_id(5)["result"]["language"], json!("python"));
    assert!(by_id(6)["error"].is_object(), "expected sandbox error: {}", by_id(6));
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_FIXED);
    assert_eq!(std::fs::read_to_string(dir.join("src").join("note.py")).unwrap(), "x = 1\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn code_editor_http_bearer_required_in_multi_tenant() {
    let dir = workspace("code-editor-tenant");
    let mock = MockOpenAi::start(vec![]);
    let cfg = config_at(&dir, mock.port);
    let db = dir.join("Data").join("tenant.db");
    let mut args = vec![
        "serve".into(),
        "--port".into(),
        "0".into(),
        "--no-open".into(),
        "--multi-tenant".into(),
    ];
    args.extend(base_args(&dir, &cfg, &db));
    let mut server = spawn_server(&dir, &args);
    let base = wait_for_listening_url(&mut server);

    let (code, _) = http_json("GET", &format!("{base}/api/files"), None);
    assert_eq!(code, 401);
    // 登录页仍可匿名加载，供前端填写 Bearer 令牌。
    assert!(http_text(&format!("{base}/")).contains("id=\"codeArea\""));
    // 未授权编辑不得落盘。
    let (code, _) = http_json_with_token(
        "PUT",
        &format!("{base}/api/files/content"),
        Some(&json!({"path": "calc.py", "content": "hacked"})),
        None,
    );
    assert_eq!(code, 401);
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_BUGGY);

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
