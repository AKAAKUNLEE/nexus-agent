//! M9 认知闭环集成测试：结构化自我反思、经审批计划模板复用与反思注入。
//! 模型端点全部指向本地 MockServer（OpenAI 兼容），零外网、零 API key。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{MockResponse, MockServer, TempWorkspace, audit_entries, chat_body, local_config};
use nexus_protocol::{ApprovalPolicy, Constraints, ResultStatus, TaskCard, PROTOCOL_VERSION, Role, SubTask};
use nexus_runtime::{AdaptiveOptions, PolicyGate, RoleTable, Runtime, RuntimeConfig};
use nexus_store::{Store, TEMPLATE_SCOPE_TENANT};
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

fn ok_server() -> MockServer {
    MockServer::start(|_| MockResponse::json(200, chat_body("REVIEW:PASS 验收通过", 10, 8)))
}

#[test]
fn m9_reflection_and_template_require_approval_then_reuse() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m9-01");
    let server = ok_server();
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let options = AdaptiveOptions {
        allow_llm_plan: false,
        distill_skills: false,
        ..Default::default()
    };

    let first = rt
        .run_adaptive("分析服务健康", Constraints::default(), ApprovalPolicy::Never, &options)
        .expect("first run");
    assert_eq!(first.status, ResultStatus::Done);
    assert_eq!(first.reflections.len(), 1);
    assert_eq!(first.reflections[0].verdict, "success");
    assert!(first.reflections[0].quality > 0.0);
    assert_eq!(first.templates_distilled.len(), 1);
    assert!(!first.templates_distilled[0].enabled, "模板必须待审批启用");

    let tpl_id = first.templates_distilled[0].id.clone();
    assert!(store
        .match_agent_plan_templates("分析服务健康", None, 5)
        .expect("match")
        .is_empty());

    let stored = store.list_agent_reflections(Some(&first.code), 10).expect("reflections");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].lesson, first.reflections[0].lesson);
    let audits = audit_entries(&store, &first.code);
    assert!(audits.iter().any(|e| e.kind == "adaptive.reflection"));

    assert!(store.set_agent_plan_template_enabled(&tpl_id, true).expect("enable"));
    let second = rt
        .run_adaptive("分析服务健康", Constraints::default(), ApprovalPolicy::Never, &options)
        .expect("second run");
    assert_eq!(second.status, ResultStatus::Done);
    let plan = audit_entries(&store, &second.code)
        .into_iter()
        .find(|e| e.kind == "adaptive.plan")
        .expect("plan audit");
    assert_eq!(plan.payload["templates"][0], json!(tpl_id));
    assert_eq!(plan.payload["dag"][0]["role"], "researcher", "应复用已启用模板的 DAG");
    assert_eq!(
        store
            .list_agent_plan_templates(true, None)
            .expect("templates")[0]
            .success_count,
        1
    );
}

#[test]
fn m9_reflection_injected_into_next_repair_round() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m9-02");
    let first_reject = Arc::new(AtomicBool::new(true));
    let seen_reflection = Arc::new(AtomicBool::new(false));
    let fr = first_reject.clone();
    let sr = seen_reflection.clone();
    let server = MockServer::start(move |req| {
        if req.body.contains("[自我反思]") {
            sr.store(true, Ordering::SeqCst);
        }
        if req.body.contains("复核交付是否满足目标") && fr.swap(false, Ordering::SeqCst) {
            return MockResponse::json(200, chat_body("REVIEW:REJECT 缺少证据", 10, 8));
        }
        if req.body.contains("复核返工结果") {
            return MockResponse::json(200, chat_body("REVIEW:PASS 返工通过", 10, 8));
        }
        MockResponse::json(200, chat_body("已补充证据", 10, 8))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let options = AdaptiveOptions {
        allow_llm_plan: false,
        max_review_rounds: 1,
        ..Default::default()
    };

    let outcome = rt
        .run_adaptive("检查文件内容", Constraints::default(), ApprovalPolicy::Never, &options)
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert_eq!(outcome.rounds, 2);
    assert_eq!(outcome.reflections.len(), 2);
    assert_eq!(outcome.reflections[0].verdict, "partial");
    assert_eq!(outcome.reflections[1].verdict, "success");
    assert!(seen_reflection.load(Ordering::SeqCst), "反思应注入下一轮诊断");
}

#[test]
fn m9_tenant_template_scope_is_isolated() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m9-03");
    let server = ok_server();
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let options = AdaptiveOptions {
        allow_llm_plan: false,
        distill_skills: false,
        memory_scope: "tenant".to_owned(),
        tenant_id: "t-alpha".to_owned(),
        ..Default::default()
    };

    let out = rt
        .run_adaptive("检查部署清单", Constraints::default(), ApprovalPolicy::Never, &options)
        .expect("run");
    assert_eq!(out.status, ResultStatus::Done);
    let tpl = &out.templates_distilled[0];
    assert_eq!(tpl.scope, TEMPLATE_SCOPE_TENANT);
    assert_eq!(tpl.tenant_id, "t-alpha");
    assert!(store.set_agent_plan_template_enabled(&tpl.id, true).unwrap());
    assert_eq!(
        store
            .match_agent_plan_templates("检查部署清单", Some("t-alpha"), 5)
            .unwrap()
            .len(),
        1
    );
    assert!(store
        .match_agent_plan_templates("检查部署清单", Some("t-beta"), 5)
        .unwrap()
        .is_empty());
}

#[test]
fn m9_template_reuse_still_passes_protocol_validation() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let card = TaskCard {
        protocol_version: PROTOCOL_VERSION.to_owned(),
        code: "bad-tpl".to_owned(),
        goal: "非法模板".to_owned(),
        dag: vec![SubTask {
            id: "s1".to_owned(),
            role: Role::Executor,
            depends_on: vec!["missing".to_owned()],
            input: "bad".to_owned(),
            budget: Default::default(),
        }],
        constraints: Constraints::default(),
        approval_policy: ApprovalPolicy::Never,
        context_refs: Vec::new(),
    };
    let tpl = store
        .save_agent_plan_template(nexus_store::AgentPlanTemplateInput {
            id: "bad-tpl-id".into(),
            name: "bad-tpl".into(),
            pattern_key: "bad".into(),
            title: "非法依赖模板".into(),
            goal_hint: "非法模板".into(),
            tags: vec!["非法".into(), "模板".into()],
            dag: json!({"dag": card.dag}),
            required_perms: "exec".into(),
            scope: "global".into(),
            tenant_id: String::new(),
        })
        .expect("save");
    store.set_agent_plan_template_enabled(&tpl.id, true).expect("enable");

    let ws = TempWorkspace::new("m9-04");
    let server = ok_server();
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let out = rt
        .run_adaptive("非法模板", Constraints::default(), ApprovalPolicy::Never, &AdaptiveOptions {
            allow_llm_plan: false,
            ..Default::default()
        })
        .expect("run");
    assert_eq!(out.status, ResultStatus::Done, "非法模板应被跳过并回退启发式规划");
}
