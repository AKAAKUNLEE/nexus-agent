//! NexusAgent Agent 运行时（T6）：角色路由、审批门禁、预算强制、上下文裁剪。
//!
//! 定位（策划案 L113/L137/L174）：runtime 是 CORE 与 M/T 的中枢——
//! 接收调度器 [`SubTaskRequest`]（nexus-core 契约），驱动 agent 循环
//! （模型 ⇄ 工具），强制预算，审批门禁全程留痕。
//! 验收锚点：计划审批的拒绝与批准续跑双路径均留痕（append-only 审计账本）。

pub mod agent_loop;
pub mod approval;
pub mod budget;
pub mod clarify;
pub mod codemap;
pub mod coding;
pub mod config;
pub mod context;
pub mod critique;
pub mod error;
pub mod executor;
pub mod impact;
pub mod planner;
pub mod preflight;
pub mod roles;
pub mod runtime;

pub use planner::{
    AdaptiveOptions, DynamicPlanner, PlanHints, RepairDiagnosis, failure_diagnosis,
    record_success_learning, review_rejected,
};

pub use agent_loop::{
    CodingAgentLoop, LoopContext, LoopOutcome, LoopRound, VerificationEvidence, load_project_rules,
};
pub use approval::{
    AUDIT_APPROVAL_DECISION, AUDIT_APPROVAL_REQUESTED, ApprovalDecision, ApprovalDecisionSink,
    ApprovalGate, ApprovalKind, ApprovalRequest, ApprovalResponder, ChannelGate, PolicyGate,
    ScriptedGate, decide_with_audit, new_approval_code, policy_auto_approve, requires_approval,
};
pub use budget::{AUDIT_BUDGET_EXCEEDED, BudgetCheck, BudgetLedger};
pub use clarify::{Clarification, analyze as clarify_goal, assumptions_brief};
pub use codemap::{context_summary, index_workspace, paths_in_text};
pub use coding::{CODING_PHASES, coding_dag, has_verification_phase, is_coding_goal};
pub use config::RuntimeConfig;
pub use critique::{AUDIT_EVIDENCE_CRITIQUE, Critique, check as critique_evidence};
pub use impact::{ImpactReport, analyze as analyze_impact, change_set_id, select_changed_files};
pub use error::{Result, RuntimeError};
pub use executor::{RuntimeExecutor, TaskContext};
pub use roles::{RiskLevel, RolePolicy, RoleTable, risk_of};
pub use preflight::{AUDIT_TOOL_PREFLIGHT, PreflightVerdict, check as preflight_check};
pub use runtime::{AdaptiveContext, AdaptiveOutcome, RunOutcome, Runtime};
