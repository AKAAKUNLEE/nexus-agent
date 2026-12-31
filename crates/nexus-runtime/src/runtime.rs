//! Runtime 门面（T6）：任务执行入口——计划审批 → 调度执行 → RESULT-BLOCK。
//!
//! 验收锚点（策划案 L174）：计划审批的拒绝与批准续跑双路径均留痕。
//! - 拒绝：`approval_requested` + `approval_decision(approved=false)` 审计
//!   + 任务置 `cancelled`（拒绝是用户意志，非执行故障，D7）；
//! - 批准：`approval_requested` + `approval_decision(approved=true)` 审计
//!   + 调度续跑至终态；
//! - 策略自动放行（Never / OnHighRisk 非高风险计划）：仅写决定审计
//!   （actor=`policy`），全程可追溯。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use nexus_core::{CancelRegistry, RunReport, Scheduler, SchedulerConfig};
use nexus_model::Router;
use nexus_protocol::{Budget, PROTOCOL_VERSION, ResultBlock, ResultStatus, TaskCard, Usage};
use nexus_store::Store;
use nexus_tools::ToolHost;
use serde_json::{Value, json};

use crate::approval::{
    ApprovalDecision, ApprovalGate, ApprovalKind, ApprovalRequest, decide_with_audit,
    new_approval_code, policy_auto_approve, requires_approval,
};
use crate::budget::BudgetLedger;
use crate::config::RuntimeConfig;
use crate::error::{Result, RuntimeError};
use crate::executor::{RuntimeExecutor, TaskContext};
use crate::roles::{RiskLevel, RoleTable, risk_of};

/// 运行结果：调度报告 + 任务级 RESULT-BLOCK + 计划审批决定。
#[derive(Debug)]
pub struct RunOutcome {
    pub report: RunReport,
    pub result: ResultBlock,
    /// 计划审批决定；`None` = resume 路径（此前已批准，不再重复请求）。
    pub plan_approval: Option<ApprovalDecision>,
}

/// Runtime 门面：装配 store / router / tools / gate / 角色表。
pub struct Runtime {
    store: Arc<Store>,
    router: Arc<Router>,
    tools: Arc<ToolHost>,
    gate: Arc<dyn ApprovalGate>,
    roles: RoleTable,
    config: RuntimeConfig,
    /// 取消登记表（T8）：Runtime 常驻，使「取消任务」能在执行期间从外部线程生效。
    cancels: CancelRegistry,
}

impl Runtime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        router: Arc<Router>,
        tools: Arc<ToolHost>,
        gate: Arc<dyn ApprovalGate>,
        roles: RoleTable,
        config: RuntimeConfig,
    ) -> Self {
        // 工作区根归一化（沙箱挂载根；不存在时保留原值，工具调用期再报错）。
        let mut config = config;
        config.workspace_root = std::fs::canonicalize(&config.workspace_root)
            .unwrap_or_else(|_| config.workspace_root.clone());
        Self {
            store,
            router,
            tools,
            gate,
            roles,
            config,
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 请求取消任务（T8）：停止认领新子任务、pending 转 cancelled，在途 worker 收尾。
    ///
    /// 取消标志存在 Runtime 常驻的登记表里并注入调度器，因此**跨多次执行调用生效**；
    /// 对已终结的任务置标志无副作用（调度器不会再认领工作）。
    pub fn request_cancel(&self, code: &str) {
        self.cancel_flag(code).store(true, Ordering::SeqCst);
    }

    fn cancel_flag(&self, code: &str) -> Arc<AtomicBool> {
        let mut map = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(code.to_string())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone()
    }

    /// 执行任务卡：落库 → 计划审批 → 调度执行 → RESULT-BLOCK。
    pub fn run(&self, card: &TaskCard) -> Result<RunOutcome> {
        self.store.insert_task(card)?; // 含协议校验（版本/编码/DAG/预算）
        let approval = self.approve_plan(card)?;
        if !approval.approved {
            // D7：拒绝 → 任务置 cancelled（审批双审计已由 decide_with_audit 写入）。
            self.store.set_task_status(&card.code, "cancelled")?;
            return Err(RuntimeError::PlanRejected(
                approval
                    .reason
                    .unwrap_or_else(|| "rejected by approver".to_owned()),
            ));
        }
        self.execute(card, Some(approval))
    }

    /// 断点续跑：跳过计划审批（此前已批准），工具级/预算门禁保留。
    pub fn resume(&self, code: &str) -> Result<RunOutcome> {
        let card = self.store.get_task(code)?;
        self.execute(&card, None)
    }

    fn execute(
        &self,
        card: &TaskCard,
        plan_approval: Option<ApprovalDecision>,
    ) -> Result<RunOutcome> {
        let budgets: HashMap<String, Budget> = card
            .dag
            .iter()
            .map(|st| (st.id.clone(), st.budget))
            .collect();
        let ledger = Arc::new(BudgetLedger::new());
        let executor = RuntimeExecutor::new(
            self.router.clone(),
            self.tools.clone(),
            Some(self.store.clone()),
            self.gate.clone(),
            self.roles.clone(),
            budgets,
            ledger.clone(),
            self.config.clone(),
            TaskContext {
                task_code: card.code.clone(),
                goal: card.goal.clone(),
                privacy: card.constraints.privacy,
                approval_policy: card.approval_policy,
                constraints: card.constraints.clone(),
            },
        );
        // 注入常驻取消登记表：壳层可在执行期间随时请求取消（T8）。
        let scheduler = Scheduler::with_cancels(
            self.store.clone(),
            SchedulerConfig::default(),
            Arc::clone(&self.cancels),
        );
        let report = scheduler.run_task(&card.code, &executor)?;

        let total = ledger.total();
        let status = match report.status.as_str() {
            "done" => ResultStatus::Done,
            "cancelled" => ResultStatus::Cancelled,
            _ => ResultStatus::Failed,
        };
        let error = match status {
            ResultStatus::Failed => Some(format!("{} subtask(s) failed", report.failed)),
            ResultStatus::Cancelled => Some(format!("{} subtask(s) cancelled", report.cancelled)),
            ResultStatus::Done => None,
        };
        let result = ResultBlock {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: card.code.clone(),
            status,
            summary: format!(
                "{} subtask(s): {} done, {} failed, {} cancelled",
                report.total, report.done, report.failed, report.cancelled
            ),
            artifacts: Vec::new(),
            usage: Usage {
                tokens_in: total.tokens_in,
                tokens_out: total.tokens_out,
                cost_micros: total.cost_micros,
                elapsed_ms: report.elapsed_ms,
            },
            error,
        };
        Ok(RunOutcome {
            report,
            result,
            plan_approval,
        })
    }

    /// 计划审批（D3 策略映射 + 留痕）。计划风险 = 所有子任务角色风险的最高级。
    fn approve_plan(&self, card: &TaskCard) -> Result<ApprovalDecision> {
        let plan_risk = card
            .dag
            .iter()
            .map(|st| self.roles.risk_of_role(st.role))
            .max()
            .unwrap_or(RiskLevel::Low);
        let req = ApprovalRequest {
            code: new_approval_code(),
            kind: ApprovalKind::Plan,
            task_code: card.code.clone(),
            subtask_id: None,
            risk: plan_risk,
            tool: None,
            detail: plan_summary(card, &self.roles),
        };
        if !requires_approval(card.approval_policy, plan_risk) {
            return Ok(policy_auto_approve(Some(self.store.as_ref()), &req));
        }
        Ok(decide_with_audit(
            &*self.gate,
            Some(self.store.as_ref()),
            &req,
        ))
    }
}

/// 计划摘要（审批明细）：目标 + 策略 + 各子任务角色/依赖/风险/预算。
fn plan_summary(card: &TaskCard, roles: &RoleTable) -> Value {
    json!({
        "goal": card.goal,
        "approval_policy": serde_json::to_value(card.approval_policy).unwrap_or(Value::Null),
        "privacy": serde_json::to_value(card.constraints.privacy).unwrap_or(Value::Null),
        "subtasks": card.dag.iter().map(|st| json!({
            "id": st.id,
            "role": serde_json::to_value(st.role).unwrap_or(Value::Null),
            "depends_on": st.depends_on,
            "risk": risk_of(roles.get(st.role).permissions).as_str(),
            "budget": {
                "max_tokens": st.budget.max_tokens,
                "max_cost_micros": st.budget.max_cost_micros,
                "max_retries": st.budget.max_retries,
            },
        })).collect::<Vec<_>>(),
    })
}
