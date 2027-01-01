//! M12 候选计划博弈账本：记录每轮规划的多策略候选 DAG、评分与选择理由。
//!
//! 设计边界：
//! - 候选计划按策略生成并确定性打分，仅用于择优与审计留痕；
//! - 任何被选中的候选仍须完整经过 `TASK-CARD/v1` 协议校验、计划审批、
//!   角色权限位与工具审批门禁；
//! - 按 `tenant_id` 隔离多租户记录。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::{Store, now_ms};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanCandidate {
    pub id: String,
    pub task_code: String,
    pub round: i64,
    pub strategy: String,
    pub dag: Value,
    pub score: f64,
    pub reasons: Vec<String>,
    pub selected: bool,
    pub tenant_id: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone)]
pub struct PlanCandidateInput {
    pub id: String,
    pub task_code: String,
    pub round: i64,
    pub strategy: String,
    pub dag: Value,
    pub score: f64,
    pub reasons: Vec<String>,
    pub selected: bool,
    pub tenant_id: String,
}

const COLUMNS: &str = "id, task_code, round, strategy, dag_json, score, reasons_json, selected, tenant_id, created_ms";

fn row_to_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<PlanCandidate> {
    let dag_json: String = row.get(4)?;
    let reasons_json: String = row.get(6)?;
    let selected: i64 = row.get(7)?;
    Ok(PlanCandidate {
        id: row.get(0)?,
        task_code: row.get(1)?,
        round: row.get(2)?,
        strategy: row.get(3)?,
        dag: serde_json::from_str(&dag_json).unwrap_or(Value::Null),
        score: row.get(5)?,
        reasons: serde_json::from_str(&reasons_json).unwrap_or_default(),
        selected: selected != 0,
        tenant_id: row.get(8)?,
        created_ms: row.get(9)?,
    })
}

impl Store {
    /// 批量落账一轮规划的候选计划（幂等覆盖同 id）。
    pub fn save_plan_candidates(&self, items: &[PlanCandidateInput]) -> Result<Vec<PlanCandidate>> {
        let now = now_ms();
        self.with_conn(|c| {
            for item in items {
                let dag = serde_json::to_string(&item.dag).unwrap_or_else(|_| "[]".to_owned());
                let reasons =
                    serde_json::to_string(&item.reasons).unwrap_or_else(|_| "[]".to_owned());
                c.execute(
                    "INSERT INTO agent_plan_candidates(id, task_code, round, strategy, dag_json,
                        score, reasons_json, selected, tenant_id, created_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(id) DO UPDATE SET
                       dag_json = excluded.dag_json, score = excluded.score,
                       reasons_json = excluded.reasons_json, selected = excluded.selected",
                    rusqlite::params![
                        item.id,
                        item.task_code,
                        item.round,
                        item.strategy,
                        dag,
                        item.score,
                        reasons,
                        i64::from(item.selected),
                        item.tenant_id,
                        now
                    ],
                )?;
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let mut stmt = c.prepare(&format!(
                    "SELECT {COLUMNS} FROM agent_plan_candidates WHERE id = ?1"
                ))?;
                out.push(stmt.query_row([&item.id], row_to_candidate)?);
            }
            Ok(out)
        })
    }

    /// 查询候选计划账本：`tenant_id` 非空时仅返回全局或本租户记录。
    pub fn list_plan_candidates(
        &self,
        task_code: Option<&str>,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PlanCandidate>> {
        let limit = limit.clamp(1, 200) as i64;
        self.with_conn(|c| {
            let mut sql = format!("SELECT {COLUMNS} FROM agent_plan_candidates WHERE 1=1");
            let mut args: Vec<String> = Vec::new();
            if let Some(code) = task_code {
                sql.push_str(" AND task_code = ?");
                args.push(code.to_owned());
            }
            if let Some(tenant) = tenant_id {
                sql.push_str(" AND (tenant_id = '' OR tenant_id = ?)");
                args.push(tenant.to_owned());
            }
            sql.push_str(" ORDER BY created_ms DESC, round DESC, score DESC, id DESC LIMIT ?");
            let mut stmt = c.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::ToSql> = args
                .iter()
                .map(|s| s as &dyn rusqlite::ToSql)
                .chain(std::iter::once(&limit as &dyn rusqlite::ToSql))
                .collect();
            let rows = stmt.query_map(params.as_slice(), row_to_candidate)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 读取一轮中得分最高的候选（仅用于诊断，不改变已落账选择标记）。
    pub fn best_plan_candidate(
        &self,
        task_code: &str,
        round: i64,
        tenant_id: Option<&str>,
    ) -> Result<Option<PlanCandidate>> {
        let mut items = self.list_plan_candidates(Some(task_code), tenant_id, 200)?;
        items.retain(|c| c.round == round);
        items.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(items.into_iter().next())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_roundtrip_and_tenant_isolation() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.user_version().expect("version"), 14);
        let saved = store
            .save_plan_candidates(&[
                PlanCandidateInput {
                    id: "cand-1".into(),
                    task_code: "task-1".into(),
                    round: 1,
                    strategy: "baseline".into(),
                    dag: serde_json::json!([{"id": "review"}]),
                    score: 1.2,
                    reasons: vec!["goal alignment".into()],
                    selected: true,
                    tenant_id: "t-a".into(),
                },
                PlanCandidateInput {
                    id: "cand-2".into(),
                    task_code: "task-1".into(),
                    round: 1,
                    strategy: "lean".into(),
                    dag: serde_json::json!([{"id": "deliver"}]),
                    score: 0.9,
                    reasons: vec!["fewer steps".into()],
                    selected: false,
                    tenant_id: "t-b".into(),
                },
            ])
            .expect("save");
        assert_eq!(saved.len(), 2);
        assert!(saved[0].selected);

        let a = store
            .list_plan_candidates(Some("task-1"), Some("t-a"), 20)
            .expect("list a");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].id, "cand-1");

        let all = store
            .list_plan_candidates(Some("task-1"), None, 20)
            .expect("list all");
        assert_eq!(all.len(), 2);

        let best = store
            .best_plan_candidate("task-1", 1, None)
            .expect("best")
            .expect("some");
        assert_eq!(best.id, "cand-1");
        assert_eq!(best.reasons, vec!["goal alignment"]);

        store
            .save_plan_candidates(&[PlanCandidateInput {
                id: "cand-1".into(),
                task_code: "task-1".into(),
                round: 1,
                strategy: "baseline".into(),
                dag: serde_json::json!([{"id": "review"}]),
                score: 0.5,
                reasons: vec![],
                selected: false,
                tenant_id: "t-a".into(),
            }])
            .expect("upsert");
        let updated = store
            .best_plan_candidate("task-1", 1, Some("t-a"))
            .expect("best")
            .expect("some");
        assert!((updated.score - 0.5).abs() < 1e-9);
        assert!(!updated.selected);
    }
}
