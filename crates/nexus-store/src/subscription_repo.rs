//! 订阅生命周期与转化/续费可观测账本（M3-C）。
//!
//! - 每租户一条 `subscriptions`，状态机 `trial|active|past_due|canceled`；
//! - `past_due` / `canceled` 时 `effective_plan` 降级为 `free`，配额门禁与账单同步生效；
//! - `billing_events` 记录每次订阅状态/套餐变更与续费，指标从事件聚合，无需外部 BI；
//! - 老库无订阅行的租户按 `tenants.plan` 合成只读默认订阅，保证平滑升级。

use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::billing_repo::{PLAN_ENTERPRISE, PLAN_FREE, PLAN_PRO};
use crate::error::{Result, StoreError};
use crate::{Store, now_ms};

pub const SUB_TRIAL: &str = "trial";
pub const SUB_ACTIVE: &str = "active";
pub const SUB_PAST_DUE: &str = "past_due";
pub const SUB_CANCELED: &str = "canceled";

pub const EVENT_TRIAL_STARTED: &str = "trial_started";
pub const EVENT_ACTIVATED: &str = "activated";
pub const EVENT_PLAN_CHANGED: &str = "plan_changed";
pub const EVENT_RENEWED: &str = "renewed";
pub const EVENT_PAST_DUE: &str = "past_due";
pub const EVENT_CANCELED: &str = "canceled";
pub const EVENT_TRIAL_EXPIRED: &str = "trial_expired";
pub const EVENT_RENEWAL_DUE: &str = "renewal_due";

pub const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Subscription {
    pub tenant_id: String,
    pub plan: String,
    pub status: String,
    pub price_micros_per_month: i64,
    pub started_ms: i64,
    pub current_period_start_ms: i64,
    pub current_period_end_ms: i64,
    pub cancel_at_period_end: bool,
    pub renewed_count: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BillingEvent {
    pub id: i64,
    pub tenant_id: String,
    pub kind: String,
    pub from_plan: String,
    pub to_plan: String,
    pub amount_micros: i64,
    pub ts_ms: i64,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricsSnapshot {
    pub tenants_total: i64,
    pub trial: i64,
    pub active: i64,
    pub past_due: i64,
    pub canceled: i64,
    pub paid_tenants: i64,
    pub mrr_micros: i64,
    pub conversion_rate_permille: i64,
    pub renewals: i64,
    pub cancellations: i64,
    pub churn_rate_permille: i64,
    pub events_total: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettlementReport {
    pub settled: i64,
    pub events: Vec<String>,
}

/// 套餐月价（micro 单位，1_000_000 = 1 计费单位）；可用管理端覆盖。
pub fn default_price_micros(plan: &str) -> i64 {
    match plan {
        PLAN_PRO => 29_000_000,
        PLAN_ENTERPRISE => 299_000_000,
        _ => 0,
    }
}

pub fn valid_status(status: &str) -> bool {
    matches!(status, SUB_TRIAL | SUB_ACTIVE | SUB_PAST_DUE | SUB_CANCELED)
}

impl Subscription {
    /// 合成默认订阅：free 套餐为试用，付费套餐为生效中；周期 30 天。
    pub fn synthetic(tenant_id: &str, plan: &str, now: i64) -> Self {
        let status = if plan == PLAN_FREE { SUB_TRIAL } else { SUB_ACTIVE };
        Self {
            tenant_id: tenant_id.into(),
            plan: plan.into(),
            status: status.into(),
            price_micros_per_month: default_price_micros(plan),
            started_ms: now,
            current_period_start_ms: now,
            current_period_end_ms: now + 30 * DAY_MS,
            cancel_at_period_end: false,
            renewed_count: 0,
            updated_ms: now,
        }
    }
}

impl Store {
    pub fn get_subscription(&self, tenant_id: &str) -> Result<Subscription> {
        self.with_conn(|c| {
            let row = c
                .query_row(
                    "SELECT tenant_id, plan, status, price_micros_per_month, started_ms,
                            current_period_start_ms, current_period_end_ms, cancel_at_period_end,
                            renewed_count, updated_ms
                     FROM subscriptions WHERE tenant_id = ?1",
                    params![tenant_id],
                    |r| {
                        Ok(Subscription {
                            tenant_id: r.get(0)?,
                            plan: r.get(1)?,
                            status: r.get(2)?,
                            price_micros_per_month: r.get(3)?,
                            started_ms: r.get(4)?,
                            current_period_start_ms: r.get(5)?,
                            current_period_end_ms: r.get(6)?,
                            cancel_at_period_end: r.get::<_, i64>(7)? != 0,
                            renewed_count: r.get(8)?,
                            updated_ms: r.get(9)?,
                        })
                    },
                )
                .optional()?;
            if let Some(sub) = row {
                return Ok(sub);
            }
            let plan: String = c
                .query_row("SELECT plan FROM tenants WHERE id = ?1", params![tenant_id], |r| r.get(0))
                .optional()?
                .unwrap_or_else(|| PLAN_FREE.into());
            Ok(Subscription::synthetic(tenant_id, &plan, now_ms()))
        })
    }

    /// 全平台订阅列表（含尚未显式落订阅行的租户合成视图），按租户名排序。
    pub fn list_subscriptions(&self) -> Result<Vec<Subscription>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT t.id, t.plan, s.status, s.price_micros_per_month, s.started_ms,
                        s.current_period_start_ms, s.current_period_end_ms, s.cancel_at_period_end,
                        s.renewed_count, s.updated_ms
                 FROM tenants t LEFT JOIN subscriptions s ON s.tenant_id = t.id
                 ORDER BY t.created_ms ASC, t.id ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                let status: Option<String> = r.get(2)?;
                Ok(match status {
                    Some(status) => Subscription {
                        tenant_id: r.get(0)?,
                        plan: r.get(1)?,
                        status,
                        price_micros_per_month: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        started_ms: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        current_period_start_ms: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        current_period_end_ms: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                        cancel_at_period_end: r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                        renewed_count: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                        updated_ms: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                    },
                    None => Subscription::synthetic(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?, now_ms()),
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 实际生效的套餐：欠费或已取消一律降级为 free。
    pub fn effective_plan(&self, tenant_id: &str) -> Result<String> {
        let sub = self.get_subscription(tenant_id)?;
        Ok(if matches!(sub.status.as_str(), SUB_PAST_DUE | SUB_CANCELED) {
            PLAN_FREE.into()
        } else {
            sub.plan
        })
    }

    /// 原子保存订阅并写入一条变更事件；`event_kind` 为空则只落订阅。
    pub fn save_subscription(
        &self,
        sub: &Subscription,
        event_kind: &str,
        from_plan: &str,
        detail: &str,
    ) -> Result<()> {
        self.with_conn(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO subscriptions(tenant_id, plan, status, price_micros_per_month, started_ms,
                                           current_period_start_ms, current_period_end_ms, cancel_at_period_end,
                                           renewed_count, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(tenant_id) DO UPDATE SET
                   plan = excluded.plan, status = excluded.status,
                   price_micros_per_month = excluded.price_micros_per_month,
                   started_ms = excluded.started_ms,
                   current_period_start_ms = excluded.current_period_start_ms,
                   current_period_end_ms = excluded.current_period_end_ms,
                   cancel_at_period_end = excluded.cancel_at_period_end,
                   renewed_count = excluded.renewed_count,
                   updated_ms = excluded.updated_ms",
                params![
                    sub.tenant_id,
                    sub.plan,
                    sub.status,
                    sub.price_micros_per_month,
                    sub.started_ms,
                    sub.current_period_start_ms,
                    sub.current_period_end_ms,
                    sub.cancel_at_period_end as i64,
                    sub.renewed_count,
                    sub.updated_ms,
                ],
            )?;
            let touched = tx.execute(
                "UPDATE tenants SET plan = ?2, updated_ms = ?3 WHERE id = ?1",
                params![sub.tenant_id, sub.plan, sub.updated_ms],
            )?;
            if touched == 0 {
                return Err(StoreError::NotFound(format!("tenant {}", sub.tenant_id)));
            }
            if !event_kind.is_empty() {
                tx.execute(
                    "INSERT INTO billing_events(tenant_id, kind, from_plan, to_plan, amount_micros, ts_ms, detail)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        sub.tenant_id,
                        event_kind,
                        from_plan,
                        sub.plan,
                        sub.price_micros_per_month,
                        sub.updated_ms,
                        detail,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// 订阅变更与续费时间线；`tenant_id` 为 None 时返回全平台事件。
    pub fn billing_events(&self, tenant_id: Option<&str>, limit: i64) -> Result<Vec<BillingEvent>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, tenant_id, kind, from_plan, to_plan, amount_micros, ts_ms, detail
                 FROM billing_events WHERE (?1 IS NULL OR tenant_id = ?1)
                 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![tenant_id, limit], |r| {
                Ok(BillingEvent {
                    id: r.get(0)?,
                    tenant_id: r.get(1)?,
                    kind: r.get(2)?,
                    from_plan: r.get(3)?,
                    to_plan: r.get(4)?,
                    amount_micros: r.get(5)?,
                    ts_ms: r.get(6)?,
                    detail: r.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 到期自动结算：期末取消 → `canceled`；试用/活跃到期未续 → `past_due`（降级 free）。
    /// 幂等：已 `past_due` 且无取消标记的订阅不会重复写事件。
    pub fn settle_due_subscriptions(&self, now: i64) -> Result<SettlementReport> {
        self.with_conn(|c| {
            let tx = c.transaction()?;
            let mut stmt = tx.prepare(
                "SELECT tenant_id, plan, status, price_micros_per_month, cancel_at_period_end
                 FROM subscriptions
                 WHERE current_period_end_ms <= ?1
                   AND (status IN ('trial', 'active') OR (status = 'past_due' AND cancel_at_period_end != 0))",
            )?;
            let rows = stmt
                .query_map(params![now], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)? != 0,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            let mut report = SettlementReport {
                settled: 0,
                events: Vec::new(),
            };
            for (tenant_id, plan, status, price, cancel_marked) in rows {
                // 期末取消到期：即使状态已是 past_due 也要结清为 canceled
                let (new_status, kind, detail) = if cancel_marked {
                    (
                        SUB_CANCELED,
                        EVENT_CANCELED,
                        "period ended with cancel_at_period_end",
                    )
                } else if status == SUB_TRIAL {
                    (SUB_PAST_DUE, EVENT_TRIAL_EXPIRED, "trial period ended")
                } else {
                    (SUB_PAST_DUE, EVENT_RENEWAL_DUE, "renewal period ended")
                };
                tx.execute(
                    "UPDATE subscriptions SET status = ?2, cancel_at_period_end = 0, updated_ms = ?3
                     WHERE tenant_id = ?1",
                    params![tenant_id, new_status, now],
                )?;
                // 生效套餐降级到 free（保留订阅档位与价格供补缴/续费恢复）
                tx.execute(
                    "INSERT INTO billing_events(tenant_id, kind, from_plan, to_plan, amount_micros, ts_ms, detail)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![tenant_id, kind, plan, PLAN_FREE, price, now, detail],
                )?;
                report.settled += 1;
                report.events.push(format!("{tenant_id}:{kind}"));
            }
            tx.commit()?;
            Ok(report)
        })
    }

    /// 付费转化、MRR、续费与流失指标快照（千分比避免浮点误差）。
    pub fn metrics_snapshot(&self) -> Result<MetricsSnapshot> {
        self.with_conn(|c| {
            // 与 get_subscription / list_subscriptions 一致：未显式落订阅的租户按 tenants.plan 合成
            let mut stmt = c.prepare(
                "SELECT t.id, t.plan, s.status, s.price_micros_per_month
                 FROM tenants t LEFT JOIN subscriptions s ON s.tenant_id = t.id",
            )?;
            let subs = stmt.query_map([], |r| {
                let status: Option<String> = r.get(2)?;
                let price: Option<i64> = r.get(3)?;
                Ok(match status {
                    Some(status) => (status, price.unwrap_or(0)),
                    None => {
                        let syn = Subscription::synthetic(
                            &r.get::<_, String>(0)?,
                            &r.get::<_, String>(1)?,
                            now_ms(),
                        );
                        (syn.status, syn.price_micros_per_month)
                    }
                })
            })?;
            let mut trial = 0;
            let mut active = 0;
            let mut past_due = 0;
            let mut canceled = 0;
            let mut paid_tenants = 0;
            let mut mrr_micros = 0;
            for row in subs {
                let (status, price) = row?;
                match status.as_str() {
                    SUB_TRIAL => trial += 1,
                    SUB_ACTIVE => active += 1,
                    SUB_PAST_DUE => past_due += 1,
                    SUB_CANCELED => canceled += 1,
                    _ => {}
                }
                if status == SUB_ACTIVE && price > 0 {
                    paid_tenants += 1;
                    mrr_micros += price;
                }
            }
            let tenants_total: i64 =
                c.query_row("SELECT COUNT(*) FROM tenants", [], |r| r.get(0))?;
            let events_total: i64 =
                c.query_row("SELECT COUNT(*) FROM billing_events", [], |r| r.get(0))?;
            let renewals: i64 = c.query_row(
                "SELECT COUNT(*) FROM billing_events WHERE kind = ?1",
                params![EVENT_RENEWED],
                |r| r.get(0),
            )?;
            let cancellations: i64 = c.query_row(
                "SELECT COUNT(*) FROM billing_events WHERE kind = ?1",
                params![EVENT_CANCELED],
                |r| r.get(0),
            )?;
            let denom = tenants_total.max(1);
            let base = tenants_total + cancellations;
            Ok(MetricsSnapshot {
                tenants_total,
                trial,
                active,
                past_due,
                canceled,
                paid_tenants,
                mrr_micros,
                conversion_rate_permille: (paid_tenants * 1000) / denom,
                renewals,
                cancellations,
                churn_rate_permille: if base == 0 {
                    0
                } else {
                    (cancellations * 1000) / base
                },
                events_total,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_lifecycle_events_and_metrics() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.user_version().unwrap(), 13);

        let t1 = store.create_tenant("alpha", PLAN_FREE).unwrap();
        let t2 = store.create_tenant("beta", PLAN_PRO).unwrap();
        // 老库合成视图：free -> trial，pro -> active
        assert_eq!(store.get_subscription(&t1.id).unwrap().status, SUB_TRIAL);
        assert_eq!(store.get_subscription(&t2.id).unwrap().status, SUB_ACTIVE);
        assert_eq!(store.effective_plan(&t1.id).unwrap(), PLAN_FREE);
        assert_eq!(store.effective_plan(&t2.id).unwrap(), PLAN_PRO);
        assert_eq!(store.list_subscriptions().unwrap().len(), 2);

        let mut sub = store.get_subscription(&t2.id).unwrap();
        sub.renewed_count += 1;
        sub.current_period_end_ms += 30 * DAY_MS;
        store
            .save_subscription(&sub, EVENT_RENEWED, &sub.plan, "auto")
            .unwrap();
        assert_eq!(store.get_subscription(&t2.id).unwrap().renewed_count, 1);

        let mut sub1 = store.get_subscription(&t1.id).unwrap();
        sub1.plan = PLAN_PRO.into();
        sub1.status = SUB_ACTIVE.into();
        sub1.price_micros_per_month = default_price_micros(PLAN_PRO);
        store
            .save_subscription(&sub1, EVENT_ACTIVATED, PLAN_FREE, "upgrade")
            .unwrap();

        let metrics = store.metrics_snapshot().unwrap();
        assert_eq!(metrics.tenants_total, 2);
        assert_eq!(metrics.paid_tenants, 2);
        assert_eq!(metrics.mrr_micros, 2 * default_price_micros(PLAN_PRO));
        assert_eq!(metrics.conversion_rate_permille, 1000);
        assert_eq!(metrics.renewals, 1);
        assert!(metrics.churn_rate_permille == 0);

        // 欠费与取消降级到 free 配额
        sub.plan = PLAN_PRO.into();
        sub.status = SUB_PAST_DUE.into();
        store
            .save_subscription(&sub, EVENT_PAST_DUE, PLAN_PRO, "invoice failed")
            .unwrap();
        assert_eq!(store.effective_plan(&t2.id).unwrap(), PLAN_FREE);
        sub.status = SUB_CANCELED.into();
        sub.cancel_at_period_end = false;
        store
            .save_subscription(&sub, EVENT_CANCELED, PLAN_PRO, "user")
            .unwrap();
        assert_eq!(store.effective_plan(&t2.id).unwrap(), PLAN_FREE);

        let metrics = store.metrics_snapshot().unwrap();
        assert_eq!(metrics.paid_tenants, 1);
        assert_eq!(metrics.cancellations, 1);
        assert_eq!(metrics.churn_rate_permille, 333);
        assert_eq!(store.billing_events(Some(&t2.id), 10).unwrap().len(), 3);
        assert_eq!(store.billing_events(None, 10).unwrap().len(), 4);
    }

    #[test]
    fn settle_due_subscriptions_covers_trial_renewal_and_period_end_cancel() {
        let store = Store::open_in_memory().unwrap();
        let now = now_ms();

        let trial = store.create_tenant("trial-due", PLAN_FREE).unwrap();
        let active = store.create_tenant("active-due", PLAN_PRO).unwrap();
        let cancel = store.create_tenant("cancel-due", PLAN_PRO).unwrap();
        let future = store.create_tenant("not-due", PLAN_PRO).unwrap();

        let mut s = store.get_subscription(&trial.id).unwrap();
        s.current_period_end_ms = now - 1;
        store.save_subscription(&s, "", "", "").unwrap();

        let mut s = store.get_subscription(&active.id).unwrap();
        s.status = SUB_ACTIVE.into();
        s.price_micros_per_month = default_price_micros(PLAN_PRO);
        s.current_period_end_ms = now - 1000;
        store.save_subscription(&s, "", "", "").unwrap();

        let mut s = store.get_subscription(&cancel.id).unwrap();
        s.status = SUB_ACTIVE.into();
        s.price_micros_per_month = default_price_micros(PLAN_PRO);
        s.current_period_end_ms = now - 1000;
        s.cancel_at_period_end = true;
        store.save_subscription(&s, "", "", "").unwrap();

        let first = store.settle_due_subscriptions(now).unwrap();
        assert_eq!(first.settled, 3);
        assert_eq!(store.get_subscription(&trial.id).unwrap().status, SUB_PAST_DUE);
        assert_eq!(store.get_subscription(&active.id).unwrap().status, SUB_PAST_DUE);
        assert_eq!(store.get_subscription(&cancel.id).unwrap().status, SUB_CANCELED);
        assert!(!store.get_subscription(&cancel.id).unwrap().cancel_at_period_end);
        assert_eq!(store.effective_plan(&active.id).unwrap(), PLAN_FREE);
        assert_eq!(store.effective_plan(&future.id).unwrap(), PLAN_PRO);

        // 幂等：重复结算不再写事件
        let second = store.settle_due_subscriptions(now + 1).unwrap();
        assert_eq!(second.settled, 0);
        assert!(second.events.is_empty());
        assert_eq!(store.billing_events(None, 100).unwrap().len(), 3);

        // 期末取消且已 past_due 的订阅在到期后仍可结清为 canceled
        let mut s = store.get_subscription(&active.id).unwrap();
        s.cancel_at_period_end = true;
        store.save_subscription(&s, "", "", "").unwrap();
        let third = store.settle_due_subscriptions(now + 2).unwrap();
        assert_eq!(third.settled, 1);
        assert_eq!(store.get_subscription(&active.id).unwrap().status, SUB_CANCELED);
        assert_eq!(store.settle_due_subscriptions(now + 3).unwrap().settled, 0);
        let metrics = store.metrics_snapshot().unwrap();
        assert_eq!(metrics.cancellations, 2);
        assert_eq!(metrics.paid_tenants, 1);
    }
}
