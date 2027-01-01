//! NexusAgent SQLite 仓储层（阶段三：企业级治理 + 工作台 + 最小内核）。
//!
//! 表：`kv`、`audit_log`（只追加）、`approvals`、`transcripts`、`sessions`、
//! `tenants`、`api_tokens`、`quotas`、`usage_daily`、`backups`。
//! `Store` 内部 `Mutex<Connection>`，Send + Sync。

pub mod approval_repo;
pub mod audit;
pub mod error;
pub mod governance_repo;
pub mod migrate;
pub mod session_repo;

pub use approval_repo::{
    APPROVAL_APPROVED, APPROVAL_PENDING, APPROVAL_REJECTED, ApprovalInput, ApprovalRow,
};
pub use audit::AuditEntry;
pub use error::{Result, StoreError};
pub use governance_repo::{
    AuthPrincipal, BackupRow, QuotaRow, ROLE_ADMIN, ROLE_MEMBER, TENANT_ACTIVE, TENANT_SUSPENDED,
    TenantRow, UsageDailyRow, sha256_hex, today_utc,
};
pub use session_repo::{
    SESSION_CANCELLED, SESSION_DONE, SESSION_FAILED, SESSION_RUNNING, SessionRow,
};

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;

/// 一条终端会话消息记录。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TranscriptEntry {
    pub seq: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub tool_calls: Value,
    pub tool_call_id: Option<String>,
    pub ts_ms: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// 打开（或创建）文件数据库：WAL + synchronous=NORMAL + 自动迁移。
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// 内存库（测试便捷入口）。
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        let mut conn = conn;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        migrate::run(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut conn)
    }

    pub fn journal_mode(&self) -> Result<String> {
        self.with_conn(|c| Ok(c.query_row("PRAGMA journal_mode", [], |row| row.get(0))?))
    }

    pub fn user_version(&self) -> Result<i64> {
        self.with_conn(|c| migrate::current_version(c))
    }

    pub fn put_kv(&self, key: &str, value: &str) -> Result<()> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO kv(key, value, updated_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_ms = excluded.updated_ms",
                params![key, value, now],
            )?;
            Ok(())
        })
    }

    pub fn get_kv(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("SELECT value FROM kv WHERE key = ?1")?;
            let mut rows = stmt.query_map(params![key], |row| row.get::<_, String>(0))?;
            match rows.next() {
                Some(value) => Ok(Some(value?)),
                None => Ok(None),
            }
        })
    }

    /// 追加一条终端会话消息。
    pub fn append_transcript(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        tool_calls: &Value,
        tool_call_id: Option<&str>,
    ) -> Result<i64> {
        let now = now_ms();
        let calls = serde_json::to_string(tool_calls)?;
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO transcripts(session_id, role, content, tool_calls_json, tool_call_id, ts_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![session_id, role, content, calls, tool_call_id, now],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    /// 读取会话记录（seq 升序）；`limit <= 0` 表示不限制。
    pub fn query_transcripts(&self, session_id: &str, limit: i64) -> Result<Vec<TranscriptEntry>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, session_id, role, content, tool_calls_json, tool_call_id, ts_ms
                 FROM transcripts WHERE session_id = ?1 ORDER BY seq ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![session_id, limit], |row| {
                let calls_json: String = row.get(4)?;
                Ok(TranscriptEntry {
                    seq: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    tool_calls: serde_json::from_str(&calls_json).unwrap_or(Value::Null),
                    tool_call_id: row.get(5)?,
                    ts_ms: row.get(6)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 清空一个会话的终端记录（`/clear`）。
    pub fn clear_transcripts(&self, session_id: &str) -> Result<usize> {
        self.with_conn(|c| Ok(c.execute("DELETE FROM transcripts WHERE session_id = ?1", params![session_id])?))
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
