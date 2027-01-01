//! 预算账本（阶段一）：按会话累计 usage 并对照上限检查。
//! 超限暂停并请求审批；批准 = 本次运行内豁免，拒绝 = 不可继续。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use nexus_protocol::{Budget, Usage};

pub const AUDIT_BUDGET_EXCEEDED: &str = "budget_exceeded";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetCheck {
    Ok,
    Exceeded,
    Waived,
}

#[derive(Default)]
pub struct BudgetLedger {
    usage: Mutex<HashMap<String, Usage>>,
    waived: Mutex<HashSet<String>>,
}

impl BudgetLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// 入账一次模型调用 usage（按会话累计）。
    pub fn accumulate(&self, session_id: &str, usage: Usage) {
        let mut map = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(session_id.to_owned()).or_default();
        entry.tokens_in = entry.tokens_in.saturating_add(usage.tokens_in);
        entry.tokens_out = entry.tokens_out.saturating_add(usage.tokens_out);
        entry.cost_micros = entry.cost_micros.saturating_add(usage.cost_micros);
        entry.elapsed_ms = entry.elapsed_ms.saturating_add(usage.elapsed_ms);
    }

    pub fn spent(&self, session_id: &str) -> Usage {
        self.usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .copied()
            .unwrap_or_default()
    }

    pub fn check(&self, session_id: &str, budget: &Budget) -> BudgetCheck {
        if self
            .waived
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(session_id)
        {
            return BudgetCheck::Waived;
        }
        let spent = self.spent(session_id);
        let tokens = spent.tokens_in.saturating_add(spent.tokens_out);
        let over_tokens = budget.max_tokens.is_some_and(|m| tokens > u64::from(m));
        let over_cost = budget.max_cost_micros.is_some_and(|m| spent.cost_micros > m);
        if over_tokens || over_cost {
            BudgetCheck::Exceeded
        } else {
            BudgetCheck::Ok
        }
    }

    pub fn waive(&self, session_id: &str) {
        self.waived
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_owned());
    }

    pub fn total(&self) -> Usage {
        let map = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = Usage::default();
        for u in map.values() {
            total.merge(u);
        }
        total
    }
}
