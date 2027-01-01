//! NexusAgent 终端循环内核（阶段一：Claude Code 式自主循环）。
//!
//! 单智能体、单循环：感知（项目规则 + 工作区地图 + 会话历史）→ 决策
//! （模型 function calling）→ 编辑/执行（工具门禁 + 审批 + 沙箱 + 审计）
//! → 验证（构建/测试命令退出码）→ 自修（诊断回喂）→ 证据复核。
//!
//! 无任何 DAG / 任务卡 / 子任务 / 调度器概念。

pub mod approval;
pub mod budget;
pub mod config;
pub mod context;
pub mod error;
pub mod preflight;
pub mod terminal_loop;

pub use approval::{
    AUDIT_APPROVAL_DECISION, AUDIT_APPROVAL_REQUESTED, ApprovalDecision, ApprovalGate,
    ApprovalKind, ApprovalRequest, ApprovalResponder, ChannelGate, PolicyGate, ScriptedGate,
    TtyGate, decide_with_audit, new_approval_code, policy_auto_approve, requires_approval, risk_of,
    RiskLevel,
};
pub use budget::{AUDIT_BUDGET_EXCEEDED, BudgetCheck, BudgetLedger};
pub use config::RuntimeConfig;
pub use context::{compact_messages, fit_to_budget, load_project_rules, truncate_chars, workspace_map};
pub use error::{Result, RuntimeError};
pub use preflight::{AUDIT_TOOL_PREFLIGHT, PreflightVerdict, check as preflight_check};
pub use terminal_loop::{
    LoopOptions, LoopOutcome, ModelClient, ModelReply, TerminalLoop, TurnEvent,
    VerificationEvidence, usage_from_tokens,
};
