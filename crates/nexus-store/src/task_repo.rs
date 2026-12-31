//! 会话 / 任务 / 子任务 CRUD。任务卡以 `nexus_protocol::TaskCard` 类型直接存取。

use nexus_protocol::{Role, TaskCard};
use rusqlite::params;
use serde_json::Value;

use crate::error::{Result, StoreError};
use crate::{Store, now_ms};

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskSummary {
    pub code: String,
    pub goal: String,
    pub status: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubTaskRow {
    pub task_code: String,
    pub subtask_id: String,
    pub role: String,
    pub status: String,
    pub attempt: i64,
    pub input: String,
    pub depends_on: Vec<String>,
    pub result: Option<Value>,
}

fn role_to_str(role: Role) -> &'static str {
    match role {
        Role::Planner => "planner",
        Role::Researcher => "researcher",
        Role::Executor => "executor",
        Role::Reviewer => "reviewer",
    }
}

impl Store {
    // ---------- sessions ----------

    pub fn insert_session(&self, id: &str, title: &str) -> Result<()> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO sessions(id, title, created_ms, updated_ms) VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT(id) DO UPDATE SET title = excluded.title, updated_ms = excluded.updated_ms",
                params![id, title, now],
            )?;
            Ok(())
        })
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        self.with_conn(|c| {
            let mut stmt =
                c.prepare("SELECT id, title, created_ms, updated_ms FROM sessions WHERE id = ?1")?;
            let mut rows = stmt.query_map(params![id], |row| {
                Ok(Session {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    created_ms: row.get(2)?,
                    updated_ms: row.get(3)?,
                })
            })?;
            match rows.next() {
                Some(session) => Ok(Some(session?)),
                None => Ok(None),
            }
        })
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, title, created_ms, updated_ms FROM sessions ORDER BY created_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(Session {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    created_ms: row.get(2)?,
                    updated_ms: row.get(3)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    // ---------- tasks ----------

    /// 校验并落库任务卡；同时把 DAG 子任务铺进步骤账本（初始 pending）。
    pub fn insert_task(&self, card: &TaskCard) -> Result<()> {
        nexus_protocol::validate(card)?;
        let card_json = serde_json::to_string(card)?;
        let now = now_ms();
        self.with_conn(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO tasks(id, code, goal, card_json, status, created_ms, updated_ms)
                 VALUES (?1, ?1, ?2, ?3, 'pending', ?4, ?4)
                 ON CONFLICT(code) DO UPDATE SET goal = excluded.goal,
                   card_json = excluded.card_json, updated_ms = excluded.updated_ms",
                params![card.code, card.goal, card_json, now],
            )?;
            for st in &card.dag {
                let depends_on_json = serde_json::to_string(&st.depends_on)?;
                let budget_json = serde_json::to_string(&st.budget)?;
                tx.execute(
                    "INSERT INTO subtasks(task_code, subtask_id, role, status, attempt, input, depends_on_json, budget_json)
                     VALUES (?1, ?2, ?3, 'pending', 0, ?4, ?5, ?6)
                     ON CONFLICT(task_code, subtask_id) DO UPDATE SET role = excluded.role,
                       input = excluded.input, depends_on_json = excluded.depends_on_json,
                       budget_json = excluded.budget_json",
                    params![
                        card.code,
                        st.id,
                        role_to_str(st.role),
                        st.input,
                        depends_on_json,
                        budget_json
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn get_task(&self, code: &str) -> Result<TaskCard> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("SELECT card_json FROM tasks WHERE code = ?1")?;
            let mut rows = stmt.query(params![code])?;
            match rows.next()? {
                Some(row) => {
                    let card_json: String = row.get(0)?;
                    Ok(serde_json::from_str(&card_json)?)
                }
                None => Err(StoreError::NotFound(format!("task {code}"))),
            }
        })
    }

    pub fn set_task_status(&self, code: &str, status: &str) -> Result<()> {
        let now = now_ms();
        let affected = self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE tasks SET status = ?2, updated_ms = ?3 WHERE code = ?1",
                params![code, status, now],
            )?)
        })?;
        if affected == 0 {
            return Err(StoreError::NotFound(format!("task {code}")));
        }
        Ok(())
    }

    pub fn list_tasks(&self, status: Option<&str>) -> Result<Vec<TaskSummary>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT code, goal, status, created_ms FROM tasks
                 WHERE (?1 IS NULL OR status = ?1)
                 ORDER BY created_ms ASC, code ASC",
            )?;
            let rows = stmt.query_map(params![status], |row| {
                Ok(TaskSummary {
                    code: row.get(0)?,
                    goal: row.get(1)?,
                    status: row.get(2)?,
                    created_ms: row.get(3)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    // ---------- subtasks ----------

    pub fn set_subtask_status(
        &self,
        task_code: &str,
        subtask_id: &str,
        status: &str,
        attempt: i64,
        result: Option<&Value>,
    ) -> Result<()> {
        let result_json = result.map(serde_json::to_string).transpose()?;
        let affected = self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE subtasks SET status = ?3, attempt = ?4, result_json = ?5
                 WHERE task_code = ?1 AND subtask_id = ?2",
                params![task_code, subtask_id, status, attempt, result_json],
            )?)
        })?;
        if affected == 0 {
            return Err(StoreError::NotFound(format!(
                "subtask {task_code}/{subtask_id}"
            )));
        }
        Ok(())
    }

    pub fn list_subtasks(&self, task_code: &str) -> Result<Vec<SubTaskRow>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT task_code, subtask_id, role, status, attempt, input, depends_on_json, result_json
                 FROM subtasks WHERE task_code = ?1 ORDER BY rowid ASC",
            )?;
            let rows = stmt.query_map(params![task_code], |row| {
                let depends_on_json: String = row.get(6)?;
                let result_json: Option<String> = row.get(7)?;
                Ok(SubTaskRow {
                    task_code: row.get(0)?,
                    subtask_id: row.get(1)?,
                    role: row.get(2)?,
                    status: row.get(3)?,
                    attempt: row.get(4)?,
                    input: row.get(5)?,
                    depends_on: serde_json::from_str(&depends_on_json).unwrap_or_default(),
                    result: result_json.and_then(|j| serde_json::from_str(&j).ok()),
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// CAS 认领：仅当 status 为 pending/failed 且 attempt 等于期望值时成功，
    /// 成功置 running 并 attempt+1。双调度器并发或重启续跑下保证单子任务单执行。
    pub fn claim_subtask(
        &self,
        task_code: &str,
        subtask_id: &str,
        expected_attempt: i64,
    ) -> Result<bool> {
        self.with_conn(|c| {
            let affected = c.execute(
                "UPDATE subtasks SET status = 'running', attempt = attempt + 1
                 WHERE task_code = ?1 AND subtask_id = ?2
                   AND status IN ('pending', 'failed') AND attempt = ?3",
                params![task_code, subtask_id, expected_attempt],
            )?;
            Ok(affected == 1)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_protocol::{PROTOCOL_VERSION, Role, SubTask, TaskCard};

    fn sample_card() -> TaskCard {
        TaskCard {
            protocol_version: PROTOCOL_VERSION.into(),
            code: "CLAIM-1".into(),
            goal: "claim test".into(),
            dag: vec![SubTask {
                id: "s1".into(),
                role: Role::Planner,
                depends_on: vec![],
                input: String::new(),
                budget: Default::default(),
            }],
            constraints: Default::default(),
            approval_policy: Default::default(),
            context_refs: vec![],
        }
    }

    #[test]
    fn claim_cas_succeeds_once_per_attempt() {
        let store = Store::open_in_memory().unwrap();
        store.insert_task(&sample_card()).unwrap();

        // 首次认领（expected_attempt=0）成功，attempt 0→1
        assert!(store.claim_subtask("CLAIM-1", "s1", 0).unwrap());
        // 同一期望值再认领失败（已 running 且 attempt 已变）
        assert!(!store.claim_subtask("CLAIM-1", "s1", 0).unwrap());
        // 新期望值仍失败（status=running 不可认领）
        assert!(!store.claim_subtask("CLAIM-1", "s1", 1).unwrap());

        // 回退 pending 后可按新 attempt 认领（重试语义）
        store
            .set_subtask_status("CLAIM-1", "s1", "pending", 1, None)
            .unwrap();
        assert!(store.claim_subtask("CLAIM-1", "s1", 1).unwrap());

        // failed 状态也可被重跑认领（断点续跑语义）
        store
            .set_subtask_status("CLAIM-1", "s1", "failed", 2, None)
            .unwrap();
        assert!(store.claim_subtask("CLAIM-1", "s1", 2).unwrap());

        // done 不可再认领（done 不重跑）
        store
            .set_subtask_status("CLAIM-1", "s1", "done", 3, None)
            .unwrap();
        assert!(!store.claim_subtask("CLAIM-1", "s1", 3).unwrap());
    }
}
