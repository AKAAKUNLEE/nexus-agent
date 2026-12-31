//! T6/T8 runtime 集成测试：审批双路径留痕（验收锚点）+ 工具闭环 / 预算强制 /
//! 角色路由 / 上下文裁剪 / 可重试失败；T8 追加执行中途取消、通道门禁落库与超时结清。
//!
//! 模型端点全部指向本地 MockServer（OpenAI 兼容），零外网。

mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::{
    MockResponse, MockServer, TempWorkspace, audit_entries, audit_kinds, card, chat_body,
    local_config, router, scripted, subtask, task_status, tool_call, tool_call_body,
};
use nexus_protocol::{ApprovalPolicy, Budget, ResultStatus, Role};
use nexus_runtime::{
    ApprovalDecision, ApprovalGate, ChannelGate, PolicyGate, RoleTable, Runtime, RuntimeConfig,
    RuntimeError, ScriptedGate,
};
use nexus_store::{APPROVAL_APPROVED, APPROVAL_PENDING, APPROVAL_REJECTED, AuditEntry, Store};
use nexus_tools::{HostConfig, ToolHost};
use serde_json::{Value, json};

/// 装配 Runtime：内存库 + 直连 mock 的 Router + 默认工具宿主。
fn make_runtime(
    store: Arc<Store>,
    server_url: &str,
    gate: Arc<dyn ApprovalGate>,
    ws: &TempWorkspace,
    max_context_chars: usize,
) -> Runtime {
    let config = RuntimeConfig {
        workspace_root: ws.root.clone(),
        max_context_chars,
        ..Default::default()
    };
    Runtime::new(
        store,
        router(&local_config(server_url)),
        Arc::new(ToolHost::new(HostConfig::default())),
        gate,
        RoleTable::new(),
        config,
    )
}

/// 指定 kind 的审计行（seq 升序）。
fn entries_of(store: &Store, code: &str, kind: &str) -> Vec<AuditEntry> {
    audit_entries(store, code)
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect()
}

/// ① 计划审批拒绝留痕：PlanRejected + cancelled + 双审计，任务从未启动。
#[test]
fn test01_plan_rejection_leaves_full_trace() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-01");
    let server = MockServer::start(scripted(vec![]));
    let gate: Arc<dyn ApprovalGate> = Arc::new(PolicyGate::deny_all());
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let card = card(
        "t6-01",
        "生成季度报告",
        ApprovalPolicy::Always,
        vec![subtask(
            "s1",
            Role::Planner,
            &[],
            "拟定规划",
            Budget::default(),
        )],
    );
    let err = rt.run(&card).expect_err("计划拒绝必须报错");
    match err {
        RuntimeError::PlanRejected(reason) => assert!(
            reason.contains("policy default deny"),
            "拒绝原因应透传：{reason}"
        ),
        other => panic!("expected PlanRejected, got {other:?}"),
    }

    // D7：拒绝是用户意志 → cancelled（非 failed）。
    assert_eq!(task_status(&store, "t6-01"), "cancelled");

    let requested = entries_of(&store, "t6-01", "approval_requested");
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0].payload["kind"], "plan");
    assert_eq!(requested[0].payload["risk"], "low");
    let decided = entries_of(&store, "t6-01", "approval_decision");
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0].payload["approved"], false);
    assert_eq!(decided[0].actor.as_deref(), Some("policy"));

    let kinds = audit_kinds(&store, "t6-01");
    assert!(
        !kinds.contains(&"task_started".to_owned()),
        "拒绝后任务不得启动：{kinds:?}"
    );
    assert!(!kinds.contains(&"subtask_claimed".to_owned()));
    assert_eq!(server.request_count(), 0, "拒绝后不得调用模型");
}

/// ② 批准续跑留痕：审计链完整 + ResultBlock Done + usage 聚合。
#[test]
fn test02_plan_approval_resume_leaves_full_trace() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-02");
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("全部完成", 12, 8),
    )]));
    let gate: Arc<dyn ApprovalGate> =
        Arc::new(ScriptedGate::new(vec![ApprovalDecision::approved("alice")]));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let card = card(
        "t6-02",
        "重构模块",
        ApprovalPolicy::Always,
        vec![subtask(
            "s1",
            Role::Executor,
            &[],
            "执行重构",
            Budget::default(),
        )],
    );
    let outcome = rt.run(&card).expect("批准的计划应跑完");

    assert_eq!(outcome.report.status, "done");
    assert_eq!(outcome.report.done, 1);
    assert_eq!(outcome.result.status, ResultStatus::Done);
    assert_eq!(outcome.result.usage.tokens_in, 12);
    assert_eq!(outcome.result.usage.tokens_out, 8);
    let approval = outcome.plan_approval.expect("run 路径应携带审批决定");
    assert!(approval.approved);
    assert_eq!(approval.actor, "alice");

    // 审计链完整：审批（请求→决定）→ 任务启动 → 认领 → 完成 → 收尾。
    let kinds = audit_kinds(&store, "t6-02");
    let pos = |k: &str| {
        kinds
            .iter()
            .position(|x| x == k)
            .unwrap_or_else(|| panic!("missing audit {k}, actual: {kinds:?}"))
    };
    assert!(pos("approval_requested") < pos("approval_decision"));
    assert!(pos("approval_decision") < pos("task_started"));
    assert!(pos("task_started") < pos("subtask_claimed"));
    assert!(pos("subtask_claimed") < pos("subtask_done"));
    assert!(pos("subtask_done") < pos("task_finished"));

    let decided = entries_of(&store, "t6-02", "approval_decision");
    assert_eq!(decided[0].payload["kind"], "plan");
    assert_eq!(decided[0].payload["approved"], true);
    assert_eq!(decided[0].actor.as_deref(), Some("alice"));
    assert_eq!(server.request_count(), 1);
}

/// ③ Never 策略自动放行留痕：不上门禁，决定审计 actor=policy。
#[test]
fn test03_never_policy_auto_approves_with_policy_audit() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-03");
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("ok", 5, 3),
    )]));
    // 空队列：若代码误上门禁会被拒 → 测试失败。证明 Never 路径完全不碰门禁。
    let gate: Arc<dyn ApprovalGate> = Arc::new(ScriptedGate::new(vec![]));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    // executor = High 风险角色：OnHighRisk 下必上门禁，但 Never → 一切自动放行。
    let card = card(
        "t6-03",
        "目标",
        ApprovalPolicy::Never,
        vec![subtask(
            "s1",
            Role::Executor,
            &[],
            "执行",
            Budget::default(),
        )],
    );
    let outcome = rt.run(&card).expect("Never 应自动放行");
    assert_eq!(outcome.result.status, ResultStatus::Done);
    assert_eq!(outcome.result.usage.tokens_in, 5);

    let kinds = audit_kinds(&store, "t6-03");
    assert!(
        !kinds.contains(&"approval_requested".to_owned()),
        "Never 不应发起审批请求：{kinds:?}"
    );
    let decided = entries_of(&store, "t6-03", "approval_decision");
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0].payload["kind"], "plan");
    assert_eq!(decided[0].payload["approved"], true);
    assert_eq!(decided[0].actor.as_deref(), Some("policy"));
    assert!(
        decided[0].payload["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("policy allows")
    );
}

/// ④ 高风险工具门禁：shell_exec(High) 被拒 → 拒绝回喂模型 → 子任务仍完成。
#[test]
fn test04_high_risk_tool_denial_is_fed_back() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-04");
    let server = MockServer::start(scripted(vec![
        MockResponse::json(
            200,
            tool_call_body(
                "",
                json!([tool_call("c1", "shell_exec", json!({"argv": ["dir"]}))]),
                10,
                5,
            ),
        ),
        MockResponse::json(200, chat_body("改用只读方式完成", 7, 4)),
    ]));
    let gate: Arc<dyn ApprovalGate> = Arc::new(ScriptedGate::new(vec![
        ApprovalDecision::approved("alice"),
        ApprovalDecision::rejected("alice", "high risk forbidden"),
    ]));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let card = card(
        "t6-04",
        "目标",
        ApprovalPolicy::OnHighRisk,
        vec![subtask(
            "s1",
            Role::Executor,
            &[],
            "跑命令",
            Budget::default(),
        )],
    );
    let outcome = rt.run(&card).expect("计划已批准");
    assert_eq!(
        outcome.result.status,
        ResultStatus::Done,
        "拒绝回喂后模型应能调整并完成"
    );
    assert_eq!(server.request_count(), 2);

    // 第 2 次请求携带工具拒绝回喂（role=tool + denied + 拒绝原因）。
    let second = &server.requests()[1];
    assert!(
        second.body.contains("\"role\":\"tool\""),
        "拒绝应以 tool 消息回喂"
    );
    assert!(second.body.contains("denied"));
    assert!(second.body.contains("high risk forbidden"));

    // 审批审计：计划（批准）+ tool_call（拒绝），双路径各留痕。
    let requested = entries_of(&store, "t6-04", "approval_requested");
    assert_eq!(requested.len(), 2);
    assert_eq!(requested[0].payload["kind"], "plan");
    assert_eq!(requested[1].payload["kind"], "tool_call");
    assert_eq!(requested[1].payload["tool"], "shell_exec");
    assert_eq!(requested[1].payload["risk"], "high");
    let decided = entries_of(&store, "t6-04", "approval_decision");
    assert_eq!(decided.len(), 2);
    assert_eq!(decided[0].payload["approved"], true);
    assert_eq!(decided[1].payload["approved"], false);
    assert_eq!(decided[1].actor.as_deref(), Some("alice"));
}

/// ⑤ 工具执行闭环：fs_write 真实落盘 + 成功结果回喂 + artifacts 进 checkpoint。
#[test]
fn test05_tool_execution_closed_loop() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-05");
    let server = MockServer::start(scripted(vec![
        MockResponse::json(
            200,
            tool_call_body(
                "",
                json!([tool_call(
                    "c1",
                    "fs_write",
                    json!({"path": "out.txt", "content": "hello t6"})
                )]),
                10,
                5,
            ),
        ),
        MockResponse::json(200, chat_body("写入完成", 6, 3)),
    ]));
    let gate: Arc<dyn ApprovalGate> =
        Arc::new(ScriptedGate::new(vec![ApprovalDecision::approved("alice")]));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let card = card(
        "t6-05",
        "目标",
        ApprovalPolicy::OnHighRisk,
        vec![subtask(
            "s1",
            Role::Executor,
            &[],
            "写文件",
            Budget::default(),
        )],
    );
    let outcome = rt.run(&card).expect("计划已批准");
    assert_eq!(outcome.result.status, ResultStatus::Done);

    // 文件真实落盘（TempWorkspace 内）。
    let written = std::fs::read_to_string(ws.root.join("out.txt")).expect("file written");
    assert_eq!(written, "hello t6");

    // 第 2 次请求携带工具成功结果（wire 转义下严格解析：tool 消息 → 结果 JSON）。
    let second_body = &server.requests()[1].body;
    let wire: Value = serde_json::from_str(second_body).expect("parse wire request");
    let tool_msg = wire["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("tool result message present");
    let tool_result: Value =
        serde_json::from_str(tool_msg["content"].as_str().expect("tool content")).unwrap();
    assert_eq!(tool_result["ok"], true);
    assert_eq!(tool_result["output"]["path"], "out.txt");
    assert_eq!(tool_result["output"]["bytes_written"], 8);

    // fs_write 是 Medium 风险：OnHighRisk 下不触发额外审批（仅计划一次）。
    let requested = entries_of(&store, "t6-05", "approval_requested");
    assert_eq!(requested.len(), 1, "Medium 风险工具不应触发额外审批");

    // artifacts 进入 checkpoint 快照（供依赖子任务消费）。
    let (_, snapshot) = store
        .latest_checkpoint("t6-05", "s1")
        .expect("query checkpoint")
        .expect("checkpoint written");
    assert_eq!(snapshot["rounds"], 1);
    assert_eq!(snapshot["artifacts"], json!(["out.txt"]));
}

/// ⑥ 预算超额 + 审批拒绝：不可重试失败 + budget_exceeded 与审批审计。
#[test]
fn test06_budget_overrun_denial_fails_without_retry() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-06");
    let server = MockServer::start(scripted(vec![
        MockResponse::json(
            200,
            tool_call_body(
                "",
                json!([tool_call("c1", "fs_read", json!({"path": "a.txt"}))]),
                100,
                50,
            ),
        ),
        MockResponse::json(200, chat_body("不应到达", 1, 1)),
    ]));
    let gate: Arc<dyn ApprovalGate> = Arc::new(ScriptedGate::new(vec![
        ApprovalDecision::approved("alice"),
        ApprovalDecision::rejected("alice", "budget insufficient"),
    ]));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    // 预算 max_tokens=10：首轮消耗 100 → 第二轮循环检查即超额。
    let budget = Budget {
        max_tokens: Some(10),
        max_cost_micros: None,
        max_retries: 0,
    };
    let card = card(
        "t6-06",
        "目标",
        ApprovalPolicy::OnHighRisk,
        vec![subtask("s1", Role::Executor, &[], "收集", budget)],
    );
    let outcome = rt.run(&card).expect("计划已批准");
    assert_eq!(outcome.report.status, "failed");
    assert_eq!(outcome.report.failed, 1);
    assert_eq!(outcome.report.attempts_total, 1, "不可重试失败不应重试");
    assert_eq!(outcome.result.status, ResultStatus::Failed);
    assert_eq!(server.request_count(), 1, "预算拒绝后应立即停止");

    // 预算对账审计：超限快照 + 拒绝结果。
    let exceeded = entries_of(&store, "t6-06", "budget_exceeded");
    assert_eq!(exceeded.len(), 1);
    assert_eq!(exceeded[0].payload["approved"], false);
    assert_eq!(exceeded[0].payload["spent"]["tokens_in"], 100);
    assert_eq!(exceeded[0].payload["actor"], "alice");

    // 预算审批双审计（计划批准 + 预算拒绝）。
    let requested = entries_of(&store, "t6-06", "approval_requested");
    assert_eq!(requested.len(), 2);
    assert_eq!(requested[1].payload["kind"], "budget");
    let decided = entries_of(&store, "t6-06", "approval_decision");
    assert_eq!(decided.len(), 2);
    assert_eq!(decided[1].payload["approved"], false);
    assert!(audit_kinds(&store, "t6-06").contains(&"subtask_failed".to_owned()));
}

/// ⑦ 预算超额 + 审批批准：豁免后续跑至完成。
#[test]
fn test07_budget_overrun_approval_resumes() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-07");
    let server = MockServer::start(scripted(vec![
        MockResponse::json(
            200,
            tool_call_body(
                "",
                json!([tool_call("c1", "fs_read", json!({"path": "a.txt"}))]),
                100,
                50,
            ),
        ),
        MockResponse::json(200, chat_body("豁免后完成", 20, 10)),
    ]));
    let gate: Arc<dyn ApprovalGate> = Arc::new(ScriptedGate::new(vec![
        ApprovalDecision::approved("alice"),
        ApprovalDecision::approved("alice"),
    ]));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let budget = Budget {
        max_tokens: Some(10),
        max_cost_micros: None,
        max_retries: 0,
    };
    let card = card(
        "t6-07",
        "目标",
        ApprovalPolicy::OnHighRisk,
        vec![subtask("s1", Role::Executor, &[], "收集", budget)],
    );
    let outcome = rt.run(&card).expect("计划已批准");
    assert_eq!(outcome.result.status, ResultStatus::Done);
    assert_eq!(server.request_count(), 2, "豁免后应继续第二次模型调用");

    let exceeded = entries_of(&store, "t6-07", "budget_exceeded");
    assert_eq!(exceeded.len(), 1);
    assert_eq!(exceeded[0].payload["approved"], true);

    // usage 聚合两轮：100+20 / 50+10。
    assert_eq!(outcome.result.usage.tokens_in, 120);
    assert_eq!(outcome.result.usage.tokens_out, 60);
}

/// ⑧ 角色路由：reviewer 只见只读工具；executor 见读写执行但不见联网。
#[test]
fn test08_role_routing_shapes_visible_tools() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-08");
    let server = MockServer::start(|req| {
        if req.body.contains("评审专家") {
            MockResponse::json(200, chat_body("评审通过", 5, 3))
        } else {
            MockResponse::json(200, chat_body("执行完成", 5, 3))
        }
    });
    let gate: Arc<dyn ApprovalGate> =
        Arc::new(ScriptedGate::new(vec![ApprovalDecision::approved("alice")]));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let card = card(
        "t6-08",
        "目标",
        ApprovalPolicy::OnHighRisk,
        vec![
            subtask("r1", Role::Reviewer, &[], "评审", Budget::default()),
            subtask("e1", Role::Executor, &[], "执行", Budget::default()),
        ],
    );
    let outcome = rt.run(&card).expect("计划已批准");
    assert_eq!(outcome.result.status, ResultStatus::Done);
    assert_eq!(outcome.report.done, 2);

    let tool_names = |body: &str| -> BTreeSet<String> {
        let v: Value = serde_json::from_str(body).expect("parse request body");
        v["tools"]
            .as_array()
            .expect("tools present in wire request")
            .iter()
            .map(|t| {
                t["function"]["name"]
                    .as_str()
                    .expect("tool name")
                    .to_owned()
            })
            .collect()
    };
    let requests = server.requests();
    let reviewer_req = requests
        .iter()
        .find(|r| r.body.contains("评审专家"))
        .expect("reviewer request");
    let executor_req = requests
        .iter()
        .find(|r| r.body.contains("执行专家"))
        .expect("executor request");

    assert_eq!(
        tool_names(&reviewer_req.body),
        BTreeSet::from(["fs_read".to_owned(), "submit_result".to_owned()]),
        "reviewer 只读角色只见只读工具"
    );
    let exec_names = tool_names(&executor_req.body);
    assert_eq!(
        exec_names,
        BTreeSet::from([
            "fs_read".to_owned(),
            "fs_write".to_owned(),
            "shell_exec".to_owned(),
            "submit_result".to_owned(),
        ]),
        "executor 见读/写/执行工具"
    );
    assert!(
        !exec_names.contains("http_fetch"),
        "executor 无 Network 权限，不应见联网工具"
    );
}

/// ⑨ 上下文裁剪 + 依赖上下文：B 携带 A 的 checkpoint 快照并在预算内截断。
#[test]
fn test09_dependency_context_and_trimming() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-09");
    let long_summary = format!("DEPSNAP{}", "x".repeat(6000));
    let server = MockServer::start(move |req| {
        if req.body.contains("规划专家") {
            MockResponse::json(200, chat_body(&long_summary, 20, 6000))
        } else {
            MockResponse::json(200, chat_body("评审通过", 5, 3))
        }
    });
    // 空队列：planner/reviewer 均 Low 风险 → OnHighRisk 不上门禁（策略放行）。
    let gate: Arc<dyn ApprovalGate> = Arc::new(ScriptedGate::new(vec![]));
    // 小上下文预算强制裁剪依赖快照。
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 1500);

    let card = card(
        "t6-09",
        "快照流水线",
        ApprovalPolicy::OnHighRisk,
        vec![
            subtask("a", Role::Planner, &[], "生成长快照", Budget::default()),
            subtask("b", Role::Reviewer, &["a"], "评审快照", Budget::default()),
        ],
    );
    let outcome = rt.run(&card).expect("策略自动放行");
    assert_eq!(outcome.result.status, ResultStatus::Done);

    let requests = server.requests();
    let b_req = requests
        .iter()
        .find(|r| r.body.contains("评审专家"))
        .expect("reviewer request");
    assert!(b_req.body.contains("DEPSNAP"), "B 应携带 A 的快照");
    // 截断标记两种皆合法：构建期 `…[truncated]`（format_dependencies）
    // 与循环复裁 `…[context trimmed]`（fit_to_budget）——复裁可能替换构建期标记。
    assert!(
        b_req.body.contains("truncated") || b_req.body.contains("trimmed"),
        "依赖快照应按预算截断并打标"
    );
    assert!(
        b_req.body.len() < 5000,
        "裁剪后请求体应显著小于未裁剪快照（~8k 字节），实际 {}",
        b_req.body.len()
    );
    // Low 风险计划：不发审批请求（策略放行只写决定审计）。
    assert!(!audit_kinds(&store, "t6-09").contains(&"approval_requested".to_owned()));
}

/// ⑩ 可重试失败 → 调度器重试：首次 500 → attempt 2 成功 + 重试审计。
#[test]
fn test10_retryable_failure_retries_and_succeeds() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t6-10");
    let server = MockServer::start(scripted(vec![
        MockResponse::json(500, "upstream boom"),
        MockResponse::json(200, chat_body("已恢复", 4, 2)),
    ]));
    // planner = Low 风险 → 策略放行，门禁不应被触碰（deny_all 兜底暴露误触）。
    let gate: Arc<dyn ApprovalGate> = Arc::new(PolicyGate::deny_all());
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let budget = Budget {
        max_tokens: None,
        max_cost_micros: None,
        max_retries: 2,
    };
    let card = card(
        "t6-10",
        "目标",
        ApprovalPolicy::OnHighRisk,
        vec![subtask("s1", Role::Planner, &[], "规划", budget)],
    );
    let outcome = rt.run(&card).expect("策略自动放行");
    assert_eq!(outcome.result.status, ResultStatus::Done);
    assert_eq!(server.request_count(), 2);
    assert_eq!(outcome.report.attempts_total, 2);

    let kinds = audit_kinds(&store, "t6-10");
    assert!(kinds.contains(&"subtask_retry".to_owned()), "重试应留痕");
    assert!(
        !kinds.contains(&"approval_requested".to_owned()),
        "Low 风险计划不应发审批请求：{kinds:?}"
    );
}

/// ⑪ 执行中途取消（T8）：Runtime 常驻登记表跨调度器生命周期生效——
/// 在途子任务收尾、未认领子任务转 cancelled 并留痕，此后不再认领新工作。
#[test]
fn test11_midflight_cancel_stops_unclaimed_subtasks() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t8-cancel");
    // s1 响应延迟：在途期间测试线程可以从外部请求取消。
    let mut slow = MockResponse::json(200, chat_body("慢但完整", 4, 2));
    slow.delay = Duration::from_millis(1500);
    let server = MockServer::start(scripted(vec![slow]));
    // Never 策略不碰门禁：deny_all 兜底暴露误触。
    let gate: Arc<dyn ApprovalGate> = Arc::new(PolicyGate::deny_all());
    let rt = Arc::new(make_runtime(store.clone(), &server.url, gate, &ws, 24_000));

    // 链式 DAG s1 → s2 → s3：s1 在途取消时 s2/s3 尚未认领。
    let card = card(
        "t8-cancel",
        "目标",
        ApprovalPolicy::Never,
        vec![
            subtask("s1", Role::Executor, &[], "执行", Budget::default()),
            subtask("s2", Role::Executor, &["s1"], "执行", Budget::default()),
            subtask("s3", Role::Executor, &["s2"], "执行", Budget::default()),
        ],
    );
    let rt2 = Arc::clone(&rt);
    let runner = thread::spawn(move || rt2.run(&card));

    // 等 s1 被认领进入 running 再取消——避开「尚未认领」的时序竞态。
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let running = store
            .list_subtasks("t8-cancel")
            .expect("list subtasks")
            .iter()
            .any(|r| r.subtask_id == "s1" && r.status == "running");
        if running {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "s1 应在 10 秒内被认领进入 running"
        );
        thread::sleep(Duration::from_millis(10));
    }
    rt.request_cancel("t8-cancel");

    let outcome = runner.join().expect("run thread").expect("取消不是错误");
    assert_eq!(outcome.report.status, "cancelled");
    assert_eq!(outcome.report.done, 1, "在途的 s1 应收尾完成");
    assert_eq!(outcome.report.failed, 0);
    assert_eq!(outcome.report.cancelled, 2, "未认领的 s2/s3 应转 cancelled");
    assert_eq!(outcome.result.status, ResultStatus::Cancelled);
    assert_eq!(task_status(&store, "t8-cancel"), "cancelled");

    // 取消后不再认领新工作：模型只被调用一次（仅 s1）。
    assert_eq!(server.request_count(), 1);

    // 子任务终态核对。
    let rows = store.list_subtasks("t8-cancel").expect("rows");
    let status_of = |id: &str| {
        rows.iter()
            .find(|r| r.subtask_id == id)
            .map(|r| r.status.clone())
            .unwrap_or_default()
    };
    assert_eq!(status_of("s1"), "done");
    assert_eq!(status_of("s2"), "cancelled");
    assert_eq!(status_of("s3"), "cancelled");

    // 留痕：s2/s3 各一条 task_cancelled；claim 审计只有 s1。
    let cancelled = entries_of(&store, "t8-cancel", "task_cancelled");
    assert_eq!(cancelled.len(), 2);
    let mut ids: Vec<String> = cancelled
        .iter()
        .map(|e| e.subtask_id.clone().unwrap_or_default())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["s2".to_owned(), "s3".to_owned()]);
    let claimed = entries_of(&store, "t8-cancel", "subtask_claimed");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].subtask_id.as_deref(), Some("s1"));
}

/// ⑫ 通道门禁落库（T8）：待决项在请求发出前落库、按句柄决定后结清，
/// 句柄与审计账本一致（`approvals` ↔ `audit_log` 的对账键）。
#[test]
fn test12_channel_gate_persists_pending_and_settles() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t8-channel");
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("完成", 4, 2),
    )]));
    let (gate, responder) =
        ChannelGate::pair_with_store(Duration::from_secs(30), Some(Arc::clone(&store)));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    // 响应端线程：收到请求 → 待决项必须已落库 → 按句柄批准。
    let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen2 = Arc::clone(&seen);
    let store2 = Arc::clone(&store);
    let responder_thread = thread::spawn(move || {
        let req = responder
            .recv_request_timeout(Duration::from_secs(10))
            .expect("审批请求应到达");
        assert!(req.code.starts_with("APR-"), "句柄格式：{}", req.code);
        let pending = store2
            .get_approval(&req.code)
            .expect("query approval")
            .expect("请求发出前待决项必须已落库");
        assert_eq!(pending.status, APPROVAL_PENDING);
        assert_eq!(pending.task_code, "t8-channel");
        assert_eq!(pending.kind, "plan");
        *seen2.lock().unwrap() = Some(req.code.clone());
        responder.respond(&req.code, ApprovalDecision::approved("alice"))
    });

    let card = card(
        "t8-channel",
        "目标",
        ApprovalPolicy::Always,
        vec![subtask(
            "s1",
            Role::Executor,
            &[],
            "执行",
            Budget::default(),
        )],
    );
    let outcome = rt.run(&card).expect("批准后应跑完");
    assert!(responder_thread.join().expect("responder thread"));

    assert_eq!(outcome.result.status, ResultStatus::Done);
    let approval = outcome.plan_approval.expect("run 路径应携带审批决定");
    assert!(approval.approved);
    assert_eq!(approval.actor, "alice");

    // 结清：approved + actor + 决定时间；表中不再有待决项。
    let code = seen.lock().unwrap().clone().expect("句柄已捕获");
    let row = store
        .get_approval(&code)
        .expect("query")
        .expect("结清后记录保留");
    assert_eq!(row.status, APPROVAL_APPROVED);
    assert_eq!(row.actor.as_deref(), Some("alice"));
    assert!(row.decided_ms.is_some());
    assert!(
        store
            .list_pending_approvals()
            .expect("list pending")
            .is_empty()
    );

    // 对账键：请求与决定两条审计都携带同一句柄。
    let requested = entries_of(&store, "t8-channel", "approval_requested");
    assert_eq!(requested[0].payload["code"], code);
    let decided = entries_of(&store, "t8-channel", "approval_decision");
    assert_eq!(decided[0].payload["code"], code);
    assert_eq!(decided[0].payload["approved"], true);
}

/// ⑬ 通道门禁超时（T8）：fail-safe 拒绝并结清待决项；
/// 过期句柄的迟到答复被拒（门禁已释放该 waiter）。
#[test]
fn test13_channel_gate_timeout_settles_and_rejects_stale_reply() {
    let store = Arc::new(Store::open_in_memory().expect("open store"));
    let ws = TempWorkspace::new("t8-timeout");
    // 空脚本：若超时后仍有模型调用，500 会暴露问题。
    let server = MockServer::start(scripted(vec![]));
    let (gate, responder) =
        ChannelGate::pair_with_store(Duration::from_millis(150), Some(Arc::clone(&store)));
    let rt = make_runtime(store.clone(), &server.url, gate, &ws, 24_000);

    let card = card(
        "t8-timeout",
        "目标",
        ApprovalPolicy::Always,
        vec![subtask("s1", Role::Planner, &[], "规划", Budget::default())],
    );
    let runner = thread::spawn(move || rt.run(&card));

    // 请求到达（待决项已落库）但无人答复 → 门禁超时拒绝。
    let req = responder
        .recv_request_timeout(Duration::from_secs(5))
        .expect("审批请求应到达");
    let pending = store
        .get_approval(&req.code)
        .expect("query")
        .expect("待决项已落库");
    assert_eq!(pending.status, APPROVAL_PENDING);

    let err = runner
        .join()
        .expect("run thread")
        .expect_err("超时必须拒绝");
    match err {
        RuntimeError::PlanRejected(reason) => {
            assert!(reason.contains("timed out"), "拒绝原因应说明超时：{reason}")
        }
        other => panic!("expected PlanRejected, got {other:?}"),
    }

    // 结清：rejected + actor=timeout；表中不再有待决项；任务按 D7 置 cancelled。
    let row = store
        .get_approval(&req.code)
        .expect("query")
        .expect("记录保留");
    assert_eq!(row.status, APPROVAL_REJECTED);
    assert_eq!(row.actor.as_deref(), Some("timeout"));
    assert!(
        row.reason
            .as_deref()
            .unwrap_or_default()
            .contains("timed out")
    );
    assert!(
        store
            .list_pending_approvals()
            .expect("list pending")
            .is_empty()
    );
    assert_eq!(task_status(&store, "t8-timeout"), "cancelled");

    // 过期句柄：门禁已释放 waiter，迟到答复与未知句柄一律被拒。
    assert!(!responder.respond(&req.code, ApprovalDecision::approved("late")));
    assert!(!responder.respond("APR-never-existed", ApprovalDecision::approved("x")));

    // 决定审计同样留痕（actor=timeout）。
    let decided = entries_of(&store, "t8-timeout", "approval_decision");
    assert_eq!(decided[0].payload["code"], req.code);
    assert_eq!(decided[0].payload["approved"], false);
    assert_eq!(decided[0].actor.as_deref(), Some("timeout"));
}
