//! 数据保留与清理（M5-C）。
//!
//! 默认只回收可再生的运行态数据（检查点、已决审批）；
//! 审计与计费账本属于合规/财务记录，须显式 `--include-audit` / `--include-billing` 才清理。
//! 租户、用户、令牌、订阅与任务账本永不清理。

use std::collections::BTreeMap;

use serde::Serialize;

use crate::error::Result;
use crate::{DAY_MS, Store, now_ms};

#[derive(Debug, Clone, Copy, Default)]
pub struct GcOptions {
    pub older_than_days: i64,
    pub dry_run: bool,
    pub include_audit: bool,
    pub include_billing: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct GcReport {
    pub cutoff_ms: i64,
    pub dry_run: bool,
    pub deleted: BTreeMap<String, i64>,
    pub total_deleted: i64,
}

impl Store {
    /// 按时间戳清理过期记录，返回各表删除计数；`dry_run=true` 只统计不修改。
    pub fn gc_expired(&self, options: GcOptions) -> Result<GcReport> {
        let days = options.older_than_days.max(1);
        let cutoff_ms = now_ms().saturating_sub(days.saturating_mul(DAY_MS));
        let mut jobs: Vec<(&str, String)> = vec![
            ("checkpoints", "DELETE FROM checkpoints WHERE created_ms < ?1".into()),
            (
                "approvals",
                "DELETE FROM approvals WHERE status != 'pending' AND decided_ms IS NOT NULL AND decided_ms < ?1"
                    .into(),
            ),
        ];
        if options.include_audit {
            jobs.push(("audit_log", "DELETE FROM audit_log WHERE ts_ms < ?1".into()));
            jobs.push(("admin_audit", "DELETE FROM admin_audit WHERE ts_ms < ?1".into()));
        }
        if options.include_billing {
            jobs.push((
                "tenant_usage_daily",
                "DELETE FROM tenant_usage_daily WHERE recorded_ms < ?1".into(),
            ));
            jobs.push(("billing_events", "DELETE FROM billing_events WHERE ts_ms < ?1".into()));
        }
        let mut report = GcReport {
            cutoff_ms,
            dry_run: options.dry_run,
            deleted: BTreeMap::new(),
            total_deleted: 0,
        };
        self.with_conn(|c| {
            for (table, sql) in jobs {
                let count = if options.dry_run {
                    let select = sql.replacen("DELETE FROM", "SELECT COUNT(*) FROM", 1);
                    c.query_row(&select, [cutoff_ms], |r| r.get(0))?
                } else {
                    c.execute(&sql, [cutoff_ms])? as i64
                };
                report.deleted.insert(table.to_owned(), count);
                report.total_deleted += count;
            }
            Ok(())
        })?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ROLE_OWNER;

    #[test]
    fn gc_respects_dry_run_and_opt_in_tables() {
        let store = Store::open_in_memory().unwrap();
        let tenant = store.create_tenant("GcCo", "pro").unwrap();
        let user = store.create_user(&tenant.id, "gc-owner", ROLE_OWNER).unwrap();
        let principal = store
            .authenticate_token(&store.issue_token(&user.id, "gc").unwrap().1)
            .unwrap()
            .unwrap();
        let old = now_ms() - 40 * DAY_MS;
        let recent = now_ms() - DAY_MS;

        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO checkpoints(task_code, subtask_id, seq, snapshot_json, created_ms) VALUES ('T1','s1',1,'{}',?1)",
                    [old],
                )?;
                c.execute(
                    "INSERT INTO audit_log(ts_ms, kind, task_code, payload_json) VALUES (?1,'old','T1','{}')",
                    [old],
                )?;
                c.execute(
                    "INSERT INTO audit_log(ts_ms, kind, task_code, payload_json) VALUES (?1,'recent','T1','{}')",
                    [recent],
                )?;
                c.execute(
                    "INSERT INTO admin_audit(ts_ms, actor_user_id, actor_username, actor_role, tenant_id, action, target_type, detail_json) VALUES (?1,'u','o','owner','tn','token.revoke','token','{}')",
                    [old],
                )?;
                c.execute(
                    "INSERT INTO tenant_usage_daily(tenant_id, day, task_code, tokens_in, tokens_out, cost_micros, recorded_ms) VALUES (?1,'2025-01-01','T1',1,1,0,?2)",
                    rusqlite::params![tenant.id, old],
                )?;
                c.execute(
                    "INSERT INTO billing_events(tenant_id, kind, ts_ms) VALUES (?1,'past_due',?2)",
                    rusqlite::params![tenant.id, old],
                )?;
                Ok(())
            })
            .unwrap();
        // 让审计写入可编译（principal 用于确认 role 边界）
        assert!(principal.is_admin());

        let dry = store.gc_expired(GcOptions { older_than_days: 30, dry_run: true, ..Default::default() }).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.deleted["checkpoints"], 1);
        assert_eq!(store.admin_audit_count(None).unwrap(), 1);

        let safe = store.gc_expired(GcOptions { older_than_days: 30, ..Default::default() }).unwrap();
        assert_eq!(safe.deleted["checkpoints"], 1);
        assert_eq!(store.admin_audit_count(None).unwrap(), 1);
        assert_eq!(store.usage_entries(&tenant.id, "2025-01", 10).unwrap().len(), 1);

        let full = store.gc_expired(GcOptions {
            older_than_days: 30,
            include_audit: true,
            include_billing: true,
            ..Default::default()
        }).unwrap();
        assert_eq!(full.deleted["audit_log"], 1);
        assert_eq!(full.deleted["admin_audit"], 1);
        assert_eq!(full.deleted["tenant_usage_daily"], 1);
        assert_eq!(full.deleted["billing_events"], 1);
        assert_eq!(store.admin_audit_count(None).unwrap(), 0);
        assert_eq!(store.usage_entries(&tenant.id, "2025-01", 10).unwrap().len(), 0);
        assert_eq!(store.list_tenants().unwrap().len(), 1);
        assert_eq!(store.list_users(None).unwrap().len(), 1);
    }
}
