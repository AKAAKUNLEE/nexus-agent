//! 自适应智能层账本（M8-A）：跨任务记忆、轨迹经验、技能沉淀与重规划记录。
//!
//! 检索采用纯本地关键词/标签打分（无外部向量依赖，隐私链不因记忆回注入而出网）：
//! - 查询按分隔符切词，中文额外取 2-gram 以覆盖子串命中；
//! - 标签命中权 4、标题权 2、正文权 1，再乘以记忆自身权重 `score`；
//! - 命中次数 `hits` 在注入上下文后递增，长期沉淀高价值记忆。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::{Store, now_ms};

pub const MEMORY_SCOPE_GLOBAL: &str = "global";
pub const MEMORY_SCOPE_TENANT: &str = "tenant";
pub const MEMORY_SCOPE_TASK: &str = "task";

pub const MEMORY_KIND_FACT: &str = "fact";
pub const MEMORY_KIND_LESSON: &str = "lesson";
pub const MEMORY_KIND_PREFERENCE: &str = "preference";
pub const MEMORY_KIND_TOOL_HINT: &str = "tool_hint";

pub const OUTCOME_SUCCESS: &str = "success";
pub const OUTCOME_FAILURE: &str = "failure";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentMemory {
    pub id: String,
    pub scope: String,
    pub tenant_id: String,
    pub task_code: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub score: f64,
    pub hits: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AgentMemoryInput {
    pub id: String,
    pub scope: String,
    pub tenant_id: String,
    pub task_code: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentExperience {
    pub id: String,
    pub task_code: String,
    pub goal: String,
    pub role: String,
    pub outcome: String,
    pub diagnostic: String,
    pub lesson: String,
    pub tags: Vec<String>,
    pub created_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AgentExperienceInput {
    pub id: String,
    pub task_code: String,
    pub goal: String,
    pub role: String,
    pub outcome: String,
    pub diagnostic: String,
    pub lesson: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub trigger_tags: Vec<String>,
    pub steps: Vec<String>,
    pub required_perms: String,
    pub risk: String,
    pub approval_required: bool,
    pub source_task_code: String,
    pub success_count: i64,
    pub enabled: bool,
    pub score: f64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AgentSkillInput {
    pub id: String,
    pub name: String,
    pub description: String,
    pub trigger_tags: Vec<String>,
    pub steps: Vec<String>,
    pub required_perms: String,
    pub risk: String,
    pub approval_required: bool,
    pub source_task_code: String,
    /// 默认 false：沉淀技能须经显式审批启用，不可自动获得更高权限。
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentReplan {
    pub seq: i64,
    pub task_code: String,
    pub round: i64,
    pub trigger: String,
    pub reason: String,
    pub plan: Value,
    pub created_ms: i64,
}

impl Store {
    // --- 记忆 -------------------------------------------------------------

    pub fn save_agent_memory(&self, input: AgentMemoryInput) -> Result<AgentMemory> {
        let now = now_ms();
        let tags = serde_json::to_string(&input.tags).unwrap_or_else(|_| "[]".to_owned());
        let scope = normalize_scope(&input.scope);
        let kind = normalize_kind(&input.kind);
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_memories(id, scope, tenant_id, task_code, kind, title, content,
                    tags_json, score, hits, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                   scope = excluded.scope, tenant_id = excluded.tenant_id,
                   task_code = excluded.task_code, kind = excluded.kind,
                   title = excluded.title, content = excluded.content,
                   tags_json = excluded.tags_json, score = excluded.score,
                   updated_ms = excluded.updated_ms",
                rusqlite::params![
                    input.id,
                    scope,
                    input.tenant_id,
                    input.task_code,
                    kind,
                    input.title,
                    input.content,
                    tags,
                    input.score.max(0.0),
                    now
                ],
            )?;
            c.query_row(
                "SELECT id, scope, tenant_id, task_code, kind, title, content, tags_json,
                        score, hits, created_ms, updated_ms
                 FROM agent_memories WHERE id = ?1",
                [&input.id],
                row_to_memory,
            )
            .map_err(Into::into)
        })
    }

    pub fn get_agent_memory(&self, id: &str) -> Result<Option<AgentMemory>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, scope, tenant_id, task_code, kind, title, content, tags_json,
                        score, hits, created_ms, updated_ms
                 FROM agent_memories WHERE id = ?1",
            )?;
            let mut rows = stmt.query([id])?;
            match rows.next()? {
                Some(row) => Ok(Some(row_to_memory(row)?)),
                None => Ok(None),
            }
        })
    }

    pub fn list_agent_memories(
        &self,
        scope: Option<&str>,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentMemory>> {
        self.with_conn(|c| {
            let mut sql = String::from(
                "SELECT id, scope, tenant_id, task_code, kind, title, content, tags_json,
                        score, hits, created_ms, updated_ms
                 FROM agent_memories WHERE 1=1",
            );
            let mut params: Vec<String> = Vec::new();
            if let Some(scope) = scope {
                sql.push_str(" AND scope = ?");
                params.push(normalize_scope(scope));
            }
            if let Some(tenant) = tenant_id {
                sql.push_str(" AND (tenant_id = ? OR tenant_id = '')");
                params.push(tenant.to_owned());
            }
            sql.push_str(" ORDER BY updated_ms DESC, id LIMIT ?");
            params.push((limit.clamp(1, 500) as i64).to_string());
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(params.iter().map(|s| s.as_str())),
                row_to_memory,
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }

    /// 关键词检索：只返回命中查询的记忆；空查询按最近更新返回。
    /// `tenant_id` 用于隔离 `tenant` 作用域记忆（global 对所有租户可见）。
    pub fn search_agent_memories(
        &self,
        query: &str,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentMemory>> {
        let tokens = query_tokens(query);
        let mut ranked = self
            .list_agent_memories(None, tenant_id, 500)?
            .into_iter()
            .filter(|m| m.scope != MEMORY_SCOPE_TASK || tenant_id.is_none())
            .map(|m| {
                let s = if tokens.is_empty() {
                    m.score
                } else {
                    m.score * score_text(&tokens, &m.tags) * 4.0
                        + m.score * score_text(&tokens, std::slice::from_ref(&m.title)) * 2.0
                        + m.score * score_text(&tokens, std::slice::from_ref(&m.content))
                };
                (s, m)
            })
            .filter(|(s, _)| *s > 0.0)
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.hits.cmp(&a.1.hits))
                .then_with(|| b.1.updated_ms.cmp(&a.1.updated_ms))
                .then_with(|| a.1.id.cmp(&b.1.id))
        });
        Ok(ranked
            .into_iter()
            .take(limit.clamp(1, 50))
            .map(|(_, m)| m)
            .collect())
    }

    pub fn record_agent_memory_hit(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE agent_memories SET hits = hits + 1 WHERE id = ?1",
                [id],
            )? > 0)
        })
    }

    pub fn delete_agent_memory(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| Ok(c.execute("DELETE FROM agent_memories WHERE id = ?1", [id])? > 0))
    }

    // --- 轨迹经验 ---------------------------------------------------------

    pub fn save_agent_experience(&self, input: AgentExperienceInput) -> Result<AgentExperience> {
        let now = now_ms();
        let tags = serde_json::to_string(&input.tags).unwrap_or_else(|_| "[]".to_owned());
        let outcome = if input.outcome == OUTCOME_FAILURE {
            OUTCOME_FAILURE
        } else {
            OUTCOME_SUCCESS
        };
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_experiences(id, task_code, goal, role, outcome, diagnostic,
                    lesson, tags_json, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   diagnostic = excluded.diagnostic, lesson = excluded.lesson,
                   tags_json = excluded.tags_json",
                rusqlite::params![
                    input.id,
                    input.task_code,
                    input.goal,
                    input.role,
                    outcome,
                    input.diagnostic,
                    input.lesson,
                    tags,
                    now
                ],
            )?;
            c.query_row(
                "SELECT id, task_code, goal, role, outcome, diagnostic, lesson, tags_json, created_ms
                 FROM agent_experiences WHERE id = ?1",
                [&input.id],
                row_to_experience,
            )
            .map_err(Into::into)
        })
    }

    pub fn search_agent_experiences(
        &self,
        query: &str,
        outcome: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentExperience>> {
        let tokens = query_tokens(query);
        let rows = self.with_conn(|c| {
            let mut sql = String::from(
                "SELECT id, task_code, goal, role, outcome, diagnostic, lesson, tags_json, created_ms
                 FROM agent_experiences WHERE 1=1",
            );
            let mut params: Vec<String> = Vec::new();
            if let Some(outcome) = outcome {
                sql.push_str(" AND outcome = ?");
                params.push(if outcome == OUTCOME_FAILURE {
                    OUTCOME_FAILURE.to_owned()
                } else {
                    OUTCOME_SUCCESS.to_owned()
                });
            }
            sql.push_str(" ORDER BY created_ms DESC LIMIT 300");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(params.iter().map(|s| s.as_str())),
                row_to_experience,
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })?;
        let mut ranked = rows
            .into_iter()
            .map(|e| {
                let s = if tokens.is_empty() {
                    1.0
                } else {
                    score_text(&tokens, &e.tags) * 3.0
                        + score_text(&tokens, &[e.goal.clone(), e.role.clone()])
                        + score_text(&tokens, &[e.diagnostic.clone(), e.lesson.clone()]) * 0.5
                };
                (s, e)
            })
            .filter(|(s, _)| *s > 0.0)
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.created_ms.cmp(&a.1.created_ms))
        });
        Ok(ranked
            .into_iter()
            .take(limit.clamp(1, 50))
            .map(|(_, e)| e)
            .collect())
    }

    // --- 技能沉淀 ---------------------------------------------------------

    pub fn save_agent_skill(&self, input: AgentSkillInput) -> Result<AgentSkill> {
        let now = now_ms();
        let tags = serde_json::to_string(&input.trigger_tags).unwrap_or_else(|_| "[]".to_owned());
        let steps = serde_json::to_string(&input.steps).unwrap_or_else(|_| "[]".to_owned());
        let enabled = input.enabled && !input.approval_required;
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_skills(id, name, description, trigger_tags_json, steps_json,
                    required_perms, risk, approval_required, source_task_code, success_count,
                    enabled, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?11)
                 ON CONFLICT(name) DO UPDATE SET
                   description = excluded.description,
                   trigger_tags_json = excluded.trigger_tags_json,
                   steps_json = excluded.steps_json,
                   required_perms = excluded.required_perms,
                   risk = excluded.risk,
                   source_task_code = excluded.source_task_code,
                   updated_ms = excluded.updated_ms",
                rusqlite::params![
                    input.id,
                    input.name,
                    input.description,
                    tags,
                    steps,
                    input.required_perms,
                    input.risk,
                    i64::from(input.approval_required),
                    input.source_task_code,
                    i64::from(enabled),
                    now
                ],
            )?;
            c.query_row(
                "SELECT id, name, description, trigger_tags_json, steps_json, required_perms,
                        risk, approval_required, source_task_code, success_count, enabled,
                        created_ms, updated_ms, score
                 FROM agent_skills WHERE name = ?1",
                [&input.name],
                row_to_skill,
            )
            .map_err(Into::into)
        })
    }

    pub fn get_agent_skill(&self, id: &str) -> Result<Option<AgentSkill>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, name, description, trigger_tags_json, steps_json, required_perms,
                        risk, approval_required, source_task_code, success_count, enabled,
                        created_ms, updated_ms, score
                 FROM agent_skills WHERE id = ?1 OR name = ?1",
            )?;
            let mut rows = stmt.query([id])?;
            match rows.next()? {
                Some(row) => Ok(Some(row_to_skill(row)?)),
                None => Ok(None),
            }
        })
    }

    pub fn list_agent_skills(&self, enabled_only: bool) -> Result<Vec<AgentSkill>> {
        self.with_conn(|c| {
            let sql = format!(
                "SELECT id, name, description, trigger_tags_json, steps_json, required_perms,
                        risk, approval_required, source_task_code, success_count, enabled,
                        created_ms, updated_ms, score
                 FROM agent_skills {}
                 ORDER BY enabled DESC, success_count DESC, name",
                if enabled_only { "WHERE enabled = 1" } else { "" }
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map([], row_to_skill)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }

    /// 按触发标签匹配已启用技能（供规划器注入）。
    pub fn match_agent_skills(&self, query: &str, limit: usize) -> Result<Vec<AgentSkill>> {
        let tokens = query_tokens(query);
        let mut ranked = self
            .list_agent_skills(true)?
            .into_iter()
            .map(|s| {
                let score = if tokens.is_empty() {
                    0.0
                } else {
                    s.score
                        * (score_text(&tokens, &s.trigger_tags) * 4.0
                            + score_text(&tokens, &[s.name.clone(), s.description.clone()]))
                };
                (score, s)
            })
            .filter(|(s, _)| *s > 0.0)
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.success_count.cmp(&a.1.success_count))
                .then_with(|| a.1.name.cmp(&b.1.name))
        });
        Ok(ranked
            .into_iter()
            .take(limit.clamp(1, 20))
            .map(|(_, s)| s)
            .collect())
    }

    /// 显式审批通过后启用技能；审批门禁仍由执行期角色权限与工具审批决定。
    pub fn set_agent_skill_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE agent_skills SET enabled = ?1, updated_ms = ?2 WHERE id = ?3 OR name = ?3",
                rusqlite::params![i64::from(enabled), now, id],
            )? > 0)
        })
    }

    pub fn record_agent_skill_success(&self, id: &str) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE agent_skills SET success_count = success_count + 1, updated_ms = ?1
                 WHERE id = ?2 OR name = ?2",
                rusqlite::params![now, id],
            )? > 0)
        })
    }

    pub fn delete_agent_skill(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| {
            Ok(c.execute("DELETE FROM agent_skills WHERE id = ?1 OR name = ?1", [id])? > 0)
        })
    }

    // --- 重规划记录 -------------------------------------------------------

    pub fn save_agent_replan(
        &self,
        task_code: &str,
        round: i64,
        trigger: &str,
        reason: &str,
        plan: &Value,
    ) -> Result<AgentReplan> {
        let now = now_ms();
        let plan_json = serde_json::to_string(plan).unwrap_or_else(|_| "{}".to_owned());
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_replans(task_code, round, trigger, reason, plan_json, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![task_code, round, trigger, reason, plan_json, now],
            )?;
            let seq = c.last_insert_rowid();
            Ok(AgentReplan {
                seq,
                task_code: task_code.to_owned(),
                round,
                trigger: trigger.to_owned(),
                reason: reason.to_owned(),
                plan: plan.clone(),
                created_ms: now,
            })
        })
    }

    pub fn list_agent_replans(&self, task_code: &str) -> Result<Vec<AgentReplan>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, task_code, round, trigger, reason, plan_json, created_ms
                 FROM agent_replans WHERE task_code = ?1 ORDER BY round, seq",
            )?;
            let rows = stmt.query_map([task_code], |row| {
                let raw: String = row.get(5)?;
                Ok(AgentReplan {
                    seq: row.get(0)?,
                    task_code: row.get(1)?,
                    round: row.get(2)?,
                    trigger: row.get(3)?,
                    reason: row.get(4)?,
                    plan: serde_json::from_str(&raw).unwrap_or(Value::Null),
                    created_ms: row.get(6)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }
}

fn normalize_scope(scope: &str) -> String {
    match scope {
        MEMORY_SCOPE_TENANT | MEMORY_SCOPE_TASK => scope.to_owned(),
        _ => MEMORY_SCOPE_GLOBAL.to_owned(),
    }
}

fn normalize_kind(kind: &str) -> String {
    match kind {
        MEMORY_KIND_FACT | MEMORY_KIND_PREFERENCE | MEMORY_KIND_TOOL_HINT => kind.to_owned(),
        _ => MEMORY_KIND_LESSON.to_owned(),
    }
}

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentMemory> {
    let tags_raw: String = row.get(7)?;
    Ok(AgentMemory {
        id: row.get(0)?,
        scope: row.get(1)?,
        tenant_id: row.get(2)?,
        task_code: row.get(3)?,
        kind: row.get(4)?,
        title: row.get(5)?,
        content: row.get(6)?,
        tags: parse_tags(&tags_raw),
        score: row.get(8)?,
        hits: row.get(9)?,
        created_ms: row.get(10)?,
        updated_ms: row.get(11)?,
    })
}

fn row_to_experience(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentExperience> {
    let tags_raw: String = row.get(7)?;
    Ok(AgentExperience {
        id: row.get(0)?,
        task_code: row.get(1)?,
        goal: row.get(2)?,
        role: row.get(3)?,
        outcome: row.get(4)?,
        diagnostic: row.get(5)?,
        lesson: row.get(6)?,
        tags: parse_tags(&tags_raw),
        created_ms: row.get(8)?,
    })
}

fn row_to_skill(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSkill> {
    let tags_raw: String = row.get(3)?;
    let steps_raw: String = row.get(4)?;
    Ok(AgentSkill {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        trigger_tags: parse_tags(&tags_raw),
        steps: parse_tags(&steps_raw),
        required_perms: row.get(5)?,
        risk: row.get(6)?,
        approval_required: row.get::<_, i64>(7)? != 0,
        source_task_code: row.get(8)?,
        success_count: row.get(9)?,
        enabled: row.get::<_, i64>(10)? != 0,
        score: row.get(13)?,
        created_ms: row.get(11)?,
        updated_ms: row.get(12)?,
    })
}

fn parse_tags(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

/// 查询切词：ASCII 字母数字下划线连续段 + 中文 2-gram。
pub(crate) fn query_tokens(query: &str) -> Vec<String> {
    let lower = query.to_lowercase();
    let mut tokens: Vec<String> = Vec::new();
    let mut ascii = String::new();
    let mut cjk = String::new();
    for ch in lower.chars().chain(std::iter::once('\0')) {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if !cjk.is_empty() {
                push_cjk_ngrams(&cjk, &mut tokens);
                cjk.clear();
            }
            ascii.push(ch);
        } else {
            if !ascii.is_empty() {
                tokens.push(std::mem::take(&mut ascii));
            }
            if ch.is_alphabetic() && !ch.is_ascii() {
                cjk.push(ch);
            } else if !cjk.is_empty() {
                push_cjk_ngrams(&cjk, &mut tokens);
                cjk.clear();
            }
        }
    }
    tokens.sort();
    tokens.dedup();
    tokens
}

fn push_cjk_ngrams(cjk: &str, tokens: &mut Vec<String>) {
    let chars: Vec<char> = cjk.chars().collect();
    if chars.len() == 1 {
        tokens.push(chars[0].to_string());
        return;
    }
    for w in chars.windows(2) {
        tokens.push(w.iter().collect());
    }
}

/// 返回命中 token 数（归一化到 [0,1]）；标签整体包含查询片段也算命中。
pub(crate) fn score_text(tokens: &[String], fields: &[String]) -> f64 {
    if tokens.is_empty() || fields.is_empty() {
        return 0.0;
    }
    let combined = fields
        .iter()
        .map(|s| s.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let hits = tokens
        .iter()
        .filter(|t| combined.contains(t.as_str()))
        .count();
    hits as f64 / tokens.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(id: &str, title: &str, content: &str, tags: &[&str], scope: &str, tenant: &str) -> AgentMemoryInput {
        AgentMemoryInput {
            id: id.to_owned(),
            scope: scope.to_owned(),
            tenant_id: tenant.to_owned(),
            task_code: String::new(),
            kind: MEMORY_KIND_LESSON.to_owned(),
            title: title.to_owned(),
            content: content.to_owned(),
            tags: tags.iter().map(|s| (*s).to_owned()).collect(),
            score: 1.0,
        }
    }

    #[test]
    fn memory_crud_search_and_hits() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.user_version().expect("version"), 11);
        store
            .save_agent_memory(mem("m1", "SQLite 备份", "先 WAL 检查点再在线备份", &["sqlite", "backup"], MEMORY_SCOPE_GLOBAL, ""))
            .expect("save");
        store
            .save_agent_memory(mem("m2", "Webhook 重试", "失败投递指数退避重试", &["webhook", "retry"], MEMORY_SCOPE_TENANT, "t1"))
            .expect("save");
        store
            .save_agent_memory(mem("m3", "租户私有偏好", "只使用本地模型", &["privacy"], MEMORY_SCOPE_TENANT, "t2"))
            .expect("save");

        let found = store.search_agent_memories("sqlite backup", Some("t2"), 10).expect("search");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "m1");

        let tenant_found = store.search_agent_memories("webhook", Some("t1"), 10).expect("search");
        assert_eq!(tenant_found.len(), 1);
        assert_eq!(tenant_found[0].id, "m2");

        let isolated = store.search_agent_memories("偏好", Some("t1"), 10).expect("search");
        assert!(isolated.is_empty());

        assert!(store.record_agent_memory_hit("m1").expect("hit"));
        assert_eq!(store.get_agent_memory("m1").expect("get").unwrap().hits, 1);
        assert!(store.delete_agent_memory("m1").expect("delete"));
        assert!(store.get_agent_memory("m1").expect("get").is_none());
    }

    #[test]
    fn chinese_bigram_search_and_experience() {
        let store = Store::open_in_memory().expect("open");
        store
            .save_agent_memory(mem("mc", "动态规划", "失败时带错误诊断重规划", &["重规划"], MEMORY_SCOPE_GLOBAL, ""))
            .expect("save");
        let found = store.search_agent_memories("重新规划", None, 10).expect("search");
        assert!(!found.is_empty());

        store
            .save_agent_experience(AgentExperienceInput {
                id: "e1".into(),
                task_code: "t-1".into(),
                goal: "检查服务健康".into(),
                role: "executor".into(),
                outcome: OUTCOME_FAILURE.to_owned(),
                diagnostic: "tool round limit exceeded".into(),
                lesson: "减少工具轮次并先读取配置".into(),
                tags: vec!["health".into(), "tool".into()],
            })
            .expect("exp");
        let exps = store
            .search_agent_experiences("诊断 tool", Some(OUTCOME_FAILURE), 10)
            .expect("search exp");
        assert_eq!(exps.len(), 1);
        assert_eq!(exps[0].lesson, "减少工具轮次并先读取配置");
        assert!(store
            .search_agent_experiences("诊断", Some(OUTCOME_SUCCESS), 10)
            .expect("search")
            .is_empty());
    }

    #[test]
    fn skills_require_approval_and_replans_persist() {
        let store = Store::open_in_memory().expect("open");
        let pending = store
            .save_agent_skill(AgentSkillInput {
                id: "s1".into(),
                name: "health-check".into(),
                description: "检查健康端点".into(),
                trigger_tags: vec!["health".into()],
                steps: vec!["curl /healthz".into()],
                required_perms: "exec".into(),
                risk: "high".into(),
                approval_required: true,
                source_task_code: "t-1".into(),
                enabled: true, // 审批要求为真时强制待启用
            })
            .expect("skill");
        assert!(!pending.enabled);
        assert!(store.match_agent_skills("health", 10).expect("match").is_empty());

        assert!(store.set_agent_skill_enabled("s1", true).expect("enable"));
        let matched = store.match_agent_skills("health", 10).expect("match");
        assert_eq!(matched.len(), 1);
        assert!(store.record_agent_skill_success("s1").expect("success"));
        assert_eq!(store.get_agent_skill("s1").expect("get").unwrap().success_count, 1);

        store
            .save_agent_replan("t-1", 1, "failure", "工具轮超限", &serde_json::json!({"dag": []}))
            .expect("replan");
        let replans = store.list_agent_replans("t-1").expect("list");
        assert_eq!(replans.len(), 1);
        assert_eq!(replans[0].trigger, "failure");
        assert_eq!(replans[0].round, 1);
    }
}
