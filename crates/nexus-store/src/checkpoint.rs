//! 检查点与断点恢复语义。
//!
//! 「done 不重跑」的存储层落点：[`Store::resumable_subtasks`] 只返回
//! status 非 done/cancelled 的子任务，T3 调度器据此决定续跑范围。

use rusqlite::params;
use serde_json::Value;

use crate::error::Result;
use crate::task_repo::SubTaskRow;
use crate::{Store, now_ms};

impl Store {
    /// 写入（或覆盖）某子任务某序号的检查点快照。
    pub fn write_checkpoint(
        &self,
        task_code: &str,
        subtask_id: &str,
        seq: i64,
        snapshot: &Value,
    ) -> Result<()> {
        let snapshot_json = serde_json::to_string(snapshot)?;
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO checkpoints(task_code, subtask_id, seq, snapshot_json, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(task_code, subtask_id, seq) DO UPDATE SET
                   snapshot_json = excluded.snapshot_json, created_ms = excluded.created_ms",
                params![task_code, subtask_id, seq, snapshot_json, now],
            )?;
            Ok(())
        })
    }

    /// 最新检查点（seq 最大者）：`(seq, snapshot)`。
    pub fn latest_checkpoint(
        &self,
        task_code: &str,
        subtask_id: &str,
    ) -> Result<Option<(i64, Value)>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, snapshot_json FROM checkpoints
                 WHERE task_code = ?1 AND subtask_id = ?2 ORDER BY seq DESC LIMIT 1",
            )?;
            let mut rows = stmt.query_map(params![task_code, subtask_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            match rows.next() {
                Some(row) => {
                    let (seq, snapshot_json) = row?;
                    Ok(Some((seq, serde_json::from_str(&snapshot_json)?)))
                }
                None => Ok(None),
            }
        })
    }

    /// 全部检查点，seq 升序。
    pub fn list_checkpoints(&self, task_code: &str, subtask_id: &str) -> Result<Vec<(i64, Value)>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, snapshot_json FROM checkpoints
                 WHERE task_code = ?1 AND subtask_id = ?2 ORDER BY seq ASC",
            )?;
            let rows = stmt.query_map(params![task_code, subtask_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (seq, snapshot_json) = row?;
                out.push((seq, serde_json::from_str(&snapshot_json)?));
            }
            Ok(out)
        })
    }

    /// 可续跑子任务：status 非 done/cancelled（done 不重跑语义）。
    pub fn resumable_subtasks(&self, task_code: &str) -> Result<Vec<SubTaskRow>> {
        Ok(self
            .list_subtasks(task_code)?
            .into_iter()
            .filter(|row| row.status != "done" && row.status != "cancelled")
            .collect())
    }
}
