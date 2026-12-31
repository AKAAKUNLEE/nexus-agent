//! 基于 `PRAGMA user_version` 的迁移执行器。
//!
//! 规则：静态列表按 version 升序应用；schema 全部 `IF NOT EXISTS` 保证幂等，
//! `user_version` 在事务提交后回写——即使回写失败，下次重跑也只会重复幂等建表。

use rusqlite::Connection;

use crate::error::{Result, StoreError};

pub struct Migration {
    pub version: i64,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: SCHEMA_V1,
    },
    Migration {
        version: 2,
        sql: SCHEMA_V2,
    },
];

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id         TEXT PRIMARY KEY,
    title      TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tasks (
    id         TEXT PRIMARY KEY,
    code       TEXT NOT NULL UNIQUE,
    goal       TEXT NOT NULL,
    card_json  TEXT NOT NULL,
    status     TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS subtasks (
    task_code       TEXT NOT NULL,
    subtask_id      TEXT NOT NULL,
    role            TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'pending',
    attempt         INTEGER NOT NULL DEFAULT 0,
    input           TEXT NOT NULL DEFAULT '',
    result_json     TEXT,
    depends_on_json TEXT NOT NULL DEFAULT '[]',
    budget_json     TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (task_code, subtask_id)
);
CREATE TABLE IF NOT EXISTS checkpoints (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    task_code     TEXT NOT NULL,
    subtask_id    TEXT NOT NULL,
    seq           INTEGER NOT NULL,
    snapshot_json TEXT NOT NULL,
    created_ms    INTEGER NOT NULL,
    UNIQUE (task_code, subtask_id, seq)
);
CREATE TABLE IF NOT EXISTS audit_log (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms        INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    task_code    TEXT,
    subtask_id   TEXT,
    actor        TEXT,
    payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS kv (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_subtasks_task ON subtasks(task_code);
CREATE INDEX IF NOT EXISTS idx_checkpoints_task ON checkpoints(task_code, subtask_id);
CREATE INDEX IF NOT EXISTS idx_audit_task ON audit_log(task_code, ts_ms);
"#;

/// v2：待决审批落库（T8）。
///
/// 动机：审批待办此前只存在于运行中进程的内存通道，进程重启即消失，
/// 桌面壳刷新后无法呈现「还有哪些在等我决定」。落库后 UI 可查询、
/// 重启后可按 fail-safe 策略结清，避免「有审批但无人能答」。
///
/// `code` 为宿主对接句柄（`approval/respond` 入参）；`status` 取值见
/// [`crate::approval_repo`] 的 `APPROVAL_*` 常量。
const SCHEMA_V2: &str = r#"
CREATE TABLE IF NOT EXISTS approvals (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    code         TEXT NOT NULL UNIQUE,
    task_code    TEXT NOT NULL,
    subtask_id   TEXT,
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
CREATE INDEX IF NOT EXISTS idx_approvals_task ON approvals(task_code);
"#;

/// 读取当前 schema 版本。
pub fn current_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// 应用所有高于当前版本的迁移，返回最终版本。
pub fn run(conn: &mut Connection) -> Result<i64> {
    let mut version = current_version(conn)?;
    // 先收集待应用迁移，避免 filter 闭包借用 version 与循环内赋值冲突
    let pending: Vec<&Migration> = MIGRATIONS.iter().filter(|m| m.version > version).collect();
    for migration in pending {
        {
            let tx = conn.transaction()?;
            tx.execute_batch(migration.sql)
                .map_err(|e| StoreError::Migration(migration.version, e.to_string()))?;
            tx.commit()?;
        }
        // version 为自有静态常量，无注入面
        conn.execute_batch(&format!("PRAGMA user_version = {};", migration.version))
            .map_err(|e| StoreError::Migration(migration.version, e.to_string()))?;
        version = migration.version;
    }
    Ok(version)
}
