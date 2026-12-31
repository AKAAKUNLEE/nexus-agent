//! 预算账本（T6 预算强制执行）：按子任务累计 usage 并对照上限检查。
//!
//! 策划案 L152「任务级 token/费用预算上限，超额暂停并请求审批」：
//! 预算挂在 [`nexus_protocol::Budget`]（子任务粒度）；超限判定后由 runtime
//! 发起预算审批（暂停语义），批准 = 本次运行内豁免，拒绝 = 不可重试失败。
//! 模型层只计量不熔断（nexus-model cost.rs 注释），强制点在本层。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use nexus_protocol::{Budget, Usage};

/// 审计 kind：预算超额事件。
pub const AUDIT_BUDGET_EXCEEDED: &str = "budget_exceeded";

/// 预算检查结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetCheck {
    /// 预算内。
    Ok,
    /// 超限（token 或费用）。
    Exceeded,
    /// 已获预算审批豁免（本次运行内）。
    Waived,
}

/// 用量账本 + 预算豁免集合（线程安全；调度器 worker 线程共享）。
#[derive(Default)]
pub struct BudgetLedger {
    usage: Mutex<HashMap<String, Usage>>,
    waived: Mutex<HashSet<String>>,
}

impl BudgetLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// 入账一次模型调用 usage（按子任务累计）。
    pub fn accumulate(&self, subtask_id: &str, usage: Usage) {
        let mut map = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(subtask_id.to_owned()).or_default();
        entry.tokens_in = entry.tokens_in.saturating_add(usage.tokens_in);
        entry.tokens_out = entry.tokens_out.saturating_add(usage.tokens_out);
        entry.cost_micros = entry.cost_micros.saturating_add(usage.cost_micros);
        entry.elapsed_ms = entry.elapsed_ms.saturating_add(usage.elapsed_ms);
    }

    /// 子任务已用额度快照。
    pub fn spent(&self, subtask_id: &str) -> Usage {
        self.usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(subtask_id)
            .copied()
            .unwrap_or_default()
    }

    /// 检查预算：已豁免 → [`BudgetCheck::Waived`]；无上限或未到 → `Ok`；
    /// 超限且未豁免 → `Exceeded`。
    pub fn check(&self, subtask_id: &str, budget: &Budget) -> BudgetCheck {
        if self
            .waived
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(subtask_id)
        {
            return BudgetCheck::Waived;
        }
        let spent = self.spent(subtask_id);
        let tokens = spent.tokens_in.saturating_add(spent.tokens_out);
        let over_tokens = budget.max_tokens.is_some_and(|m| tokens > u64::from(m));
        let over_cost = budget
            .max_cost_micros
            .is_some_and(|m| spent.cost_micros > m);
        if over_tokens || over_cost {
            BudgetCheck::Exceeded
        } else {
            BudgetCheck::Ok
        }
    }

    /// 标记预算审批已批准（本次运行内该子任务豁免）。
    pub fn waive(&self, subtask_id: &str) {
        self.waived
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(subtask_id.to_owned());
    }

    /// 全部子任务 usage 合计（任务级 RESULT-BLOCK 聚合）。
    pub fn total(&self) -> Usage {
        let map = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = Usage::default();
        for u in map.values() {
            total.tokens_in = total.tokens_in.saturating_add(u.tokens_in);
            total.tokens_out = total.tokens_out.saturating_add(u.tokens_out);
            total.cost_micros = total.cost_micros.saturating_add(u.cost_micros);
            total.elapsed_ms = total.elapsed_ms.saturating_add(u.elapsed_ms);
        }
        total
    }
}
