//! M10 自调优闭环集成测试：工具参数预判、经验反馈权重与停滞早停。
//! 模型端点全部指向本地 MockServer（OpenAI 兼容），零外网、零 API key。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{
    MockResponse, MockServer, TempWorkspace, audit_entries, chat_body, local_config, tool_call,
    tool_call_body,
};
use nexus_protocol::{ApprovalPolicy, Constraints, ResultStatus, Role, SubTask};
use nexus_runtime::{AdaptiveOptions, PolicyGate, RoleTable, Runtime, RuntimeConfig};
use nexus_store::{
    AgentFeedbackInput, AgentMemoryInput, AgentPlanTemplateInput, AgentSkillInput,
    FEEDBACK_OUTCOME_FAILURE, FEEDBACK_OUTCOME_SUCCESS, FEEDBACK_TARGET_MEMORY,
    FEEDBACK_TARGET_SKILL, FEEDBACK_TARGET_TEMPLATE, Store, TEMPLATE_SCOPE_GLOBAL,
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

fn seed_knowledge(store: &Store) {
    store
        .save_agent_memory(AgentMemoryInput {
            id: "mem-m10".into(),
            scope: "global".into(),
            tenant_id: String::new(),
            task_code: String::new(),
            kind: "tool_hint".into(),
            title: "部署检查要点".into(),
            content: "执行部署检查前先核对清单".into(),
            tags: vec!["部署".into(), "检查".into()],
            score: 1.0,
        })
        .expect("seed memory");
    store
        .save_agent_skill(AgentSkillInput {
            id: "skill-m10".into(),
            name: "deploy-check".into(),
            description: "部署检查流程".into(),
            trigger_tags: vec!["部署".into(), "检查".into()],
            steps: vec!["fs_read".into()],
            required_perms: "read".into(),
            risk: "low".into(),
            approval_required: true,
            source_task_code: "seed".into(),
            enabled: false,
        })
        .expect("seed skill");
    store
        .set_agent_skill_enabled("skill-m10", true)
        .expect("approve skill");
    let dag = vec![
        SubTask {
            id: "research".into(),
            role: Role::Researcher,
            depends_on: vec![],
            input: "收集部署检查上下文：{goal}".into(),
            budget: Default::default(),
        },
        SubTask {
            id: "review".into(),
            role: Role::Reviewer,
            depends_on: vec!["research".into()],
            input: "复核部署检查：{goal}".into(),
            budget: Default::default(),
        },
    ];
    store
        .save_agent_plan_template(AgentPlanTemplateInput {
            id: "tpl-m10".into(),
            name: "deploy-check-tpl".into(),
            pattern_key: "部署".into(),
            title: "部署检查模板".into(),
            goal_hint: "执行部署检查".into(),
            tags: vec!["部署".into(), "检查".into()],
            dag: serde_json::to_value(&dag).unwrap(),
            required_perms: "read".into(),
            scope: TEMPLATE_SCOPE_GLOBAL.into(),
            tenant_id: String::new(),
        })
        .expect("seed template");
    store
        .set_agent_plan_template_enabled("tpl-m10", true)
        .expect("approve template");
}

/// 工具参数预判：缺必填/路径越界在审批与 ToolHost 执行前被拦截，并回喂模型自纠错。
#[test]
fn m10_tool_preflight_blocks_invalid_args_and_self_corrects() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m10-01");
    let first = Arc::new(AtomicBool::new(true));
    let f = first.clone();
    let server = MockServer::start(move |_req| {
        if f.swap(false, Ordering::SeqCst) {
            MockResponse::json(
                200,
                tool_call_body(
                    "尝试越界读取",
                    json!([tool_call("c1", "fs_read", json!({"path": "../outside.txt"}))]),
                    10,
                    10,
                ),
            )
        } else {
            MockResponse::json(200, chat_body("REVIEW:PASS 已改用沙箱内路径", 10, 6))
        }
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive(
            "检查文件内容",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false,
                ..Default::default()
            },
        )
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);

    let audits = audit_entries(&store, &outcome.code);
    let preflight: Vec<_> = audits
        .iter()
        .filter(|e| e.kind == "tool.preflight")
        .collect();
    assert_eq!(preflight.len(), 1);
    assert_eq!(preflight[0].payload["code"], "invalid_path");
    assert!(
        !audits.iter().any(|e| e.kind == "tool_call"),
        "参数预判拦截后不应进入 ToolHost 执行"
    );
    assert!(audits.iter().any(|e| e.kind == "tool.self_correct"));
    assert!(server
        .requests()
        .iter()
        .any(|r| r.body.contains("工具调用纠错")));
}

/// 经验反馈：失败对记忆/技能/模板降权，成功提权，且全程落账可追溯。
#[test]
fn m10_feedback_downweights_on_failure_and_upweights_on_success() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    seed_knowledge(&store);
    let ws = TempWorkspace::new("m10-02");
    let fail = Arc::new(AtomicBool::new(true));
    let flag = fail.clone();
    let server = MockServer::start(move |_req| {
        if flag.load(Ordering::SeqCst) {
            MockResponse::json(500, "{\"error\":\"simulated outage\"}")
        } else {
            MockResponse::json(200, chat_body("REVIEW:PASS 验收通过", 10, 8))
        }
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let options = AdaptiveOptions {
        allow_llm_plan: false,
        max_replans: 0,
        reuse_cases: false,
        clarify_goals: false,
        ..Default::default()
    };

    let failed = rt
        .run_adaptive(
            "执行部署检查",
            Constraints::default(),
            ApprovalPolicy::Never,
            &options,
        )
        .expect("failed run");
    assert_eq!(failed.status, ResultStatus::Failed);
    assert_eq!(failed.feedback.len(), 3);
    assert!(failed.feedback.iter().all(|f| f.delta < 0.0));
    assert_eq!(
        store.get_agent_memory("mem-m10").unwrap().unwrap().score,
        0.65
    );
    assert_eq!(
        store.get_agent_skill("skill-m10").unwrap().unwrap().score,
        0.65
    );
    assert_eq!(
        store
            .list_agent_plan_templates(true, None)
            .unwrap()
            .into_iter()
            .find(|t| t.id == "tpl-m10")
            .unwrap()
            .score,
        0.65
    );
    assert!(audit_entries(&store, &failed.code)
        .iter()
        .any(|e| e.kind == "adaptive.feedback"));

    fail.store(false, Ordering::SeqCst);
    let succeeded = rt
        .run_adaptive(
            "执行部署检查",
            Constraints::default(),
            ApprovalPolicy::Never,
            &options,
        )
        .expect("successful run");
    assert_eq!(succeeded.status, ResultStatus::Done);
    assert_eq!(succeeded.feedback.len(), 3);
    assert!(succeeded.feedback.iter().all(|f| f.delta > 0.0));
    assert!((store.get_agent_memory("mem-m10").unwrap().unwrap().score - 0.8).abs() < 1e-6);
    let ledger = store
        .list_agent_feedback(None, None, None, 50)
        .expect("feedback ledger");
    assert_eq!(ledger.len(), 6);
    assert!(ledger.iter().any(|f| f.outcome == FEEDBACK_OUTCOME_FAILURE));
    assert!(ledger.iter().any(|f| f.outcome == FEEDBACK_OUTCOME_SUCCESS));
}

/// 停滞早停：连续两轮反思质量无提升时提前结束重规划，且不突破 max_replans。
#[test]
fn m10_stall_early_stop_bounds_replans() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m10-03");
    let server = MockServer::start(|_req| MockResponse::json(500, "{\"error\":\"always down\"}"));
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let base = AdaptiveOptions {
        allow_llm_plan: false,
        max_replans: 3,
        feedback_weighting: false,
        ..Default::default()
    };

    let stopped = rt
        .run_adaptive(
            "执行部署检查",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                stall_early_stop: true,
                ..base.clone()
            },
        )
        .expect("stall run");
    assert_eq!(stopped.status, ResultStatus::Failed);
    assert!(stopped.stalled_early);
    assert_eq!(stopped.rounds, 2, "质量停滞应在第 2 轮后早停");
    assert_eq!(stopped.replans.len(), 1);
    let exhausted = audit_entries(&store, &stopped.code)
        .into_iter()
        .find(|e| e.kind == "adaptive.exhausted")
        .expect("exhausted audit");
    assert_eq!(exhausted.payload["reason"], "stall");

    let full = rt
        .run_adaptive(
            "执行部署检查",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                stall_early_stop: false,
                ..base
            },
        )
        .expect("full run");
    assert_eq!(full.rounds, 4);
    assert_eq!(full.replans.len(), 4);
    assert!(!full.stalled_early);
}

/// 反馈账本按租户隔离：租户 A 看不到租户 B 的反馈记录。
#[test]
fn m10_feedback_is_tenant_scoped() {
    let store = Store::open_in_memory().expect("open");
    for (tenant, target) in [
        ("t-alpha", "mem-a"),
        ("t-beta", "mem-b"),
        ("", "mem-global"),
    ] {
        store
            .apply_agent_feedback(AgentFeedbackInput {
                task_code: "t-tenant".into(),
                round: 1,
                tenant_id: tenant.into(),
                target_type: FEEDBACK_TARGET_MEMORY.into(),
                target_id: target.into(),
                outcome: FEEDBACK_OUTCOME_SUCCESS.into(),
                reason: "tenant check".into(),
            })
            .expect("feedback");
    }
    let alpha = store
        .list_agent_feedback(Some("t-alpha"), None, None, 50)
        .expect("alpha");
    assert_eq!(alpha.len(), 2);
    assert!(alpha.iter().all(|f| f.tenant_id.is_empty() || f.tenant_id == "t-alpha"));
    let by_target = store
        .list_agent_feedback(None, Some(FEEDBACK_TARGET_SKILL), Some("skill-x"), 10)
        .expect("target filter");
    assert!(by_target.is_empty());
    assert_eq!(
        store
            .list_agent_feedback(None, Some(FEEDBACK_TARGET_TEMPLATE), None, 10)
            .unwrap()
            .len(),
        0
    );
}
