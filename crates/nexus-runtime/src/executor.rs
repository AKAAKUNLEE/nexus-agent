//! Runtime 执行器（T6）：[`SubTaskExecutor`] 实现——agent 循环。
//!
//! 每个子任务：预算检查 →（模型 ⇄ 工具）循环 → 终答。
//! - 模型调用经 [`Router`] 三层路由（隐私链由任务卡 constraints 决定，
//!   角色不强制 tier，见 [`crate::roles`] D4）；
//! - 工具可见性/授权集由角色路由决定；
//! - 审批门禁：高风险工具与预算超额经 [`decide_with_audit`] 留痕
//!   （请求/决定双审计，批准拒绝双路径均可追溯）；
//! - 工具审批拒绝回喂模型（D6，轮数上限兜底）；预算审批拒绝为不可重试失败（D5）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use nexus_core::{ExecError, SubTaskExecutor, SubTaskOutcome, SubTaskRequest};
use nexus_model::{ChatMessage, ChatRequest, ModelError, Router};
use nexus_protocol::{
    ApprovalPolicy, Budget, Constraints, Privacy, Role, ToolCall, ToolErrorInfo, ToolResult,
    ToolSpec, Usage,
};
use nexus_store::Store;
use nexus_tools::{ToolContext, ToolHost};
use serde_json::{Value, json};

use crate::approval::{
    ApprovalDecision, ApprovalGate, ApprovalKind, ApprovalRequest, decide_with_audit,
    new_approval_code, policy_auto_approve, requires_approval,
};
use crate::budget::{AUDIT_BUDGET_EXCEEDED, BudgetCheck, BudgetLedger};
use crate::config::RuntimeConfig;
use crate::context::{self, ContextInput};
use crate::roles::{RiskLevel, RolePolicy, RoleTable, risk_of};

use crate::planner::AdaptiveOptions;
use crate::preflight::{AUDIT_TOOL_PREFLIGHT, check as preflight_check};

/// 任务级上下文（runtime 构造时注入）。
#[derive(Debug, Clone, Default)]
pub struct TaskContext {
    pub task_code: String,
    pub goal: String,
    pub privacy: Privacy,
    pub approval_policy: ApprovalPolicy,
    pub constraints: Constraints,
    /// 规划期检索到的记忆/经验/技能摘要（M8-C）。
    pub memory_brief: String,
    /// 本轮自修复诊断（M8-B；首轮为 None）。
    pub repair_diagnosis: Option<String>,
    /// 自适应策略（自纠错、自一致性等开关）。
    pub adaptive: AdaptiveOptions,
}

/// agent 执行器：一次任务运行一个实例（router/tools/ledger/gate 跨子任务共享）。
pub struct RuntimeExecutor {
    router: Arc<Router>,
    tools: Arc<ToolHost>,
    store: Option<Arc<Store>>,
    gate: Arc<dyn ApprovalGate>,
    roles: RoleTable,
    /// 子任务预算表（来自任务卡；缺失 = 无上限）。
    budgets: HashMap<String, Budget>,
    ledger: Arc<BudgetLedger>,
    config: RuntimeConfig,
    task: TaskContext,
}

impl std::fmt::Debug for RuntimeExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeExecutor")
            .field("task", &self.task)
            .field("config", &self.config)
            .field("store", &self.store.as_ref().map(|_| "<Store>"))
            .finish()
    }
}

impl RuntimeExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router: Arc<Router>,
        tools: Arc<ToolHost>,
        store: Option<Arc<Store>>,
        gate: Arc<dyn ApprovalGate>,
        roles: RoleTable,
        budgets: HashMap<String, Budget>,
        ledger: Arc<BudgetLedger>,
        config: RuntimeConfig,
        task: TaskContext,
    ) -> Self {
        Self {
            router,
            tools,
            store,
            gate,
            roles,
            budgets,
            ledger,
            config,
            task,
        }
    }

    pub fn ledger(&self) -> &Arc<BudgetLedger> {
        &self.ledger
    }

    /// 角色可见工具（spec.permissions ⊆ 角色授权集）。
    fn visible_specs(&self, role: Role) -> Vec<ToolSpec> {
        let policy = self.roles.get(role);
        self.tools
            .registry()
            .list_specs()
            .into_iter()
            .filter(|spec| spec.permissions.subset_of(&policy.permissions))
            .collect()
    }

    /// 预算超额：暂停并请求审批（策划案 L152）；写 `budget_exceeded` 审计
    /// （超限快照 + 决定结果一条对账）。
    fn approve_budget_overrun(&self, req: &SubTaskRequest, budget: &Budget) -> ApprovalDecision {
        let spent = self.ledger.spent(&req.subtask_id);
        let approval_req = ApprovalRequest {
            code: new_approval_code(),
            kind: ApprovalKind::Budget,
            task_code: req.task_code.clone(),
            subtask_id: Some(req.subtask_id.clone()),
            // 预算超额是硬停级事件，按高风险可见性呈现。
            risk: RiskLevel::High,
            tool: None,
            detail: json!({
                "subtask_id": req.subtask_id,
                "budget": {"max_tokens": budget.max_tokens, "max_cost_micros": budget.max_cost_micros},
                "spent": {"tokens_in": spent.tokens_in, "tokens_out": spent.tokens_out, "cost_micros": spent.cost_micros},
            }),
        };
        // 预算审批不走风险映射（超额即请求）；仅 Never 策略 = 用户预授权一切时自动放行。
        let decision = if self.task.approval_policy == ApprovalPolicy::Never {
            policy_auto_approve(self.store.as_deref(), &approval_req)
        } else {
            decide_with_audit(&*self.gate, self.store.as_deref(), &approval_req)
        };
        self.audit(
            AUDIT_BUDGET_EXCEEDED,
            &req.task_code,
            &req.subtask_id,
            &json!({
                "budget": {"max_tokens": budget.max_tokens, "max_cost_micros": budget.max_cost_micros},
                "spent": {"tokens_in": spent.tokens_in, "tokens_out": spent.tokens_out, "cost_micros": spent.cost_micros},
                "approved": decision.approved,
                "actor": decision.actor,
                "reason": decision.reason,
            }),
        );
        decision
    }

    /// 单次工具调用：可见性 → 审批门禁 → ToolHost 执行 → 归一化 ToolResult JSON。
    fn dispatch_tool(&self, call: &ToolCall, req: &SubTaskRequest, policy: &RolePolicy) -> Value {
        // 工具声明查找（风险分级 + 可见性）；未知工具按高风险处理。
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
        // 参数有效性预判（M10-B）：在审批门禁与 ToolHost 执行前拦截明显无效调用，
        // 只做参数质量检查，绝不替代角色权限位与审批决策；失败照常回喂模型自纠错。
        if self.task.adaptive.preflight_tools
            && let Some(spec) = &spec
        {
            let verdict = preflight_check(spec, &call.args);
            if !verdict.ok {
                self.audit(
                    AUDIT_TOOL_PREFLIGHT,
                    &req.task_code,
                    &req.subtask_id,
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
        // 审批门禁（策略映射；Never 策略下不请求，ToolHost 的 tool_call 审计照写）。
        if requires_approval(self.task.approval_policy, risk) {
            let approval_req = ApprovalRequest {
                code: new_approval_code(),
                kind: ApprovalKind::ToolCall,
                task_code: req.task_code.clone(),
                subtask_id: Some(req.subtask_id.clone()),
                risk,
                tool: Some(call.tool.clone()),
                detail: json!({"args": call.args}),
            };
            let decision = decide_with_audit(&*self.gate, self.store.as_deref(), &approval_req);
            if !decision.approved {
                // D6：拒绝回喂模型（模型可调整策略），轮数上限兜底。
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
        // 执行（ToolHost 内部已有权限门禁 + tool_call 审计）。
        let mut ctx = ToolContext::new(self.config.workspace_root.clone(), req.task_code.clone())
            .with_subtask_id(req.subtask_id.clone())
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

    fn audit(&self, kind: &str, task_code: &str, subtask_id: &str, payload: &Value) {
        if let Some(store) = &self.store {
            let _ = store.append_audit(
                kind,
                Some(task_code),
                Some(subtask_id),
                Some("runtime"),
                payload,
            );
        }
    }
}

impl SubTaskExecutor for RuntimeExecutor {
    fn execute(&self, req: &SubTaskRequest) -> Result<SubTaskOutcome, ExecError> {
        let started = Instant::now();
        let policy = self.roles.get(req.role);
        let specs = self.visible_specs(req.role);

        // 依赖快照（尽力而为：缺上下文不阻断执行）。
        let mut dependencies: Vec<(String, Value)> = Vec::new();
        if let Some(store) = &self.store {
            for dep in &req.depends_on {
                if let Ok(Some((_, snapshot))) = store.latest_checkpoint(&req.task_code, dep) {
                    dependencies.push((dep.clone(), snapshot));
                }
            }
        }

        let mut messages = context::build_initial(
            &ContextInput {
                goal: &self.task.goal,
                constraints: &self.task.constraints,
                subtask_id: &req.subtask_id,
                input: &req.input,
                attempt: req.attempt,
                checkpoint: req.checkpoint.as_ref(),
                dependencies: &dependencies,
                has_tools: !specs.is_empty(),
                memory_brief: &self.task.memory_brief,
                repair_diagnosis: self.task.repair_diagnosis.as_deref(),
            },
            &policy,
            self.config.max_context_chars,
        );

        let budget = self
            .budgets
            .get(&req.subtask_id)
            .copied()
            .unwrap_or_default();
        let mut tokens_in = 0u64;
        let mut tokens_out = 0u64;
        let mut cost_micros = 0u64;
        let mut artifacts: Vec<String> = Vec::new();
        let mut rounds = 0usize;
        let mut consistency_applied = false;

        loop {
            // 1) 上下文复裁（工具轮历史可能超预算）。
            messages = context::fit_to_budget(&messages, self.config.max_context_chars);

            // 2) 预算检查：超额 → 暂停并请求审批（L152）。
            if let BudgetCheck::Exceeded = self.ledger.check(&req.subtask_id, &budget) {
                let decision = self.approve_budget_overrun(req, &budget);
                if !decision.approved {
                    return Err(ExecError {
                        message: format!(
                            "budget exceeded and approval denied by {}",
                            decision.actor
                        ),
                        retryable: false,
                    });
                }
                self.ledger.waive(&req.subtask_id);
            }

            // 3) 模型调用（角色可见工具；隐私链由任务卡决定）。
            let chat_req =
                ChatRequest::new(self.task.privacy, messages.clone()).with_tools(specs.clone());
            let result = match self.router.chat(&chat_req, None) {
                Ok(r) => r,
                Err(e) => return Err(map_model_error(&e)),
            };
            // 自一致性：仅在终答轮（无工具调用）触发多候选择优，
            // usage 按实际调用累加，预算门禁与隐私链均不变。
            let result = if result.response.tool_calls.is_empty()
                && !consistency_applied
                && self.task.adaptive.self_consistency > 1
            {
                consistency_applied = true;
                match self
                    .router
                    .chat_consistent(&chat_req, self.task.adaptive.self_consistency as usize)
                {
                    Ok(r) => r,
                    Err(e) => return Err(map_model_error(&e)),
                }
            } else {
                result
            };
            let usage = result.usage;
            self.ledger.accumulate(&req.subtask_id, usage);
            tokens_in = tokens_in.saturating_add(usage.tokens_in);
            tokens_out = tokens_out.saturating_add(usage.tokens_out);
            cost_micros = cost_micros.saturating_add(usage.cost_micros);

            // 4) 终答 → 产物。
            if result.response.tool_calls.is_empty() {
                let summary = context::truncate_chars(
                    &result.response.content,
                    self.config.max_summary_chars,
                );
                let snapshot = json!({
                    "rounds": rounds,
                    "finish": result.response.finish_reason,
                    "summary": summary,
                    "artifacts": artifacts,
                });
                return Ok(SubTaskOutcome {
                    summary,
                    artifacts,
                    usage: Usage {
                        tokens_in,
                        tokens_out,
                        cost_micros,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    },
                    snapshot: Some(snapshot),
                });
            }

            // 5) 工具轮上限（防失控循环）。
            rounds += 1;
            if rounds > self.config.max_tool_rounds {
                return Err(ExecError {
                    message: format!(
                        "tool round limit exceeded ({} rounds)",
                        self.config.max_tool_rounds
                    ),
                    retryable: false,
                });
            }

            // 6) assistant 历史 + 逐条执行并回喂。
            messages.push(ChatMessage::with_tool_calls(
                result.response.content.clone(),
                result.response.tool_calls.clone(),
            ));
            let mut failures: Vec<(String, String, String)> = Vec::new();
            for (i, call) in result.response.tool_calls.iter().enumerate() {
                let outcome = self.dispatch_tool(call, req, &policy);
                if let Some(err) = outcome.get("error") {
                    let code = err.get("code").and_then(Value::as_str).unwrap_or("error");
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown tool error");
                    failures.push((call.tool.clone(), code.to_owned(), message.to_owned()));
                }
                // 产物收集：fs_write 成功输出的路径。
                if call.tool == "fs_write"
                    && let Some(path) = outcome
                        .get("output")
                        .and_then(|o| o.get("path"))
                        .and_then(|p| p.as_str())
                {
                    artifacts.push(path.to_owned());
                }
                let call_id = call.call_id.clone().unwrap_or_else(|| format!("call_{i}"));
                messages.push(ChatMessage::tool_result(
                    call_id,
                    serde_json::to_string(&outcome).unwrap_or_else(|_| "{}".to_owned()),
                ));
            }
            // 工具纠错（M8-C）：带错误码与原因回喂模型，引导下一轮改参或换路。
            if self.task.adaptive.tool_self_correct && !failures.is_empty() {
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
                    &req.task_code,
                    &req.subtask_id,
                    &json!({"round": rounds, "failures": failures}),
                );
            }
        }
    }
}

/// 模型错误 → 执行失败分类：Timeout/Http 可重试（调度器退避重试）；
/// Protocol/Config/NoProvider 不可重试（重试无益）。
fn map_model_error(e: &ModelError) -> ExecError {
    let retryable = matches!(e, ModelError::Timeout(_) | ModelError::Http(_));
    ExecError {
        message: e.to_string(),
        retryable,
    }
}

/// 归一化 ToolResult → JSON（回喂模型的消息内容）。
fn tool_result_json(ok: bool, output: Option<Value>, error: Option<ToolErrorInfo>) -> Value {
    serde_json::to_value(ToolResult { ok, output, error }).unwrap_or(Value::Null)
}
