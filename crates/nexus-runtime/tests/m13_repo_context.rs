//! M13 确定性 RepoMap、变更影响分析与增量验证计划集成测试。
//! 模型端点全部指向本地 MockServer，零外网；不执行任何真实构建或写文件命令。

mod common;

use std::fs;
use std::sync::Arc;

use common::{MockResponse, MockServer, TempWorkspace, audit_entries, chat_body, local_config};
use nexus_protocol::{ApprovalPolicy, Constraints, ResultStatus};
use nexus_runtime::{AdaptiveOptions, PolicyGate, RoleTable, Runtime, RuntimeConfig};
use nexus_store::Store;
use nexus_tools::{HostConfig, ToolHost};

fn make_runtime(store: Arc<Store>, server_url: &str, ws: &TempWorkspace) -> Runtime {
    Runtime::new(
        store.clone(),
        Arc::new(
            nexus_model::Router::new(
                &local_config(server_url),
                Some(store.clone()),
                nexus_model::PriceTable::default(),
            )
            .expect("router with local tier"),
        ),
        Arc::new(ToolHost::new(HostConfig::default())),
        Arc::new(PolicyGate::auto_approve()),
        RoleTable::new(),
        RuntimeConfig {
            workspace_root: ws.root.clone(),
            ..Default::default()
        },
    )
}

fn seed_workspace(ws: &TempWorkspace) {
    let files = [
        (
            "crates/nexus-runtime/src/codemap.rs",
            "pub fn index_workspace() {}\npub fn context_summary() {}\n",
        ),
        (
            "crates/nexus-runtime/src/planner.rs",
            "use crate::codemap::index_workspace;\npub struct DynamicPlanner;\npub fn select_plan() {}\n",
        ),
        (
            "crates/nexus-runtime/src/runtime.rs",
            "use crate::planner::DynamicPlanner;\npub struct Runtime;\n",
        ),
        (
            "crates/nexus-store/src/migrate.rs",
            "pub fn run() {}\n",
        ),
    ];
    for (rel, body) in files {
        let path = ws.root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, body).expect("write fixture");
    }
    let ignored = ws.root.join("target/debug/generated.rs");
    fs::create_dir_all(ignored.parent().expect("parent")).expect("mkdir ignored");
    fs::write(&ignored, "pub fn ignored() {}\n").expect("write ignored");
}

/// 研发类目标建立本地 RepoMap、计算反向依赖影响与定向验证计划，并注入模型上下文。
#[test]
fn m13_coding_goal_indexes_repo_and_injects_verification_plan() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m13-01");
    seed_workspace(&ws);
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let rec = requests.clone();
    let server = MockServer::start(move |req| {
        rec.lock().unwrap().push(req.body.clone());
        let content = if req.body.contains("核对需求、代码改动与测试证据") {
            "REVIEW:PASS 已核对测试证据"
        } else {
            "已完成阶段交付"
        };
        MockResponse::json(200, chat_body(content, 10, 8))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "修复 crates/nexus-runtime/src/codemap.rs 的索引问题",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false,
                max_replans: 0,
                ..Default::default()
            },
        )
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);

    let indexed = store.list_repo_files(None, 50).expect("list repo files");
    assert_eq!(indexed.len(), 4, "target/ must be skipped");
    assert!(indexed.iter().any(|f| f.path == "crates/nexus-runtime/src/codemap.rs" && f.symbols.contains(&"index_workspace".to_owned())));
    assert!(indexed.iter().any(|f| f.path == "crates/nexus-runtime/src/planner.rs" && f.imports.iter().any(|i| i.contains("codemap"))));

    let audits = audit_entries(&store, &outcome.code);
    let map = audits
        .iter()
        .find(|e| e.kind == "adaptive.repo_map")
        .expect("repo_map audit");
    assert_eq!(map.payload["files"], 4);
    assert_eq!(map.payload["indexed"], 4);
    let ctx = audits
        .iter()
        .find(|e| e.kind == "adaptive.coding_context")
        .expect("coding_context audit");
    assert_eq!(ctx.payload["changed"][0], "crates/nexus-runtime/src/codemap.rs");
    assert!(ctx.payload["impacted"].as_array().unwrap().iter().any(|v| v == "crates/nexus-runtime/src/planner.rs"));
    assert!(ctx.payload["verification"].as_array().unwrap().iter().any(|v| v == "cargo test -p nexus-runtime"));
    assert!(!ctx.payload["reasons"].as_array().unwrap().is_empty());

    let changes = store
        .list_change_sets(Some(&outcome.code), None, 20)
        .expect("list change sets");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].status, "completed");
    assert_eq!(changes[0].round, 1);
    assert!(changes[0].verification.contains(&"cargo test -p nexus-runtime".to_owned()));
    assert_eq!(outcome.change_sets.len(), 1);
    assert_eq!(outcome.change_sets[0].status, "completed");

    let bodies = requests.lock().unwrap();
    assert!(bodies.iter().any(|b| b.contains("[代码库 RepoMap]")), "RepoMap not injected");
    assert!(bodies.iter().any(|b| b.contains("[变更影响与验证计划]")), "verification plan not injected");
    assert!(bodies.iter().any(|b| b.contains("cargo test -p nexus-runtime")), "targeted test command not injected");
}

/// 非研发类目标不建立代码库索引、不生成变更集。
#[test]
fn m13_non_coding_goal_skips_repo_context() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m13-02");
    seed_workspace(&ws);
    let server = MockServer::start(|_req| {
        MockResponse::json(200, chat_body("REVIEW:PASS 已核对证据", 10, 8))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "总结一下本周的日程安排",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false,
                max_replans: 0,
                ..Default::default()
            },
        )
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert!(store.list_repo_files(None, 20).expect("files").is_empty());
    assert!(store.list_change_sets(None, None, 20).expect("changes").is_empty());
    assert!(outcome.change_sets.is_empty());
    let audits = audit_entries(&store, &outcome.code);
    assert!(!audits.iter().any(|e| e.kind == "adaptive.repo_map"));
    assert!(!audits.iter().any(|e| e.kind == "adaptive.coding_context"));
}

/// 显式关闭 repo_context 后，研发类目标不建索引、不改账本。
#[test]
fn m13_repo_context_option_can_be_disabled() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m13-03");
    seed_workspace(&ws);
    let server = MockServer::start(|_req| {
        MockResponse::json(200, chat_body("REVIEW:PASS 已核对证据", 10, 8))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "修复 crates/nexus-runtime/src/codemap.rs 的索引问题",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false,
                max_replans: 0,
                repo_context: false,
                ..Default::default()
            },
        )
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert!(store.list_repo_files(None, 20).expect("files").is_empty());
    assert!(outcome.change_sets.is_empty());
    let audits = audit_entries(&store, &outcome.code);
    assert!(!audits.iter().any(|e| e.kind == "adaptive.repo_map"));
}
