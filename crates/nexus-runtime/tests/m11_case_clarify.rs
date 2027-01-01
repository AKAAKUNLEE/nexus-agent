//! M11 案例推理与主动澄清闭环集成测试：模型端点全部指向本地 MockServer，零外网。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{MockResponse, MockServer, TempWorkspace, audit_entries, chat_body, local_config};
use nexus_protocol::{ApprovalPolicy, Constraints, ResultStatus};
use nexus_runtime::{AdaptiveOptions, PolicyGate, RoleTable, Runtime, RuntimeConfig};
use nexus_store::{
    AgentCaseInput, CASE_OUTCOME_FAILURE, CASE_OUTCOME_SUCCESS, CASE_SCOPE_GLOBAL,
    CASE_SCOPE_TENANT, FEEDBACK_OUTCOME_FAILURE, FEEDBACK_OUTCOME_SUCCESS, FEEDBACK_TARGET_CASE,
    Store,
};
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

/// 模糊目标生成澄清问题与显式假设，假设进入计划审计与子任务上下文，并沉淀案例。
#[test]
fn m11_vague_goal_clarifies_and_injects_assumptions() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m11-01");
    let server = MockServer::start(|_req| {
        MockResponse::json(200, chat_body("REVIEW:PASS 已按假设完成交付", 10, 8))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "优化一下这个",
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
    assert_eq!(outcome.clarifications.len(), 3);
    assert_eq!(outcome.cases_distilled.len(), 1);

    let audits = audit_entries(&store, &outcome.code);
    let clarify = audits
        .iter()
        .find(|e| e.kind == "adaptive.clarify")
        .expect("clarify audit");
    assert_eq!(clarify.payload["clarifications"].as_array().unwrap().len(), 3);
    let plan = audits
        .iter()
        .find(|e| e.kind == "adaptive.plan")
        .expect("plan audit");
    assert!(!plan.payload["assumptions"].as_array().unwrap().is_empty());

    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.body.contains("目标假设")),
        "显式假设应进入子任务模型上下文"
    );

    let case = &outcome.cases_distilled[0];
    assert_eq!(case.outcome, CASE_OUTCOME_SUCCESS);
    assert_eq!(case.clarifications.len(), 3);
    assert_eq!(case.assumptions.len(), 3);
    assert!(case.dag_pattern.is_array());
}

/// 历史案例在规划时按相似度命中，成功提权、失败降权，且全量落反馈账。
#[test]
fn m11_case_reused_in_plan_and_weighted_by_feedback() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    store
        .save_agent_case(AgentCaseInput {
            id: "case-seed".into(),
            goal: "检查服务健康并输出报告".into(),
            tags: vec!["检查".into(), "健康".into()],
            outcome: CASE_OUTCOME_SUCCESS.into(),
            clarifications: vec![],
            assumptions: vec!["按最小可验证交付执行".into()],
            dag_pattern: serde_json::json!([{"id": "research", "role": "researcher"}]),
            lesson: "先只读诊断再输出报告".into(),
            scope: CASE_SCOPE_GLOBAL.into(),
            tenant_id: String::new(),
        })
        .expect("seed case");

    let ws = TempWorkspace::new("m11-02");
    let fail = Arc::new(AtomicBool::new(true));
    let flag = fail.clone();
    let server = MockServer::start(move |_req| {
        if flag.load(Ordering::SeqCst) {
            MockResponse::json(200, chat_body("REVIEW:PASS 已完成检查", 10, 8))
        } else {
            MockResponse::json(500, "{\"error\":\"simulated outage\"}")
        }
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let options = AdaptiveOptions {
        allow_llm_plan: false,
        max_replans: 0,
        ..Default::default()
    };

    let ok = rt
        .run_adaptive(
            "检查服务健康并输出报告",
            Constraints::default(),
            ApprovalPolicy::Never,
            &options,
        )
        .expect("success run");
    assert_eq!(ok.status, ResultStatus::Done);
    let plan = audit_entries(&store, &ok.code)
        .into_iter()
        .find(|e| e.kind == "adaptive.plan")
        .expect("plan audit");
    assert_eq!(plan.payload["cases"][0], "case-seed");
    let card = store.get_task(&ok.code).expect("task card");
    assert!(card.context_refs.contains(&"case:case-seed".to_owned()));

    let feedback = store
        .list_agent_feedback(None, Some(FEEDBACK_TARGET_CASE), None, 50)
        .expect("feedback");
    assert_eq!(feedback.len(), 1);
    assert_eq!(feedback[0].outcome, FEEDBACK_OUTCOME_SUCCESS);
    assert!(feedback[0].delta > 0.0);
    let cases = store.list_agent_cases(None, None, 20).expect("cases");
    let seed = cases.iter().find(|c| c.id == "case-seed").unwrap();
    assert_eq!(seed.hits, 1);
    assert!((seed.score - 1.15).abs() < 1e-6);

    fail.store(false, Ordering::SeqCst);
    let failed = rt
        .run_adaptive(
            "检查服务健康并输出报告",
            Constraints::default(),
            ApprovalPolicy::Never,
            &options,
        )
        .expect("failed run");
    assert_eq!(failed.status, ResultStatus::Failed);
    let cases = store.list_agent_cases(None, None, 20).expect("cases");
    let seed = cases.iter().find(|c| c.id == "case-seed").unwrap();
    assert!((seed.score - 0.8).abs() < 1e-6);
    let feedback = store
        .list_agent_feedback(None, Some(FEEDBACK_TARGET_CASE), None, 50)
        .expect("feedback");
    assert_eq!(feedback.len(), 3);
    assert_eq!(
        feedback
            .iter()
            .filter(|f| f.outcome == FEEDBACK_OUTCOME_FAILURE)
            .count(),
        2,
        "失败轮命中种子案例与首轮沉淀案例，两者均降权"
    );
}

/// 失败轨迹沉淀 failure 案例；租户作用域下的案例检索严格隔离。
#[test]
fn m11_failure_case_distilled_and_tenant_scoped() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m11-03");
    let server = MockServer::start(|_req| MockResponse::json(500, "{\"error\":\"always down\"}"));
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "检查服务健康并输出报告",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false,
                max_replans: 0,
                memory_scope: "tenant".into(),
                tenant_id: "t-alpha".into(),
                ..Default::default()
            },
        )
        .expect("failed run");
    assert_eq!(outcome.status, ResultStatus::Failed);
    assert!(outcome.clarifications.is_empty());
    assert_eq!(outcome.cases_distilled.len(), 1);
    let case = &outcome.cases_distilled[0];
    assert_eq!(case.outcome, CASE_OUTCOME_FAILURE);
    assert_eq!(case.scope, CASE_SCOPE_TENANT);
    assert_eq!(case.tenant_id, "t-alpha");

    let alpha = store.match_agent_cases("检查服务健康", Some("t-alpha"), 5).unwrap();
    assert_eq!(alpha.len(), 1);
    let beta = store.match_agent_cases("检查服务健康", Some("t-beta"), 5).unwrap();
    assert!(beta.is_empty());
}
