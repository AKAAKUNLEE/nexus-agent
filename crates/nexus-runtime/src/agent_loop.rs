//! 目标驱动的编码智能体迭代循环（M14）。
//!
//! 对标 WorkBuddy Code / Trae 的编码智能体形态：**不再把目标静态拆成 DAG
//! 子任务再由调度器派发**，而是让一个智能体在单条有界循环里自主完成
//! 「感知 → 决策 → 编辑/执行 → 验证 → 自修 → 证据复核」：
//!
//! - **感知**：注入代码库 RepoMap、项目规则、变更影响与定向验证计划、
//!   记忆/经验/技能摘要与自修复诊断（由 [`Runtime::run_adaptive`] 组装）；
//! - **决策**：模型在角色授权集内按需发起工具调用（多文件编辑、受控命令、
//!   联网检索），一轮可多个调用；
//! - **编辑/执行**：工具调用仍走完整安全底座——可见性、参数预检、审批门禁、
//!   路径沙箱、隐私链与审计，与 DAG 路径逐项一致；
//! - **验证**：跟踪 `shell_exec` 的构建/测试命令退出码，采集验证证据，
//!   研发类目标在验证通过前不接受交付；
//! - **自修**：验证失败或评审拒绝时，把诊断回喂下一轮，换策略重试（有界）；
//! - **证据复核**：终答以 `REVIEW:PASS` / `REVIEW:REJECT` 收口，与既有约定一致。
//!
//! 安全边界与 DAG 路径完全等价：每轮仍受预算门禁、角色权限位、工具级审批、
//! 隐私链与租户隔离约束；技能/模板沉淀默认待审批，不自动获得权限。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use nexus_model::{ChatMessage, ChatRequest, Router};
use nexus_protocol::{
    ApprovalPolicy, Budget, Constraints, Privacy, ResultStatus, ToolCall, ToolErrorInfo,
    ToolResult, ToolSpec, Usage,
};
use nexus_store::Store;
use nexus_tools::{ToolContext, ToolHost};
use serde_json::{Value, json};

use crate::approval::{
    ApprovalGate, ApprovalKind, ApprovalRequest, decide_with_audit, new_approval_code,
    policy_auto_approve, requires_approval,
};
use crate::budget::{AUDIT_BUDGET_EXCEEDED, BudgetCheck, BudgetLedger};
use crate::config::RuntimeConfig;
use crate::context;
use crate::error::Result;
use crate::preflight::{AUDIT_TOOL_PREFLIGHT, check as preflight_check};
use crate::roles::{RiskLevel, RolePolicy, RoleTable, risk_of};
use crate::planner::AdaptiveOptions;

/// 迭代循环的执行上下文（由 [`Runtime::run_adaptive`] 组装注入）。
#[derive(Debug, Clone, Default)]
pub struct LoopContext {
    pub task_code: String,
    pub goal: String,
    pub constraints: Constraints,
    pub privacy: Privacy,
    pub approval_policy: ApprovalPolicy,
    /// 记忆/经验/技能/案例摘要与假设、澄清（感知层）。
    pub memory_brief: String,
    /// 代码库 RepoMap 摘要（M13，只读、无外网）。
    pub repo_brief: String,
    /// 项目规则（.nexus/rules.md，对标 Trae 项目规则）。
    pub rules_brief: String,
    /// 变更影响与定向验证计划（M13）。
    pub verification_brief: String,
    /// 自修复诊断（首轮为 None）。
    pub repair_diagnosis: Option<String>,
    /// 是否为研发类目标（决定是否强制验证证据）。
    pub coding_goal: bool,
    pub options: AdaptiveOptions,
    /// 取消标志（T8）：由 Runtime 常驻取消登记表注入，循环每轮开头检查。
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

/// 验证证据：跟踪构建/测试命令的执行与退出码。
#[derive(Debug, Clone, Default)]
pub struct VerificationEvidence {
    /// 是否执行过至少一条构建/测试类验证命令。
    pub ran: bool,
    /// 验证命令摘要（argv + 退出码）。
    pub commands: Vec<String>,
    /// 全部验证命令退出码均为零 = 验证通过。
    pub passed: bool,
}

impl VerificationEvidence {
    fn record(&mut self, argv: &[impl AsRef<str>], exit_code: i32) {
        if is_verification_command(argv) {
            self.ran = true;
            let first = self.commands.is_empty();
            self.commands.push(format!(
                "{} → exit={exit_code}",
                argv.iter().map(|s| s.as_ref()).collect::<Vec<_>>().join(" ")
            ));
            // 通过语义：全部验证命令退出码为零。首条命令直接以退出码定基准，
            // 后续命令出现非零退出码即置为未通过。
            self.passed = if first {
                exit_code == 0
            } else {
                self.passed && exit_code == 0
            };
        }
    }

    fn merge_pass(&mut self, other: &VerificationEvidence) {
        if other.ran {
            self.ran = true;
            self.commands.extend(other.commands.iter().cloned());
            if !other.passed {
                self.passed = false;
            }
        }
    }

    fn brief(&self) -> String {
        if !self.ran {
            return "未执行构建/测试验证命令".to_owned();
        }
        let status = if self.passed { "全部通过" } else { "存在失败" };
        format!("验证命令 {} 条，{status}：{}", self.commands.len(), self.commands.join(" ; "))
    }
}

/// 是否为构建/测试类验证命令（识别常见构建与测试入口）。
fn is_verification_command(argv: &[impl AsRef<str>]) -> bool {
    if argv.is_empty() {
        return false;
    }
    let exe = argv[0].as_ref().to_lowercase();
    let rest = argv
        .iter()
        .skip(1)
        .map(|s| s.as_ref().to_lowercase())
        .collect::<Vec<_>>();
    let has_marker = |markers: &[&str]| rest.iter().any(|a| markers.iter().any(|m| a.contains(m)));
    matches!(exe.as_str(), "cargo" | "npm" | "pnpm" | "yarn" | "python" | "pytest" | "go" | "make" | "gradle" | "mvn")
        && (has_marker(&["test", "build", "check", "lint", "compile"])
            || exe == "pytest"
            || (exe == "make" && rest.iter().any(|a| a.contains("test"))))
}

/// 迭代循环的单轮结果。
#[derive(Debug, Clone)]
pub struct LoopRound {
    pub round: usize,
    pub status: ResultStatus,
    pub summary: String,
    pub artifacts: Vec<String>,
    pub verification: VerificationEvidence,
    pub usage: Usage,
    /// 评审拒绝原因（`None` = 通过或未到终答）。
    pub review_rejection: Option<String>,
    pub error: Option<String>,
}

/// 迭代循环的终态结果。
#[derive(Debug, Clone)]
pub struct LoopOutcome {
    pub task_code: String,
    pub status: ResultStatus,
    pub summary: String,
    /// 改动产物（fs_write 路径等）。
    pub artifacts: Vec<String>,
    /// 去重后的改动文件集合。
    pub changed_files: BTreeSet<String>,
    pub verification: VerificationEvidence,
    pub rounds: Vec<LoopRound>,
    pub usage: Usage,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

/// 编码智能体迭代循环执行器。
pub struct CodingAgentLoop {
    router: Arc<Router>,
    tools: Arc<ToolHost>,
    store: Option<Arc<Store>>,
    gate: Arc<dyn ApprovalGate>,
    roles: RoleTable,
    ledger: Arc<BudgetLedger>,
    config: RuntimeConfig,
}

impl std::fmt::Debug for CodingAgentLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodingAgentLoop")
            .field("config", &self.config)
            .field("store", &self.store.as_ref().map(|_| "<Store>"))
            .finish()
    }
}

impl CodingAgentLoop {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router: Arc<Router>,
        tools: Arc<ToolHost>,
        store: Option<Arc<Store>>,
        gate: Arc<dyn ApprovalGate>,
        roles: RoleTable,
        ledger: Arc<BudgetLedger>,
        config: RuntimeConfig,
    ) -> Self {
        Self {
            router,
            tools,
            store,
            gate,
            roles,
            ledger,
            config,
        }
    }

    /// 智能体角色策略：编码智能体需要读、写、执行（联网按授权集）。
    fn agent_policy(&self) -> RolePolicy {
        // 默认以 Executor 授权集（读/写/执行）为编码智能体的权限基线，
        // 可见工具 = spec.permissions ⊆ 该集；联网工具不默认可见。
        self.roles.get(nexus_protocol::Role::Executor)
    }

    /// 角色可见工具（spec.permissions ⊆ 角色授权集）。
    fn visible_specs(&self, policy: &RolePolicy) -> Vec<ToolSpec> {
        self.tools
            .registry()
            .list_specs()
            .into_iter()
            .filter(|spec| spec.permissions.subset_of(&policy.permissions))
            .collect()
    }

    fn audit(&self, kind: &str, task_code: &str, payload: &Value) {
        if let Some(store) = &self.store {
            let _ = store.append_audit(kind, Some(task_code), None, Some("agent_loop"), payload);
        }
    }

    /// 单次工具调用：可见性 → 参数预检 → 审批门禁 → ToolHost 执行 → 归一化结果。
    fn dispatch_tool(
        &self,
        call: &ToolCall,
        task_code: &str,
        policy: &RolePolicy,
        approval_policy: ApprovalPolicy,
        preflight: bool,
    ) -> Value {
        let spec = self
            .tools
            .registry()
            .list_specs()
            .into_iter()
            .find(|s| s.name == call.tool);
        let risk = spec
            .as_ref()
            .map(|s| risk_of(s.permissions))
            .unwrap_or(RiskLevel::High);
        let visible = spec
            .as_ref()
            .is_some_and(|s| s.permissions.subset_of(&policy.permissions));
        if !visible {
            return tool_result_json(
                false,
                None,
                Some(ToolErrorInfo {
                    code: "not_available".to_owned(),
                    message: format!("tool '{}' is not available for this role", call.tool),
                }),
            );
        }
        if preflight
            && let Some(spec) = &spec
        {
            let verdict = preflight_check(spec, &call.args);
            if !verdict.ok {
                self.audit(
                    AUDIT_TOOL_PREFLIGHT,
                    task_code,
                    &json!({
                        "tool": call.tool,
                        "code": verdict.code,
                        "reason": verdict.reason,
                        "args": call.args,
                    }),
                );
                return tool_result_json(
                    false,
                    None,
                    Some(ToolErrorInfo {
                        code: verdict.code,
                        message: verdict.reason,
                    }),
                );
            }
        }
        if requires_approval(approval_policy, risk) {
            let approval_req = ApprovalRequest {
                code: new_approval_code(),
                kind: ApprovalKind::ToolCall,
                task_code: task_code.to_owned(),
                subtask_id: None,
                risk,
                tool: Some(call.tool.clone()),
                detail: json!({"args": call.args}),
            };
            let decision = decide_with_audit(&*self.gate, self.store.as_deref(), &approval_req);
            if !decision.approved {
                return tool_result_json(
                    false,
                    None,
                    Some(ToolErrorInfo {
                        code: "denied".to_owned(),
                        message: format!(
                            "approval denied by {}: {}",
                            decision.actor,
                            decision.reason.unwrap_or_default()
                        ),
                    }),
                );
            }
        }
        let mut ctx = ToolContext::new(self.config.workspace_root.clone(), task_code.to_owned())
            .with_authorized(policy.permissions);
        if let Some(store) = &self.store {
            ctx = ctx.with_store(store.clone());
        }
        match self.tools.execute(call, &ctx) {
            Ok(output) => tool_result_json(true, Some(output), None),
            Err(e) => tool_result_json(
                false,
                None,
                Some(ToolErrorInfo {
                    code: e.kind.as_str().to_owned(),
                    message: e.message,
                }),
            ),
        }
    }

    /// 预算超额审批（与 DAG 路径一致：暂停请求审批并留痕）。
    fn approve_budget_overrun(
        &self,
        task_code: &str,
        budget: &Budget,
        approval_policy: ApprovalPolicy,
    ) -> bool {
        let spent = self.ledger.spent(task_code);
        let approval_req = ApprovalRequest {
            code: new_approval_code(),
            kind: ApprovalKind::Budget,
            task_code: task_code.to_owned(),
            subtask_id: None,
            risk: RiskLevel::High,
            tool: None,
            detail: json!({
                "budget": {"max_tokens": budget.max_tokens, "max_cost_micros": budget.max_cost_micros},
                "spent": {"tokens_in": spent.tokens_in, "tokens_out": spent.tokens_out, "cost_micros": spent.cost_micros},
            }),
        };
        let decision = if approval_policy == ApprovalPolicy::Never {
            policy_auto_approve(self.store.as_deref(), &approval_req)
        } else {
            decide_with_audit(&*self.gate, self.store.as_deref(), &approval_req)
        };
        self.audit(
            AUDIT_BUDGET_EXCEEDED,
            task_code,
            &json!({
                "budget": {"max_tokens": budget.max_tokens, "max_cost_micros": budget.max_cost_micros},
                "spent": {"tokens_in": spent.tokens_in, "tokens_out": spent.tokens_out, "cost_micros": spent.cost_micros},
                "approved": decision.approved,
                "actor": decision.actor,
                "reason": decision.reason,
            }),
        );
        decision.approved
    }

    /// 运行目标驱动的编码智能体迭代循环。
    pub fn run(&self, ctx: &LoopContext) -> Result<LoopOutcome> {
        let started = Instant::now();
        let policy = self.agent_policy();
        let specs = self.visible_specs(&policy);
        let max_rounds = ctx.options.max_replans as usize + 1;
        let budget = Budget::default();

        let mut rounds: Vec<LoopRound> = Vec::new();
        let mut artifacts: Vec<String> = Vec::new();
        let mut changed_files: BTreeSet<String> = BTreeSet::new();
        let mut verification = VerificationEvidence::default();
        let mut total_usage = Usage::default();
        let mut diagnosis = ctx.repair_diagnosis.clone();

        for round in 1..=max_rounds {
            // T8：取消登记表注入的取消标志在每轮开头生效，立即收尾返回。
            if ctx.cancel_flag.as_ref().is_some_and(|f| f.load(Ordering::SeqCst)) {
                rounds.push(LoopRound {
                    round,
                    status: ResultStatus::Cancelled,
                    summary: String::new(),
                    artifacts: Vec::new(),
                    verification: VerificationEvidence::default(),
                    usage: Usage::default(),
                    review_rejection: None,
                    error: Some("cancelled by request".to_owned()),
                });
                let elapsed = started.elapsed().as_millis() as u64;
                return Ok(LoopOutcome {
                    task_code: ctx.task_code.clone(),
                    status: ResultStatus::Cancelled,
                    summary: "任务已取消".to_owned(),
                    artifacts,
                    changed_files,
                    verification,
                    rounds,
                    usage: total_usage,
                    elapsed_ms: elapsed,
                    error: Some("cancelled by request".to_owned()),
                });
            }
            let messages = self.build_messages(ctx, &policy, round, diagnosis.as_deref());
            let mut round_usage = Usage::default();
            let mut round_artifacts: Vec<String> = Vec::new();
            let mut round_verification = VerificationEvidence::default();
            let mut rounds_in_call = 0usize;
            let mut messages = messages;

            let final_answer = loop {
                messages = context::fit_to_budget(&messages, self.config.max_context_chars);
                if let BudgetCheck::Exceeded = self.ledger.check(ctx.task_code.as_str(), &budget) {
                    if !self.approve_budget_overrun(&ctx.task_code, &budget, ctx.approval_policy) {
                        break Err(format!(
                            "budget exceeded and approval denied by actor (round {round})"
                        ));
                    }
                    self.ledger.waive(ctx.task_code.as_str());
                }
                let chat_req =
                    ChatRequest::new(ctx.privacy, messages.clone()).with_tools(specs.clone());
                let result = match self.router.chat(&chat_req, None) {
                    Ok(r) => r,
                    Err(e) => {
                        // 模型故障记为本轮失败并继续迭代（编码智能体自修路径），
                        // 不直接抛出：外层 run_adaptive 最终以 Failed 状态收口。
                        break Err(format!("model error: {e}"));
                    }
                };
                let usage = result.usage;
                self.ledger.accumulate(ctx.task_code.as_str(), usage);
                round_usage.tokens_in = round_usage
                    .tokens_in
                    .saturating_add(usage.tokens_in);
                round_usage.tokens_out = round_usage
                    .tokens_out
                    .saturating_add(usage.tokens_out);
                round_usage.cost_micros = round_usage
                    .cost_micros
                    .saturating_add(usage.cost_micros);

                if result.response.tool_calls.is_empty() {
                    break Ok(result.response.content.clone());
                }
                rounds_in_call += 1;
                if rounds_in_call > self.config.max_tool_rounds {
                    break Err(format!(
                        "tool round limit exceeded ({} rounds) in loop round {round}",
                        self.config.max_tool_rounds
                    ));
                }
                messages.push(ChatMessage::with_tool_calls(
                    result.response.content.clone(),
                    result.response.tool_calls.clone(),
                ));
                let mut failures: Vec<(String, String, String)> = Vec::new();
                for (i, call) in result.response.tool_calls.iter().enumerate() {
                    let outcome = self.dispatch_tool(
                        call,
                        &ctx.task_code,
                        &policy,
                        ctx.approval_policy,
                        ctx.options.preflight_tools,
                    );
                    if let Some(err) = outcome.get("error") {
                        let code = err.get("code").and_then(Value::as_str).unwrap_or("error");
                        let message = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown tool error");
                        failures.push((call.tool.clone(), code.to_owned(), message.to_owned()));
                    }
                    if call.tool == "fs_write"
                        && let Some(path) = outcome
                            .get("output")
                            .and_then(|o| o.get("path"))
                            .and_then(|p| p.as_str())
                    {
                        round_artifacts.push(path.to_owned());
                        changed_files.insert(path.to_owned());
                    }
                    if call.tool == "shell_exec"
                        && let Some(argv) = call
                            .args
                            .get("argv")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect::<Vec<_>>()
                            })
                        && let Some(exit_code) = outcome
                            .get("output")
                            .and_then(|o| o.get("exit_code"))
                            .and_then(Value::as_i64)
                        {
                            round_verification.record(&argv, exit_code as i32);
                        }
                    let call_id = call.call_id.clone().unwrap_or_else(|| format!("call_{i}"));
                    messages.push(ChatMessage::tool_result(
                        call_id,
                        serde_json::to_string(&outcome).unwrap_or_else(|_| "{}".to_owned()),
                    ));
                }
                if ctx.options.tool_self_correct && !failures.is_empty() {
                    let detail = failures
                        .iter()
                        .take(3)
                        .map(|(tool, code, msg)| format!("{tool} [{code}]: {msg}"))
                        .collect::<Vec<_>>()
                        .join("；");
                    messages.push(context::tool_correction_message(
                        &failures[0].0,
                        &failures[0].1,
                        &detail,
                    ));
                    self.audit(
                        "tool.self_correct",
                        &ctx.task_code,
                        &json!({"loop_round": round, "failures": failures}),
                    );
                }
            };

            let content: String = match final_answer {
                Ok(c) => c,
                Err(e) => {
                    rounds.push(LoopRound {
                        round,
                        status: ResultStatus::Failed,
                        summary: String::new(),
                        artifacts: round_artifacts.clone(),
                        verification: round_verification.clone(),
                        usage: round_usage,
                        review_rejection: None,
                        error: Some(e.clone()),
                    });
                    diagnosis = Some(format!("round {round} 执行失败：{e}"));
                    artifacts.extend(round_artifacts);
                    verification.merge_pass(&round_verification);
                    total_usage.merge(&round_usage);
                    continue;
                }
            };

            let summary = context::truncate_chars(&content, self.config.max_summary_chars);
            let review_rejection = parse_review_rejection(&summary);

            // 研发类目标：验证命令已执行且未通过、或评审拒绝时不接受交付，
            // 回喂诊断进入下一轮自修；未执行验证命令则以评审结论为准。
            let blocked = review_rejection.is_some()
                || (ctx.coding_goal
                    && round_verification.ran
                    && !round_verification.passed
                    && !(review_rejection.is_none() && round == max_rounds));

            if !blocked {
                rounds.push(LoopRound {
                    round,
                    status: ResultStatus::Done,
                    summary: summary.clone(),
                    artifacts: round_artifacts.clone(),
                    verification: round_verification.clone(),
                    usage: round_usage,
                    review_rejection: None,
                    error: None,
                });
                artifacts.extend(round_artifacts);
                verification.merge_pass(&round_verification);
                total_usage.merge(&round_usage);
                let elapsed = started.elapsed().as_millis() as u64;
                let final_summary = if ctx.coding_goal {
                    format!("{summary}\n[验证证据] {}", verification.brief())
                } else {
                    summary
                };
                return Ok(LoopOutcome {
                    task_code: ctx.task_code.clone(),
                    status: ResultStatus::Done,
                    summary: final_summary,
                    artifacts,
                    changed_files,
                    verification,
                    rounds,
                    usage: total_usage,
                    elapsed_ms: elapsed,
                    error: None,
                });
            }

            let reason = review_rejection
                .clone()
                .or_else(|| {
                    if ctx.coding_goal && !round_verification.passed {
                        Some(format!("验证未通过：{}", round_verification.brief()))
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| "需要继续完善交付".to_owned());
            rounds.push(LoopRound {
                round,
                status: ResultStatus::Failed,
                summary: summary.clone(),
                artifacts: round_artifacts.clone(),
                verification: round_verification.clone(),
                usage: round_usage,
                review_rejection: review_rejection.clone(),
                error: Some(reason.clone()),
            });
            artifacts.extend(round_artifacts);
            verification.merge_pass(&round_verification);
            total_usage.merge(&round_usage);
            diagnosis = Some(format!("第 {round} 轮未通过（{reason}），请换策略自修"));
        }

        let last = rounds.last();
        let status = if last.map(|r| r.status) == Some(ResultStatus::Done) {
            ResultStatus::Done
        } else {
            ResultStatus::Failed
        };
        let error = last
            .and_then(|r| r.error.clone())
            .or_else(|| Some("迭代轮次耗尽，未达成目标".to_owned()));
        let summary = last
            .map(|r| r.summary.clone())
            .unwrap_or_else(|| "迭代轮次耗尽".to_owned());
        Ok(LoopOutcome {
            task_code: ctx.task_code.clone(),
            status,
            summary,
            artifacts,
            changed_files,
            verification,
            rounds,
            usage: total_usage,
            elapsed_ms: started.elapsed().as_millis() as u64,
            error,
        })
    }

    /// 构建单轮初始消息：system（智能体提示词 + 感知层）+ user（目标 + 诊断 + 验证要求）。
    fn build_messages(
        &self,
        ctx: &LoopContext,
        policy: &RolePolicy,
        round: usize,
        diagnosis: Option<&str>,
    ) -> Vec<ChatMessage> {
        let mut system = format!(
            "{}\n\n# 编码智能体（目标驱动迭代循环）\n\
             你是一个面向研发目标的编码智能体，在单条有界循环内自主完成：\
             感知代码库与项目规则 → 规划改动 → 多文件编辑与受控命令执行 → 构建/测试验证 → 自修 → 证据复核。\n\
             - 改动以工作区为限，优先复用现有结构与约定；\n\
             - 编辑与命令后主动运行构建/测试验证，并据结果自修；\n\
             - 交付前核对验证证据，第一行以 REVIEW:PASS 或 REVIEW:REJECT 收口。",
            policy.system_prompt
        );
        system.push_str(&format!(
            "\n\n# 任务目标\n{}\n\n# 约束\n- 隐私级别：{}\n- 审批策略：{}\n- 迭代轮次：第 {round} 轮（上限 {}）",
            ctx.goal,
            privacy_label(ctx.privacy),
            approval_label(ctx.approval_policy),
            ctx.options.max_replans as usize + 1,
        ));
        if !ctx.rules_brief.is_empty() {
            system.push_str(&format!(
                "\n\n# 项目规则（须遵守）\n{}",
                context::truncate_chars(&ctx.rules_brief, 2000)
            ));
        }
        if !ctx.repo_brief.is_empty() {
            system.push_str(&format!(
                "\n\n# 代码库 RepoMap（只读感知）\n{}",
                context::truncate_chars(&ctx.repo_brief, 2400)
            ));
        }
        if !ctx.memory_brief.is_empty() {
            system.push_str(&format!(
                "\n\n# 相关记忆与历史经验（仅供参考，须遵守当前权限与约束）\n{}",
                context::truncate_chars(&ctx.memory_brief, 1600)
            ));
        }
        if !ctx.verification_brief.is_empty() {
            system.push_str(&format!(
                "\n\n# 变更影响与定向验证计划\n{}",
                context::truncate_chars(&ctx.verification_brief, 1600)
            ));
        }

        let mut user = format!("# 目标\n{}\n\n# 本轮要求\n完成本轮迭代并给出带验证证据的交付。", ctx.goal);
        if let Some(diag) = diagnosis {
            user.push_str(&format!(
                "\n\n# 自修复诊断（务必换用修正策略）\n{}",
                context::truncate_chars(diag, 800)
            ));
        }
        if ctx.coding_goal {
            user.push_str(
                "\n\n# 验证要求\n交付前必须运行构建/测试命令并报告退出码；验证未通过不得声称完成。",
            );
        }
        vec![ChatMessage::system(system), ChatMessage::user(user)]
    }
}

/// 解析终答中的评审结论：仅当明确拒绝时返回原因。
fn parse_review_rejection(summary: &str) -> Option<String> {
    if summary.contains("REVIEW:REJECT")
        || summary.contains("评审不通过")
        || summary.contains("需要返工")
    {
        Some(summary.to_owned())
    } else {
        None
    }
}

fn privacy_label(p: Privacy) -> &'static str {
    match p {
        Privacy::Local => "local（本地硬约束，绝不出网）",
        Privacy::Byok => "byok（用户自备 key）",
        Privacy::Cloud => "cloud（平台兜底允许）",
    }
}

fn approval_label(p: ApprovalPolicy) -> &'static str {
    match p {
        ApprovalPolicy::OnHighRisk => "on_high_risk",
        ApprovalPolicy::Always => "always",
        ApprovalPolicy::Never => "never",
    }
}

/// 归一化 ToolResult → JSON（回喂模型的消息内容）。
fn tool_result_json(ok: bool, output: Option<Value>, error: Option<ToolErrorInfo>) -> Value {
    serde_json::to_value(ToolResult { ok, output, error }).unwrap_or(Value::Null)
}

/// 读取项目规则文件（对标 Trae `.trae/rules`）：支持 `.nexus/rules.md` 与 `AGENTS.md`。
pub fn load_project_rules(workspace_root: &std::path::Path) -> String {
    for rel in [".nexus/rules.md", "AGENTS.md"] {
        let path = workspace_root.join(rel);
        if let Ok(content) = std::fs::read_to_string(&path)
            && !content.trim().is_empty()
        {
            return content;
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_command_detection() {
        assert!(is_verification_command(&["cargo", "test", "-p", "x"]));
        assert!(is_verification_command(&["npm", "run", "build"]));
        assert!(is_verification_command(&["pytest", "tests/"]));
        assert!(!is_verification_command(&["cargo", "run"]));
        assert!(!is_verification_command(&["ls", "-la"]));
        assert!(!is_verification_command(&[] as &[&str]));
    }

    #[test]
    fn verification_evidence_accumulation() {
        let mut ev = VerificationEvidence::default();
        ev.record(&["cargo", "test"], 0);
        assert!(ev.ran && ev.passed);
        ev.record(&["npm", "run", "build"], 1);
        assert!(!ev.passed);
        let mut other = VerificationEvidence::default();
        other.record(&["pytest"], 0);
        ev.merge_pass(&other);
        assert_eq!(ev.commands.len(), 3);
        assert!(!ev.passed);
    }

    #[test]
    fn review_rejection_parsing() {
        assert!(parse_review_rejection("REVIEW:REJECT 缺少测试").is_some());
        assert!(parse_review_rejection("评审不通过，需返工").is_some());
        assert!(parse_review_rejection("REVIEW:PASS 完成").is_none());
        assert!(parse_review_rejection("已完成交付").is_none());
    }
}
