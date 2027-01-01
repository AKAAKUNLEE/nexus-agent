//! 基于 `PRAGMA user_version` 的迁移执行器（阶段一：最小内核 schema v1）。
//!
//! 只有四张表：键值状态、只追加审计账本、待决审批、终端会话记录。
//! 所有建表 `IF NOT EXISTS` 保证幂等；`user_version` 在事务提交后回写。

use rusqlite::Connection;

use crate::error::{Result, StoreError};

pub struct Migration {
    pub version: i64,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    sql: SCHEMA_V1,
}];

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS kv (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS audit_log (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms        INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    session_id   TEXT,
    actor        TEXT,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_audit_session ON audit_log(session_id, seq);
CREATE INDEX IF NOT EXISTS idx_audit_kind ON audit_log(kind, seq);
CREATE TABLE IF NOT EXISTS approvals (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    code         TEXT NOT NULL UNIQUE,
    session_id   TEXT NOT NULL,
    kind         TEXT NOT NULL,
    risk         TEXT NOT NULL,
    tool         TEXT,
    detail_json  TEXT NOT NULL DEFAULT '{}',
    status       TEXT NOT NULL DEFAULT 'pending',
    actor        TEXT,
    reason       TEXT,
    requested_ms INTEGER NOT NULL,
    decided_ms   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_approvals_status ON approvals(status);
CREATE TABLE IF NOT EXISTS transcripts (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id      TEXT NOT NULL,
    role            TEXT NOT NULL,
    content         TEXT NOT NULL,
    tool_calls_json TEXT NOT NULL DEFAULT '[]',
    tool_call_id    TEXT,
    ts_ms           INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_transcripts_session ON transcripts(session_id, seq);
"#;

/// 读取当前 schema 版本。
pub fn current_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// 应用所有高于当前版本的迁移，返回最终版本。
pub fn run(conn: &mut Connection) -> Result<i64> {
    let mut version = current_version(conn)?;
    let pending: Vec<&Migration> = MIGRATIONS.iter().filter(|m| m.version > version).collect();
    for migration in pending {
        {
            let tx = conn.transaction()?;
            tx.execute_batch(migration.sql)
                .map_err(|e| StoreError::Migration(migration.version, e.to_string()))?;
            tx.commit()?;
        }
        conn.execute_batch(&format!("PRAGMA user_version = {};", migration.version))
            .map_err(|e| StoreError::Migration(migration.version, e.to_string()))?;
        version = migration.version;
    }
    Ok(version)
}
