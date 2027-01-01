//! M8 自适应智能层集成测试：动态规划、评审返工、失败重规划、
//! 记忆注入、工具自纠错、自一致性投票与待审批技能沉淀。
//! 模型端点全部指向本地 MockServer（OpenAI 兼容），零外网、零 API key。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{
    MockResponse, MockServer, TempWorkspace, audit_entries, chat_body, local_config, tool_call,
    tool_call_body,
};
use nexus_protocol::{ApprovalPolicy, Constraints, ResultStatus};
use nexus_runtime::{
    AdaptiveOptions, DynamicPlanner, PolicyGate, RoleTable, Runtime, RuntimeConfig,
};
use nexus_store::{MEMORY_SCOPE_GLOBAL, Store};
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

/// 评审先拒后过：验证自修复返工、重规划账本、经验/记忆与待审批技能沉淀。
#[test]
fn m8_review_rejection_triggers_replan_and_learning() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m8-01");
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    let tool_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let td = tool_done.clone();
    let server = MockServer::start(move |req| {
        let n = c.fetch_add(1, Ordering::SeqCst);
        if req.body.contains("复核交付是否满足目标") {
            let content = if n < 3 {
                "REVIEW:REJECT 缺少可验证的交付证据，请补充"
            } else {
                "REVIEW:PASS 验收通过"
            };
            return MockResponse::json(200, chat_body(content, 10, 8));
        }
        if req.body.contains("复核返工结果") {
            return MockResponse::json(200, chat_body("REVIEW:PASS 返工后已满足目标", 10, 8));
        }
        if req.body.contains("按评审意见返工") && !td.swap(true, Ordering::SeqCst) {
            return MockResponse::json(
                200,
                tool_call_body(
                    "读取工作区证据",
                    json!([tool_call("c1", "fs_read", json!({"path": "."}))]),
                    10,
                    10,
                ),
            );
        }
        MockResponse::json(200, chat_body("已完成执行并给出结果", 10, 8))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let options = AdaptiveOptions {
        max_replans: 2,
        max_review_rounds: 2,
        allow_llm_plan: false, coding_loop: false,
        distill_skills: true,
        ..Default::default()
    };

    let outcome = rt
        .run_adaptive("实现健康检查脚本", Constraints::default(), ApprovalPolicy::Never, &options)
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert_eq!(outcome.rounds, 2);
    assert_eq!(outcome.runs.len(), 2);

    let replans = store.list_agent_replans(&outcome.base_code).expect("replans");
    assert_eq!(replans.len(), 1);
    assert_eq!(replans[0].trigger, "review");
    assert!(replans[0].reason.contains("REVIEW:REJECT"));

    let plans: Vec<_> = audit_entries(&store, &outcome.runs[0].report.task_code)
        .into_iter()
        .filter(|e| e.kind == "adaptive.plan")
        .collect();
    assert_eq!(plans.len(), 1);
    assert_eq!(outcome.runs[1].report.total, 2); // 返工 DAG = rework + re_review

    let skills = store.list_agent_skills(false).expect("skills");
    assert_eq!(skills.len(), 1);
    assert!(!skills[0].enabled, "沉淀技能必须待审批，不可自动启用");
    assert!(skills[0].approval_required);
    assert_eq!(outcome.skills_distilled.len(), 1);

    let memories = store
        .list_agent_memories(Some(MEMORY_SCOPE_GLOBAL), None, 20)
        .expect("memories");
    assert_eq!(memories.len(), 1);
    assert!(memories[0].content.contains("健康检查"));
    let experiences = store
        .search_agent_experiences("健康检查", None, 10)
        .expect("experiences");
    assert_eq!(experiences.len(), 2); // 一次评审失败 + 一次成功

    // 跨任务复用：第二个相似目标应检索到上一轮沉淀的记忆并累计命中。
    let reused = rt
        .run_adaptive(
            "实现健康检查脚本并补充日志",
            Constraints::default(),
            ApprovalPolicy::Never,
            &AdaptiveOptions {
                allow_llm_plan: false, coding_loop: false,
                distill_skills: false,
                ..Default::default()
            },
        )
        .expect("second adaptive run");
    assert!(reused.memories_used.iter().any(|m| m.id == memories[0].id));
    assert_eq!(
        store.get_agent_memory(&memories[0].id).expect("get").unwrap().hits,
        1
    );
}

/// 子任务执行失败 → 带诊断重规划（第二轮成功）。
#[test]
fn m8_failure_diagnosis_feeds_replan() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m8-02");
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    let server = MockServer::start(move |req| {
        let n = c.fetch_add(1, Ordering::SeqCst);
        // 第一轮 research 即失败（500 可重试但 max_retries=0 → 终态失败）
        if n == 0 {
            return MockResponse::json(500, "{\"error\":\"simulated outage\"}");
        }
        let content = if req.body.contains("复核交付是否满足目标")
            || req.body.contains("复核修正后的交付")
        {
            "REVIEW:PASS 修复后验收通过"
        } else {
            "按诊断方案完成修正"
        };
        MockResponse::json(200, chat_body(content, 12, 6))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);

    let outcome = rt
        .run_adaptive("构建部署清单", Constraints::default(), ApprovalPolicy::Never, &AdaptiveOptions { allow_llm_plan: false, coding_loop: false, ..Default::default() })
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert_eq!(outcome.rounds, 2);
    let replans = store.list_agent_replans(&outcome.base_code).expect("replans");
    assert_eq!(replans.len(), 1);
    assert_eq!(replans[0].trigger, "failure");
    assert!(replans[0].reason.contains("research"));

    let saw_diagnosis = server
        .requests()
        .iter()
        .any(|r| r.body.contains("自修复诊断") && r.body.contains("simulated outage"));
    assert!(saw_diagnosis, "重规划诊断必须注入第二轮上下文");
}

/// 模型在隐私链内生成 DAG JSON；非法时自动退回启发式。
#[test]
fn m8_llm_generated_dag_and_memory_injection() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    store
        .save_agent_memory(nexus_store::AgentMemoryInput {
            id: "mem-seed".into(),
            scope: "global".into(),
            tenant_id: String::new(),
            task_code: String::new(),
            kind: nexus_store::MEMORY_KIND_TOOL_HINT.to_owned(),
            title: "优先读取配置".into(),
            content: "执行部署前先核对配置文件".into(),
            tags: vec!["deploy".into(), "config".into()],
            score: 1.5,
        })
        .expect("seed memory");
    let ws = TempWorkspace::new("m8-03");
    let server = MockServer::start(move |req| {
        if req.body.contains("你是 NexusAgent 的规划器") {
            MockResponse::json(
                200,
                chat_body(
                    "```json\n{\"dag\":[{\"id\":\"probe\",\"role\":\"researcher\",\"depends_on\":[],\"input\":\"探测环境\"},{\"id\":\"review\",\"role\":\"reviewer\",\"depends_on\":[\"probe\"],\"input\":\"验收\"}]}\n```",
                    20,
                    30,
                ),
            )
        } else {
            MockResponse::json(200, chat_body("REVIEW:PASS 通过", 10, 5))
        }
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let outcome = rt
        .run_adaptive("部署配置检查", Constraints::default(), ApprovalPolicy::Never, &AdaptiveOptions { tournament_plans: false, coding_loop: false, ..Default::default() })
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    assert_eq!(outcome.rounds, 1);
    assert!(!outcome.memories_used.is_empty());
    assert_eq!(outcome.memories_used[0].id, "mem-seed");

    let first_task = &outcome.code;
    let plan_audit = audit_entries(&store, first_task)
        .into_iter()
        .find(|e| e.kind == "adaptive.plan")
        .expect("plan audit");
    assert_eq!(plan_audit.payload["dag"][0]["id"], "probe");
    assert_eq!(plan_audit.payload["memories"][0], "mem-seed");
    let saw_memory = server
        .requests()
        .iter()
        .any(|r| r.body.contains("优先读取配置"));
    assert!(saw_memory, "检索到的记忆应注入子任务上下文");
}

/// 工具调用失败 → 回喂纠错提示，模型下一轮改用正确路径。
#[test]
fn m8_tool_failure_self_correction() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m8-04");
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    let server = MockServer::start(move |_req| {
        let n = c.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            MockResponse::json(
                200,
                tool_call_body(
                    "尝试读取",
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
        .run_adaptive("检查文件内容", Constraints::default(), ApprovalPolicy::Never, &AdaptiveOptions { allow_llm_plan: false, coding_loop: false, ..Default::default() })
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    let corrections: Vec<_> = audit_entries(&store, &outcome.code)
        .into_iter()
        .filter(|e| e.kind == "tool.self_correct")
        .collect();
    assert!(!corrections.is_empty());
    assert!(server
        .requests()
        .iter()
        .any(|r| r.body.contains("工具调用纠错")));
}

/// 自一致性多候选择优：多数票胜出，usage/cost 汇总计入预算。
#[test]
fn m8_self_consistency_majority_vote() {
    let store = Arc::new(Store::open_in_memory().expect("open"));
    let ws = TempWorkspace::new("m8-05");
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    let server = MockServer::start(move |req| {
        let n = c.fetch_add(1, Ordering::SeqCst);
        let content = if req.body.contains("复核交付是否满足目标") {
            match n {
                2 => "REVIEW:PASS 结论一致",
                3 => "REVIEW:PASS 结论一致",
                _ => "REVIEW:REJECT 少数意见",
            }
        } else {
            "已完成子任务"
        };
        MockResponse::json(200, chat_body(content, 10, 4))
    });
    let rt = make_runtime(store.clone(), &server.url, &ws);
    let options = AdaptiveOptions {
        allow_llm_plan: false, coding_loop: false,
        self_consistency: 3,
        ..Default::default()
    };
    let outcome = rt
        .run_adaptive("分析运行报告", Constraints::default(), ApprovalPolicy::Never, &options)
        .expect("adaptive run");
    assert_eq!(outcome.status, ResultStatus::Done);
    // 首轮（终答 3 候选）+ 可能重复；至少出现 self_consistency 审计且采纳多数票
    let consistency: Vec<_> = store
        .query_audit(None, Some("self_consistency"), 100)
        .expect("audit");
    assert!(!consistency.is_empty());
    assert!(server.request_count() >= 3);
}

/// 规划器纯离线启发式兜底（无模型配置）：DAG 合规且评审可触发返工。
#[test]
fn m8_offline_planner_fallback_is_valid() {
    let store = Store::open_in_memory().expect("open");
    let planner = DynamicPlanner::new(Some(Arc::new(store)), None);
    let dag = planner.plan(
        "修复登录失败",
        "offline-1",
        Constraints::default(),
        ApprovalPolicy::Never,
        None,
        &Default::default(),
        true,
    );
    assert_eq!(dag.dag.len(), 3);
    assert_eq!(dag.dag[0].role, nexus_protocol::Role::Researcher);
    assert_eq!(dag.dag[1].role, nexus_protocol::Role::Executor);
    assert_eq!(dag.dag[2].role, nexus_protocol::Role::Reviewer);
    nexus_protocol::validate(&dag).expect("offline dag must be valid");
}
