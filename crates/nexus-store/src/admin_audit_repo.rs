//! 管理操作审计账本（M4-B）。
//!
//! 与任务级 `audit_log` 分离：记录管理面所有写操作（租户/用户/令牌/订阅/结算），
//! 包含操作者身份、作用租户、动作与脱敏详情（绝不记录明文令牌），
//! 供 owner 全平台追溯与 admin 本租户自查。

use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

use crate::error::Result;
use crate::{AuthPrincipal, Store, now_ms};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AdminAuditEntry {
    pub seq: i64,
    pub ts_ms: i64,
    pub actor_user_id: String,
    pub actor_username: String,
    pub actor_role: String,
    pub tenant_id: String,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    pub detail: Value,
}

impl Store {
    /// 写入一条管理审计记录，返回自增序号。
    pub fn record_admin_audit(
        &self,
        principal: &AuthPrincipal,
        tenant_id: &str,
        action: &str,
        target_type: &str,
        target_id: &str,
        detail: &Value,
    ) -> Result<i64> {
        let ts_ms = now_ms();
        let detail_json = serde_json::to_string(detail).unwrap_or_else(|_| "{}".into());
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO admin_audit(ts_ms, actor_user_id, actor_username, actor_role,
                                         tenant_id, action, target_type, target_id, detail_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    ts_ms,
                    principal.user_id,
                    principal.username,
                    principal.role,
                    tenant_id,
                    action,
                    target_type,
                    target_id,
                    detail_json,
                ],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    /// 按租户/动作/游标查询管理审计，按 seq 倒序（最新在前）。
    /// `tenant_id=None` 表示全平台（调用方须确保为 owner）。
    pub fn query_admin_audit(
        &self,
        tenant_id: Option<&str>,
        action: Option<&str>,
        before_seq: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AdminAuditEntry>> {
        self.query_admin_audit_impl(tenant_id, action, before_seq, limit.clamp(1, 500))
    }

    /// 合规导出：单次最多 50_000 条，按 seq 倒序（调用方须确保 owner 或本租户范围）。
    pub fn export_admin_audit(
        &self,
        tenant_id: Option<&str>,
        action: Option<&str>,
        before_seq: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AdminAuditEntry>> {
        self.query_admin_audit_impl(tenant_id, action, before_seq, limit.clamp(1, 50_000))
    }

    fn query_admin_audit_impl(
        &self,
        tenant_id: Option<&str>,
        action: Option<&str>,
        before_seq: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AdminAuditEntry>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, ts_ms, actor_user_id, actor_username, actor_role, tenant_id,
                        action, target_type, target_id, detail_json
                 FROM admin_audit
                 WHERE (?1 IS NULL OR tenant_id = ?1)
                   AND (?2 IS NULL OR action = ?2)
                   AND (?3 IS NULL OR seq < ?3)
                 ORDER BY seq DESC
                 LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![tenant_id, action, before_seq, limit], |r| {
                let detail_json: String = r.get(9)?;
                Ok(AdminAuditEntry {
                    seq: r.get(0)?,
                    ts_ms: r.get(1)?,
                    actor_user_id: r.get(2)?,
                    actor_username: r.get(3)?,
                    actor_role: r.get(4)?,
                    tenant_id: r.get(5)?,
                    action: r.get(6)?,
                    target_type: r.get(7)?,
                    target_id: r.get(8)?,
                    detail: serde_json::from_str(&detail_json).unwrap_or(Value::Null),
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 管理审计条数（供诊断/测试）。
    pub fn admin_audit_count(&self, tenant_id: Option<&str>) -> Result<i64> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM admin_audit WHERE (?1 IS NULL OR tenant_id = ?1)",
                params![tenant_id],
                |r| r.get(0),
            )
            .optional()
            .map(|v| v.unwrap_or(0))
            .map_err(Into::into)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ROLE_OWNER;

    #[test]
    fn admin_audit_scope_action_and_cursor() {
        let store = Store::open_in_memory().unwrap();
        let t1 = store.create_tenant("A", "free").unwrap();
        let t2 = store.create_tenant("B", "free").unwrap();
        let u1 = store.create_user(&t1.id, "owner-a", ROLE_OWNER).unwrap();
        let p = store
            .authenticate_token(&store.issue_token(&u1.id, "audit").unwrap().1)
            .unwrap()
            .unwrap();

        let s1 = store
            .record_admin_audit(&p, &t1.id, "tenant.create", "tenant", &t2.id, &serde_json::json!({"name":"B"}))
            .unwrap();
        let s2 = store
            .record_admin_audit(&p, &t2.id, "token.revoke", "token", "tok_1", &serde_json::json!({}))
            .unwrap();
        assert_eq!(store.admin_audit_count(None).unwrap(), 2);
        assert_eq!(store.admin_audit_count(Some(&t1.id)).unwrap(), 1);
        assert_eq!(store.admin_audit_count(Some(&t2.id)).unwrap(), 1);

        let all = store.query_admin_audit(None, None, None, 10).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].seq, s2);
        assert_eq!(all[0].actor_username, "owner-a");
        assert_eq!(all[1].seq, s1);
        assert_eq!(all[1].detail["name"], "B");

        let filtered = store.query_admin_audit(Some(&t2.id), Some("token.revoke"), None, 10).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].target_id, "tok_1");
        let paged = store.query_admin_audit(None, None, Some(s2), 10).unwrap();
        assert_eq!(paged.len(), 1);
        assert_eq!(paged[0].seq, s1);
    }
}
