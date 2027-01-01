//! MCP 会话层测试（T7-B）：协议帧、工具面、任务执行、审批决定映射。
//!
//! 测试即宿主：直接驱动 [`Session::handle_line`]，从帧接收端读 worker 结果。
//! 进程级 stdio 闭环见 `tests/mcp_e2e.rs`（T7-D）。

mod common;

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use common::{
    MockResponse, MockServer, TempWorkspace, audit_kinds, card, chat_body, harness, local_config,
    router, scripted, session_with_config, subtask, task_status,
};
use nexus_model::{ModelConfig, PriceTable, Router};
use nexus_protocol::{ApprovalPolicy, Budget, Role};
use nexus_runtime::{PolicyGate, ScriptedGate};
use nexus_server::mcp::{InFrame, Outgoing, Session, WorkerMsg, mcp_tool_specs};
use nexus_store::{ApprovalInput, Store};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 发送一行请求，解析响应帧；`None` = 服务端不应答（通知/异步派发）。
fn send(session: &Session, line: &str) -> Option<Value> {
    match session.handle_line(line)? {
        Outgoing::Frame(s) | Outgoing::FrameThenExit(s) => {
            Some(serde_json::from_str(&s).expect("response is json"))
        }
    }
}

fn call(id: i64, name: &str, args: Value) -> String {
    json!({
        "jsonrpc": "2.0", "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    })
    .to_string()
}

/// 解析 `tools/call` 结果中的文本载荷（结果 JSON）。
fn payload_of(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    serde_json::from_str(text).expect("payload json")
}

fn card_json(code: &str, policy: ApprovalPolicy) -> Value {
    let card = card(
        code,
        "产出结论",
        policy,
        vec![subtask(
            "s1",
            Role::Planner,
            &[],
            "写一份结论",
            Budget::default(),
        )],
    );
    serde_json::to_value(card).expect("card to json")
}

fn recv_worker(rx: &Receiver<InFrame>) -> WorkerMsg {
    match rx.recv().expect("worker frame") {
        InFrame::Worker(msg) => msg,
        other => panic!("expected worker frame, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 协议帧（承接 T6 spike 的 4 项语义）
// ---------------------------------------------------------------------------

#[test]
fn initialize_roundtrip() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-init");
    let (session, _frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let resp = send(
        &session,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    )
    .expect("response");
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(resp["result"]["serverInfo"]["name"], "nexus-server");
    assert!(resp["result"]["capabilities"]["tools"].is_object());
}

#[test]
fn unknown_method_returns_error() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-unknown");
    let (session, _frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let resp = send(&session, r#"{"jsonrpc":"2.0","id":7,"method":"nope"}"#).expect("response");
    assert_eq!(resp["error"]["code"], -32601);
}

#[test]
fn malformed_frame_returns_parse_error() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-parse");
    let (session, _frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let resp = send(&session, "{not json").expect("error frame");
    assert_eq!(resp["error"]["code"], -32700);
    assert!(resp["id"].is_null());
}

#[test]
fn notification_without_id_is_silent() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-notify");
    let (session, _frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    assert!(send(&session, r#"{"jsonrpc":"2.0","method":"initialized"}"#).is_none());
}

#[test]
fn ping_returns_empty_result() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-ping");
    let (session, _frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let resp = send(&session, r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).expect("response");
    assert_eq!(resp["result"], json!({}));
}

// ---------------------------------------------------------------------------
// 工具面
// ---------------------------------------------------------------------------

#[test]
fn tools_list_exposes_console_tool_surface() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-toolist");
    let (session, _frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let resp = send(
        &session,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    )
    .expect("resp");
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        [
            "task_run",
            "task_resume",
            "task_status",
            "audit_query",
            "tools_list",
            // M8 自适应智能层工具面
            "adaptive_run",
            "memory_search",
            "memory_save",
            "skills_list",
            "skill_enable",
            "replans_list",
            // M9 认知闭环工具面
            "reflections_list",
            "templates_list",
            "template_enable",
            // M10 经验反馈账本
            "feedback_list",
            // M11 案例推理账本
            "case_list",
            // M12 候选计划评估账本
            "candidate_list",
            // M13 代码库索引与变更集账本
            "repo_map",
            "change_list",
            // T8 控制台工具面
            "tasks",
            "task_cancel",
            "approvals_pending",
            "usage_summary",
            "config_get",
            "config_set",
        ]
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["description"].as_str().is_some());
    }
    // 与公开的工具面定义一致（宿主可据此预校验）。
    assert_eq!(tools.len(), mcp_tool_specs().len());
}

#[test]
fn tools_list_tool_reports_builtin_specs() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-builtin");
    let (session, _frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let resp = send(&session, &call(4, "tools_list", json!({}))).expect("response");
    assert_eq!(resp["result"]["isError"], false);
    let payload = payload_of(&resp);
    let names: Vec<&str> = payload["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names.len(), 5);
    for expected in [
        "fs_read",
        "fs_write",
        "shell_exec",
        "http_fetch",
        "submit_result",
    ] {
        assert!(names.contains(&expected), "missing builtin tool {expected}");
    }
    // 权限声明随行（宿主可据此预判门禁）。
    assert!(payload["tools"][0]["permissions"].is_object());
}

#[test]
fn unknown_tool_and_missing_params_are_protocol_errors() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-params");
    let (session, frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let resp = send(&session, &call(5, "no_such_tool", json!({}))).expect("response");
    assert_eq!(resp["error"]["code"], -32602);

    let resp = send(&session, &call(6, "task_run", json!({}))).expect("response");
    assert_eq!(resp["error"]["code"], -32602);
    assert!(resp["error"]["message"].as_str().unwrap().contains("card"));

    let resp = send(&session, &call(7, "task_status", json!({}))).expect("response");
    assert_eq!(resp["error"]["code"], -32602);

    // 入参错在派发前拦截：不产生 worker 帧。
    assert!(frames.try_recv().is_err());
}

// ---------------------------------------------------------------------------
// 任务执行
// ---------------------------------------------------------------------------

#[test]
fn task_run_end_to_end_with_status_and_audit() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("ALL DONE", 12, 8),
    )]));
    let ws = TempWorkspace::new("mcp-run");
    let (session, frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    // Never 策略：门禁不应被询问（deny_all 兜底即暴露问题）。
    let line = call(
        1,
        "task_run",
        json!({ "card": card_json("T-MCP-1", ApprovalPolicy::Never) }),
    );
    assert!(
        session.handle_line(&line).is_none(),
        "task_run 应异步派发，不同步应答"
    );

    let WorkerMsg::Done(id, payload) = recv_worker(&frames) else {
        panic!("expected Done");
    };
    assert_eq!(id, json!(1));
    assert_eq!(payload["result"]["status"], "done");
    assert_eq!(payload["result"]["code"], "T-MCP-1");
    assert_eq!(payload["result"]["usage"]["tokens_in"], 12);
    assert_eq!(payload["report"]["done"], 1);
    assert_eq!(payload["report"]["status"], "done");
    // Never 策略：计划审批由策略自动放行（仍留痕，actor=policy）。
    assert_eq!(payload["plan_approval"]["approved"], true);
    assert_eq!(payload["plan_approval"]["actor"], "policy");
    // 模型确实收到了子任务输入。
    assert!(server.requests()[0].body.contains("写一份结论"));
    // Never 策略无审批留痕。
    assert!(!audit_kinds(&store, "T-MCP-1").contains(&"approval_requested".to_owned()));

    // 状态查询
    let resp = send(
        &session,
        &call(2, "task_status", json!({ "code": "T-MCP-1" })),
    )
    .expect("resp");
    assert_eq!(resp["result"]["isError"], false);
    let status = payload_of(&resp);
    assert_eq!(status["task"]["status"], "done");
    assert_eq!(status["task"]["subtask_count"], 1);
    assert_eq!(status["task"]["subtasks"][0]["subtask_id"], "s1");

    // 审计查询（按 kind 过滤）
    let resp = send(
        &session,
        &call(
            3,
            "audit_query",
            json!({ "code": "T-MCP-1", "kind": "task_finished" }),
        ),
    )
    .expect("resp");
    let audit = payload_of(&resp);
    assert_eq!(audit["audit"]["count"], 1);
    assert_eq!(audit["audit"]["entries"][0]["kind"], "task_finished");

    // 未知任务 → isError（执行错，非协议错）
    let resp = send(&session, &call(8, "task_status", json!({ "code": "GONE" }))).expect("resp");
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not found")
    );
}

#[test]
fn task_run_invalid_card_is_params_error() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-badcard");
    let (session, frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    // 协议版本不符 → 边界校验同步回 -32602，不派发 worker。
    let mut bad = card_json("T-MCP-BAD", ApprovalPolicy::Never);
    bad["protocol_version"] = json!("v999");
    let resp = send(&session, &call(1, "task_run", json!({ "card": bad }))).expect("response");
    assert_eq!(resp["error"]["code"], -32602);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("version"),
        "{}",
        resp["error"]["message"]
    );

    // 反序列化失败（缺字段）→ 同样同步 -32602。
    let resp = send(
        &session,
        &call(2, "task_run", json!({ "card": { "code": "" } })),
    )
    .expect("response");
    assert_eq!(resp["error"]["code"], -32602);
    assert!(frames.try_recv().is_err());
}

#[test]
fn task_run_plan_rejected_reports_is_error_and_audits() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-reject");
    // Always 策略 + 空脚本门禁 → 拒绝（fail-safe）。
    let (session, frames, _decisions, store) =
        harness(&server.url, Arc::new(ScriptedGate::new(vec![])), &ws);

    let line = call(
        1,
        "task_run",
        json!({ "card": card_json("T-MCP-R", ApprovalPolicy::Always) }),
    );
    assert!(session.handle_line(&line).is_none());
    let WorkerMsg::Failed(id, message) = recv_worker(&frames) else {
        panic!("expected Failed");
    };
    assert_eq!(id, json!(1));
    assert!(message.contains("plan approval rejected"), "{message}");

    // 拒绝双路径留痕 + 任务置 cancelled（策划案 L174 验收锚点）。
    let kinds = audit_kinds(&store, "T-MCP-R");
    assert!(
        kinds.contains(&"approval_requested".to_owned()),
        "{kinds:?}"
    );
    assert!(kinds.contains(&"approval_decision".to_owned()), "{kinds:?}");
    assert_eq!(task_status(&store, "T-MCP-R"), "cancelled");
    // 计划被拒 → 不应触达模型。
    assert_eq!(server.request_count(), 0);
}

#[test]
fn task_run_model_failure_is_result_not_protocol_error() {
    // 空脚本 → 模型 500 → 子任务失败：属执行结果（isError=false），非协议错。
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-fail");
    let (session, frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let line = call(
        1,
        "task_run",
        json!({ "card": card_json("T-MCP-F", ApprovalPolicy::Never) }),
    );
    assert!(session.handle_line(&line).is_none());
    let WorkerMsg::Done(_, payload) = recv_worker(&frames) else {
        panic!("expected Done");
    };
    assert_eq!(payload["result"]["status"], "failed");
    assert_eq!(payload["report"]["failed"], 1);
    assert!(
        payload["result"]["error"]
            .as_str()
            .unwrap()
            .contains("failed")
    );
}

#[test]
fn task_resume_unknown_code_reports_not_found() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-resume");
    let (session, frames, _decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    let line = call(1, "task_resume", json!({ "code": "GONE" }));
    assert!(session.handle_line(&line).is_none());
    let WorkerMsg::Failed(_, message) = recv_worker(&frames) else {
        panic!("expected Failed");
    };
    assert!(message.contains("not found"), "{message}");
}

// ---------------------------------------------------------------------------
// 审批决定映射
// ---------------------------------------------------------------------------

#[test]
fn approval_respond_maps_host_decision() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-approve");
    let (session, _frames, decisions, _store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    // 批准
    let resp = send(
        &session,
        r#"{"jsonrpc":"2.0","id":9,"method":"approval/respond","params":{"code":"APR-1","approved":true}}"#,
    )
    .expect("response");
    assert_eq!(resp["result"]["ok"], true);
    let (code, decision) = decisions.recv().expect("decision");
    assert_eq!(code, "APR-1", "句柄须原样带回，供中继线程路由");
    assert!(decision.approved);
    assert_eq!(decision.actor, "mcp");
    assert!(decision.reason.is_none());

    // 拒绝 + 原因
    send(
        &session,
        r#"{"jsonrpc":"2.0","id":10,"method":"approval/respond","params":{"code":"APR-2","approved":false,"reason":"超出预算"}}"#,
    )
    .expect("response");
    let (code, decision) = decisions.recv().expect("decision");
    assert_eq!(code, "APR-2");
    assert!(!decision.approved);
    assert_eq!(decision.reason.as_deref(), Some("超出预算"));

    // 入参不可解析 → fail-safe 拒绝（宁可错停不可错放）。
    send(
        &session,
        r#"{"jsonrpc":"2.0","id":11,"method":"approval/respond","params":{"code":"APR-3","approved":"yes"}}"#,
    )
    .expect("response");
    let (_, decision) = decisions.recv().expect("decision");
    assert!(!decision.approved);
    assert!(decision.reason.unwrap().contains("invalid"));

    // 缺 code → 无从路由，按入参错误拒绝，且不产生决定。
    let resp = send(
        &session,
        r#"{"jsonrpc":"2.0","id":12,"method":"approval/respond","params":{"approved":true}}"#,
    )
    .expect("response");
    assert_eq!(resp["error"]["code"], -32602);
    assert!(
        decisions.try_recv().is_err(),
        "缺句柄不应产生一条无处投递的决定"
    );
}

// ---------------------------------------------------------------------------
// T8 控制台工具面：tasks / task_cancel / approvals_pending / usage_summary /
// audit_query.after_seq / config_get / config_set
// ---------------------------------------------------------------------------

fn one_subtask_dag() -> Vec<nexus_protocol::SubTask> {
    vec![subtask(
        "s1",
        Role::Planner,
        &[],
        "写一份结论",
        Budget::default(),
    )]
}

#[test]
fn tasks_tool_lists_and_filters() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-tasks");
    let (session, _frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    // 直接造两条任务（pending），再把其中一条推到 done。
    store
        .insert_task(&card(
            "T-LIST-A",
            "目标 A",
            ApprovalPolicy::Never,
            one_subtask_dag(),
        ))
        .expect("insert A");
    store
        .insert_task(&card(
            "T-LIST-B",
            "目标 B",
            ApprovalPolicy::Never,
            one_subtask_dag(),
        ))
        .expect("insert B");
    store.set_task_status("T-LIST-B", "done").expect("set done");

    // 无过滤：全部任务。
    let resp = send(&session, &call(1, "tasks", json!({}))).expect("resp");
    assert_eq!(resp["result"]["isError"], false);
    let payload = payload_of(&resp);
    assert_eq!(payload["count"], 2);
    assert_eq!(payload["total"], 2);
    let codes: Vec<&str> = payload["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, ["T-LIST-A", "T-LIST-B"]);

    // 状态过滤。
    let resp = send(&session, &call(2, "tasks", json!({ "status": "done" }))).expect("resp");
    let payload = payload_of(&resp);
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["total"], 1);
    assert_eq!(payload["tasks"][0]["code"], "T-LIST-B");
    assert_eq!(payload["tasks"][0]["status"], "done");

    // limit 截断：count 为截断后条数，total 仍为截断前总数。
    let resp = send(&session, &call(3, "tasks", json!({ "limit": 1 }))).expect("resp");
    let payload = payload_of(&resp);
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["total"], 2);
}

#[test]
fn task_cancel_unknown_or_finished_is_is_error() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-cancel-guard");
    let (session, _frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    // 未知任务 → isError（执行错语义，非协议错）。
    let resp = send(&session, &call(1, "task_cancel", json!({ "code": "GONE" }))).expect("resp");
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not found")
    );

    // 已终态 → isError "already finished"。
    store
        .insert_task(&card(
            "T-CANCEL-DONE",
            "目标",
            ApprovalPolicy::Never,
            one_subtask_dag(),
        ))
        .expect("insert");
    store
        .set_task_status("T-CANCEL-DONE", "done")
        .expect("set done");
    let resp = send(
        &session,
        &call(2, "task_cancel", json!({ "code": "T-CANCEL-DONE" })),
    )
    .expect("resp");
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("already finished")
    );

    // 缺 code → 入参协议错。
    let resp = send(&session, &call(3, "task_cancel", json!({}))).expect("resp");
    assert_eq!(resp["error"]["code"], -32602);
}

#[test]
fn task_cancel_flags_pending_task_and_audits() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-cancel-ok");
    let (session, frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    store
        .insert_task(&card(
            "T-CANCEL-1",
            "目标",
            ApprovalPolicy::Never,
            one_subtask_dag(),
        ))
        .expect("insert");

    let resp = send(
        &session,
        &call(1, "task_cancel", json!({ "code": "T-CANCEL-1" })),
    )
    .expect("resp");
    assert_eq!(resp["result"]["isError"], false);
    let payload = payload_of(&resp);
    assert_eq!(payload["code"], "T-CANCEL-1");
    assert_eq!(payload["cancelled"], true);

    // 任务级取消留痕：actor=mcp、subtask_id=None（区别于调度器逐子任务记录）。
    let entries = store
        .query_audit(Some("T-CANCEL-1"), Some("task_cancelled"), 10)
        .expect("query audit");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].actor.as_deref(), Some("mcp"));
    assert!(entries[0].subtask_id.is_none());

    // 取消标志对后续执行生效：同码 task_run 首轮即归一取消，不触达模型。
    let line = call(
        2,
        "task_run",
        json!({ "card": card_json("T-CANCEL-1", ApprovalPolicy::Never) }),
    );
    assert!(session.handle_line(&line).is_none());
    let WorkerMsg::Done(_, payload) = recv_worker(&frames) else {
        panic!("expected Done");
    };
    assert_eq!(payload["result"]["status"], "cancelled");
    assert_eq!(payload["report"]["cancelled"], 1);
    assert_eq!(payload["report"]["done"], 0);
    assert_eq!(server.request_count(), 0, "取消后不应触达模型");
    assert_eq!(task_status(&store, "T-CANCEL-1"), "cancelled");
}

#[test]
fn approvals_pending_lists_pending_rows() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-appr");
    let (session, _frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    // 空库 → 空清单。
    let resp = send(&session, &call(1, "approvals_pending", json!({}))).expect("resp");
    let payload = payload_of(&resp);
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(payload["count"], 0);

    store
        .insert_pending_approval(&ApprovalInput {
            code: "APR-TEST-1",
            task_code: "T-APPR",
            subtask_id: Some("s1"),
            kind: "tool_call",
            risk: "high",
            tool: Some("shell_exec"),
            detail: &json!({ "command": "rm -rf /tmp/x" }),
        })
        .expect("insert approval");

    let resp = send(&session, &call(2, "approvals_pending", json!({}))).expect("resp");
    let payload = payload_of(&resp);
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["items"][0]["code"], "APR-TEST-1");
    assert_eq!(payload["items"][0]["task_code"], "T-APPR");
    assert_eq!(payload["items"][0]["subtask_id"], "s1");
    assert_eq!(payload["items"][0]["tool"], "shell_exec");
    assert_eq!(payload["items"][0]["detail"]["command"], "rm -rf /tmp/x");
    assert!(payload["items"][0]["requested_ms"].as_i64().unwrap() > 0);
}

#[test]
fn audit_query_after_seq_returns_only_new_entries() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("OK", 3, 2),
    )]));
    let ws = TempWorkspace::new("mcp-after-seq");
    let (session, frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);

    // 跑一个任务产生审计条目。
    let line = call(
        1,
        "task_run",
        json!({ "card": card_json("T-SEQ", ApprovalPolicy::Never) }),
    );
    assert!(session.handle_line(&line).is_none());
    let _ = recv_worker(&frames);

    // 第一页：全量。
    let resp = send(
        &session,
        &call(2, "audit_query", json!({ "code": "T-SEQ" })),
    )
    .expect("resp");
    let first = payload_of(&resp);
    let count = first["audit"]["count"].as_i64().expect("count");
    assert!(count > 0);
    let last_seq = first["audit"]["entries"][count as usize - 1]["seq"]
        .as_i64()
        .expect("last seq");

    // 第二页：after_seq=last_seq → 空。
    let resp = send(
        &session,
        &call(
            3,
            "audit_query",
            json!({ "code": "T-SEQ", "after_seq": last_seq }),
        ),
    )
    .expect("resp");
    let second = payload_of(&resp);
    assert_eq!(second["audit"]["count"], 0);

    // 追加新审计 → 只回新条目，seq 严格递增。
    store
        .append_audit(
            "task_cancelled",
            Some("T-SEQ"),
            None,
            Some("mcp"),
            &json!({}),
        )
        .expect("append audit");
    let resp = send(
        &session,
        &call(
            4,
            "audit_query",
            json!({ "code": "T-SEQ", "after_seq": last_seq }),
        ),
    )
    .expect("resp");
    let third = payload_of(&resp);
    assert_eq!(third["audit"]["count"], 1);
    assert_eq!(third["audit"]["entries"][0]["kind"], "task_cancelled");
    assert!(third["audit"]["entries"][0]["seq"].as_i64().expect("seq") > last_seq);
}

#[test]
fn usage_summary_aggregates_model_call_audits() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("OK", 11, 7),
    )]));
    let ws = TempWorkspace::new("mcp-usage");
    // Router 接上 store：真实执行会写 model_call 审计入库
    // （`harness` 的缺省 Router 无 store，不产生模型审计）。
    let store = Arc::new(Store::open_in_memory().expect("memory store"));
    let router = Arc::new(
        Router::new(
            &local_config(&server.url),
            Some(store.clone()),
            PriceTable::default(),
        )
        .expect("router with local tier"),
    );
    let (session, frames, _decisions) = session_with_config(
        store.clone(),
        router,
        Arc::new(PolicyGate::deny_all()),
        &ws.root,
        None,
    );

    // 跑一次任务（真实 model_call 审计；mock 模型未收录价目 → cost=0）。
    let line = call(
        1,
        "task_run",
        json!({ "card": card_json("T-USAGE", ApprovalPolicy::Never) }),
    );
    assert!(session.handle_line(&line).is_none());
    let _ = recv_worker(&frames);

    // 再手工追加一条已知值的 model_call 审计，验证聚合数学。
    store
        .append_audit(
            "model_call",
            None,
            None,
            Some("router"),
            &json!({ "tokens_in": 100, "tokens_out": 50, "cost_micros": 1234 }),
        )
        .expect("append model_call");

    let resp = send(&session, &call(2, "usage_summary", json!({}))).expect("resp");
    assert_eq!(resp["result"]["isError"], false);
    let payload = payload_of(&resp);
    assert_eq!(payload["scope"], "global");
    assert_eq!(payload["calls"], 2);

    // 验证段第 6 项：汇总 == 各 model_call payload 之和。
    let entries = store
        .query_audit(None, Some("model_call"), 100)
        .expect("query model_call");
    let sum = |field: &str| -> u64 {
        entries
            .iter()
            .map(|e| e.payload[field].as_u64().unwrap_or(0))
            .sum()
    };
    assert_eq!(payload["tokens_in"], sum("tokens_in"));
    assert_eq!(payload["tokens_out"], sum("tokens_out"));
    assert_eq!(payload["cost_micros"], sum("cost_micros"));
    assert_eq!(payload["by_kind"]["model_call"]["count"], 2);
    assert_eq!(
        payload["by_kind"]["model_call"]["cost_micros"],
        payload["cost_micros"]
    );

    // 按 code 过滤：model_call 审计无任务归属 → 空汇总（工具描述已如实说明）。
    let resp = send(
        &session,
        &call(3, "usage_summary", json!({ "code": "T-USAGE" })),
    )
    .expect("resp");
    let filtered = payload_of(&resp);
    assert_eq!(filtered["scope"], "task");
    assert_eq!(filtered["calls"], 0);
    assert_eq!(filtered["tokens_in"], 0);
    assert_eq!(filtered["cost_micros"], 0);
}

#[test]
fn config_get_masks_api_keys() {
    let ws = TempWorkspace::new("mcp-cfg-get");
    // 三层各带一个明文 key 的配置文件。
    let cfg_path = ws.root.join("model.toml");
    std::fs::write(
        &cfg_path,
        r#"[local]
enabled = true
base_url = "http://127.0.0.1:9/v1"
model = "local-model"
api_key = "sk-local-secret"

[[byok]]
name = "deepseek"
protocol = "openai"
base_url = "https://api.deepseek.com/v1"
model = "deepseek-chat"
api_key = "sk-byok-secret"

[platform]
enabled = true
base_url = "https://platform.example.com/v1"
model = "platform-model"
api_key = "sk-platform-secret"
"#,
    )
    .expect("write config");

    let store = Arc::new(Store::open_in_memory().expect("memory store"));
    let (session, _frames, _decisions) = session_with_config(
        store,
        router(&local_config("http://127.0.0.1:9/v1")),
        Arc::new(PolicyGate::deny_all()),
        &ws.root,
        Some(cfg_path.clone()),
    );

    let resp = send(&session, &call(1, "config_get", json!({}))).expect("resp");
    assert_eq!(resp["result"]["isError"], false);
    // 验证段第 5 项：载荷全文不得出现任何 key 明文。
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text")
        .to_owned();
    for secret in ["sk-local-secret", "sk-byok-secret", "sk-platform-secret"] {
        assert!(!text.contains(secret), "config_get 泄露了 {secret}");
    }
    let payload = payload_of(&resp);
    assert_eq!(payload["path"], cfg_path.to_string_lossy().as_ref());
    assert_eq!(payload["local"]["api_key"], "***");
    assert_eq!(payload["local"]["model"], "local-model");
    assert_eq!(payload["byok"][0]["api_key"], "***");
    assert_eq!(payload["byok"][0]["protocol"], "openai");
    assert_eq!(payload["byok"][0]["name"], "deepseek");
    assert_eq!(payload["platform"]["api_key"], "***");
    assert_eq!(payload["platform"]["enabled"], true);
    assert_eq!(payload["skipped"].as_array().unwrap().len(), 0);
}

#[test]
fn config_set_writes_scalar_and_never_echoes_secret() {
    let ws = TempWorkspace::new("mcp-cfg-set");
    // 起始配置已含 key（验证 config_set 不破坏既有内容、也不回显）。
    let cfg_path = ws.root.join("model.toml");
    std::fs::write(
        &cfg_path,
        "[local]\nenabled = true\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"sk-existing-secret\"\n",
    )
    .expect("write config");

    let store = Arc::new(Store::open_in_memory().expect("memory store"));
    let (session, _frames, _decisions) = session_with_config(
        store,
        router(&local_config("http://127.0.0.1:9/v1")),
        Arc::new(PolicyGate::deny_all()),
        &ws.root,
        Some(cfg_path.clone()),
    );

    // 写标量 → applied + restart_required。
    let resp = send(
        &session,
        &call(
            1,
            "config_set",
            json!({ "section": "local", "key": "model", "value": "gpt-x" }),
        ),
    )
    .expect("resp");
    assert_eq!(resp["result"]["isError"], false);
    let payload = payload_of(&resp);
    assert_eq!(payload["applied"], true);
    assert_eq!(payload["restart_required"], true);
    assert_eq!(payload["section"], "local");
    assert_eq!(payload["key"], "model");

    // 文件落盘：既有内容保留 + 新键生效 + 仍可解析。
    let text = std::fs::read_to_string(&cfg_path).expect("read config");
    assert!(
        text.contains("sk-existing-secret"),
        "config_set 不应破坏既有内容: {text}"
    );
    assert!(text.contains("gpt-x"), "{text}");
    ModelConfig::load(&cfg_path).expect("config still parseable");

    // 验证段第 5 项：写 key 时响应载荷不得出现明文（只进文件、不出载荷）。
    let resp = send(
        &session,
        &call(
            2,
            "config_set",
            json!({ "section": "local", "key": "api_key", "value": "sk-super-secret" }),
        ),
    )
    .expect("resp");
    let raw = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text")
        .to_owned();
    assert!(
        !raw.contains("sk-super-secret"),
        "config_set 泄露了 key: {raw}"
    );
    // 写后 config_get 读回 → 掩码。
    let resp = send(&session, &call(3, "config_get", json!({}))).expect("resp");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text")
        .to_owned();
    assert!(!text.contains("sk-super-secret"), "{text}");
    assert_eq!(payload_of(&resp)["local"]["api_key"], "***");

    // 数组/对象 → isError（标量接口覆盖不到数组型表）。
    let resp = send(
        &session,
        &call(
            4,
            "config_set",
            json!({ "section": "local", "key": "x", "value": json!(["a"]) }),
        ),
    )
    .expect("resp");
    assert_eq!(resp["result"]["isError"], true);

    // 缺 section → 入参协议错。
    let resp = send(
        &session,
        &call(5, "config_set", json!({ "key": "k", "value": json!(1) })),
    )
    .expect("resp");
    assert_eq!(resp["error"]["code"], -32602);
}

// ---------------------------------------------------------------------------
// 降级壳（引擎装配失败）
// ---------------------------------------------------------------------------

#[test]
fn degraded_session_serves_protocol_and_rejects_tasks() {
    let (frame_tx, frames) = channel();
    let (decision_tx, _decisions) = channel();
    let session = Session::degraded("model config missing".to_owned(), frame_tx, decision_tx);

    // 协议面照常服务（壳层不会因配置缺失失去会话）。
    let resp = send(
        &session,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    )
    .expect("response");
    assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
    let resp = send(
        &session,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    )
    .expect("resp");
    assert_eq!(resp["result"]["tools"].as_array().unwrap().len(), 25);

    // 任务类工具明确回绝并带上原因（同步，不派发 worker）。
    for (id, name, args) in [
        (
            3,
            "task_run",
            json!({ "card": card_json("T-DEG", ApprovalPolicy::Never) }),
        ),
        (4, "task_resume", json!({ "code": "T-DEG" })),
        (5, "task_cancel", json!({ "code": "T-DEG" })),
    ] {
        let resp = send(&session, &call(id, name, args)).expect("response");
        assert_eq!(resp["result"]["isError"], true, "{name}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("model config missing"), "{text}");
    }
    assert!(frames.try_recv().is_err());
}

#[test]
fn m12_candidate_list_tool_returns_ledger() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-candidate-list");
    let (session, _frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);
    store
        .save_plan_candidates(&[nexus_store::PlanCandidateInput {
            id: "cand-mcp-1".into(),
            task_code: "T-MCP".into(),
            round: 1,
            strategy: "coding".into(),
            dag: json!([{"id": "requirements"}]),
            score: 2.0,
            reasons: vec!["研发闭环含独立测试验证阶段".into()],
            selected: true,
            tenant_id: String::new(),
        }])
        .expect("save candidate");

    let resp = send(
        &session,
        &call(
            77,
            "candidate_list",
            json!({"task_code": "T-MCP", "limit": 10}),
        ),
    )
    .expect("response");
    let data = payload_of(&resp);
    assert_eq!(data["count"], 1);
    assert_eq!(data["candidates"][0]["id"], "cand-mcp-1");
    assert_eq!(data["candidates"][0]["strategy"], "coding");
    assert_eq!(data["candidates"][0]["selected"], true);
}

#[test]
fn m13_repo_map_and_change_list_tools_return_ledgers() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-repo-map");
    let root = ws.root.join("sample");
    std::fs::create_dir_all(&root).expect("mkdir sample");
    std::fs::write(
        root.join("lib.rs"),
        "pub fn index_repo() {}\n",
    )
    .expect("write fixture");
    let (session, _frames, _decisions, store) =
        harness(&server.url, Arc::new(PolicyGate::deny_all()), &ws);
    store
        .save_change_set(&nexus_store::ChangeSetInput {
            id: "cs-mcp-1".into(),
            task_code: "T-MCP".into(),
            round: 1,
            files: vec!["sample/lib.rs".into()],
            impact: vec!["sample/main.rs".into()],
            verification: vec!["cargo test -p nexus-runtime".into()],
            status: "completed".into(),
            tenant_id: String::new(),
        })
        .expect("save change set");

    let resp = send(
        &session,
        &call(
            78,
            "repo_map",
            json!({"workspace": ws.root.to_string_lossy(), "limit": 20}),
        ),
    )
    .expect("response");
    let data = payload_of(&resp);
    assert_eq!(data["count"], 1);
    assert_eq!(data["files"][0]["path"], "sample/lib.rs");
    assert_eq!(data["files"][0]["symbols"][0], "index_repo");

    let resp = send(
        &session,
        &call(79, "change_list", json!({"task_code": "T-MCP", "limit": 10})),
    )
    .expect("response");
    let data = payload_of(&resp);
    assert_eq!(data["count"], 1);
    assert_eq!(data["changes"][0]["id"], "cs-mcp-1");
    assert_eq!(data["changes"][0]["status"], "completed");
    assert_eq!(
        data["changes"][0]["verification"][0],
        "cargo test -p nexus-runtime"
    );
}
