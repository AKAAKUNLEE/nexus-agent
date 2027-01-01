//! M11 案例推理账本：沉淀目标级成功/失败案例并按相似度检索复用。
//!
//! 设计边界：
//! - 案例包含模糊目标的澄清问题、执行前显式假设、DAG 结构模式与教训，
//!   供规划器作为上下文参考注入；不直接替代审批或权限校验；
//! - 按 `scope` / `tenant_id` 隔离多租户数据，`score` 与 M10 反馈账本联动；
//! - 仅影响规划参考与检索排序，绝不绕过计划审批、角色权限位、工具门禁与隐私链。

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent_memory_repo::{query_tokens, score_text};
use crate::error::Result;
use crate::{Store, now_ms};

pub const CASE_OUTCOME_SUCCESS: &str = "success";
pub const CASE_OUTCOME_FAILURE: &str = "failure";
pub const CASE_SCOPE_GLOBAL: &str = "global";
pub const CASE_SCOPE_TENANT: &str = "tenant";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentCase {
    pub id: String,
    pub goal: String,
    pub tags: Vec<String>,
    pub outcome: String,
    pub clarifications: Vec<String>,
    pub assumptions: Vec<String>,
    pub dag_pattern: Value,
    pub lesson: String,
    pub scope: String,
    pub tenant_id: String,
    pub hits: i64,
    pub score: f64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AgentCaseInput {
    pub id: String,
    pub goal: String,
    pub tags: Vec<String>,
    pub outcome: String,
    pub clarifications: Vec<String>,
    pub assumptions: Vec<String>,
    pub dag_pattern: Value,
    pub lesson: String,
    pub scope: String,
    pub tenant_id: String,
}

impl Store {
    /// 沉淀或更新目标案例；`hits` 与 `score` 在重沉淀时保留，避免抹掉历史反馈。
    pub fn save_agent_case(&self, input: AgentCaseInput) -> Result<AgentCase> {
        let now = now_ms();
        let scope = if input.scope == CASE_SCOPE_TENANT {
            CASE_SCOPE_TENANT
        } else {
            CASE_SCOPE_GLOBAL
        };
        let tenant_id = if scope == CASE_SCOPE_TENANT {
            input.tenant_id
        } else {
            String::new()
        };
        let outcome = if input.outcome == CASE_OUTCOME_SUCCESS {
            CASE_OUTCOME_SUCCESS
        } else {
            CASE_OUTCOME_FAILURE
        };
        let tags = serde_json::to_string(&input.tags).unwrap_or_else(|_| "[]".to_owned());
        let clarifications =
            serde_json::to_string(&input.clarifications).unwrap_or_else(|_| "[]".to_owned());
        let assumptions =
            serde_json::to_string(&input.assumptions).unwrap_or_else(|_| "[]".to_owned());
        let pattern =
            serde_json::to_string(&input.dag_pattern).unwrap_or_else(|_| "[]".to_owned());
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_cases(id, goal, tags_json, outcome, clarifications_json,
                    assumptions_json, dag_pattern_json, lesson, scope, tenant_id,
                    hits, score, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 1.0, ?11, ?11)
                 ON CONFLICT(id) DO UPDATE SET
                   goal = excluded.goal, tags_json = excluded.tags_json,
                   outcome = excluded.outcome, clarifications_json = excluded.clarifications_json,
                   assumptions_json = excluded.assumptions_json,
                   dag_pattern_json = excluded.dag_pattern_json,
                   lesson = excluded.lesson, scope = excluded.scope,
                   tenant_id = excluded.tenant_id, updated_ms = excluded.updated_ms",
                rusqlite::params![
                    input.id,
                    input.goal,
                    tags,
                    outcome,
                    clarifications,
                    assumptions,
                    pattern,
                    input.lesson,
                    scope,
                    tenant_id,
                    now
                ],
            )?;
            let mut stmt = c.prepare(
                "SELECT id, goal, tags_json, outcome, clarifications_json, assumptions_json,
                        dag_pattern_json, lesson, scope, tenant_id, hits, score,
                        created_ms, updated_ms
                 FROM agent_cases WHERE id = ?1",
            )?;
            Ok(stmt.query_row([&input.id], row_to_case)?)
        })
    }

    pub fn list_agent_cases(
        &self,
        tenant_id: Option<&str>,
        outcome: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentCase>> {
        let limit = limit.clamp(1, 200) as i64;
        self.with_conn(|c| {
            let mut sql = String::from(
                "SELECT id, goal, tags_json, outcome, clarifications_json, assumptions_json,
                        dag_pattern_json, lesson, scope, tenant_id, hits, score,
                        created_ms, updated_ms
                 FROM agent_cases WHERE 1=1",
            );
            let mut args: Vec<String> = Vec::new();
            if let Some(t) = tenant_id {
                sql.push_str(" AND (scope = 'global' OR tenant_id = ?)");
                args.push(t.to_owned());
            }
            if let Some(o) = outcome {
                sql.push_str(" AND outcome = ?");
                args.push(o.to_owned());
            }
            sql.push_str(" ORDER BY score DESC, hits DESC, updated_ms DESC LIMIT ?");
            args.push(limit.to_string());
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(args.iter().map(|s| s.as_str())),
                row_to_case,
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }

    /// 按关键词/标签与权重检索历史案例，供规划器注入参考上下文。
    pub fn match_agent_cases(
        &self,
        query: &str,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentCase>> {
        let tokens = query_tokens(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let mut ranked = self
            .list_agent_cases(tenant_id, None, 200)?
            .into_iter()
            .map(|c| {
                let score = score_text(&tokens, &c.tags) * 4.0
                    + score_text(&tokens, std::slice::from_ref(&c.goal));
                (c.score * score, c)
            })
            .filter(|(s, _)| *s > 0.0)
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.hits.cmp(&a.1.hits))
                .then_with(|| b.1.updated_ms.cmp(&a.1.updated_ms))
        });
        Ok(ranked
            .into_iter()
            .take(limit.clamp(1, 10))
            .map(|(_, c)| c)
            .collect())
    }

    pub fn record_agent_case_hit(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE agent_cases SET hits = hits + 1 WHERE id = ?1",
                [id],
            )? > 0)
        })
    }

    pub fn adjust_agent_case_score(&self, id: &str, delta: f64) -> Result<Option<f64>> {
        self.with_conn(|c| {
            let current: Option<f64> = c
                .query_row("SELECT score FROM agent_cases WHERE id = ?1", [id], |r| r.get(0))
                .optional()?;
            let Some(next) = current.map(|s| crate::clamp_score(s + delta)) else {
                return Ok(None);
            };
            c.execute(
                "UPDATE agent_cases SET score = ?1, updated_ms = ?2 WHERE id = ?3",
                rusqlite::params![next, now_ms(), id],
            )?;
            Ok(Some(next))
        })
    }
}

fn row_to_case(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentCase> {
    let tags_raw: String = row.get(2)?;
    let clarify_raw: String = row.get(4)?;
    let assume_raw: String = row.get(5)?;
    let pattern_raw: String = row.get(6)?;
    Ok(AgentCase {
        id: row.get(0)?,
        goal: row.get(1)?,
        tags: serde_json::from_str(&tags_raw).unwrap_or_default(),
        outcome: row.get(3)?,
        clarifications: serde_json::from_str(&clarify_raw).unwrap_or_default(),
        assumptions: serde_json::from_str(&assume_raw).unwrap_or_default(),
        dag_pattern: serde_json::from_str(&pattern_raw).unwrap_or(Value::Null),
        lesson: row.get(7)?,
        scope: row.get(8)?,
        tenant_id: row.get(9)?,
        hits: row.get(10)?,
        score: row.get(11)?,
        created_ms: row.get(12)?,
        updated_ms: row.get(13)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(id: &str, goal: &str, scope: &str, tenant_id: &str) -> AgentCaseInput {
        AgentCaseInput {
            id: id.into(),
            goal: goal.into(),
            tags: vec!["health".into(), "check".into()],
            outcome: CASE_OUTCOME_SUCCESS.into(),
            clarifications: vec!["验收标准是什么？".into()],
            assumptions: vec!["按最小可验证交付执行".into()],
            dag_pattern: serde_json::json!([{"id": "research", "role": "researcher"}]),
            lesson: "先只读诊断再交付".into(),
            scope: scope.into(),
            tenant_id: tenant_id.into(),
        }
    }

    #[test]
    fn cases_match_by_similarity_and_tenant_scope() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.user_version().expect("version"), 13);

        let c = store
            .save_agent_case(case("c-1", "检查服务健康", CASE_SCOPE_TENANT, "t1"))
            .expect("save");
        assert_eq!(c.score, 1.0);
        assert_eq!(c.hits, 0);
        assert_eq!(c.assumptions.len(), 1);
        assert_eq!(store.match_agent_cases("健康检查", Some("t1"), 5).unwrap().len(), 1);
        assert!(store.match_agent_cases("健康检查", Some("t2"), 5).unwrap().is_empty());

        assert!(store.record_agent_case_hit("c-1").unwrap());
        assert!(store
            .adjust_agent_case_score("c-1", crate::FEEDBACK_DELTA_FAILURE)
            .unwrap()
            .is_some());
        let refreshed = store.list_agent_cases(Some("t1"), Some(CASE_OUTCOME_SUCCESS), 10).unwrap();
        assert_eq!(refreshed[0].hits, 1);
        assert!((refreshed[0].score - 0.65).abs() < 1e-6);
    }
}
