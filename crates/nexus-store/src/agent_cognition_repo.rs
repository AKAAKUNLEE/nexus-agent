//! M9 认知闭环账本：每轮自我反思与经审批启用的计划模板。
//!
//! 反思写入 append-only 账本，作为下一轮规划的执行诊断；计划模板从成功轨迹提炼，
//! 默认 `enabled=0`，必须显式审批后才能被规划器复用。复用模板生成的 DAG 仍走
//! 完整 `TASK-CARD/v1` 协议校验、计划审批、角色权限位与工具审批门禁。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent_memory_repo::{query_tokens, score_text};
use crate::error::Result;
use crate::{Store, now_ms};

pub const REFLECTION_VERDICT_SUCCESS: &str = "success";
pub const REFLECTION_VERDICT_PARTIAL: &str = "partial";
pub const REFLECTION_VERDICT_FAILURE: &str = "failure";

pub const TEMPLATE_SCOPE_GLOBAL: &str = "global";
pub const TEMPLATE_SCOPE_TENANT: &str = "tenant";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentReflection {
    pub seq: i64,
    pub task_code: String,
    pub round: i64,
    pub goal: String,
    pub verdict: String,
    pub quality: f64,
    pub findings: Vec<String>,
    pub lesson: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentPlanTemplate {
    pub id: String,
    pub name: String,
    pub pattern_key: String,
    pub title: String,
    pub goal_hint: String,
    pub tags: Vec<String>,
    pub dag: Value,
    pub required_perms: String,
    pub scope: String,
    pub tenant_id: String,
    pub success_count: i64,
    pub hits: i64,
    pub enabled: bool,
    pub score: f64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AgentPlanTemplateInput {
    pub id: String,
    pub name: String,
    pub pattern_key: String,
    pub title: String,
    pub goal_hint: String,
    pub tags: Vec<String>,
    pub dag: Value,
    pub required_perms: String,
    pub scope: String,
    pub tenant_id: String,
}

impl Store {
    // --- 反思 -------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn save_agent_reflection(
        &self,
        task_code: &str,
        round: i64,
        goal: &str,
        verdict: &str,
        quality: f64,
        findings: Vec<String>,
        lesson: &str,
    ) -> Result<AgentReflection> {
        let now = now_ms();
        let findings_json = serde_json::to_string(&findings).unwrap_or_else(|_| "[]".to_owned());
        let verdict = match verdict {
            REFLECTION_VERDICT_SUCCESS | REFLECTION_VERDICT_FAILURE => verdict.to_owned(),
            _ => REFLECTION_VERDICT_PARTIAL.to_owned(),
        };
        let quality = quality.clamp(0.0, 1.0);
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_reflections(task_code, round, goal, verdict, quality,
                    findings_json, lesson, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![
                    task_code,
                    round,
                    goal,
                    verdict,
                    quality,
                    findings_json,
                    lesson,
                    now
                ],
            )?;
            Ok(AgentReflection {
                seq: c.last_insert_rowid(),
                task_code: task_code.to_owned(),
                round,
                goal: goal.to_owned(),
                verdict,
                quality,
                findings,
                lesson: lesson.to_owned(),
                created_ms: now,
            })
        })
    }

    pub fn list_agent_reflections(
        &self,
        task_code: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentReflection>> {
        let limit = limit.clamp(1, 200) as i64;
        self.with_conn(|c| {
            let rows = match task_code {
                Some(code) => {
                    let mut stmt = c.prepare(
                        "SELECT seq, task_code, round, goal, verdict, quality, findings_json,
                                lesson, created_ms
                         FROM agent_reflections WHERE task_code = ?1
                         ORDER BY seq DESC LIMIT ?2",
                    )?;
                    stmt.query_map(rusqlite::params![code, limit], row_to_reflection)?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                }
                None => {
                    let mut stmt = c.prepare(
                        "SELECT seq, task_code, round, goal, verdict, quality, findings_json,
                                lesson, created_ms
                         FROM agent_reflections ORDER BY seq DESC LIMIT ?1",
                    )?;
                    stmt.query_map([limit], row_to_reflection)?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                }
            };
            Ok(rows)
        })
    }

    // --- 计划模板 ---------------------------------------------------------

    /// 沉淀候选模板，强制 `enabled=0`（待审批），不自动获得复用资格。
    pub fn save_agent_plan_template(
        &self,
        input: AgentPlanTemplateInput,
    ) -> Result<AgentPlanTemplate> {
        let now = now_ms();
        let scope = if input.scope == TEMPLATE_SCOPE_TENANT {
            TEMPLATE_SCOPE_TENANT.to_owned()
        } else {
            TEMPLATE_SCOPE_GLOBAL.to_owned()
        };
        let tags = serde_json::to_string(&input.tags).unwrap_or_else(|_| "[]".to_owned());
        let dag_json = serde_json::to_string(&input.dag).unwrap_or_else(|_| "{}".to_owned());
        let tenant_id = if scope == TEMPLATE_SCOPE_TENANT {
            input.tenant_id
        } else {
            String::new()
        };
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_plan_templates(id, name, pattern_key, title, goal_hint,
                    tags_json, dag_json, required_perms, scope, tenant_id,
                    success_count, hits, enabled, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 0, 0, ?11, ?11)
                 ON CONFLICT(id) DO UPDATE SET
                   pattern_key = excluded.pattern_key, title = excluded.title,
                   goal_hint = excluded.goal_hint, tags_json = excluded.tags_json,
                   dag_json = excluded.dag_json, required_perms = excluded.required_perms,
                   updated_ms = excluded.updated_ms",
                rusqlite::params![
                    input.id,
                    input.name,
                    input.pattern_key,
                    input.title,
                    input.goal_hint,
                    tags,
                    dag_json,
                    input.required_perms,
                    scope,
                    tenant_id,
                    now
                ],
            )?;
            let mut stmt = c.prepare(
                "SELECT id, name, pattern_key, title, goal_hint, tags_json, dag_json,
                        required_perms, scope, tenant_id, success_count, hits, enabled,
                        created_ms, updated_ms, score
                 FROM agent_plan_templates WHERE id = ?1",
            )?;
            let row = stmt.query_row([&input.id], row_to_template)?;
            Ok(row)
        })
    }

    pub fn list_agent_plan_templates(
        &self,
        enabled_only: bool,
        tenant_id: Option<&str>,
    ) -> Result<Vec<AgentPlanTemplate>> {
        self.with_conn(|c| {
            let mut sql = String::from(
                "SELECT id, name, pattern_key, title, goal_hint, tags_json, dag_json,
                        required_perms, scope, tenant_id, success_count, hits, enabled,
                        created_ms, updated_ms, score
                 FROM agent_plan_templates WHERE 1=1",
            );
            let mut args: Vec<String> = Vec::new();
            if enabled_only {
                sql.push_str(" AND enabled = 1");
            }
            if let Some(t) = tenant_id {
                sql.push_str(" AND (scope = 'global' OR tenant_id = ?)");
                args.push(t.to_owned());
            }
            sql.push_str(" ORDER BY enabled DESC, success_count DESC, hits DESC, name");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(args.iter().map(|s| s.as_str())),
                row_to_template,
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    /// 按关键词/标签匹配已启用模板，供规划器作为候选 DAG 起点。
    pub fn match_agent_plan_templates(
        &self,
        query: &str,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentPlanTemplate>> {
        let tokens = query_tokens(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let mut ranked = self
            .list_agent_plan_templates(true, tenant_id)?
            .into_iter()
            .map(|t| {
                let score = score_text(&tokens, &t.tags) * 4.0
                    + score_text(&tokens, &[t.title.clone(), t.goal_hint.clone(), t.name.clone()])
                    + score_text(&tokens, std::slice::from_ref(&t.pattern_key)) * 2.0;
                (t.score * score, t)
            })
            .filter(|(s, _)| *s > 0.0)
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.success_count.cmp(&a.1.success_count))
                .then_with(|| b.1.hits.cmp(&a.1.hits))
                .then_with(|| a.1.name.cmp(&b.1.name))
        });
        Ok(ranked
            .into_iter()
            .take(limit.clamp(1, 10))
            .map(|(_, t)| t)
            .collect())
    }

    pub fn set_agent_plan_template_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE agent_plan_templates SET enabled = ?1, updated_ms = ?2 WHERE id = ?3",
                rusqlite::params![i64::from(enabled), now, id],
            )? > 0)
        })
    }

    pub fn record_agent_plan_template_hit(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE agent_plan_templates SET hits = hits + 1 WHERE id = ?1",
                [id],
            )? > 0)
        })
    }

    pub fn record_agent_plan_template_success(&self, id: &str) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE agent_plan_templates SET success_count = success_count + 1, updated_ms = ?1
                 WHERE id = ?2",
                rusqlite::params![now, id],
            )? > 0)
        })
    }

    pub fn delete_agent_plan_template(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| {
            Ok(c.execute("DELETE FROM agent_plan_templates WHERE id = ?1", [id])? > 0)
        })
    }
}

fn row_to_reflection(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentReflection> {
    let raw: String = row.get(6)?;
    Ok(AgentReflection {
        seq: row.get(0)?,
        task_code: row.get(1)?,
        round: row.get(2)?,
        goal: row.get(3)?,
        verdict: row.get(4)?,
        quality: row.get(5)?,
        findings: serde_json::from_str(&raw).unwrap_or_default(),
        lesson: row.get(7)?,
        created_ms: row.get(8)?,
    })
}

fn row_to_template(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentPlanTemplate> {
    let tags_raw: String = row.get(5)?;
    let dag_raw: String = row.get(6)?;
    Ok(AgentPlanTemplate {
        id: row.get(0)?,
        name: row.get(1)?,
        pattern_key: row.get(2)?,
        title: row.get(3)?,
        goal_hint: row.get(4)?,
        tags: serde_json::from_str(&tags_raw).unwrap_or_default(),
        dag: serde_json::from_str(&dag_raw).unwrap_or(Value::Null),
        required_perms: row.get(7)?,
        scope: row.get(8)?,
        tenant_id: row.get(9)?,
        success_count: row.get(10)?,
        hits: row.get(11)?,
        enabled: row.get::<_, i64>(12)? != 0,
        score: row.get(15)?,
        created_ms: row.get(13)?,
        updated_ms: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflections_and_templates_require_approval_and_tenant_scope() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.user_version().expect("version"), 13);

        let r = store
            .save_agent_reflection(
                "t-1",
                1,
                "检查服务健康",
                REFLECTION_VERDICT_SUCCESS,
                0.9,
                vec!["首轮通过".into()],
                "保持当前 DAG",
            )
            .expect("reflection");
        assert_eq!(r.seq, 1);
        assert_eq!(store.list_agent_reflections(Some("t-1"), 10).unwrap().len(), 1);
        assert_eq!(store.list_agent_reflections(Some("other"), 10).unwrap().len(), 0);

        let t = store
            .save_agent_plan_template(AgentPlanTemplateInput {
                id: "tpl-1".into(),
                name: "health-check".into(),
                pattern_key: "health".into(),
                title: "健康检查流程".into(),
                goal_hint: "检查服务健康".into(),
                tags: vec!["health".into(), "check".into()],
                dag: serde_json::json!({"dag": []}),
                required_perms: "exec".into(),
                scope: TEMPLATE_SCOPE_TENANT.to_owned(),
                tenant_id: "t1".into(),
            })
            .expect("template");
        assert!(!t.enabled);
        assert!(store.match_agent_plan_templates("health", Some("t1"), 5).unwrap().is_empty());

        assert!(store.set_agent_plan_template_enabled("tpl-1", true).unwrap());
        let matched = store
            .match_agent_plan_templates("健康检查", Some("t1"), 5)
            .expect("match");
        assert_eq!(matched.len(), 1);
        assert!(store.match_agent_plan_templates("健康检查", Some("t2"), 5).unwrap().is_empty());

        assert!(store.record_agent_plan_template_hit("tpl-1").unwrap());
        assert!(store.record_agent_plan_template_success("tpl-1").unwrap());
        let refreshed = store.list_agent_plan_templates(true, Some("t1")).unwrap();
        assert_eq!(refreshed[0].hits, 1);
        assert_eq!(refreshed[0].success_count, 1);
        assert!(store.delete_agent_plan_template("tpl-1").unwrap());
    }
}
