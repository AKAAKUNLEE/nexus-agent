//! 任务工作台会话表（阶段二：WorkBuddy 式多形态外壳）。
//!
//! 每个会话代表一次终端自主循环运行，不含任何 DAG/子任务/依赖字段。
//! 状态由后台工作线程回写，取消通过 `cancel_requested` 与内存原子标志双重落盘。

use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::error::Result;
use crate::{Store, now_ms};

pub const SESSION_RUNNING: &str = "running";
pub const SESSION_DONE: &str = "done";
pub const SESSION_FAILED: &str = "failed";
pub const SESSION_CANCELLED: &str = "cancelled";

/// 工作台任务（会话）行。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionRow {
    pub id: String,
    pub goal: String,
    pub status: String,
    pub source: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub cancel_requested: bool,
    pub summary: Option<String>,
}

impl Store {
    /// 创建或重启一个会话；重复 id 覆盖目标与来源并重置取消标志。
    pub fn upsert_session(
        &self,
        id: &str,
        goal: &str,
        source: &str,
        summary: Option<&str>,
    ) -> Result<()> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO sessions(id, goal, status, source, created_ms, updated_ms, cancel_requested, summary)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 0, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   goal = excluded.goal,
                   status = excluded.status,
                   source = excluded.source,
                   updated_ms = excluded.updated_ms,
                   cancel_requested = 0,
                   summary = excluded.summary",
                params![id, goal, SESSION_RUNNING, source, now, summary],
            )?;
            Ok(())
        })
    }

    /// 回写终态与摘要。
    pub fn finish_session(&self, id: &str, status: &str, summary: &str) -> Result<()> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "UPDATE sessions SET status = ?2, summary = ?3, updated_ms = ?4 WHERE id = ?1",
                params![id, status, summary, now],
            )?;
            Ok(())
        })
    }

    /// 请求取消一个会话；返回是否确实存在该会话。
    pub fn request_cancel(&self, id: &str) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            let changed = c.execute(
                "UPDATE sessions SET cancel_requested = 1, updated_ms = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn session_cancel_requested(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| {
            Ok(c.query_row(
                "SELECT cancel_requested FROM sessions WHERE id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
                != 0)
        })
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRow>> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT id, goal, status, source, created_ms, updated_ms, cancel_requested, summary
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    /// 按创建时间倒序列出会话；`limit <= 0` 时使用 200。
    pub fn list_sessions(&self, limit: i64) -> Result<Vec<SessionRow>> {
        let limit = if limit <= 0 { 200 } else { limit.min(1000) };
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, goal, status, source, created_ms, updated_ms, cancel_requested, summary
                 FROM sessions ORDER BY created_ms DESC, id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], row_to_session)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 重启恢复：把遗留的 running 会话按 fail-safe 结清为 failed。
    pub fn fail_interrupted_sessions(&self, reason: &str) -> Result<usize> {
        let now = now_ms();
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE sessions SET status = ?1, summary = ?2, updated_ms = ?3 WHERE status = ?4",
                params![SESSION_FAILED, reason, now, SESSION_RUNNING],
            )?)
        })
    }
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: row.get(0)?,
        goal: row.get(1)?,
        status: row.get(2)?,
        source: row.get(3)?,
        created_ms: row.get(4)?,
        updated_ms: row.get(5)?,
        cancel_requested: row.get::<_, i64>(6)? != 0,
        summary: row.get(7)?,
    })
}
