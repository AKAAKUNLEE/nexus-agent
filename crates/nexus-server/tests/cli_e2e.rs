//! CLI 进程级测试（T7-C）：spawn 真实 `nexus-server` 二进制，覆盖
//! `--yes` 端到端、交互审批（批准 / EOF 拒绝）与查询类命令输出。
//!
//! 模型端点由测试内 MockServer 提供，配置经 `--config` 指向临时 TOML，
//! 数据库与工作区全部落在临时目录（Drop 自动清理）。

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};

use common::{
    MockResponse, MockServer, TempWorkspace, audit_entries, chat_body, kernel, scripted,
    write_card, write_config,
};
use nexus_protocol::ApprovalPolicy;
use serde_json::Value;

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("stdout is not json: {err}\nstdout={}", text(&output.stdout)))
}

/// `run` 的完整参数（--yes 与非交互场景共用）。
fn run_args(
    card_file: &Path,
    db: &Path,
    workspace: &Path,
    config: &Path,
    extra: &[&str],
) -> Vec<String> {
    let mut args = vec![
        "run".to_owned(),
        "--card".to_owned(),
        card_file.to_string_lossy().into_owned(),
        "--db".to_owned(),
        db.to_string_lossy().into_owned(),
        "--workspace".to_owned(),
        workspace.to_string_lossy().into_owned(),
        "--config".to_owned(),
        config.to_string_lossy().into_owned(),
    ];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

#[test]
fn run_with_yes_executes_end_to_end() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("CLI OK", 5, 3),
    )]));
    let ws = TempWorkspace::new("cli-run");
    let config = write_config(&ws.root, &server.url);
    let card_file = write_card(&ws.root, "T-CLI-YES", ApprovalPolicy::Never);
    let db = ws.root.join("nexus.db");

    let args = run_args(&card_file, &db, &ws.root, &config, &["--yes"]);
    let output = kernel().args(&args).output().expect("spawn kernel");

    assert!(
        output.status.success(),
        "exit={:?} stderr={}",
        output.status.code(),
        text(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["result"]["status"], "done");
    assert_eq!(value["result"]["code"], "T-CLI-YES");
    assert_eq!(value["result"]["usage"]["tokens_in"], 5);
    // 摘要走 stderr，stdout 只有 RESULT-BLOCK。
    let stderr = text(&output.stderr);
    assert!(stderr.contains("task T-CLI-YES done:"), "{stderr}");
    assert!(stderr.contains("plan_approval=approved"), "{stderr}");
    assert!(db.is_file(), "database should live at --db path");
    assert_eq!(server.request_count(), 1);

    // Never 策略：计划审批由策略自动放行（actor=policy，仍留痕）。
    let store = nexus_store::Store::open(&db).expect("open store");
    let decision = audit_entries(&store, "T-CLI-YES")
        .into_iter()
        .find(|entry| entry.kind == "approval_decision")
        .expect("approval_decision");
    assert_eq!(decision.actor.as_deref(), Some("policy"));
    assert_eq!(decision.payload["approved"], true);
}

#[test]
fn run_interactive_approval_accepts_yes() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("APPROVED", 7, 4),
    )]));
    let ws = TempWorkspace::new("cli-approve");
    let config = write_config(&ws.root, &server.url);
    let card_file = write_card(&ws.root, "T-CLI-OK", ApprovalPolicy::Always);
    let db = ws.root.join("nexus.db");

    let args = run_args(&card_file, &db, &ws.root, &config, &[]);
    let mut child = kernel()
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kernel");
    {
        let mut stdin = child.stdin.take().expect("stdin pipe");
        stdin.write_all(b"y\n").expect("write answer");
    }
    let output = child.wait_with_output().expect("wait kernel");

    assert!(
        output.status.success(),
        "exit={:?} stderr={}",
        output.status.code(),
        text(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["result"]["status"], "done");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("[approval] plan"), "{stderr}");
    assert!(stderr.contains("plan_approval=approved"), "{stderr}");

    // 审批留痕：请求 + 决定（actor=cli，approved=true）。
    let store = nexus_store::Store::open(&db).expect("open store");
    let entries = audit_entries(&store, "T-CLI-OK");
    let kinds: Vec<&str> = entries.iter().map(|e| e.kind.as_str()).collect();
    assert!(kinds.contains(&"approval_requested"), "{kinds:?}");
    let decision = entries
        .iter()
        .find(|e| e.kind == "approval_decision")
        .expect("approval_decision");
    assert_eq!(decision.payload["approved"], true);
    assert_eq!(decision.actor.as_deref(), Some("cli"));
}

#[test]
fn run_interactive_approval_denies_on_stdin_eof() {
    // 空脚本：一旦触达模型即 500，用来证明计划被拒前不应有模型调用。
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("cli-deny");
    let config = write_config(&ws.root, &server.url);
    let card_file = write_card(&ws.root, "T-CLI-NO", ApprovalPolicy::Always);
    let db = ws.root.join("nexus.db");

    let args = run_args(&card_file, &db, &ws.root, &config, &[]);
    let output = kernel()
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn kernel");

    // 计划被拒 → exit 1（任务置 cancelled，非用法错误）。
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr={}",
        text(&output.stderr)
    );
    assert!(
        text(&output.stderr).contains("plan approval rejected"),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(server.request_count(), 0, "model must not be reached");
    assert!(
        output.stdout.is_empty(),
        "stdout must stay clean on rejection"
    );

    let store = nexus_store::Store::open(&db).expect("open store");
    let entries = audit_entries(&store, "T-CLI-NO");
    let decision = entries
        .iter()
        .find(|e| e.kind == "approval_decision")
        .expect("approval_decision");
    assert_eq!(decision.payload["approved"], false);
    assert_eq!(decision.actor.as_deref(), Some("cli"));
    assert_eq!(
        store
            .list_tasks(None)
            .expect("list tasks")
            .iter()
            .find(|t| t.code == "T-CLI-NO")
            .map(|t| t.status.as_str()),
        Some("cancelled")
    );
}

#[test]
fn run_rejects_bad_card_and_missing_file() {
    let ws = TempWorkspace::new("cli-badcard");
    let bad = ws.root.join("bad.json");
    std::fs::write(&bad, "{not json").expect("write bad card");

    let output = kernel()
        .args(["run", "--card", &bad.to_string_lossy()])
        .output()
        .expect("spawn kernel");
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("invalid task card"));

    let missing = ws.root.join("missing.json");
    let output = kernel()
        .args(["run", "--card", &missing.to_string_lossy()])
        .output()
        .expect("spawn kernel");
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("read card"));

    // 缺 --card → 用法错误。
    let output = kernel().arg("run").output().expect("spawn kernel");
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("--card"));
}

// ---------------------------------------------------------------------------
// status / audit / tools
// ---------------------------------------------------------------------------

#[test]
fn query_commands_emit_json_without_model_config() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("QUERY", 4, 2),
    )]));
    let ws = TempWorkspace::new("cli-query");
    let config = write_config(&ws.root, &server.url);
    let card_file = write_card(&ws.root, "T-CLI-Q", ApprovalPolicy::Never);
    let db = ws.root.join("nexus.db");

    let args = run_args(&card_file, &db, &ws.root, &config, &["--yes"]);
    let output = kernel().args(&args).output().expect("spawn kernel");
    assert!(output.status.success(), "{}", text(&output.stderr));

    // status：状态 + 子任务明细。
    let output = kernel()
        .args(["status", "T-CLI-Q", "--db", &db.to_string_lossy()])
        .output()
        .expect("spawn status");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let value = json_of(&output);
    assert_eq!(value["code"], "T-CLI-Q");
    assert_eq!(value["status"], "done");
    assert_eq!(value["subtasks"][0]["subtask_id"], "s1");
    assert_eq!(value["subtasks"][0]["status"], "done");

    // audit：账本可读（含 task_finished）。
    let output = kernel()
        .args([
            "audit",
            "T-CLI-Q",
            "--db",
            &db.to_string_lossy(),
            "--limit",
            "500",
        ])
        .output()
        .expect("spawn audit");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let value = json_of(&output);
    let kinds: Vec<&str> = value["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind"))
        .collect();
    assert!(kinds.contains(&"task_finished"), "{kinds:?}");
    assert_eq!(value["count"], kinds.len());

    // tools：内置工具清单（无需模型配置，也不读库）。
    let output = kernel().arg("tools").output().expect("spawn tools");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let value = json_of(&output);
    let tools = value["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 5);
    assert!(tools[0]["permissions"].is_object());
    assert!(tools[0]["input_schema"]["type"] == "object");

    // 未知任务码 → exit 1 + 明确错误。
    let output = kernel()
        .args(["status", "GONE", "--db", &db.to_string_lossy()])
        .output()
        .expect("spawn status");
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("task not found"));
}

// ---------------------------------------------------------------------------
// bundle export / import / verify（M2）
// ---------------------------------------------------------------------------

#[test]
fn bundle_export_import_verify_roundtrip() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("BUNDLE OK", 5, 3),
    )]));
    let ws = TempWorkspace::new("cli-bundle");
    let config = write_config(&ws.root, &server.url);
    let card_file = write_card(&ws.root, "T-BUNDLE", ApprovalPolicy::Never);
    let db1 = ws.root.join("db1").join("nexus.db");
    let db2 = ws.root.join("db2").join("nexus.db");
    let bundle_file = ws.root.join("task.bundle.json");

    let run = kernel()
        .args(run_args(&card_file, &db1, &ws.root, &config, &["--yes"]))
        .output()
        .expect("spawn run");
    assert!(run.status.success(), "{}", text(&run.stderr));

    // export -> 文件
    let out = kernel()
        .args([
            "bundle",
            "export",
            "T-BUNDLE",
            "--db",
            &db1.to_string_lossy(),
            "--out",
            &bundle_file.to_string_lossy(),
        ])
        .output()
        .expect("spawn bundle export");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(bundle_file.is_file());

    // verify
    let out = kernel()
        .args(["bundle", "verify", &bundle_file.to_string_lossy()])
        .output()
        .expect("spawn bundle verify");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let verified = json_of(&out);
    assert_eq!(verified["task_code"], "T-BUNDLE");
    assert_eq!(verified["task_status"], "done");
    let fp_src = verified["fingerprint"].as_str().expect("fingerprint");

    // 目标库先写入无关噪声审计，再导入：seq 平移但语义指纹不变
    std::fs::create_dir_all(db2.parent().expect("db2 parent")).expect("create db2 dir");
    let dst_store = nexus_store::Store::open(&db2).expect("open db2");
    dst_store.insert_task(&nexus_protocol::TaskCard {
        protocol_version: nexus_protocol::PROTOCOL_VERSION.into(),
        code: "NOISE".into(),
        goal: "noise".into(),
        dag: vec![nexus_protocol::SubTask {
            id: "s1".into(),
            role: nexus_protocol::Role::Executor,
            depends_on: vec![],
            input: String::new(),
            budget: Default::default(),
        }],
        constraints: Default::default(),
        approval_policy: Default::default(),
        context_refs: vec![],
    })
    .expect("insert noise task");
    for _ in 0..3 {
        dst_store
            .append_audit("noise", Some("NOISE"), None, None, &serde_json::json!({}))
            .expect("append noise");
    }

    let out = kernel()
        .args([
            "bundle",
            "import",
            &bundle_file.to_string_lossy(),
            "--db",
            &db2.to_string_lossy(),
        ])
        .output()
        .expect("spawn bundle import");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(json_of(&out)["fingerprint"], fp_src);

    // 从目标库重新导出，stdout JSON 指纹与源文件一致
    let out = kernel()
        .args(["bundle", "export", "T-BUNDLE", "--db", &db2.to_string_lossy()])
        .output()
        .expect("spawn re-export");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let re = json_of(&out);
    assert_eq!(nexus_protocol::bundle_fingerprint(&serde_json::from_value(re.clone()).unwrap()), fp_src);
    assert_eq!(re["task_status"], "done");

    // 损坏的任务包 → exit 2
    let bad = ws.root.join("bad.bundle.json");
    std::fs::write(&bad, r#"{"bundle_version":"v9"}"#).expect("write bad bundle");
    let out = kernel()
        .args(["bundle", "verify", &bad.to_string_lossy()])
        .output()
        .expect("spawn bad verify");
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn usage_and_unknown_command_exit_two() {
    let output = kernel().output().expect("spawn kernel");
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("usage"));

    let output = kernel().arg("nope").output().expect("spawn kernel");
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("unknown command"));

    // status 缺任务码 → 用法错误。
    let output = kernel().arg("status").output().expect("spawn status");
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("task code"));
}

#[test]
fn version_flag_prints_version() {
    let output = kernel().arg("--version").output().expect("spawn kernel");
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    assert!(stdout.starts_with("nexus-server "), "{stdout}");
    // 与协议层常量同源（避免两处漂移）。
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")), "{stdout}");
}

#[test]
fn candidates_command_prints_plan_candidate_ledger() {
    let ws = TempWorkspace::new("cli-candidates");
    let db = ws.root.join("nexus.db");
    {
        let store = nexus_store::Store::open(&db).unwrap();
        store
            .save_plan_candidates(&[nexus_store::PlanCandidateInput {
                id: "cand-cli-1".into(),
                task_code: "T-CLI".into(),
                round: 1,
                strategy: "coding".into(),
                dag: serde_json::json!([{"id": "requirements"}]),
                score: 2.0,
                reasons: vec!["研发闭环含独立测试验证阶段".into()],
                selected: true,
                tenant_id: String::new(),
            }])
            .unwrap();
    }
    let out = kernel()
        .args(["candidates", "--db", db.to_str().unwrap(), "--code", "T-CLI"])
        .output()
        .expect("spawn candidates");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let value = json_of(&out);
    assert_eq!(value["count"], 1);
    assert_eq!(value["candidates"][0]["id"], "cand-cli-1");
    assert_eq!(value["candidates"][0]["selected"], true);
}

#[test]
fn codemap_and_changes_commands_print_ledgers() {
    let ws = TempWorkspace::new("cli-codemap");
    let db = ws.root.join("nexus.db");
    let root = ws.root.join("repo");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("lib.rs"), "pub fn index_repo() {}\n").unwrap();
    {
        let store = nexus_store::Store::open(&db).unwrap();
        store
            .save_change_set(&nexus_store::ChangeSetInput {
                id: "cs-cli-1".into(),
                task_code: "T-CLI".into(),
                round: 1,
                files: vec!["src/lib.rs".into()],
                impact: vec!["src/main.rs".into()],
                verification: vec!["cargo test -p nexus-runtime".into()],
                status: "completed".into(),
                tenant_id: String::new(),
            })
            .unwrap();
    }
    let out = kernel()
        .args([
            "codemap",
            "--db",
            db.to_str().unwrap(),
            "--workspace",
            root.to_str().unwrap(),
        ])
        .output()
        .expect("spawn codemap");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let value = json_of(&out);
    assert_eq!(value["count"], 1);
    assert_eq!(value["files"][0]["path"], "src/lib.rs");
    assert_eq!(value["files"][0]["symbols"][0], "index_repo");

    let out = kernel()
        .args(["changes", "--db", db.to_str().unwrap(), "--code", "T-CLI"])
        .output()
        .expect("spawn changes");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let value = json_of(&out);
    assert_eq!(value["count"], 1);
    assert_eq!(value["changes"][0]["id"], "cs-cli-1");
    assert_eq!(value["changes"][0]["status"], "completed");
}
