//! Claude Code 式终端自主循环内核（阶段一）。
//!
//! 单智能体、单循环：感知（项目规则 + 工作区地图 + 会话历史）→ 决策
//! （function calling）→ 编辑/执行（预检 + 审批 + 权限门禁 + 沙箱 + 审计）
//! → 验证（用户配置的验证命令退出码 + 模型 REVIEW:PASS 证据）→ 自修
//! （诊断回喂）→ 证据复核收口。
//!
//! 无任何 DAG / 任务卡 / 子任务 / 调度器概念；所有状态均按 `session_id` 归档。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nexus_model::{ChatMessage, ChatRequest, Router, TokenUsage};
use nexus_protocol::{
    ApprovalPolicy, Budget, LoopEvent, PermissionSet, Privacy, PROTOCOL_VERSION, ResultStatus,
    ToolCall, Usage,
};
use nexus_store::Store;
use nexus_tools::{CommandRunner, HostConfig, ToolContext, ToolHost};
use serde::Serialize;
use serde_json::{Value, json};

use crate::approval::{
    ApprovalDecision, ApprovalGate, ApprovalKind, ApprovalRequest, RiskLevel, decide_with_audit,
    new_approval_code, requires_approval, risk_of,
};
use crate::budget::{AUDIT_BUDGET_EXCEEDED, BudgetCheck, BudgetLedger};
use crate::config::RuntimeConfig;
use crate::context::{
    compact_messages, fit_to_budget, load_project_rules, tool_correction_message, truncate_chars,
    workspace_map,
};
use crate::error::{Result, RuntimeError};
use crate::preflight::{AUDIT_TOOL_PREFLIGHT, check as preflight_check};

/// 终端流式事件（与只追加审计账本共用 [`LoopEvent`] 结构）。
pub type TurnEvent = LoopEvent;

pub const AUDIT_LOOP_START: &str = "loop_start";
pub const AUDIT_LOOP_END: &str = "loop_end";
pub const AUDIT_MODEL_TURN: &str = "model_turn";
pub const AUDIT_VERIFICATION: &str = "verification";
pub const AUDIT_SELF_REPAIR: &str = "self_repair";

const MAX_SELF_REPAIRS: usize = 3;
const MAX_MODEL_ERRORS: usize = 2;
const MAX_TOOL_RESULT_CHARS: usize = 6_000;
const TAIL_CHARS: usize = 2_000;

/// 一次模型调用的结果（由 [`ModelClient`] 归一化输出）。
#[derive(Debug, Clone)]
pub struct ModelReply {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub provider: String,
}

/// 终端循环消费的最小模型接口；生产由 [`Router`] 实现，测试可注入脚本化实现。
pub trait ModelClient: Send + Sync {
    fn chat(&self, req: &ChatRequest) -> std::result::Result<ModelReply, String>;
}

impl ModelClient for Router {
    fn chat(&self, req: &ChatRequest) -> std::result::Result<ModelReply, String> {
        let result = Router::chat(self, req, None).map_err(|e| e.to_string())?;
        Ok(ModelReply {
            content: result.response.content,
            tool_calls: result.response.tool_calls,
            usage: result.usage,
            provider: result.provider,
        })
    }
}

/// 单次终端循环选项。
#[derive(Debug, Clone)]
pub struct LoopOptions {
    pub session_id: String,
    pub goal: String,
    pub privacy: Privacy,
    pub approval_policy: ApprovalPolicy,
    /// 会话授权集（工具声明权限必须为其子集；高风险工具仍先过审批门禁）。
    pub authorized: PermissionSet,
    pub budget: Budget,
    pub model: Option<String>,
    /// 用户指定的验证命令（argv）；最终收口以退出码为硬证据。
    pub verify_command: Vec<String>,
    /// 壳层注入的模式行为约束（普通 / 计划 / 问答），追加到系统提示。
    pub mode_directive: Option<String>,
    /// 续接既有会话记录（跳过重复注入 system 提示）。
    pub resume: bool,
}

impl LoopOptions {
    pub fn new(goal: impl Into<String>) -> Self {
        let ms = now_ms();
        let pid = std::process::id();
        Self {
            session_id: format!("SES-{ms}-{pid}"),
            goal: goal.into(),
            privacy: Privacy::Local,
            approval_policy: ApprovalPolicy::OnHighRisk,
            authorized: PermissionSet::ALL,
            budget: Budget::default(),
            model: None,
            verify_command: Vec::new(),
            mode_directive: None,
            resume: false,
        }
    }

    pub fn with_session_id(mut self, id: impl Into<String>) -> Self {
        self.session_id = id.into();
        self
    }

    pub fn with_verify_command(mut self, argv: Vec<String>) -> Self {
        self.verify_command = argv;
        self
    }
}

/// 验证证据：命令退出码、输出尾部、模型复核结论与累计用量。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VerificationEvidence {
    pub passed: bool,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub rounds: usize,
    pub verdict: String,
    pub approval_denied: Vec<String>,
    pub tool_errors: Vec<String>,
    pub usage: Usage,
    pub note: String,
}

impl Default for VerificationEvidence {
    fn default() -> Self {
        Self {
            passed: false,
            command: None,
            exit_code: None,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            rounds: 0,
            verdict: "NONE".to_owned(),
            approval_denied: Vec::new(),
            tool_errors: Vec::new(),
            usage: Usage::default(),
            note: String::new(),
        }
    }
}

/// 一次自主循环运行结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoopOutcome {
    pub status: ResultStatus,
    pub session_id: String,
    pub rounds: usize,
    pub summary: String,
    pub evidence: VerificationEvidence,
    pub events: Vec<TurnEvent>,
}

/// 终端自主循环内核。
pub struct TerminalLoop {
    client: Arc<dyn ModelClient>,
    host: ToolHost,
    store: Option<Arc<Store>>,
    gate: Arc<dyn ApprovalGate>,
    config: RuntimeConfig,
    ledger: BudgetLedger,
}

impl TerminalLoop {
    pub fn new(
        client: Arc<dyn ModelClient>,
        host: ToolHost,
        store: Option<Arc<Store>>,
        gate: Arc<dyn ApprovalGate>,
        config: RuntimeConfig,
    ) -> Self {
        Self {
            client,
            host,
            store,
            gate,
            config,
            ledger: BudgetLedger::new(),
        }
    }

    pub fn from_router(
        router: Arc<Router>,
        host: ToolHost,
        store: Option<Arc<Store>>,
        gate: Arc<dyn ApprovalGate>,
        config: RuntimeConfig,
    ) -> Self {
        Self::new(router, host, store, gate, config)
    }

    pub fn host(&self) -> &ToolHost {
        &self.host
    }

    pub fn ledger(&self) -> &BudgetLedger {
        &self.ledger
    }

    /// 读取既有会话记录并还原为模型消息序列（供 `--resume` / `/compact` 使用）。
    pub fn history(&self, session_id: &str) -> Result<Vec<ChatMessage>> {
        let Some(store) = &self.store else {
            return Ok(Vec::new());
        };
        let entries = store.query_transcripts(session_id, 0)?;
        Ok(entries
            .into_iter()
            .map(|e| ChatMessage {
                role: e.role,
                content: e.content,
                tool_calls: serde_json::from_value(e.tool_calls).unwrap_or_default(),
                tool_call_id: e.tool_call_id,
            })
            .collect())
    }

    /// 压缩既有会话记录（保留 system 与最近 `keep_recent` 条）。
    pub fn compact(&self, session_id: &str, keep_recent: usize) -> Result<usize> {
        let Some(store) = &self.store else {
            return Ok(0);
        };
        let entries = store.query_transcripts(session_id, 0)?;
        if entries.is_empty() {
            return Ok(0);
        }
        let messages: Vec<ChatMessage> = entries
            .into_iter()
            .map(|e| ChatMessage {
                role: e.role,
                content: e.content,
                tool_calls: serde_json::from_value(e.tool_calls).unwrap_or_default(),
                tool_call_id: e.tool_call_id,
            })
            .collect();
        let compacted = compact_messages(&messages, keep_recent);
        store.clear_transcripts(session_id)?;
        for msg in &compacted {
            store.append_transcript(
                session_id,
                &msg.role,
                &msg.content,
                &serde_json::to_value(&msg.tool_calls).unwrap_or(Value::Null),
                msg.tool_call_id.as_deref(),
            )?;
        }
        Ok(messages.len().saturating_sub(compacted.len()))
    }

    /// 执行一次自主循环。
    pub fn run(&self, options: &LoopOptions) -> Result<LoopOutcome> {
        self.run_with_cancel(options, None)
    }

    /// 执行一次自主循环，支持外部取消标志（为阶段二任务工作台预留）。
    pub fn run_with_cancel(
        &self,
        options: &LoopOptions,
        cancel: Option<&AtomicBool>,
    ) -> Result<LoopOutcome> {
        let root = nexus_tools::canonical_root(&self.config.workspace_root).map_err(|e| {
            RuntimeError::Model(format!("invalid workspace root: {}", e.message))
        })?;
        let run = LoopRun::new(self, options, cancel, root);
        run.execute()
    }

    fn tool_specs(&self) -> Vec<nexus_protocol::ToolSpec> {
        self.host.registry().list_specs()
    }

    fn verify(&self, argv: &[String]) -> (Option<i32>, String, String, String) {
        let Some(program) = argv.first() else {
            return (None, String::new(), String::new(), String::new());
        };
        let runner = CommandRunner::new(
            vec![program.clone()],
            self.config.verify_timeout,
            HostConfig::default().max_output_bytes,
        );
        match runner.run(argv, Some(&self.config.workspace_root), None) {
            Ok(out) => (
                out.exit_code,
                tail_chars(&out.stdout, TAIL_CHARS),
                tail_chars(&out.stderr, TAIL_CHARS),
                if out.truncated { "output truncated".to_owned() } else { String::new() },
            ),
            Err(e) => (
                None,
                String::new(),
                e.message.clone(),
                format!("verification command error: {}", e.kind.as_str()),
            ),
        }
    }
}

struct LoopRun<'a> {
    kernel: &'a TerminalLoop,
    options: &'a LoopOptions,
    cancel: Option<&'a AtomicBool>,
    root: std::path::PathBuf,
    events: Vec<TurnEvent>,
    seq: u64,
    messages: Vec<ChatMessage>,
    evidence: VerificationEvidence,
}

impl<'a> LoopRun<'a> {
    fn new(
        kernel: &'a TerminalLoop,
        options: &'a LoopOptions,
        cancel: Option<&'a AtomicBool>,
        root: std::path::PathBuf,
    ) -> Self {
        Self {
            kernel,
            options,
            cancel,
            root,
            events: Vec::new(),
            seq: 0,
            messages: Vec::new(),
            evidence: VerificationEvidence::default(),
        }
    }

    fn emit(&mut self, kind: &str, payload: Value) {
        self.seq += 1;
        let event = LoopEvent {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            seq: self.seq,
            ts_ms: now_ms(),
            session_id: self.options.session_id.clone(),
            kind: kind.to_owned(),
            payload,
        };
        if let Some(store) = &self.kernel.store {
            let _ = store.append_audit(
                AUDIT_LOOP_EVENT,
                Some(&event.session_id),
                Some("terminal_loop"),
                &json!({"seq": event.seq, "kind": event.kind, "payload": event.payload}),
            );
        }
        self.events.push(event);
    }

    fn say(&mut self, msg: ChatMessage) {
        if let Some(store) = &self.kernel.store {
            let _ = store.append_transcript(
                &self.options.session_id,
                &msg.role,
                &msg.content,
                &serde_json::to_value(&msg.tool_calls).unwrap_or(Value::Null),
                msg.tool_call_id.as_deref(),
            );
        }
        self.messages.push(msg);
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    }

    fn execute(mut self) -> Result<LoopOutcome> {
        let session_id = self.options.session_id.clone();
        self.emit(
            AUDIT_LOOP_START,
            json!({
                "goal": self.options.goal,
                "privacy": format!("{:?}", self.options.privacy).to_lowercase(),
                "approval_policy": format!("{:?}", self.options.approval_policy),
                "verify_command": self.options.verify_command,
                "protocol_version": PROTOCOL_VERSION,
            }),
        );

        if self.options.resume && !self.kernel.history(&session_id)?.is_empty() {
            self.messages = self.kernel.history(&session_id)?;
        } else {
            let system = self.system_prompt();
            self.say(ChatMessage::system(system));
        }
        self.say(ChatMessage::user(self.options.goal.clone()));

        let mut status = ResultStatus::Failed;
        let mut summary = String::new();
        let mut rounds = 0usize;
        let mut self_repairs = 0usize;
        let mut model_errors = 0usize;
        let cap = self.kernel.config.max_tool_rounds + MAX_SELF_REPAIRS + MAX_MODEL_ERRORS + 1;

        while rounds < cap {
            rounds += 1;
            if self.cancelled() {
                status = ResultStatus::Cancelled;
                summary = "cancelled by request".to_owned();
                break;
            }

            if let Err(reason) = self.check_budget() {
                status = ResultStatus::Failed;
                summary = reason;
                break;
            }

            let fitted = fit_to_budget(&self.messages, self.kernel.config.max_context_chars);
            let req = ChatRequest {
                privacy: self.options.privacy,
                model: self.options.model.clone(),
                session_id: Some(session_id.clone()),
                messages: fitted,
                temperature: None,
                max_tokens: None,
                tools: self.kernel.tool_specs(),
            };
            let reply = match self.kernel.client.chat(&req) {
                Ok(reply) => reply,
                Err(err) => {
                    model_errors += 1;
                    self.emit("model_error", json!({"attempt": model_errors, "error": err}));
                    if let Some(store) = &self.kernel.store {
                        let _ = store.append_audit(
                            "model_error",
                            Some(&session_id),
                            Some("terminal_loop"),
                            &json!({"attempt": model_errors, "error": err}),
                        );
                    }
                    if model_errors > MAX_MODEL_ERRORS {
                        status = ResultStatus::Failed;
                        summary = format!("model unavailable after {} attempts: {err}", model_errors);
                        break;
                    }
                    self.say(tool_correction_message(
                        "model",
                        "request_failed",
                        &err,
                    ));
                    continue;
                }
            };

            self.kernel.ledger.accumulate(&session_id, reply.usage);
            self.evidence.usage.merge(&reply.usage);
            self.emit(
                AUDIT_MODEL_TURN,
                json!({
                    "provider": reply.provider,
                    "usage": reply.usage,
                    "tool_calls": reply.tool_calls.len(),
                }),
            );

            let content = reply.content.trim().to_owned();
            let verdict = parse_verdict(&content);
            self.evidence.verdict = verdict.label().to_owned();

            if !reply.tool_calls.is_empty() {
                self.say(ChatMessage::with_tool_calls(content.clone(), reply.tool_calls.clone()));
                self.emit("model_text", json!({"text": truncate_chars(&content, TAIL_CHARS)}));
                let first_error = self.execute_tools(&reply.tool_calls);
                if let Some(diagnostic) = first_error {
                    self.say(diagnostic);
                }
                if verdict == Verdict::Reject {
                    self_repairs += 1;
                    self.emit("self_repair", json!({"source": "review_reject", "reason": verdict.detail()}));
                    self.say(ChatMessage::user(format!(
                        "# 自检未通过（REVIEW:REJECT）\n{}\n请修复问题后重新执行验证，并以 REVIEW:PASS 收口。",
                        verdict.detail()
                    )));
                }
                continue;
            }

            if !content.is_empty() {
                self.say(ChatMessage::assistant(content.clone()));
                self.emit("model_text", json!({"text": truncate_chars(&content, TAIL_CHARS)}));
            }

            if verdict == Verdict::Reject {
                self_repairs += 1;
                self.emit(AUDIT_SELF_REPAIR, json!({"source": "review_reject", "reason": verdict.detail()}));
                if self_repairs > MAX_SELF_REPAIRS {
                    status = ResultStatus::Failed;
                    summary = format!("REVIEW:REJECT not resolved after {MAX_SELF_REPAIRS} repairs");
                    break;
                }
                self.say(ChatMessage::user(format!(
                    "# 自检未通过（REVIEW:REJECT）\n{}\n请诊断并修复，随后重新运行验证并以 REVIEW:PASS 收口。",
                    verdict.detail()
                )));
                continue;
            }

            // 终答候选：以用户配置的验证命令退出码 + REVIEW:PASS 作为硬证据复核。
            let verify = if self.options.verify_command.is_empty() {
                None
            } else {
                Some(self.kernel.verify(&self.options.verify_command))
            };
            let exit_code = verify.as_ref().and_then(|v| v.0);
            let stdout_tail = verify.as_ref().map(|v| v.1.clone()).unwrap_or_default();
            let stderr_tail = verify.as_ref().map(|v| v.2.clone()).unwrap_or_default();
            let cmd_note = verify.as_ref().map(|v| v.3.clone()).unwrap_or_default();
            let passed = match (&verify, verdict) {
                (Some(_), Verdict::Pass) => exit_code == Some(0),
                (Some(_), Verdict::None) => false,
                (None, Verdict::Pass) => true,
                (None, Verdict::None) => false,
                (_, Verdict::Reject) => false,
            };
            self.evidence.passed = passed;
            self.evidence.rounds = self_repairs;
            self.evidence.command = if self.options.verify_command.is_empty() {
                None
            } else {
                Some(self.options.verify_command.join(" "))
            };
            self.evidence.exit_code = exit_code;
            self.evidence.stdout_tail = stdout_tail.clone();
            self.evidence.stderr_tail = stderr_tail.clone();
            self.evidence.note = if cmd_note.is_empty() {
                if passed {
                    "verification passed".to_owned()
                } else {
                    "verification failed".to_owned()
                }
            } else {
                cmd_note
            };
            self.emit(
                AUDIT_VERIFICATION,
                json!({
                    "passed": passed,
                    "exit_code": exit_code,
                    "verdict": self.evidence.verdict,
                    "stdout_tail": truncate_chars(&stdout_tail, TAIL_CHARS),
                    "stderr_tail": truncate_chars(&stderr_tail, TAIL_CHARS),
                }),
            );
            if let Some(store) = &self.kernel.store {
                let _ = store.append_audit(
                    AUDIT_VERIFICATION,
                    Some(&session_id),
                    Some("terminal_loop"),
                    &json!({"passed": passed, "exit_code": exit_code, "verdict": self.evidence.verdict}),
                );
            }
            if passed {
                status = ResultStatus::Done;
                summary = strip_verdict(&content);
                break;
            }

            self_repairs += 1;
            self.emit(
                AUDIT_SELF_REPAIR,
                json!({"round": self_repairs, "exit_code": exit_code, "verdict": self.evidence.verdict}),
            );
            if self_repairs >= MAX_SELF_REPAIRS {
                status = ResultStatus::Failed;
                summary = format!(
                    "verification failed after {MAX_SELF_REPAIRS} self-repair rounds (exit={exit_code:?}, verdict={})",
                    self.evidence.verdict
                );
                break;
            }
            self.say(ChatMessage::user(format!(
                "# 验证未通过，进入自修（第 {self_repairs}/{MAX_SELF_REPAIRS} 轮）\n\
                 验证命令：`{}`\n退出码：{exit_code:?}\nstdout 尾部：\n{}\nstderr 尾部：\n{}\n\
                 请定位根因、修改代码、重新运行验证；仅在验证通过且完成目标后以 REVIEW:PASS 收口。",
                self.options.verify_command.join(" "),
                truncate_chars(&stdout_tail, TAIL_CHARS),
                truncate_chars(&stderr_tail, TAIL_CHARS),
            )));
        }

        if status == ResultStatus::Failed && summary.is_empty() {
            summary = format!(
                "max rounds exhausted ({}); last verdict={}",
                self.kernel.config.max_tool_rounds + MAX_SELF_REPAIRS + MAX_MODEL_ERRORS,
                self.evidence.verdict
            );
        }
        if matches!(status, ResultStatus::Done | ResultStatus::Failed) {
            self.emit(
                AUDIT_LOOP_END,
                json!({
                    "status": format!("{status:?}").to_lowercase(),
                    "rounds": rounds,
                    "self_repairs": self_repairs,
                    "summary": truncate_chars(&summary, TAIL_CHARS),
                    "usage": self.kernel.ledger.spent(&session_id),
                }),
            );
        } else {
            self.emit(AUDIT_LOOP_END, json!({"status": "cancelled", "rounds": rounds}));
        }

        self.evidence.rounds = self_repairs;
        Ok(LoopOutcome {
            status,
            session_id,
            rounds,
            summary,
            evidence: self.evidence,
            events: self.events,
        })
    }

    fn check_budget(&mut self) -> std::result::Result<(), String> {
        let session_id = &self.options.session_id;
        match self.kernel.ledger.check(session_id, &self.options.budget) {
            BudgetCheck::Ok | BudgetCheck::Waived => Ok(()),
            BudgetCheck::Exceeded => {
                let req = ApprovalRequest {
                    code: new_approval_code(),
                    kind: ApprovalKind::Budget,
                    session_id: session_id.clone(),
                    risk: RiskLevel::High,
                    tool: None,
                    detail: json!({
                        "spent": self.kernel.ledger.spent(session_id),
                        "budget": self.options.budget,
                    }),
                };
                let decision = decide_with_audit(
                    self.kernel.gate.as_ref(),
                    self.kernel.store.as_deref(),
                    &req,
                );
                self.emit(
                    "approval",
                    json!({"code": req.code, "kind": "budget", "approved": decision.approved, "actor": decision.actor}),
                );
                if decision.approved {
                    self.kernel.ledger.waive(session_id);
                    Ok(())
                } else {
                    if let Some(store) = &self.kernel.store {
                        let _ = store.append_audit(
                            AUDIT_BUDGET_EXCEEDED,
                            Some(session_id),
                            Some("terminal_loop"),
                            &req.detail,
                        );
                    }
                    Err("budget exceeded and approval denied".to_owned())
                }
            }
        }
    }

    /// 逐条执行工具调用；返回首条失败诊断供模型自纠错（其余失败仅记录结果）。
    fn execute_tools(&mut self, calls: &[ToolCall]) -> Option<ChatMessage> {
        let mut first_error: Option<(String, String, String)> = None;
        for call in calls {
            let call_id = call.call_id.clone().unwrap_or_else(new_tool_call_id);
            let outcome = self.execute_one_tool(call);
            let content = match &outcome {
                Ok(value) => json!({"ok": true, "output": value}).to_string(),
                Err((code, message)) => json!({"ok": false, "error": {"code": code, "message": message}}).to_string(),
            };
            let content = truncate_chars(&content, MAX_TOOL_RESULT_CHARS);
            self.emit(
                "tool_result",
                json!({"tool": call.tool, "call_id": call_id, "ok": outcome.is_ok(), "content": truncate_chars(&content, TAIL_CHARS)}),
            );
            self.say(ChatMessage::tool_result(call_id, content));
            if let Err((code, message)) = outcome {
                self.evidence.tool_errors.push(format!("{}: {} ({code})", call.tool, truncate_chars(&message, 200)));
                if first_error.is_none() {
                    first_error = Some((call.tool.clone(), code, message));
                }
            }
        }
        first_error.map(|(tool, code, message)| tool_correction_message(&tool, &code, &message))
    }

    fn execute_one_tool(
        &mut self,
        call: &ToolCall,
    ) -> std::result::Result<Value, (String, String)> {
        self.emit(
            "tool_call",
            json!({"tool": call.tool, "args": truncate_chars(&call.args.to_string(), TAIL_CHARS)}),
        );
        let spec = self
            .kernel
            .host
            .registry()
            .get(&call.tool)
            .map(|t| t.spec())
            .ok_or_else(|| {
                let msg = format!("tool '{}' is not registered", call.tool);
                ("not_found".to_owned(), msg)
            })?;

        // 1) 参数预检：在审批与执行前拦截明显无效参数，减少审批噪声。
        let verdict = preflight_check(&spec, &call.args);
        if !verdict.ok {
            if let Some(store) = &self.kernel.store {
                let _ = store.append_audit(
                    AUDIT_TOOL_PREFLIGHT,
                    Some(&self.options.session_id),
                    Some("terminal_loop"),
                    &json!({"tool": call.tool, "code": verdict.code, "reason": verdict.reason}),
                );
            }
            self.emit(
                "tool_preflight",
                json!({"tool": call.tool, "code": verdict.code, "reason": verdict.reason}),
            );
            return Err((verdict.code, verdict.reason));
        }

        // 2) 审批门禁：按策略上门禁；高风险工具默认需用户确认（fail-safe）。
        let risk = risk_of(spec.permissions);
        let requires = requires_approval(self.options.approval_policy, risk);
        let mut authorized = self.options.authorized;
        if requires {
            let req = ApprovalRequest {
                code: new_approval_code(),
                kind: ApprovalKind::ToolCall,
                session_id: self.options.session_id.clone(),
                risk,
                tool: Some(call.tool.clone()),
                detail: json!({"args": call.args, "risk": risk.as_str()}),
            };
            let decision = decide_with_audit(
                self.kernel.gate.as_ref(),
                self.kernel.store.as_deref(),
                &req,
            );
            self.emit(
                "approval",
                json!({"code": req.code, "kind": "tool_call", "tool": call.tool, "risk": risk.as_str(), "approved": decision.approved, "actor": decision.actor}),
            );
            if !decision.approved {
                self.evidence.approval_denied.push(format!("{}: {}", call.tool, decision.reason.clone().unwrap_or_else(|| "denied".to_owned())));
                return reject_decision(&decision);
            }
            // 审批通过后仅授予本工具声明的权限位，不扩大到整个会话。
            authorized = merge_permissions(authorized, spec.permissions);
        }

        // 3) 权限门禁 + 沙箱 + 执行 + 审计（ToolHost 统一实施）。
        let ctx = ToolContext {
            workspace_root: self.root.clone(),
            session_id: self.options.session_id.clone(),
            authorized,
            store: self.kernel.store.clone(),
        };
        self.kernel
            .host
            .execute(call, &ctx)
            .map_err(|e| (e.kind.as_str().to_owned(), e.message))
    }

    fn system_prompt(&self) -> String {
        let rules = load_project_rules(&self.kernel.config.workspace_root);
        let map = workspace_map(&self.kernel.config.workspace_root);
        let mut prompt = format!(
            "你是 NexusAgent，一个在用户工作区内自主完成软件工程任务的终端编码智能体。\n\
             \n工作区根目录：{}\n工作区地图：{}\n\
             \n项目规则（来自 .nexus/rules.md / CLAUDE.md / AGENTS.md，必须遵守）：\n{}\n\
             \n工作方式：\n\
             1. 先用 fs_read / shell_exec 读取代码与测试，理解现状，再实施修改；不要凭空猜测文件内容。\n\
             2. 通过 function calling 调用工具：fs_read、fs_write、shell_exec、http_fetch。shell_exec 的 argv 直 spawn，不经 shell，请勿在参数里拼接管道或重定向。\n\
             3. 工具失败时先诊断原因，修正参数或换用合法方案；不要原样重复同一失败调用。\n\
             4. 涉及高风险操作时等待用户审批；被拒绝时不得绕过限制，应说明并给出不越权的替代方案。\n\
             5. 仅当目标确已完成、且验证证据通过后，在最后一行输出 `REVIEW:PASS` 并附简洁总结；未完成则输出 `REVIEW:REJECT` 并说明下一步。\n\
             6. 严禁虚构未执行的测试或验证结果。\n",
            self.kernel.config.workspace_root.display(),
            if map.is_empty() { "（空）" } else { &map },
            if rules.trim().is_empty() { "（无）" } else { &rules },
        );
        if let Some(directive) = self.options.mode_directive.as_deref()
            && !directive.trim().is_empty()
        {
            prompt.push_str(&format!("\n当前会话模式约束：\n{directive}\n"));
        }
        if !self.options.verify_command.is_empty() {
            prompt.push_str(&format!(
                "\n最终收口验证命令（由用户指定，内核将据退出码硬判定）：`{}`\n",
                self.options.verify_command.join(" ")
            ));
        }
        prompt
    }
}

const AUDIT_LOOP_EVENT: &str = "loop_event";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Reject,
    None,
}

impl Verdict {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "REVIEW:PASS",
            Self::Reject => "REVIEW:REJECT",
            Self::None => "NONE",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Pass => "review passed",
            Self::Reject => "review rejected",
            Self::None => "no review verdict",
        }
    }
}

fn parse_verdict(content: &str) -> Verdict {
    let mut last = Verdict::None;
    for line in content.lines().rev() {
        let trimmed = line.trim();
        if trimmed.contains("REVIEW:REJECT") {
            return Verdict::Reject;
        }
        if trimmed.contains("REVIEW:PASS") {
            last = Verdict::Pass;
            break;
        }
    }
    last
}

fn strip_verdict(content: &str) -> String {
    content
        .lines()
        .filter(|line| !line.trim().contains("REVIEW:PASS"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn reject_decision(decision: &ApprovalDecision) -> std::result::Result<Value, (String, String)> {
    Err((
        "approval_denied".to_owned(),
        decision
            .reason
            .clone()
            .unwrap_or_else(|| format!("approval denied by {}", decision.actor)),
    ))
}

fn merge_permissions(mut base: PermissionSet, extra: PermissionSet) -> PermissionSet {
    for perm in [
        nexus_protocol::Permission::Read,
        nexus_protocol::Permission::Write,
        nexus_protocol::Permission::Exec,
        nexus_protocol::Permission::Network,
    ] {
        if extra.contains(perm) {
            base.insert(perm);
        }
    }
    base
}

fn tail_chars(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        s.to_owned()
    } else {
        s.chars().skip(count - max).collect()
    }
}

fn new_tool_call_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("call-{}", SEQ.fetch_add(1, Ordering::Relaxed))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 把 [`TokenUsage`] 转换为协议 [`Usage`]（供外部客户端适配）。
pub fn usage_from_tokens(tokens: TokenUsage, elapsed_ms: u64) -> Usage {
    Usage {
        tokens_in: tokens.input_tokens,
        tokens_out: tokens.output_tokens,
        cost_micros: 0,
        elapsed_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_protocol::ApprovalPolicy;
    use nexus_tools::HostConfig;

    struct ScriptedClient {
        replies: std::sync::Mutex<std::collections::VecDeque<ModelReply>>,
        seen: std::sync::Mutex<Vec<ChatRequest>>,
    }

    impl ScriptedClient {
        fn new(replies: Vec<ModelReply>) -> Self {
            Self {
                replies: std::sync::Mutex::new(replies.into()),
                seen: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn seen(&self) -> Vec<ChatRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl ModelClient for ScriptedClient {
        fn chat(&self, req: &ChatRequest) -> std::result::Result<ModelReply, String> {
            self.seen.lock().unwrap().push(req.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "scripted replies exhausted".to_owned())
        }
    }

    fn reply(content: &str, calls: Vec<ToolCall>) -> ModelReply {
        ModelReply {
            content: content.to_owned(),
            tool_calls: calls,
            usage: Usage::default(),
            provider: "scripted".to_owned(),
        }
    }

    fn call(tool: &str, args: Value) -> ToolCall {
        ToolCall {
            tool: tool.to_owned(),
            args,
            call_id: Some(format!("c-{tool}")),
        }
    }

    fn loop_with(client: Arc<dyn ModelClient>, gate: Arc<dyn ApprovalGate>) -> TerminalLoop {
        TerminalLoop::new(
            client,
            ToolHost::new(HostConfig::default()),
            Some(Arc::new(Store::open_in_memory().unwrap())),
            gate,
            RuntimeConfig::default(),
        )
    }

    #[test]
    fn injects_project_rules_and_workspace_map() {
        let dir = std::env::temp_dir().join(format!("nexus-loop-rules-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("CLAUDE.md"), "RULE_MARKER: must pass").unwrap();
        let client = Arc::new(ScriptedClient::new(vec![reply("REVIEW:PASS done", vec![])]));
        let config = RuntimeConfig {
            workspace_root: dir.clone(),
            ..RuntimeConfig::default()
        };
        let kernel = TerminalLoop::new(
            client.clone(),
            ToolHost::new(HostConfig::default()),
            None,
            Arc::new(crate::approval::PolicyGate::auto_approve()),
            config,
        );
        let opts = LoopOptions::new("task");
        let outcome = kernel.run(&opts).unwrap();
        assert_eq!(outcome.status, ResultStatus::Done);
        let seen = client.seen();
        assert!(seen[0].messages[0].content.contains("RULE_MARKER: must pass"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn executes_tool_under_approval_and_feeds_result_back() {
        let dir = std::env::temp_dir().join(format!("nexus-loop-write-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let client = Arc::new(ScriptedClient::new(vec![
            reply("", vec![call("fs_write", json!({"path": "note.txt", "content": "hello"}))]),
            reply("wrote note\nREVIEW:PASS", vec![]),
        ]));
        let config = RuntimeConfig {
            workspace_root: dir.clone(),
            ..RuntimeConfig::default()
        };
        let kernel = TerminalLoop::new(
            client.clone(),
            ToolHost::new(HostConfig::default()),
            Some(Arc::new(Store::open_in_memory().unwrap())),
            Arc::new(crate::approval::PolicyGate::auto_approve()),
            config,
        );
        let outcome = kernel.run(&LoopOptions::new("write note")).unwrap();
        assert_eq!(outcome.status, ResultStatus::Done);
        assert_eq!(std::fs::read_to_string(dir.join("note.txt")).unwrap(), "hello");
        let seen = client.seen();
        assert_eq!(seen[0].messages.len(), 2);
        assert_eq!(seen[1].messages[2].role, "assistant");
        assert_eq!(seen[1].messages[3].role, "tool");
        assert!(seen[1].messages[3].content.contains("\"ok\":true"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn denied_approval_blocks_tool_and_reports_evidence() {
        let client = Arc::new(ScriptedClient::new(vec![
            reply("", vec![call("fs_write", json!({"path": "nope.txt", "content": "x"}))]),
            reply("cannot write\nREVIEW:PASS", vec![]),
        ]));
        let kernel = loop_with(
            client,
            Arc::new(crate::approval::PolicyGate::deny_all()),
        );
        let mut opts = LoopOptions::new("write");
        opts.approval_policy = ApprovalPolicy::Always;
        let outcome = kernel.run(&opts).unwrap();
        assert_eq!(outcome.evidence.approval_denied.len(), 1);
        assert!(outcome.events.iter().any(|e| e.kind == "approval"));
    }

    #[test]
    fn verification_failure_triggers_self_repair_until_pass() {
        let dir = std::env::temp_dir().join(format!("nexus-loop-verify-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        #[cfg(windows)]
        let verify = vec!["cmd".to_owned(), "/C".to_owned(), "exit /b 1".to_owned()];
        #[cfg(not(windows))]
        let verify = vec!["false".to_owned()];

        let client = Arc::new(ScriptedClient::new(vec![
            reply("done\nREVIEW:PASS", vec![]),
            reply("try 1\nREVIEW:PASS", vec![]),
            reply("try 2\nREVIEW:PASS", vec![]),
        ]));
        let config = RuntimeConfig {
            workspace_root: dir.clone(),
            ..RuntimeConfig::default()
        };
        let kernel = TerminalLoop::new(
            client.clone(),
            ToolHost::new(HostConfig::default()),
            None,
            Arc::new(crate::approval::PolicyGate::auto_approve()),
            config,
        );
        let opts = LoopOptions::new("verify").with_verify_command(verify);
        let outcome = kernel.run(&opts).unwrap();
        assert_eq!(outcome.status, ResultStatus::Failed);
        assert_eq!(outcome.evidence.rounds, 3);
        assert_eq!(outcome.evidence.exit_code, Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verdict_parsing_uses_last_line() {
        assert_eq!(parse_verdict("work\nREVIEW:PASS"), Verdict::Pass);
        assert_eq!(parse_verdict("REVIEW:PASS\nREVIEW:REJECT"), Verdict::Reject);
        assert_eq!(parse_verdict("still working"), Verdict::None);
    }
}
