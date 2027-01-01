//! stdio MCP Server（T7）：JSON-RPC 2.0 over stdin/stdout，任务级工具面。
//!
//! 并发模型（D3）：stdin 线程 + task worker 线程 + 审批中继线程 → 统一
//! `mpsc<InFrame>` → 主循环单线程写 stdout。零锁、无写竞争；JSON-RPC 按 id
//! 配对，响应允许乱序；`task_run`/`task_resume` 派发 worker，主循环不阻塞，
//! 仍可继续收 `approval/respond`、`ping`、`shutdown`。
//!
//! 审批通道（D4）：[`ChannelGate`] + 中继线程。请求经自定义通知
//! `notifications/approval_request` 上行，宿主用 `approval/respond`
//! （`{approved, reason?}`）下行；宿主不响应则门禁侧超时拒绝（fail-safe）。
//!
//! 错误分类（D7）：协议/入参错 → JSON-RPC error 帧（-32602）；
//! 任务执行错 → `tools/call` 结果 `isError=true`（宿主可见、会话不中断）。
//!
//! 退出（D8）：`shutdown` 应答后 `process::exit(0)`，运行中 worker 由进程终止
//! 强断——任务状态与检查点已落库，可经 `task_resume` 续跑。

use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use nexus_model::{AUDIT_MODEL_CALL, ModelConfig, default_config_path};
use nexus_protocol::{ApprovalPolicy, Constraints, Privacy, TaskCard, validate};
use nexus_runtime::{
    AdaptiveOptions, ApprovalDecision, ApprovalRequest, ApprovalResponder, Runtime, RuntimeError,
};
use nexus_store::{AuditEntry, Store, StoreError, SubTaskRow};
use nexus_tools::{HostConfig, ToolHost};
use serde_json::{Value, json};

use crate::VERSION;
use crate::engine::Engine;

/// MCP 协议版本（握手回显；宿主未协商能力时以此为准）。
pub const MCP_PROTOCOL: &str = "2024-11-05";

/// 审批请求上行通知方法名（自定义，非 MCP 标准 elicitation）。
pub const APPROVAL_NOTICE: &str = "notifications/approval_request";

/// 审计/状态查询默认条数上限。
const DEFAULT_AUDIT_LIMIT: i64 = 200;
const MAX_AUDIT_LIMIT: i64 = 1000;

/// 任务列表默认/上限条数（与审计查询一致的量级）。
const DEFAULT_TASK_LIMIT: i64 = 200;
const MAX_TASK_LIMIT: i64 = 1000;

/// 用量汇总扫描上限：本地账本量级足够，避免全表无界扫描。
const USAGE_SCAN_LIMIT: i64 = 1_000_000;

/// 配置 key 掩码（与 `nexus_model` 的 `Debug` 掩码约定一致，读取侧一律不泄明文）。
const MASK: &str = "***";

// ---------------------------------------------------------------------------
// 帧类型
// ---------------------------------------------------------------------------

/// 主循环输入帧：三个生产者汇聚到单通道。
#[derive(Debug)]
pub enum InFrame {
    /// stdin 线程：原始 JSON-RPC 行。
    Line(String),
    /// stdin 线程结束（宿主断开）。
    Eof,
    /// task worker 线程：执行结果。
    Worker(WorkerMsg),
    /// 审批中继线程：服务端通知。
    Notify(Value),
}

/// task worker 线程的产出。
#[derive(Debug)]
pub enum WorkerMsg {
    /// 成功：`(请求 id, 结果载荷)`。
    Done(Value, Value),
    /// 协议/入参错 → JSON-RPC error(-32602)。
    Invalid(Value, String),
    /// 执行错 → `tools/call` `isError=true`。
    Failed(Value, String),
}

/// 主循环输出。
#[derive(Debug)]
pub enum Outgoing {
    /// 写一帧到 stdout。
    Frame(String),
    /// 写最后一帧后退出进程（`shutdown` 应答）。
    FrameThenExit(String),
}

// ---------------------------------------------------------------------------
// 会话：单行请求 → 输出帧（纯函数式，便于单测）
// ---------------------------------------------------------------------------

/// 宿主审批答复：审批句柄 + 决定。
///
/// 带句柄是因为并行子任务可能同时产生多条待决审批，中继线程必须知道
/// 这条答复对应哪一次门禁请求，不能「谁先收到就喂谁」。
pub type ApprovalReply = (String, ApprovalDecision);

/// MCP 会话：持有引擎组件与两条输出通道。
pub struct Session {
    store: Arc<Store>,
    /// `None` = 引擎装配失败的降级壳（任务类工具回 isError 说明原因）。
    runtime: Option<Arc<Runtime>>,
    tools: Arc<ToolHost>,
    /// 模型配置路径（`None` = 走 `default_config_path()` 解析）；设置视图读写此文件。
    config_path: Option<PathBuf>,
    /// 降级原因（装配失败时非空）。
    degraded: Option<String>,
    /// worker 派发通道。
    frame_tx: Sender<InFrame>,
    /// 审批答复下行通道（中继线程消费并按句柄路由）。
    decision_tx: Sender<ApprovalReply>,
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        runtime: Arc<Runtime>,
        tools: Arc<ToolHost>,
        config_path: Option<PathBuf>,
        frame_tx: Sender<InFrame>,
        decision_tx: Sender<ApprovalReply>,
    ) -> Self {
        Self {
            store,
            runtime: Some(runtime),
            tools,
            config_path,
            degraded: None,
            frame_tx,
            decision_tx,
        }
    }

    /// 降级壳：模型配置/数据库不可用时仍服务协议面（握手、工具清单），
    /// 任务类工具明确回绝并带上原因——壳层不必因配置缺失而失去整个会话。
    pub fn degraded(
        reason: String,
        frame_tx: Sender<InFrame>,
        decision_tx: Sender<ApprovalReply>,
    ) -> Self {
        Self {
            store: Arc::new(Store::open_in_memory().expect("in-memory store")),
            runtime: None,
            tools: Arc::new(ToolHost::new(HostConfig::default())),
            config_path: None,
            degraded: Some(reason),
            frame_tx,
            decision_tx,
        }
    }

    fn degraded_message(&self) -> String {
        format!(
            "engine unavailable: {}",
            self.degraded.as_deref().unwrap_or("unknown reason")
        )
    }

    /// 处理一行请求；`None` = 不应答（通知类消息）。
    pub fn handle_line(&self, line: &str) -> Option<Outgoing> {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return Some(Outgoing::Frame(error_response(
                Value::Null,
                -32700,
                "parse error",
            )));
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let Some(id) = msg.get("id").cloned().filter(|v| !v.is_null()) else {
            // 无 id：通知（initialized / notifications/*），不应答。
            return None;
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
        match method {
            "initialize" => Some(Outgoing::Frame(ok_response(
                id,
                json!({
                    "protocolVersion": MCP_PROTOCOL,
                    "serverInfo": { "name": "nexus-server", "version": VERSION },
                    "capabilities": { "tools": {} }
                }),
            ))),
            "ping" => Some(Outgoing::Frame(ok_response(id, json!({})))),
            "tools/list" => Some(Outgoing::Frame(ok_response(
                id,
                json!({ "tools": mcp_tool_specs() }),
            ))),
            "tools/call" => self.tool_call(id, &params),
            "approval/respond" => Some(self.approval_respond(id, &params)),
            "shutdown" => Some(Outgoing::FrameThenExit(ok_response(
                id,
                json!({ "ok": true }),
            ))),
            _ => Some(Outgoing::Frame(error_response(
                id,
                -32601,
                "method not found",
            ))),
        }
    }

    /// `tools/call` 分发：异步工具派发 worker（返回 `None`，响应稍后送达）。
    fn tool_call(&self, id: Value, params: &Value) -> Option<Outgoing> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Some(Outgoing::Frame(error_response(
                id,
                -32602,
                "missing params.name",
            )));
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match name {
            "task_run" => self.tool_task_run(id, &args),
            "adaptive_run" => self.tool_adaptive_run(id, &args),
            "task_resume" => self.tool_task_resume(id, &args),
            "task_status" => {
                let Some(code) = str_param(&args, "code") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.code",
                    )));
                };
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.tool_task_status(code).map(|t| json!({ "task": t })),
                )))
            }
            "audit_query" => {
                let Some(code) = str_param(&args, "code") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.code",
                    )));
                };
                let kind = args.get("kind").and_then(Value::as_str);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_i64)
                    .unwrap_or(DEFAULT_AUDIT_LIMIT)
                    .clamp(1, MAX_AUDIT_LIMIT);
                let after_seq = args.get("after_seq").and_then(Value::as_i64);
                Some(Outgoing::Frame(
                    self.respond_tool(
                        id,
                        self.tool_audit_query(code, kind, limit, after_seq)
                            .map(|a| json!({ "audit": a })),
                    ),
                ))
            }
            "tools_list" => Some(Outgoing::Frame(
                self.respond_tool(id, self.tool_tools_list().map(|t| json!({ "tools": t }))),
            )),
            // T8 控制台工具面：同步只读/写入，无需派发 worker。
            "tasks" => {
                let status = args.get("status").and_then(Value::as_str);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_i64)
                    .unwrap_or(DEFAULT_TASK_LIMIT)
                    .clamp(1, MAX_TASK_LIMIT);
                Some(Outgoing::Frame(
                    self.respond_tool(id, self.tool_tasks(status, limit)),
                ))
            }
            "task_cancel" => {
                let Some(code) = str_param(&args, "code") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.code",
                    )));
                };
                Some(Outgoing::Frame(
                    self.respond_tool(id, self.tool_task_cancel(code)),
                ))
            }
            "approvals_pending" => Some(Outgoing::Frame(
                self.respond_tool(id, self.tool_approvals_pending()),
            )),
            "usage_summary" => {
                let code = args.get("code").and_then(Value::as_str);
                Some(Outgoing::Frame(
                    self.respond_tool(id, self.tool_usage_summary(code)),
                ))
            }
            "config_get" => Some(Outgoing::Frame(
                self.respond_tool(id, self.tool_config_get()),
            )),
            "config_set" => {
                let Some(section) = str_param(&args, "section") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.section",
                    )));
                };
                let Some(key) = str_param(&args, "key") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.key",
                    )));
                };
                let Some(value) = args.get("value") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.value",
                    )));
                };
                Some(Outgoing::Frame(
                    self.respond_tool(id, self.tool_config_set(section, key, value)),
                ))
            }
            // M8 自适应智能层工具面（同步读写账本）
            "memory_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args
                    .get("limit")
                    .and_then(Value::as_i64)
                    .unwrap_or(10)
                    .clamp(1, 50) as usize;
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.tool_memory_search(query, limit),
                )))
            }
            "memory_save" => Some(Outgoing::Frame(self.respond_tool(
                id,
                self.tool_memory_save(&args),
            ))),
            "skills_list" => {
                let enabled_only = args
                    .get("enabled_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_agent_skills(enabled_only)
                        .map(|skills| json!({"count": skills.len(), "skills": skills}))
                        .map_err(|e| e.to_string()),
                )))
            }
            "skill_enable" => {
                let Some(name) = str_param(&args, "name") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.name",
                    )));
                };
                let enabled = args
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .set_agent_skill_enabled(name, enabled)
                        .map(|ok| json!({"ok": ok, "name": name, "enabled": enabled}))
                        .map_err(|e| e.to_string()),
                )))
            }
            "replans_list" => {
                let Some(code) = str_param(&args, "code") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.code",
                    )));
                };
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_agent_replans(code)
                        .map(|replans| json!({"count": replans.len(), "replans": replans}))
                        .map_err(|e| e.to_string()),
                )))
            }
            "reflections_list" => {
                let code = str_param(&args, "code");
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50) as usize;
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_agent_reflections(code, limit)
                        .map(|reflections| {
                            json!({"count": reflections.len(), "reflections": reflections})
                        })
                        .map_err(|e| e.to_string()),
                )))
            }
            "templates_list" => {
                let enabled_only = args
                    .get("enabled_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let tenant = str_param(&args, "tenant_id").map(str::to_owned);
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_agent_plan_templates(enabled_only, tenant.as_deref())
                        .map(|templates| {
                            json!({"count": templates.len(), "templates": templates})
                        })
                        .map_err(|e| e.to_string()),
                )))
            }
            "template_enable" => {
                let Some(template_id) = str_param(&args, "id") else {
                    return Some(Outgoing::Frame(error_response(
                        id,
                        -32602,
                        "missing params.arguments.id",
                    )));
                };
                let enabled = args
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .set_agent_plan_template_enabled(template_id, enabled)
                        .map(|ok| json!({"ok": ok, "id": template_id, "enabled": enabled}))
                        .map_err(|e| e.to_string()),
                )))
            }
            "feedback_list" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50) as usize;
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_agent_feedback(
                            str_param(&args, "tenant_id"),
                            str_param(&args, "target_type"),
                            str_param(&args, "target_id"),
                            limit,
                        )
                        .map(|feedback| {
                            json!({"count": feedback.len(), "feedback": feedback})
                        })
                        .map_err(|e| e.to_string()),
                )))
            }
            "case_list" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50) as usize;
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_agent_cases(
                            str_param(&args, "tenant_id"),
                            str_param(&args, "outcome"),
                            limit,
                        )
                        .map(|cases| json!({"count": cases.len(), "cases": cases}))
                        .map_err(|e| e.to_string()),
                )))
            }
            "candidate_list" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50) as usize;
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_plan_candidates(
                            str_param(&args, "task_code"),
                            str_param(&args, "tenant_id"),
                            limit,
                        )
                        .map(|candidates| json!({"count": candidates.len(), "candidates": candidates}))
                        .map_err(|e| e.to_string()),
                )))
            }
            "repo_map" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100) as usize;
                let tenant = str_param(&args, "tenant_id").unwrap_or("").to_owned();
                if let Some(root) = str_param(&args, "workspace") {
                    let indexed = nexus_runtime::index_workspace(
                        std::path::Path::new(root),
                        &tenant,
                    );
                    if let Err(e) = self.store.save_repo_files(&indexed) {
                        return Some(Outgoing::Frame(self.respond_tool(
                            id,
                            Err(e.to_string()),
                        )));
                    }
                }
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_repo_files(str_param(&args, "tenant_id"), limit)
                        .map(|files| json!({"count": files.len(), "files": files}))
                        .map_err(|e| e.to_string()),
                )))
            }
            "change_list" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50) as usize;
                Some(Outgoing::Frame(self.respond_tool(
                    id,
                    self.store
                        .list_change_sets(
                            str_param(&args, "task_code"),
                            str_param(&args, "tenant_id"),
                            limit,
                        )
                        .map(|changes| json!({"count": changes.len(), "changes": changes}))
                        .map_err(|e| e.to_string()),
                )))
            }
            other => Some(Outgoing::Frame(error_response(
                id,
                -32602,
                &format!("unknown tool: {other}"),
            ))),
        }
    }

    /// 派发 task worker：立即返回 `None`，结果由 worker 线程按 id 送回。
    fn tool_task_run(&self, id: Value, args: &Value) -> Option<Outgoing> {
        let Some(card_value) = args.get("card") else {
            return Some(Outgoing::Frame(error_response(
                id,
                -32602,
                "missing params.arguments.card",
            )));
        };
        let Ok(card) = serde_json::from_value::<TaskCard>(card_value.clone()) else {
            return Some(Outgoing::Frame(error_response(
                id,
                -32602,
                "invalid task card: expected TASK-CARD/v1",
            )));
        };
        // 边界即校验：协议违规同步回 -32602，不必派发 worker 再绕一圈。
        if let Err(err) = validate(&card) {
            return Some(Outgoing::Frame(error_response(
                id,
                -32602,
                &err.to_string(),
            )));
        }
        self.spawn_worker(id, card)
    }

    /// 派发断点续跑 worker（跳过计划审批）。
    fn tool_task_resume(&self, id: Value, args: &Value) -> Option<Outgoing> {
        let Some(code) = str_param(args, "code").map(str::to_owned) else {
            return Some(Outgoing::Frame(error_response(
                id,
                -32602,
                "missing params.arguments.code",
            )));
        };
        let Some(runtime) = self.runtime.clone() else {
            return Some(Outgoing::Frame(ok_response(
                id,
                tool_error_result(&self.degraded_message()),
            )));
        };
        let frame_tx = self.frame_tx.clone();
        thread::spawn(move || {
            let msg = match runtime.resume(&code) {
                Ok(outcome) => WorkerMsg::Done(id, run_payload(&outcome)),
                Err(err) => classify_runtime_error(id, err),
            };
            let _ = frame_tx.send(InFrame::Worker(msg));
        });
        None
    }

    fn spawn_worker(&self, id: Value, card: TaskCard) -> Option<Outgoing> {
        let Some(runtime) = self.runtime.clone() else {
            return Some(Outgoing::Frame(ok_response(
                id,
                tool_error_result(&self.degraded_message()),
            )));
        };
        let frame_tx = self.frame_tx.clone();
        thread::spawn(move || {
            let msg = match runtime.run(&card) {
                Ok(outcome) => WorkerMsg::Done(id, run_payload(&outcome)),
                Err(err) => classify_runtime_error(id, err),
            };
            let _ = frame_tx.send(InFrame::Worker(msg));
        });
        None
    }

    /// 派发自适应执行 worker：编码类目标走目标驱动的编码智能体迭代循环
    /// （感知→编辑/执行→验证→自修，对标 WorkBuddy Code / Trae），
    /// 非编码目标维持动态规划 + DAG 调度，均含有界自修复。
    fn tool_adaptive_run(&self, id: Value, args: &Value) -> Option<Outgoing> {
        let Some(goal) = str_param(args, "goal").map(str::to_owned) else {
            return Some(Outgoing::Frame(error_response(
                id,
                -32602,
                "missing params.arguments.goal",
            )));
        };
        let Some(runtime) = self.runtime.clone() else {
            return Some(Outgoing::Frame(ok_response(
                id,
                tool_error_result(&self.degraded_message()),
            )));
        };
        let privacy = match str_param(args, "privacy") {
            Some("byok") => Privacy::Byok,
            Some("cloud") => Privacy::Cloud,
            _ => Privacy::Local,
        };
        let approval_policy = match str_param(args, "approval_policy") {
            Some("always") => ApprovalPolicy::Always,
            Some("never") => ApprovalPolicy::Never,
            _ => ApprovalPolicy::OnHighRisk,
        };
        let options = AdaptiveOptions {
            max_replans: args
                .get("max_replans")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .min(6) as u8,
            max_review_rounds: args
                .get("max_review_rounds")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .min(6) as u8,
            self_consistency: args
                .get("self_consistency")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .min(5) as u8,
            // 编码智能体能力面透传：编码类目标的目标驱动迭代循环与
            // RepoMap 知识注入，默认开启，可显式关闭。
            coding_loop: bool_arg(args, "coding_loop").unwrap_or(true),
            repo_context: bool_arg(args, "repo_context").unwrap_or(true),
            ..Default::default()
        };
        let frame_tx = self.frame_tx.clone();
        thread::spawn(move || {
            let result = runtime.run_adaptive(
                &goal,
                Constraints {
                    privacy,
                    ..Default::default()
                },
                approval_policy,
                &options,
            );
            let msg = match result {
                Ok(outcome) => WorkerMsg::Done(
                    id,
                    json!({
                        "code": outcome.code,
                        "base_code": outcome.base_code,
                        "rounds": outcome.rounds,
                        "status": outcome.status,
                        "replans": outcome.replans,
                        "memories_used": outcome.memories_used.iter().map(|m| json!({
                            "id": m.id, "title": m.title, "hits": m.hits
                        })).collect::<Vec<_>>(),
                        "skills_distilled": outcome.skills_distilled.iter().map(|s| json!({
                            "id": s.id, "name": s.name, "enabled": s.enabled
                        })).collect::<Vec<_>>(),
                        "result": outcome.runs.last().map(|r| &r.result),
                    }),
                ),
                Err(err) => classify_runtime_error(id, err),
            };
            let _ = frame_tx.send(InFrame::Worker(msg));
        });
        None
    }

    fn tool_memory_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Value, String> {
        self.store
            .search_agent_memories(query, None, limit)
            .map(|memories| json!({"count": memories.len(), "memories": memories}))
            .map_err(|e| e.to_string())
    }

    fn tool_memory_save(&self, args: &Value) -> Result<Value, String> {
        let title = str_param(args, "title").ok_or("missing params.arguments.title")?;
        let content = str_param(args, "content").ok_or("missing params.arguments.content")?;
        let tags = args
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let id = str_param(args, "id")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("mem-{}", nexus_runtime::planner::short_hash(&format!("{title}{content}"))));
        self.store
            .save_agent_memory(nexus_store::AgentMemoryInput {
                id,
                scope: str_param(args, "scope").unwrap_or("global").to_owned(),
                tenant_id: str_param(args, "tenant_id").unwrap_or("").to_owned(),
                task_code: String::new(),
                kind: str_param(args, "kind").unwrap_or("lesson").to_owned(),
                title: title.to_owned(),
                content: content.to_owned(),
                tags,
                score: args
                    .get("score")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0),
            })
            .map(|memory| json!({"memory": memory}))
            .map_err(|e| e.to_string())
    }

    /// 同步工具结果 → `tools/call` 响应（Ok → 文本内容；Err → `isError`）。
    fn respond_tool(&self, id: Value, outcome: Result<Value, String>) -> String {
        match outcome {
            Ok(value) => ok_response(id, tool_result(value)),
            Err(message) => ok_response(id, tool_error_result(&message)),
        }
    }

    fn tool_task_status(&self, code: &str) -> Result<Value, String> {
        let tasks = self.store.list_tasks(None).map_err(|e| e.to_string())?;
        let status = tasks
            .iter()
            .find(|t| t.code == code)
            .map(|t| t.status.clone())
            .ok_or_else(|| format!("task not found: {code}"))?;
        let subtasks = self
            .store
            .list_subtasks(code)
            .map_err(|e| e.to_string())?
            .iter()
            .map(subtask_json)
            .collect::<Vec<_>>();
        Ok(json!({
            "code": code,
            "status": status,
            "subtask_count": subtasks.len(),
            "subtasks": subtasks,
        }))
    }

    /// 审计查询；`after_seq` 为增量游标（只返回 `seq > after_seq` 的条目），
    /// 供控制台轮询账本增量——游标即上一条已渲染记录的 `seq`。
    fn tool_audit_query(
        &self,
        code: &str,
        kind: Option<&str>,
        limit: i64,
        after_seq: Option<i64>,
    ) -> Result<Value, String> {
        let entries = self
            .store
            .query_audit_since(Some(code), kind, after_seq, limit)
            .map_err(|e| e.to_string())?
            .iter()
            .map(audit_json)
            .collect::<Vec<_>>();
        Ok(json!({
            "code": code,
            "count": entries.len(),
            "entries": entries,
        }))
    }

    /// 任务列表（可按状态过滤）；`limit` 在 Rust 侧截断，`total` 为截断前总数。
    fn tool_tasks(&self, status: Option<&str>, limit: i64) -> Result<Value, String> {
        let tasks = self.store.list_tasks(status).map_err(|e| e.to_string())?;
        let total = tasks.len();
        let tasks = tasks
            .iter()
            .take(limit as usize)
            .map(|t| {
                json!({
                    "code": t.code,
                    "goal": t.goal,
                    "status": t.status,
                    "created_ms": t.created_ms,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "count": tasks.len(),
            "total": total,
            "tasks": tasks,
        }))
    }

    /// 取消任务：置取消登记表标志（调度器每轮把未认领子任务归一为
    /// `cancelled`），并留一条任务级 `task_cancelled` 审计（actor=`mcp`，
    /// `subtask_id=None` 以区别于调度器的逐子任务记录）。
    ///
    /// 已终态（done/failed/cancelled）或未知任务 → `isError`（执行错语义，
    /// 不抛协议错）。
    fn tool_task_cancel(&self, code: &str) -> Result<Value, String> {
        let Some(runtime) = self.runtime.clone() else {
            return Err(self.degraded_message());
        };
        let tasks = self.store.list_tasks(None).map_err(|e| e.to_string())?;
        let status = tasks
            .iter()
            .find(|t| t.code == code)
            .map(|t| t.status.clone())
            .ok_or_else(|| format!("task not found: {code}"))?;
        if matches!(status.as_str(), "done" | "failed" | "cancelled") {
            return Err(format!("task already finished: {code} (status={status})"));
        }
        runtime.request_cancel(code);
        // 与调度器共用 kind（nexus_core::scheduler::AUDIT_TASK_CANCELLED）；
        // nexus-server 不依赖 nexus-core，此处用字面量保持一致。
        self.store
            .append_audit("task_cancelled", Some(code), None, Some("mcp"), &json!({}))
            .map_err(|e| e.to_string())?;
        Ok(json!({ "code": code, "cancelled": true }))
    }

    /// 待决审批清单（最久等待的在前）。决定仍走 `approval/respond`（带 `code`）。
    ///
    /// 降级壳下 store 为内存空库 → 返回空清单（与 `task_status` 行为一致，
    /// 不设门禁）：审批待办的唯一事实源是落库的 `approvals` 表。
    fn tool_approvals_pending(&self) -> Result<Value, String> {
        let rows = self
            .store
            .list_pending_approvals()
            .map_err(|e| e.to_string())?
            .iter()
            .map(|r| {
                json!({
                    "code": r.code,
                    "task_code": r.task_code,
                    "subtask_id": r.subtask_id,
                    "kind": r.kind,
                    "risk": r.risk,
                    "tool": r.tool,
                    "detail": r.detail,
                    "requested_ms": r.requested_ms,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    /// 模型用量/成本汇总：聚合 `model_call` 审计 payload。
    ///
    /// 注意：`model_call` 审计由 Router 直写、**不带任务归属**（`task_code`
    /// 恒为 NULL），因此按任务聚合不可行——传 `code` 会返回空汇总。本工具
    /// 实际只有全库口径；`code` 参数保留为前向兼容（路由层若未来补任务
    /// 上下文则自动生效）。
    fn tool_usage_summary(&self, code: Option<&str>) -> Result<Value, String> {
        usage_summary_json(self.store.as_ref(), code)
    }

    /// 设置视图读取：归一化配置 + key 一律掩码（含 env 解析出的 key，
    /// 明文一律不出进程）。
    fn tool_config_get(&self) -> Result<Value, String> {
        let path = self.config_path.clone().unwrap_or_else(default_config_path);
        let cfg = ModelConfig::load(&path).map_err(|e| e.to_string())?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "local": cfg.local.as_ref().map(|l| json!({
                "base_url": l.base_url,
                "model": l.model,
                "api_key": l.api_key.as_ref().map(|_| MASK),
            })),
            "byok": cfg.byok.iter().map(|p| json!({
                "name": p.name,
                "protocol": format!("{:?}", p.protocol).to_lowercase(),
                "base_url": p.base_url,
                "model": p.model,
                "api_key": MASK,
            })).collect::<Vec<_>>(),
            "platform": cfg.platform.as_ref().map(|p| json!({
                "enabled": p.enabled,
                "base_url": p.base_url,
                "model": p.model,
                "api_key": MASK,
            })),
            "skipped": cfg.skipped.iter().map(|s| json!({
                "name": s.name,
                "reason": s.reason,
            })).collect::<Vec<_>>(),
            "prices": cfg.prices.iter().map(|(model, price)| json!({
                "model": model,
                "per_1m_input": price.per_1m_input,
                "per_1m_output": price.per_1m_output,
            })).collect::<Vec<_>>(),
        }))
    }

    /// 设置写入：直接操作 `Config/model.toml` 的 TOML 树（不经 `ModelConfig`
    /// 重序列化——那会把 env key 引用回写成明文）。仅支持标量值；写完需重启
    /// 内核生效，返回 `restart_required:true`。返回载荷不回显 value（避免
    /// key 明文出现在 MCP 载荷里）。
    fn tool_config_set(&self, section: &str, key: &str, value: &Value) -> Result<Value, String> {
        let new_value = json_to_toml(value)?;
        let path = self.config_path.clone().unwrap_or_else(default_config_path);
        let mut root: toml::Value = if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("read config {}: {e}", path.display()))?;
            toml::from_str(&text).map_err(|e| format!("parse config {}: {e}", path.display()))?
        } else {
            toml::Value::Table(toml::Table::new())
        };
        let table = root
            .as_table_mut()
            .ok_or_else(|| format!("config root of {} is not a table", path.display()))?;
        let entry = table
            .entry(section.to_owned())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let section_table = entry
            .as_table_mut()
            .ok_or_else(|| format!("config section [{section}] is not a table"))?;
        section_table.insert(key.to_owned(), new_value);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create config dir {}: {e}", parent.display()))?;
        }
        let text = toml::to_string_pretty(&root).map_err(|e| format!("serialize config: {e}"))?;
        std::fs::write(&path, text).map_err(|e| format!("write config {}: {e}", path.display()))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "section": section,
            "key": key,
            "applied": true,
            "restart_required": true,
        }))
    }

    /// 内置工具清单（agent 可用工具面；区别于 MCP 宿主侧的任务级工具面）。
    fn tool_tools_list(&self) -> Result<Value, String> {
        let tools = self
            .tools
            .registry()
            .list_specs()
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "inputSchema": spec.parameters,
                    "permissions": spec.permissions,
                })
            })
            .collect::<Vec<_>>();
        Ok(Value::Array(tools))
    }

    /// 宿主审批决定：入参须带 `code` 指明答复哪一条；`approved` 不可解析
    /// 一律拒绝（fail-safe：宁可错停不可错放）。
    fn approval_respond(&self, id: Value, params: &Value) -> Outgoing {
        let Some(code) = params.get("code").and_then(Value::as_str) else {
            // 没有句柄就无从路由——这是入参错误，不是一次审批决定。
            return Outgoing::Frame(error_response(
                id,
                -32602,
                "approval/respond requires a 'code' string",
            ));
        };
        let decision = match params.get("approved").and_then(Value::as_bool) {
            Some(true) => ApprovalDecision::approved("mcp"),
            Some(false) => ApprovalDecision::rejected(
                "mcp",
                params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected by host"),
            ),
            None => ApprovalDecision::rejected("mcp", "invalid approval/respond params"),
        };
        // 中继线程已退出时决定无处投递：门禁侧超时拒绝，此处无需报错。
        let _ = self.decision_tx.send((code.to_owned(), decision));
        Outgoing::Frame(ok_response(id, json!({ "ok": true })))
    }
}

/// worker 结果载荷：RESULT-BLOCK + 调度报告 + 计划审批决定。
fn run_payload(outcome: &nexus_runtime::RunOutcome) -> Value {
    json!({
        "result": outcome.result,
        "report": {
            "task_code": outcome.report.task_code,
            "status": outcome.report.status,
            "total": outcome.report.total,
            "done": outcome.report.done,
            "failed": outcome.report.failed,
            "cancelled": outcome.report.cancelled,
            "attempts_total": outcome.report.attempts_total,
            "elapsed_ms": outcome.report.elapsed_ms,
        },
        "plan_approval": outcome.plan_approval.as_ref().map(|d| json!({
            "approved": d.approved,
            "actor": d.actor,
            "reason": d.reason,
        })),
    })
}

/// 执行错误分类（D7）：协议校验失败属入参错，其余属执行错。
fn classify_runtime_error(id: Value, err: RuntimeError) -> WorkerMsg {
    match err {
        RuntimeError::Protocol(e) => WorkerMsg::Invalid(id, e.to_string()),
        // 仓储层透传的协议违规同属入参错。
        RuntimeError::Store(StoreError::Protocol(e)) => WorkerMsg::Invalid(id, e.to_string()),
        // 计划被拒是用户意志而非执行故障，但对宿主而言任务未完成 → isError。
        other => WorkerMsg::Failed(id, other.to_string()),
    }
}

/// 子任务行 → JSON（CLI 与 MCP 两种壳共用同一形态）。
pub(crate) fn subtask_json(row: &SubTaskRow) -> Value {
    json!({
        "subtask_id": row.subtask_id,
        "role": row.role,
        "status": row.status,
        "attempt": row.attempt,
        "input": row.input,
        "depends_on": row.depends_on,
        "result": row.result,
    })
}

/// 审计行 → JSON（CLI 与 MCP 两种壳共用同一形态）。
pub(crate) fn audit_json(entry: &AuditEntry) -> Value {
    json!({
        "seq": entry.seq,
        "ts_ms": entry.ts_ms,
        "kind": entry.kind,
        "task_code": entry.task_code,
        "subtask_id": entry.subtask_id,
        "actor": entry.actor,
        "payload": entry.payload,
    })
}

/// 用量/成本汇总（MCP / 本地 Web / 云端三壳共用同一口径）。
pub(crate) fn usage_summary_json(store: &Store, code: Option<&str>) -> Result<Value, String> {
    let entries = store
        .query_audit(code, Some(AUDIT_MODEL_CALL), USAGE_SCAN_LIMIT)
        .map_err(|e| e.to_string())?;
    Ok(usage_summary_from_entries(
        &entries.iter().collect::<Vec<_>>(),
        if code.is_some() { "task" } else { "global" },
        code,
    ))
}

/// 按租户汇总用量（M3-A 多租户隔离）。
///
/// `Router` 的 `model_call` 审计不携带 task_code（路由层与任务层解耦），
/// 因此租户账本以「归属该租户的任务 → 子任务结果中的 usage」为准，
/// 保证并发执行时归属精确、不会串户。
pub(crate) fn usage_summary_json_for_tenant(
    store: &Store,
    tenant_id: &str,
) -> Result<Value, String> {
    let codes = store
        .list_task_codes_for_tenant(tenant_id)
        .map_err(|e| e.to_string())?;
    let mut calls = 0u64;
    let (mut tokens_in, mut tokens_out, mut cost_micros) = (0u64, 0u64, 0u64);
    for code in &codes {
        let rows = store.list_subtasks(code).map_err(|e| e.to_string())?;
        for row in rows {
            let Some(result) = row.result else { continue };
            let Some(usage) = result.get("usage") else { continue };
            calls += 1;
            tokens_in += usage.get("tokens_in").and_then(Value::as_u64).unwrap_or(0);
            tokens_out += usage.get("tokens_out").and_then(Value::as_u64).unwrap_or(0);
            cost_micros += usage.get("cost_micros").and_then(Value::as_u64).unwrap_or(0);
        }
    }
    Ok(json!({
        "scope": "tenant",
        "code": null,
        "tasks": codes.len(),
        "calls": calls,
        "tokens_in": tokens_in,
        "tokens_out": tokens_out,
        "cost_micros": cost_micros,
        "by_kind": {
            "subtask_usage": {
                "count": calls,
                "tokens_in": tokens_in,
                "tokens_out": tokens_out,
                "cost_micros": cost_micros,
            }
        },
    }))
}

fn usage_summary_from_entries(entries: &[&AuditEntry], scope: &str, code: Option<&str>) -> Value {
    let mut task_codes = BTreeSet::new();
    let (mut tokens_in, mut tokens_out, mut cost_micros) = (0u64, 0u64, 0u64);
    for entry in entries {
        if let Some(task_code) = &entry.task_code {
            task_codes.insert(task_code.clone());
        }
        let payload = &entry.payload;
        tokens_in += payload.get("tokens_in").and_then(Value::as_u64).unwrap_or(0);
        tokens_out += payload.get("tokens_out").and_then(Value::as_u64).unwrap_or(0);
        cost_micros += payload
            .get("cost_micros")
            .and_then(Value::as_u64)
            .unwrap_or(0);
    }
    let mut by_kind = serde_json::Map::new();
    by_kind.insert(
        AUDIT_MODEL_CALL.to_owned(),
        json!({
            "count": entries.len(),
            "tokens_in": tokens_in,
            "tokens_out": tokens_out,
            "cost_micros": cost_micros,
        }),
    );
    json!({
        "scope": scope,
        "code": code,
        "tasks": task_codes.len(),
        "calls": entries.len(),
        "tokens_in": tokens_in,
        "tokens_out": tokens_out,
        "cost_micros": cost_micros,
        "by_kind": Value::Object(by_kind),
    })
}

fn str_param<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

/// 布尔参数读取：兼容 JSON 布尔与字符串旗标（true/false/1/0/on/off/yes/no），
/// 无法识别时返回 `None`（调用方按默认处理）。
fn bool_arg(args: &Value, name: &str) -> Option<bool> {
    match args.get(name) {
        Some(v) if v.is_boolean() => v.as_bool(),
        Some(v) => v.as_str().and_then(|s| nexus_runtime::planner::parse_bool_flag(Some(s))),
        None => None,
    }
}

/// `config_set` 值转换：仅支持标量（string/number/bool）。
///
/// 数组/对象拒绝写入——`[byok.*]`/`[prices.*]` 是数组型表，标量接口覆盖不到，
/// 与其写半份配置不如明确回绝。
fn json_to_toml(value: &Value) -> Result<toml::Value, String> {
    match value {
        Value::String(s) => Ok(toml::Value::String(s.clone())),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(toml::Value::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(toml::Value::Float(f))
            } else {
                Err("config_set: unsupported number".to_owned())
            }
        }
        Value::Bool(b) => Ok(toml::Value::Boolean(*b)),
        _ => Err("config_set: value must be a scalar (string/number/bool)".to_owned()),
    }
}

/// MCP 宿主侧工具面（D2）：任务级工具（T7）+ 控制台工具面（T8）。
///
/// 内置工具（fs_read/shell_exec/…）不经此面暴露——宿主自身是 agent，
/// 直接暴露会绕过编排、审批与审计。
pub fn mcp_tool_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "task_run",
            "description": "兼容别名（旧 DAG 入口）：提交 TASK-CARD/v1 任务卡并执行至终态，返回 RESULT-BLOCK、调度报告与计划审批决定（阻塞至完成）。新接入请优先使用 adaptive_run（编码类目标自动走编码智能体迭代循环）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "card": { "type": "object", "description": "TASK-CARD/v1 任务卡（protocol_version/code/goal/dag/…）" }
                },
                "required": ["card"]
            }
        }),
        json!({
            "name": "task_resume",
            "description": "断点续跑已落库任务（跳过计划审批，工具级/预算门禁保留）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "任务编码" }
                },
                "required": ["code"]
            }
        }),
        json!({
            "name": "task_status",
            "description": "查询任务状态与子任务明细",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "任务编码" }
                },
                "required": ["code"]
            }
        }),
        json!({
            "name": "audit_query",
            "description": "查询任务的 append-only 审计账本（可按 kind 过滤；after_seq 为增量游标）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "任务编码" },
                    "kind": { "type": "string", "description": "审计种类过滤，如 approval_decision / task_finished" },
                    "limit": { "type": "integer", "description": "条数上限，默认 200，最大 1000" },
                    "after_seq": { "type": "integer", "description": "增量游标：只返回 seq 大于该值的条目（轮询账本增量用）" }
                },
                "required": ["code"]
            }
        }),
        json!({
            "name": "tools_list",
            "description": "列出 agent 可用的内置工具（名称/入参 schema/权限）",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        // --- M8 自适应智能层 ---
        json!({
            "name": "adaptive_run",
            "description": "编码智能体目标驱动迭代循环（编码类目标：感知→编辑/执行→验证→自修，对标 WorkBuddy Code / Trae）；非编码目标走动态规划 DAG，均含有界自修复（失败诊断重规划、评审返工、记忆注入、待审批技能沉淀）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "string", "description": "自然语言目标" },
                    "privacy": { "type": "string", "enum": ["local", "byok", "cloud"] },
                    "approval_policy": { "type": "string", "enum": ["on_high_risk", "always", "never"] },
                    "max_replans": { "type": "integer", "description": "最大重规划轮次，默认 2" },
                    "max_review_rounds": { "type": "integer", "description": "最大评审返工轮次，默认 2" },
                    "self_consistency": { "type": "integer", "description": "终答多候选择优数（1=关闭，最大 5）" },
                    "coding_loop": { "type": "boolean", "description": "编码类目标启用目标驱动迭代循环（默认 true）" },
                    "repo_context": { "type": "boolean", "description": "编码类目标注入 RepoMap 代码库知识（默认 true）" }
                },
                "required": ["goal"]
            }
        }),
        json!({
            "name": "memory_search",
            "description": "按关键词/标签检索跨任务记忆与经验（纯本地，隐私链不出网）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "memory_save",
            "description": "写入一条可复用记忆（title/content/tags/kind/scope）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "content": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "kind": { "type": "string", "enum": ["fact", "lesson", "preference", "tool_hint"] },
                    "scope": { "type": "string", "enum": ["global", "tenant", "task"] },
                    "score": { "type": "number" }
                },
                "required": ["title", "content"]
            }
        }),
        json!({
            "name": "skills_list",
            "description": "列出沉淀的技能（待审批技能 enabled=false）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled_only": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "skill_enable",
            "description": "显式审批启用/停用沉淀技能（启用后仍受角色权限位与工具审批门禁约束）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "enabled": { "type": "boolean" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "replans_list",
            "description": "查询某自适应基础任务码的重规划账本",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string" }
                },
                "required": ["code"]
            }
        }),
        // --- M9 认知闭环工具面 ---
        json!({
            "name": "reflections_list",
            "description": "查询每轮结构化自我反思账本（可按任务码过滤）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "templates_list",
            "description": "列出沉淀的计划模板（默认 enabled=false，须显式审批启用）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled_only": { "type": "boolean" },
                    "tenant_id": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "template_enable",
            "description": "显式审批启用/停用计划模板（复用仍走协议校验、计划审批与权限门禁）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "enabled": { "type": "boolean" }
                },
                "required": ["id"]
            }
        }),
        // --- M10 经验反馈账本 ---
        json!({
            "name": "feedback_list",
            "description": "查询经验反馈账本（记忆/技能/模板/案例权重调整记录，可按目标过滤）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tenant_id": { "type": "string" },
                    "target_type": { "type": "string" },
                    "target_id": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        // --- M11 案例推理账本 ---
        json!({
            "name": "case_list",
            "description": "查询目标级案例推理账本（澄清问题、显式假设、DAG 模式与成败教训）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tenant_id": { "type": "string" },
                    "outcome": { "type": "string", "description": "success 或 failure" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        // --- M12 候选计划评估账本 ---
        json!({
            "name": "candidate_list",
            "description": "查询多候选计划博弈账本（各策略候选 DAG、评分、选择理由与是否中标）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_code": { "type": "string" },
                    "tenant_id": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        // --- M13 代码库索引与变更集账本 ---
        json!({
            "name": "repo_map",
            "description": "查询或建立本地确定性 RepoMap 索引（文件符号、导入与内容指纹；传入 workspace 时先索引）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "description": "可选：本地工作区路径，传入时先只读索引再落账" },
                    "tenant_id": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "change_list",
            "description": "查询变更影响分析与增量验证计划账本（改动/影响文件与定向验证命令建议）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_code": { "type": "string" },
                    "tenant_id": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        // --- T8 控制台工具面 ---
        json!({
            "name": "tasks",
            "description": "任务列表（可按状态过滤；limit 截断，默认 200，最大 1000）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string", "description": "状态过滤：pending/running/done/failed/cancelled" },
                    "limit": { "type": "integer", "description": "条数上限，默认 200，最大 1000" }
                },
                "required": []
            }
        }),
        json!({
            "name": "task_cancel",
            "description": "取消任务：未认领子任务转 cancelled；已终态或未知任务返回 isError",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "任务编码" }
                },
                "required": ["code"]
            }
        }),
        json!({
            "name": "approvals_pending",
            "description": "列出全部待决审批（最久等待的在前）；决定走 approval/respond（带 code）",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "usage_summary",
            "description": "模型用量/成本汇总（聚合 model_call 审计）。注意：model_call 审计当前不带任务归属，传 code 返回空——实际只有全库口径，code 参数保留为前向兼容",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "任务编码（保留参数；当前 model_call 审计无任务归属，过滤返回空）" }
                },
                "required": []
            }
        }),
        json!({
            "name": "config_get",
            "description": "读取模型配置归一化视图（api_key 一律掩码为 ***，明文不出进程）",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "config_set",
            "description": "写入标量配置项到 Config/model.toml（仅 string/number/bool；需重启内核生效，返回 restart_required）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "section": { "type": "string", "description": "配置表名，如 local / platform" },
                    "key": { "type": "string", "description": "配置项名" },
                    "value": { "description": "标量值：string/number/bool" }
                },
                "required": ["section", "key", "value"]
            }
        }),
    ]
}

/// 审批请求 → 通知 params。`code` 供宿主在 `approval/respond` 里回指。
fn approval_request_json(req: &ApprovalRequest) -> Value {
    json!({
        "code": req.code,
        "kind": req.kind.as_str(),
        "task_code": req.task_code,
        "subtask_id": req.subtask_id,
        "risk": req.risk.as_str(),
        "tool": req.tool,
        "detail": req.detail,
    })
}

fn tool_result(value: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "isError": false
    })
}

fn tool_error_result(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

fn ok_response(id: Value, result: Value) -> String {
    serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        .expect("serialize response")
}

fn error_response(id: Value, code: i64, message: &str) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0", "id": id,
        "error": { "code": code, "message": message }
    }))
    .expect("serialize error response")
}

/// worker 产出 → 输出帧。
fn worker_outgoing(msg: WorkerMsg) -> Outgoing {
    match msg {
        WorkerMsg::Done(id, payload) => Outgoing::Frame(ok_response(id, tool_result(payload))),
        WorkerMsg::Invalid(id, message) => Outgoing::Frame(error_response(id, -32602, &message)),
        WorkerMsg::Failed(id, message) => {
            Outgoing::Frame(ok_response(id, tool_error_result(&message)))
        }
    }
}

// ---------------------------------------------------------------------------
// 服务入口
// ---------------------------------------------------------------------------

/// 启动 stdio MCP Server：装配线程、主循环读帧写 stdout，直至宿主断开或 shutdown。
pub fn serve(mut engine: Engine) {
    let (frame_tx, frame_rx) = mpsc::channel::<InFrame>();
    let (decision_tx, decision_rx) = mpsc::channel::<ApprovalReply>();

    if let Some(responder) = engine.take_responder() {
        spawn_approval_relay(responder, frame_tx.clone(), decision_rx);
    }

    let config_path = engine.config_path().map(Path::to_path_buf);
    let session = Session::new(
        engine.store().clone(),
        engine.runtime().clone(),
        engine.tools().clone(),
        config_path,
        frame_tx.clone(),
        decision_tx,
    );
    spawn_stdin_reader(frame_tx);
    run_loop(session, frame_rx);
}

/// 降级启动：引擎装配失败（模型配置缺失/数据库不可写）时仍服务协议的握手与
/// 工具清单，任务类工具回 [`Session::degraded_message`] 说明原因。
///
/// 壳层（Tauri spike / T8 控制台）因此不会因一份缺失的 `Config/model.toml`
/// 而彻底失去内核会话。
pub fn serve_degraded(reason: String) {
    let (frame_tx, frame_rx) = mpsc::channel::<InFrame>();
    let (decision_tx, _decision_rx) = mpsc::channel::<ApprovalReply>();
    let session = Session::degraded(reason, frame_tx.clone(), decision_tx);
    spawn_stdin_reader(frame_tx);
    run_loop(session, frame_rx);
}

/// 主循环：单线程消费帧并写 stdout（零锁、无写竞争）。
fn run_loop(session: Session, frame_rx: Receiver<InFrame>) {
    let mut stdout = std::io::stdout();
    while let Ok(frame) = frame_rx.recv() {
        let outgoing = match frame {
            InFrame::Eof => break,
            InFrame::Notify(value) => match serde_json::to_string(&value) {
                Ok(line) => Outgoing::Frame(line),
                Err(_) => continue,
            },
            InFrame::Line(line) => match session.handle_line(&line) {
                Some(outgoing) => outgoing,
                None => continue,
            },
            InFrame::Worker(msg) => worker_outgoing(msg),
        };
        match outgoing {
            Outgoing::Frame(line) => {
                if writeln!(stdout, "{line}").is_err() || stdout.flush().is_err() {
                    break;
                }
            }
            Outgoing::FrameThenExit(line) => {
                let _ = writeln!(stdout, "{line}");
                let _ = stdout.flush();
                // D8：应答后退出；运行中 worker 由进程终止强断（任务可 resume）。
                std::process::exit(0);
            }
        }
    }
}

/// stdin 读线程：逐行送帧；流结束送 [`InFrame::Eof`]。
fn spawn_stdin_reader(frame_tx: Sender<InFrame>) {
    thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) if !line.trim().is_empty() => {
                    if frame_tx.send(InFrame::Line(line)).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = frame_tx.send(InFrame::Eof);
    });
}

/// 审批中继：上行通知与下行决定拆成两个线程。
///
/// 通知线程**不阻塞等答复**——并行子任务可能同时产生多条待决审批，
/// 若在发完通知后停下等决定，后续请求就永远发不出去（宿主只看得到第一条）。
/// 决定线程按句柄把答复路由回对应的门禁请求。
fn spawn_approval_relay(
    responder: ApprovalResponder,
    frame_tx: Sender<InFrame>,
    decision_rx: Receiver<ApprovalReply>,
) {
    let sink = responder.decision_sink();
    thread::spawn(move || {
        while let Some(req) = responder.recv_request() {
            let notice = json!({
                "jsonrpc": "2.0",
                "method": APPROVAL_NOTICE,
                "params": approval_request_json(&req),
            });
            if frame_tx.send(InFrame::Notify(notice)).is_err() {
                break; // 主循环已退出
            }
        }
    });
    thread::spawn(move || {
        // 宿主不答复时由门禁侧超时拒绝（fail-safe），此处无需计时。
        while let Ok((code, decision)) = decision_rx.recv() {
            // 句柄未知/已过期 = 壳层答错了对象，丢弃即可（门禁自会超时）。
            let _ = sink.respond(&code, decision);
        }
    });
}
