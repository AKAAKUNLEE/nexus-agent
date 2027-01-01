//! 只追加审计账本。不提供 update/delete API；`seq` 自增主键保证全局顺序。

use rusqlite::params;
use serde::Serialize;
use serde_json::Value;

use crate::error::Result;
use crate::{Store, now_ms};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditEntry {
    pub seq: i64,
    pub ts_ms: i64,
    pub kind: String,
    pub session_id: Option<String>,
    pub actor: Option<String>,
    pub payload: Value,
}

impl Store {
    /// 追加一条审计记录，返回自增 seq。
    pub fn append_audit(
        &self,
        kind: &str,
        session_id: Option<&str>,
        actor: Option<&str>,
        payload: &Value,
    ) -> Result<i64> {
        let payload_json = serde_json::to_string(payload)?;
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO audit_log(ts_ms, kind, session_id, actor, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![now, kind, session_id, actor, payload_json],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    /// 按条件查询审计记录（seq 升序）。`session_id`/`kind` 传 `None` 表示不过滤。
    pub fn query_audit(
        &self,
        session_id: Option<&str>,
        kind: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>> {
        self.query_audit_since(session_id, kind, None, limit)
    }

    /// 增量查询：只返回 `seq > after_seq` 的记录（seq 升序）。
    pub fn query_audit_since(
        &self,
        session_id: Option<&str>,
        kind: Option<&str>,
        after_seq: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, ts_ms, kind, session_id, actor, payload_json
                 FROM audit_log
                 WHERE (?1 IS NULL OR session_id = ?1)
                   AND (?2 IS NULL OR kind = ?2)
                   AND (?3 IS NULL OR seq > ?3)
                 ORDER BY seq ASC LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![session_id, kind, after_seq, limit], |row| {
                let payload_json: String = row.get(5)?;
                Ok(AuditEntry {
                    seq: row.get(0)?,
                    ts_ms: row.get(1)?,
                    kind: row.get(2)?,
                    session_id: row.get(3)?,
                    actor: row.get(4)?,
                    payload: serde_json::from_str(&payload_json).unwrap_or(Value::Null),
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
