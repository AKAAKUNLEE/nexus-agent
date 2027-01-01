//! 待决审批账本：`code` 为宿主对接句柄且须唯一；`resolve_*` 只接受 pending 记录。
//! 与只追加 `audit_log` 分工：本表回答「现在还有哪些在等我决定」。

use rusqlite::params;
use serde_json::Value;

use crate::error::Result;
use crate::{Store, now_ms};

pub const APPROVAL_PENDING: &str = "pending";
pub const APPROVAL_APPROVED: &str = "approved";
pub const APPROVAL_REJECTED: &str = "rejected";

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalInput<'a> {
    pub code: &'a str,
    pub session_id: &'a str,
    /// `tool_call` / `budget`（对齐 `ApprovalKind::as_str`）。
    pub kind: &'a str,
    /// `low` / `medium` / `high`（对齐 `RiskLevel`）。
    pub risk: &'a str,
    pub tool: Option<&'a str>,
    pub detail: &'a Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRow {
    pub id: i64,
    pub code: String,
    pub session_id: String,
    pub kind: String,
    pub risk: String,
    pub tool: Option<String>,
    pub detail: Value,
    pub status: String,
    pub actor: Option<String>,
    pub reason: Option<String>,
    pub requested_ms: i64,
    pub decided_ms: Option<i64>,
}

const COLUMNS: &str = "id, code, session_id, kind, risk, tool, detail_json, status, actor, reason, requested_ms, decided_ms";

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRow> {
    let detail_json: String = row.get(6)?;
    Ok(ApprovalRow {
        id: row.get(0)?,
        code: row.get(1)?,
        session_id: row.get(2)?,
        kind: row.get(3)?,
        risk: row.get(4)?,
        tool: row.get(5)?,
        detail: serde_json::from_str(&detail_json).unwrap_or(Value::Null),
        status: row.get(7)?,
        actor: row.get(8)?,
        reason: row.get(9)?,
        requested_ms: row.get(10)?,
        decided_ms: row.get(11)?,
    })
}

impl Store {
    pub fn insert_pending_approval(&self, input: &ApprovalInput<'_>) -> Result<()> {
        let detail_json = serde_json::to_string(input.detail)?;
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO approvals(code, session_id, kind, risk, tool,
                                       detail_json, status, requested_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    input.code,
                    input.session_id,
                    input.kind,
                    input.risk,
                    input.tool,
                    detail_json,
                    APPROVAL_PENDING,
                    now,
                ],
            )?;
            Ok(())
        })
    }

    /// 结清一条待决审批。仅当仍处于 `pending` 时生效；返回是否更新了行。
    pub fn resolve_approval(
        &self,
        code: &str,
        status: &str,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            let changed = c.execute(
                "UPDATE approvals
                    SET status = ?2, actor = ?3, reason = ?4, decided_ms = ?5
                  WHERE code = ?1 AND status = ?6",
                params![code, status, actor, reason, now, APPROVAL_PENDING],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn get_approval(&self, code: &str) -> Result<Option<ApprovalRow>> {
        self.with_conn(|c| {
            let sql = format!("SELECT {COLUMNS} FROM approvals WHERE code = ?1");
            let mut stmt = c.prepare(&sql)?;
            let mut rows = stmt.query_map(params![code], map_row)?;
            match rows.next() {
                Some(row) => Ok(Some(row?)),
                None => Ok(None),
            }
        })
    }

    pub fn list_pending_approvals(&self) -> Result<Vec<ApprovalRow>> {
        self.with_conn(|c| {
            let sql = format!(
                "SELECT {COLUMNS} FROM approvals
                  WHERE status = ?1
                  ORDER BY requested_ms ASC, id ASC"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params![APPROVAL_PENDING], map_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// fail-safe 结清：重启后把所有遗留 pending 判为拒绝。
    pub fn reject_pending_approvals(&self, actor: &str, reason: &str) -> Result<usize> {
        let now = now_ms();
        self.with_conn(|c| {
            let changed = c.execute(
                "UPDATE approvals
                    SET status = ?1, actor = ?2, reason = ?3, decided_ms = ?4
                  WHERE status = ?5",
                params![APPROVAL_REJECTED, actor, reason, now, APPROVAL_PENDING],
            )?;
            Ok(changed)
        })
    }
}
