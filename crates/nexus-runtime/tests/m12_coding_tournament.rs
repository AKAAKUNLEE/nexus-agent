//! M12 多候选计划博弈、假设证据自批评与 Coding Agent 研发闭环集成测试。
//! 模型端点全部指向本地 MockServer，零外网。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{MockResponse, MockServer, TempWorkspace, audit_entries, chat_body, local_config};
use nexus_protocol::{ApprovalPolicy, Constraints, ResultStatus};
use nexus_runtime::{AdaptiveOptions, CODING_PHASES, PolicyGate, RoleTable, Runtime, RuntimeConfig};
use nexus_store::{
    AgentCaseInput, CASE_OUTCOME_FAILURE, CASE_OUTCOME_SUCCESS, CASE_SCOPE_GLOBAL, Store,
};
use nexus_tools::{HostConfig, ToolHost};
use serde_json::json;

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

/// 研发类目标进入「需求→设计→编码→测试→验收」五阶段闭环，且候选与审计落账。
#[test]
fn m12_coding_goal_selects_five_phase_loop_and_audit() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m12-01");
    let server = MockServer::start(|req| {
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
            "实现健康检查脚本并补充日志",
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
    assert_eq!(outcome.runs[0].report.total, 5, "audits={:?}", audit_entries(&store, &outcome.code).iter().filter(|e| e.kind == "adaptive.plan_select").map(|e| e.payload.clone()).collect::<Vec<_>>());

    let card = store.get_task(&outcome.code).expect("task card");
    let ids: Vec<&str> = card.dag.iter().map(|st| st.id.as_str()).collect();
    assert_eq!(ids, CODING_PHASES);

    let audits = audit_entries(&store, &outcome.code);
    let select = audits
        .iter()
        .find(|e| e.kind == "adaptive.plan_select")
        .expect("plan_select audit");
    assert_eq!(select.payload["strategy"], "coding");
    assert!(select.payload["candidates"].as_array().unwrap().len() >= 2);
    let loop_audit = audits
        .iter()
        .find(|e| e.kind == "adaptive.coding_loop")
        .expect("coding_loop audit");
    assert_eq!(loop_audit.payload["verification"], true);
    assert_eq!(loop_audit.payload["phases"].as_array().unwrap().len(), 5);

    let candidates = store
        .list_plan_candidates(Some(&outcome.code), None, 20)
        .expect("candidates");
    assert!(candidates.iter().any(|c| c.selected && c.strategy == "coding"));
    assert_eq!(outcome.candidates.len(), 1);
    assert!(outcome.critique_gaps.is_empty());
}

/// 历史案例结构匹配影响候选评分，择优结果落账且案例权重随成败反馈升降。
#[test]
fn m12_candidate_tournament_scores_case_patterns() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    store
        .save_agent_case(AgentCaseInput {
            id: "case-lean-win".into(),
            goal: "检查服务健康并输出报告".into(),
            tags: vec!["检查".into(), "健康".into()],
            outcome: CASE_OUTCOME_SUCCESS.into(),
            clarifications: vec![],
            assumptions: vec![],
            dag_pattern: json!([{"id": "deliver", "role": "executor"}, {"id": "review", "role": "reviewer"}]),
            lesson: "精简执行路径曾成功".into(),
            scope: CASE_SCOPE_GLOBAL.into(),
            tenant_id: String::new(),
        })
        .expect("seed success case");
    store
        .save_agent_case(AgentCaseInput {
            id: "case-baseline-fail".into(),
            goal: "检查服务健康并输出报告".into(),
            tags: vec!["检查".into(), "健康".into()],
            outcome: CASE_OUTCOME_FAILURE.into(),
            clarifications: vec![],
            assumptions: vec![],
            dag_pattern: json!([{"id": "research", "role": "researcher"}, {"id": "review", "role": "reviewer"}]),
            lesson: "先调研再评审曾失败".into(),
            scope: CASE_SCOPE_GLOBAL.into(),
            tenant_id: String::new(),
        })
        .expect("seed failure case");

    let ws = TempWorkspace::new("m12-02");
    let server = MockServer::start(|_req| {
        MockResponse::json(200, chat_body("REVIEW:PASS 已核对证据", 10, 8))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "检查服务健康并输出报告",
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

    let candidates = store
        .list_plan_candidates(Some(&outcome.code), None, 20)
        .expect("candidates");
    let selected = candidates.iter().find(|c| c.selected).expect("selected");
    assert_eq!(selected.strategy, "lean");
    assert!(selected.reasons.iter().any(|r| r.contains("case-lean-win")));
    assert!(candidates.iter().any(|c| c.strategy == "baseline" && !c.selected));
    assert!(candidates.iter().any(|c| c.score < selected.score));
}

/// 交付文本出现未决标记时触发有界证据复核，复核通过后收敛。
#[test]
fn m12_evidence_critique_triggers_bounded_repair() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m12-03");
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let server = MockServer::start(move |_req| {
        if c.fetch_add(1, Ordering::SeqCst) == 0 {
            MockResponse::json(200, chat_body("REVIEW:PASS 但部分结论未验证", 10, 8))
        } else {
            MockResponse::json(200, chat_body("REVIEW:PASS 已核对证据", 10, 8))
        }
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "优化一下这个",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false,
                max_replans: 1,
                ..Default::default()
            },
        )
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert_eq!(outcome.rounds, 2);
    assert!(!outcome.critique_gaps.is_empty());
    assert!(outcome.critique_gaps.iter().any(|g| g.contains("未验证")));
    assert_eq!(outcome.replans.len(), 1);
    assert_eq!(outcome.replans[0].trigger, "critique");

    let mut critiques = Vec::new();
    for run in &outcome.runs {
        critiques.extend(
            audit_entries(&store, &run.report.task_code)
                .into_iter()
                .filter(|e| e.kind == "adaptive.critique"),
        );
    }
    assert_eq!(critiques.len(), 2);
    assert_eq!(critiques[0].payload["verdict"], "gap");
    assert_eq!(critiques[1].payload["verdict"], "grounded");
}

/// Coding Agent 测试失败标记会被自批评捕获并触发复核。
#[test]
fn m12_coding_verification_failure_self_repairs() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m12-04");
    let review_calls = Arc::new(AtomicUsize::new(0));
    let rc = review_calls.clone();
    let server = MockServer::start(move |req| {
        if req.body.contains("核对需求、代码改动与测试证据") {
            let content = if rc.fetch_add(1, Ordering::SeqCst) == 0 {
                "REVIEW:PASS 但测试失败，证据不足"
            } else {
                "REVIEW:PASS 已通过全部测试并附证据"
            };
            MockResponse::json(200, chat_body(content, 10, 8))
        } else {
            MockResponse::json(200, chat_body("已完成阶段交付", 10, 8))
        }
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "修复登录接口 bug",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false,
                max_replans: 1,
                ..Default::default()
            },
        )
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert_eq!(outcome.rounds, 2);
    assert!(outcome.critique_gaps.iter().any(|g| g.contains("测试失败")), "gaps={:?} replans={:?}", outcome.critique_gaps, outcome.replans);
    let audits = audit_entries(&store, &outcome.base_code);
    assert!(audits.iter().any(|e| e.kind == "adaptive.coding_loop"));
    assert_eq!(outcome.replans[0].trigger, "critique");
}
