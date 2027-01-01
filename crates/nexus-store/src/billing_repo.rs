//! 套餐配额与按租户每日用量账本（M3-B）。
//!
//! - 配额按套餐存 `plan_quotas`，`-1` 表示不限；
//! - `tenant_usage_daily` 以 `(tenant_id, day, task_code)` 为主键，按任务幂等记账，
//!   重复回放 / 重试不会重复计费；
//! - 日期用 UTC  civil-from-days 算法生成 `YYYY-MM-DD`、`YYYY-MM`，零额外依赖。

use nexus_protocol::Usage;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::error::Result;
use crate::{Store, now_ms};

pub const PLAN_FREE: &str = "free";
pub const PLAN_PRO: &str = "pro";
pub const PLAN_ENTERPRISE: &str = "enterprise";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanQuota {
    pub plan: String,
    pub max_tasks_per_day: i64,
    pub max_tokens_per_month: i64,
    pub max_cost_micros_per_month: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UsageWindow {
    pub tasks: i64,
    pub calls: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_micros: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageEntry {
    pub day: String,
    pub task_code: String,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_micros: i64,
    pub recorded_ms: i64,
}

/// 内置默认套餐配额；可在 `plan_quotas` 表覆盖。
pub fn default_quota(plan: &str) -> PlanQuota {
    match plan {
        PLAN_PRO => PlanQuota {
            plan: PLAN_PRO.into(),
            max_tasks_per_day: 200,
            max_tokens_per_month: 5_000_000,
            max_cost_micros_per_month: -1,
        },
        PLAN_ENTERPRISE => PlanQuota {
            plan: PLAN_ENTERPRISE.into(),
            max_tasks_per_day: -1,
            max_tokens_per_month: -1,
            max_cost_micros_per_month: -1,
        },
        _ => PlanQuota {
            plan: PLAN_FREE.into(),
            max_tasks_per_day: 20,
            max_tokens_per_month: 200_000,
            max_cost_micros_per_month: -1,
        },
    }
}

/// UTC 日与月字符串（`YYYY-MM-DD`、`YYYY-MM`）。
pub fn utc_day_month() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    let day = format!("{year:04}-{:02}-{:02}", m, d);
    let month = day[..7].to_owned();
    (day, month)
}

impl Store {
    pub fn get_quota(&self, plan: &str) -> Result<PlanQuota> {
        self.with_conn(|c| {
            let row = c
                .query_row(
                    "SELECT plan, max_tasks_per_day, max_tokens_per_month, max_cost_micros_per_month
                     FROM plan_quotas WHERE plan = ?1",
                    params![plan],
                    |r| {
                        Ok(PlanQuota {
                            plan: r.get(0)?,
                            max_tasks_per_day: r.get(1)?,
                            max_tokens_per_month: r.get(2)?,
                            max_cost_micros_per_month: r.get(3)?,
                        })
                    },
                )
                .optional()?;
            Ok(row.unwrap_or_else(|| default_quota(plan)))
        })
    }

    pub fn set_quota(&self, quota: &PlanQuota) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO plan_quotas(plan, max_tasks_per_day, max_tokens_per_month, max_cost_micros_per_month)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(plan) DO UPDATE SET
                   max_tasks_per_day = excluded.max_tasks_per_day,
                   max_tokens_per_month = excluded.max_tokens_per_month,
                   max_cost_micros_per_month = excluded.max_cost_micros_per_month",
                params![
                    quota.plan,
                    quota.max_tasks_per_day,
                    quota.max_tokens_per_month,
                    quota.max_cost_micros_per_month,
                ],
            )?;
            Ok(())
        })
    }

    /// 幂等登记单任务用量；同一 `(tenant_id, day, task_code)` 重复写入返回 `false`。
    pub fn record_task_usage(
        &self,
        tenant_id: &str,
        day: &str,
        task_code: &str,
        usage: &Usage,
    ) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            let changed = c.execute(
                "INSERT OR IGNORE INTO tenant_usage_daily
                   (tenant_id, day, task_code, tokens_in, tokens_out, cost_micros, recorded_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    tenant_id,
                    day,
                    task_code,
                    usage.tokens_in as i64,
                    usage.tokens_out as i64,
                    usage.cost_micros as i64,
                    now,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 按日期前缀聚合用量；前缀 `YYYY-MM-DD` 为日窗口，`YYYY-MM` 为月窗口。
    pub fn usage_window(&self, tenant_id: &str, day_prefix: &str) -> Result<UsageWindow> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*), COUNT(*),
                        COALESCE(SUM(tokens_in), 0), COALESCE(SUM(tokens_out), 0), COALESCE(SUM(cost_micros), 0)
                 FROM tenant_usage_daily WHERE tenant_id = ?1 AND day LIKE ?2",
                params![tenant_id, format!("{day_prefix}%")],
                |r| {
                    Ok(UsageWindow {
                        tasks: r.get(0)?,
                        calls: r.get(1)?,
                        tokens_in: r.get(2)?,
                        tokens_out: r.get(3)?,
                        cost_micros: r.get(4)?,
                    })
                },
            )
            .map_err(Into::into)
        })
    }

    /// 全平台按日期前缀聚合用量（Prometheus 指标用）。
    pub fn usage_window_all(&self, day_prefix: &str) -> Result<UsageWindow> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*), COUNT(*),
                        COALESCE(SUM(tokens_in), 0), COALESCE(SUM(tokens_out), 0), COALESCE(SUM(cost_micros), 0)
                 FROM tenant_usage_daily WHERE day LIKE ?1",
                params![format!("{day_prefix}%")],
                |r| {
                    Ok(UsageWindow {
                        tasks: r.get(0)?,
                        calls: r.get(1)?,
                        tokens_in: r.get(2)?,
                        tokens_out: r.get(3)?,
                        cost_micros: r.get(4)?,
                    })
                },
            )
            .map_err(Into::into)
        })
    }

    /// 指定月份逐任务账本条目（账单明细）。
    pub fn usage_entries(&self, tenant_id: &str, month: &str, limit: i64) -> Result<Vec<UsageEntry>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT day, task_code, tokens_in, tokens_out, cost_micros, recorded_ms
                 FROM tenant_usage_daily
                 WHERE tenant_id = ?1 AND day LIKE ?2
                 ORDER BY day ASC, task_code ASC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![tenant_id, format!("{month}%"), limit], |r| {
                Ok(UsageEntry {
                    day: r.get(0)?,
                    task_code: r.get(1)?,
                    tokens_in: r.get(2)?,
                    tokens_out: r.get(3)?,
                    cost_micros: r.get(4)?,
                    recorded_ms: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_defaults_overrides_and_idempotent_ledger() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.user_version().unwrap(), 11);
        assert_eq!(default_quota(PLAN_FREE).max_tasks_per_day, 20);
        assert_eq!(default_quota(PLAN_PRO).max_tasks_per_day, 200);
        assert_eq!(default_quota(PLAN_ENTERPRISE).max_tasks_per_day, -1);

        let mut quota = default_quota(PLAN_FREE);
        quota.max_tasks_per_day = 2;
        store.set_quota(&quota).unwrap();
        assert_eq!(store.get_quota(PLAN_FREE).unwrap(), quota);

        let usage = Usage {
            tokens_in: 11,
            tokens_out: 7,
            cost_micros: 300,
            elapsed_ms: 12,
        };
        assert!(store.record_task_usage("tn_1", "2026-12-31", "T1", &usage).unwrap());
        assert!(!store.record_task_usage("tn_1", "2026-12-31", "T1", &usage).unwrap());
        assert!(store.record_task_usage("tn_1", "2026-12-31", "T2", &usage).unwrap());
        assert!(store.record_task_usage("tn_1", "2026-11-01", "T0", &usage).unwrap());

        let day = store.usage_window("tn_1", "2026-12-31").unwrap();
        assert_eq!(day.tasks, 2);
        assert_eq!(day.tokens_in, 22);
        assert_eq!(day.tokens_out, 14);
        assert_eq!(day.cost_micros, 600);
        let month = store.usage_window("tn_1", "2026-12").unwrap();
        assert_eq!(month.tokens_in, 22);
        let entries = store.usage_entries("tn_1", "2026-12", 100).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].task_code, "T1");
    }

    #[test]
    fn utc_date_format_is_stable() {
        let (day, month) = utc_day_month();
        assert_eq!(day.len(), 10);
        assert_eq!(month.len(), 7);
        assert_eq!(&day[..7], &month);
        assert_eq!(day.as_bytes()[4], b'-');
        assert_eq!(day.as_bytes()[7], b'-');
    }
}
