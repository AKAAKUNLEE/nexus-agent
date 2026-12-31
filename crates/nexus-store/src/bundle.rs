//! TASK-BUNDLE/v1 导出与导入（M2）：任务跨形态可移植快照。
//!
//! 导出从三个表拼装：`tasks` + `subtasks` + `audit_log`；
//! 导入在同一事务内回放任务卡、状态、子任务结果与审计流，保持事件相对顺序。
//! 若目标库已有审计记录，按目标库 `MAX(seq)` 平移 seq 以避免主键冲突
//! （语义指纹忽略绝对 seq，因此同源比对仍然有效）。

use nexus_protocol::{BUNDLE_VERSION, BundleAuditEntry, BundleSubTask, PROTOCOL_VERSION, TaskBundle, validate_bundle};
use rusqlite::params;

use crate::error::Result;
use crate::{AuditEntry, Store};

impl Store {
    /// 读取任务当前状态。
    pub fn get_task_status(&self, code: &str) -> Result<String> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("SELECT status FROM tasks WHERE code = ?1")?;
            let mut rows = stmt.query(params![code])?;
            match rows.next()? {
                Some(row) => Ok(row.get(0)?),
                None => Err(crate::StoreError::NotFound(format!("task {code}"))),
            }
        })
    }

    /// 导出单个任务的完整包（任务卡、状态、子任务明细、审计流）。
    pub fn export_bundle(&self, task_code: &str) -> Result<TaskBundle> {
        let task = self.get_task(task_code)?;
        let task_status = self.get_task_status(task_code)?;
        let subtasks = self
            .list_subtasks(task_code)?
            .into_iter()
            .map(|s| BundleSubTask {
                subtask_id: s.subtask_id,
                role: s.role,
                status: s.status,
                attempt: s.attempt,
                input: s.input,
                depends_on: s.depends_on,
                result: s.result,
            })
            .collect();
        let audit = self
            .query_audit(Some(task_code), None, i64::MAX)?
            .into_iter()
            .map(|e| BundleAuditEntry {
                seq: e.seq,
                ts_ms: e.ts_ms,
                kind: e.kind,
                task_code: e.task_code,
                subtask_id: e.subtask_id,
                actor: e.actor,
                payload: e.payload,
            })
            .collect();
        Ok(TaskBundle {
            bundle_version: BUNDLE_VERSION.into(),
            protocol_version: PROTOCOL_VERSION.into(),
            task,
            task_status,
            subtasks,
            audit,
        })
    }

    /// 导入任务包（校验 → 任务卡 → 状态 → 子任务 → 审计流）。
    pub fn import_bundle(&self, bundle: &TaskBundle) -> Result<()> {
        validate_bundle(bundle)?;
        let code = bundle.task.code.clone();
        let status = bundle.task_status.clone();
        self.insert_task(&bundle.task)?;
        self.set_task_status(&code, &status)?;
        for sub in &bundle.subtasks {
            self.set_subtask_status(
                &code,
                &sub.subtask_id,
                &sub.status,
                sub.attempt,
                sub.result.as_ref(),
            )?;
        }
        // 平移 seq：目标库为空且首条 seq=1 时与原 seq 完全一致
        let first = bundle.audit.first().map(|e| e.seq).unwrap_or(1);
        let base = self.with_conn(|c| {
            let max_seq: i64 =
                c.query_row("SELECT COALESCE(MAX(seq), 0) FROM audit_log", [], |row| row.get(0))?;
            Ok(max_seq.saturating_sub(first))
        })?;
        if !bundle.audit.is_empty() {
            self.with_conn(|c| {
                let tx = c.transaction()?;
                for entry in &bundle.audit {
                    tx.execute(
                        "INSERT INTO audit_log(seq, ts_ms, kind, task_code, subtask_id, actor, payload_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(seq) DO UPDATE SET ts_ms = excluded.ts_ms,
                           kind = excluded.kind, task_code = excluded.task_code,
                           subtask_id = excluded.subtask_id, actor = excluded.actor,
                           payload_json = excluded.payload_json",
                        params![
                            entry.seq.saturating_add(base),
                            entry.ts_ms,
                            entry.kind,
                            entry.task_code,
                            entry.subtask_id,
                            entry.actor,
                            serde_json::to_string(&entry.payload)?,
                        ],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// 导入后按任务 code 取回审计流（供回放校验）。
    pub fn bundle_audit_entries(&self, task_code: &str) -> Result<Vec<AuditEntry>> {
        self.query_audit(Some(task_code), None, i64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_protocol::{PROTOCOL_VERSION, Role, SubTask, TaskCard, bundle_fingerprint};

    fn card(code: &str) -> TaskCard {
        TaskCard {
            protocol_version: PROTOCOL_VERSION.into(),
            code: code.into(),
            goal: "bundle roundtrip".into(),
            dag: vec![SubTask {
                id: "s1".into(),
                role: Role::Executor,
                depends_on: vec![],
                input: "go".into(),
                budget: Default::default(),
            }],
            constraints: Default::default(),
            approval_policy: Default::default(),
            context_refs: vec![],
        }
    }

    #[test]
    fn export_import_roundtrip_preserves_fingerprint() {
        let src = Store::open_in_memory().unwrap();
        src.insert_task(&card("B-1")).unwrap();
        src.set_task_status("B-1", "done").unwrap();
        src.set_subtask_status("B-1", "s1", "done", 1, Some(&serde_json::json!({"summary":"ok"})))
            .unwrap();
        src.append_audit("task_created", Some("B-1"), None, Some("cli"), &serde_json::json!({}))
            .unwrap();
        src.append_audit(
            "subtask_done",
            Some("B-1"),
            Some("s1"),
            Some("runtime"),
            &serde_json::json!({"summary":"ok"}),
        )
        .unwrap();

        let bundle = src.export_bundle("B-1").unwrap();
        let expected = bundle_fingerprint(&bundle);

        // 导入到全新库：指纹一致
        let dst = Store::open_in_memory().unwrap();
        dst.import_bundle(&bundle).unwrap();
        let re = dst.export_bundle("B-1").unwrap();
        assert_eq!(bundle_fingerprint(&re), expected);
        assert_eq!(re.task_status, "done");
        assert_eq!(re.subtasks[0].status, "done");
        assert_eq!(re.audit.len(), 2);

        // 目标库已有其它任务的审计流：seq 平移后指纹仍一致
        let occupied = Store::open_in_memory().unwrap();
        occupied.insert_task(&card("OTHER")).unwrap();
        for _ in 0..5 {
            occupied.append_audit("noise", Some("OTHER"), None, None, &serde_json::json!({}))
                .unwrap();
        }
        occupied.import_bundle(&bundle).unwrap();
        let re2 = occupied.export_bundle("B-1").unwrap();
        assert_eq!(bundle_fingerprint(&re2), expected);
        assert_eq!(occupied.bundle_audit_entries("B-1").unwrap().len(), 2);
    }
}
