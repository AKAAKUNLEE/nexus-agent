//! 待决审批账本（T8 / 迁移 v2）。
//!
//! 设计要点：
//! - `code` 为宿主对接句柄（MCP 面 `approval/respond` 的入参），由调用方生成且须唯一；
//! - `resolve_*` 只接受当前为 `pending` 的记录，重复决定不会覆盖既有结论；
//! - 与 `audit_log` 的分工：本表回答「现在还有哪些在等我决定」，
//!   `audit_log` 回答「历史上发生过什么」（只追加、不可篡改）。

use rusqlite::params;
use serde_json::Value;

use crate::error::Result;
use crate::{Store, now_ms};

/// 审批状态：待决。
pub const APPROVAL_PENDING: &str = "pending";
/// 审批状态：已批准。
pub const APPROVAL_APPROVED: &str = "approved";
/// 审批状态：已拒绝（含进程重启后的 fail-safe 结清）。
pub const APPROVAL_REJECTED: &str = "rejected";

/// 新建待决审批的入参。
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalInput<'a> {
    /// 全局唯一句柄（`approval/respond` 用它定位）。
    pub code: &'a str,
    pub task_code: &'a str,
    pub subtask_id: Option<&'a str>,
    /// `plan` / `tool_call` / `budget`（对齐 `ApprovalKind::as_str`）。
    pub kind: &'a str,
    /// `low` / `medium` / `high`（对齐 `RiskLevel`）。
    pub risk: &'a str,
    pub tool: Option<&'a str>,
    pub detail: &'a Value,
}

/// 一条审批记录。
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRow {
    pub id: i64,
    pub code: String,
    pub task_code: String,
    pub subtask_id: Option<String>,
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

const COLUMNS: &str = "id, code, task_code, subtask_id, kind, risk, tool, detail_json, status, actor, reason, requested_ms, decided_ms";

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRow> {
    let detail_json: String = row.get(7)?;
    Ok(ApprovalRow {
        id: row.get(0)?,
        code: row.get(1)?,
        task_code: row.get(2)?,
        subtask_id: row.get(3)?,
        kind: row.get(4)?,
        risk: row.get(5)?,
        tool: row.get(6)?,
        detail: serde_json::from_str(&detail_json).unwrap_or(Value::Null),
        status: row.get(8)?,
        actor: row.get(9)?,
        reason: row.get(10)?,
        requested_ms: row.get(11)?,
        decided_ms: row.get(12)?,
    })
}

impl Store {
    /// 落库一条待决审批。`code` 重复会触发 UNIQUE 冲突（调用方须保证唯一）。
    pub fn insert_pending_approval(&self, input: &ApprovalInput<'_>) -> Result<()> {
        let detail_json = serde_json::to_string(input.detail)?;
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO approvals(code, task_code, subtask_id, kind, risk, tool,
                                       detail_json, status, requested_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    input.code,
                    input.task_code,
                    input.subtask_id,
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

    /// 结清一条待决审批。仅当当前仍为 `pending` 时生效；返回是否真的更新了行。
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

    /// 全部待决审批（按请求时间升序，最久等待的在前）。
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

    /// fail-safe 结清：把所有遗留 `pending` 判为拒绝，返回处理条数。
    ///
    /// 用于内核重启后清理上一进程留下的待决项——那些请求的接收方已随进程消失，
    /// 继续挂着会让 UI 出现「能看见但答不了」的审批。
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
