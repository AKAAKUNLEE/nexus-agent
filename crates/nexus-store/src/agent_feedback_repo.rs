//! M10/M11 经验反馈账本：按任务成败反向调整记忆/技能/模板/案例权重。
//!
//! 设计边界：
//! - 权重只影响检索排序，不绕过审批门禁、角色权限位与隐私链；
//! - 分数夹在 `[0.1, 5.0]`，失败降权而非删除，避免一次误判永久丢失经验；
//! - 每条反馈独立落账，可按租户/目标追溯权重变化原因。

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::{Store, now_ms};

pub const FEEDBACK_TARGET_MEMORY: &str = "memory";
pub const FEEDBACK_TARGET_SKILL: &str = "skill";
pub const FEEDBACK_TARGET_TEMPLATE: &str = "template";
pub const FEEDBACK_TARGET_CASE: &str = "case";

pub const FEEDBACK_OUTCOME_SUCCESS: &str = "success";
pub const FEEDBACK_OUTCOME_FAILURE: &str = "failure";

pub const SCORE_MIN: f64 = 0.1;
pub const SCORE_MAX: f64 = 5.0;
pub const FEEDBACK_DELTA_SUCCESS: f64 = 0.15;
pub const FEEDBACK_DELTA_FAILURE: f64 = -0.35;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentFeedback {
    pub seq: i64,
    pub task_code: String,
    pub round: i64,
    pub tenant_id: String,
    pub target_type: String,
    pub target_id: String,
    pub outcome: String,
    pub delta: f64,
    pub reason: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AgentFeedbackInput {
    pub task_code: String,
    pub round: i64,
    pub tenant_id: String,
    pub target_type: String,
    pub target_id: String,
    pub outcome: String,
    pub reason: String,
}

/// 反馈幅度：成功小幅提权、失败更大幅度降权（避免误导经验反复抢占上下文）。
pub fn feedback_delta(outcome: &str) -> f64 {
    if outcome == FEEDBACK_OUTCOME_SUCCESS {
        FEEDBACK_DELTA_SUCCESS
    } else {
        FEEDBACK_DELTA_FAILURE
    }
}

pub fn clamp_score(score: f64) -> f64 {
    score.clamp(SCORE_MIN, SCORE_MAX)
}

impl Store {
    pub fn save_agent_feedback(&self, input: AgentFeedbackInput) -> Result<AgentFeedback> {
        let now = now_ms();
        let target_type = match input.target_type.as_str() {
            FEEDBACK_TARGET_SKILL => FEEDBACK_TARGET_SKILL,
            FEEDBACK_TARGET_TEMPLATE => FEEDBACK_TARGET_TEMPLATE,
            FEEDBACK_TARGET_CASE => FEEDBACK_TARGET_CASE,
            _ => FEEDBACK_TARGET_MEMORY,
        };
        let outcome = if input.outcome == FEEDBACK_OUTCOME_SUCCESS {
            FEEDBACK_OUTCOME_SUCCESS
        } else {
            FEEDBACK_OUTCOME_FAILURE
        };
        let delta = feedback_delta(outcome);
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO agent_feedback(task_code, round, tenant_id, target_type,
                    target_id, outcome, delta, reason, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    input.task_code,
                    input.round,
                    input.tenant_id,
                    target_type,
                    input.target_id,
                    outcome,
                    delta,
                    input.reason,
                    now
                ],
            )?;
            Ok(AgentFeedback {
                seq: c.last_insert_rowid(),
                task_code: input.task_code,
                round: input.round,
                tenant_id: input.tenant_id,
                target_type: target_type.to_owned(),
                target_id: input.target_id,
                outcome: outcome.to_owned(),
                delta,
                reason: input.reason,
                created_ms: now,
            })
        })
    }

    /// 落账并按目标类型同步调整对应实体的 `score`；目标不存在时仅保留反馈记录。
    pub fn apply_agent_feedback(&self, input: AgentFeedbackInput) -> Result<AgentFeedback> {
        let target_type = input.target_type.clone();
        let target_id = input.target_id.clone();
        let feedback = self.save_agent_feedback(input)?;
        match target_type.as_str() {
            FEEDBACK_TARGET_SKILL => {
                let _ = self.adjust_agent_skill_score(&target_id, feedback.delta);
            }
            FEEDBACK_TARGET_TEMPLATE => {
                let _ = self.adjust_agent_plan_template_score(&target_id, feedback.delta);
            }
            FEEDBACK_TARGET_CASE => {
                let _ = self.adjust_agent_case_score(&target_id, feedback.delta);
            }
            _ => {
                let _ = self.adjust_agent_memory_score(&target_id, feedback.delta);
            }
        }
        Ok(feedback)
    }

    pub fn list_agent_feedback(
        &self,
        tenant_id: Option<&str>,
        target_type: Option<&str>,
        target_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentFeedback>> {
        self.with_conn(|c| {
            let mut sql = String::from(
                "SELECT seq, task_code, round, tenant_id, target_type, target_id,
                        outcome, delta, reason, created_ms
                 FROM agent_feedback WHERE 1=1",
            );
            let mut args: Vec<String> = Vec::new();
            if let Some(t) = tenant_id {
                sql.push_str(" AND (tenant_id = '' OR tenant_id = ?)");
                args.push(t.to_owned());
            }
            if let Some(kind) = target_type {
                sql.push_str(" AND target_type = ?");
                args.push(kind.to_owned());
            }
            if let Some(id) = target_id {
                sql.push_str(" AND target_id = ?");
                args.push(id.to_owned());
            }
            sql.push_str(" ORDER BY seq DESC LIMIT ?");
            args.push((limit.clamp(1, 500) as i64).to_string());
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(args.iter().map(|s| s.as_str())),
                |row| {
                    Ok(AgentFeedback {
                        seq: row.get(0)?,
                        task_code: row.get(1)?,
                        round: row.get(2)?,
                        tenant_id: row.get(3)?,
                        target_type: row.get(4)?,
                        target_id: row.get(5)?,
                        outcome: row.get(6)?,
                        delta: row.get(7)?,
                        reason: row.get(8)?,
                        created_ms: row.get(9)?,
                    })
                },
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }

    pub fn adjust_agent_memory_score(&self, id: &str, delta: f64) -> Result<Option<f64>> {
        self.with_conn(|c| {
            let current: Option<f64> = c
                .query_row("SELECT score FROM agent_memories WHERE id = ?1", [id], |r| r.get(0))
                .optional()?;
            let Some(next) = current.map(|s| clamp_score(s + delta)) else {
                return Ok(None);
            };
            c.execute(
                "UPDATE agent_memories SET score = ?1, updated_ms = ?2 WHERE id = ?3",
                rusqlite::params![next, now_ms(), id],
            )?;
            Ok(Some(next))
        })
    }

    pub fn adjust_agent_skill_score(&self, id: &str, delta: f64) -> Result<Option<f64>> {
        self.with_conn(|c| {
            let current: Option<f64> = c
                .query_row("SELECT score FROM agent_skills WHERE id = ?1 OR name = ?1", [id], |r| r.get(0))
                .optional()?;
            let Some(next) = current.map(|s| clamp_score(s + delta)) else {
                return Ok(None);
            };
            c.execute(
                "UPDATE agent_skills SET score = ?1, updated_ms = ?2 WHERE id = ?3 OR name = ?3",
                rusqlite::params![next, now_ms(), id],
            )?;
            Ok(Some(next))
        })
    }

    pub fn adjust_agent_plan_template_score(&self, id: &str, delta: f64) -> Result<Option<f64>> {
        self.with_conn(|c| {
            let current: Option<f64> = c
                .query_row("SELECT score FROM agent_plan_templates WHERE id = ?1", [id], |r| r.get(0))
                .optional()?;
            let Some(next) = current.map(|s| clamp_score(s + delta)) else {
                return Ok(None);
            };
            c.execute(
                "UPDATE agent_plan_templates SET score = ?1, updated_ms = ?2 WHERE id = ?3",
                rusqlite::params![next, now_ms(), id],
            )?;
            Ok(Some(next))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_memory_repo::{AgentMemoryInput, AgentSkillInput, MEMORY_SCOPE_GLOBAL};

    fn feedback(target_type: &str, target_id: &str, outcome: &str) -> AgentFeedbackInput {
        AgentFeedbackInput {
            task_code: "t-fb".into(),
            round: 1,
            tenant_id: String::new(),
            target_type: target_type.into(),
            target_id: target_id.into(),
            outcome: outcome.into(),
            reason: "test".into(),
        }
    }

    #[test]
    fn feedback_adjusts_scores_and_clamps() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.user_version().expect("version"), 13);
        store
            .save_agent_memory(AgentMemoryInput {
                id: "m1".into(),
                scope: MEMORY_SCOPE_GLOBAL.into(),
                tenant_id: String::new(),
                task_code: String::new(),
                kind: "lesson".into(),
                title: "SQLite 备份".into(),
                content: "先 WAL 检查点".into(),
                tags: vec!["sqlite".into()],
                score: 1.0,
            })
            .expect("mem");
        store
            .save_agent_skill(AgentSkillInput {
                id: "s1".into(),
                name: "backup".into(),
                description: "备份流程".into(),
                trigger_tags: vec!["sqlite".into()],
                steps: vec!["fs_read".into()],
                required_perms: "read".into(),
                risk: "low".into(),
                approval_required: true,
                source_task_code: "t-fb".into(),
                enabled: false,
            })
            .expect("skill");

        let fb = store
            .apply_agent_feedback(feedback(FEEDBACK_TARGET_MEMORY, "m1", FEEDBACK_OUTCOME_FAILURE))
            .expect("feedback");
        assert_eq!(fb.delta, FEEDBACK_DELTA_FAILURE);
        assert!((store.get_agent_memory("m1").unwrap().unwrap().score - 0.65).abs() < 1e-6);
        assert!((store.get_agent_skill("s1").unwrap().unwrap().score - 1.0).abs() < 1e-6);

        for _ in 0..30 {
            store
                .apply_agent_feedback(feedback(FEEDBACK_TARGET_MEMORY, "m1", FEEDBACK_OUTCOME_SUCCESS))
                .expect("feedback");
        }
        assert!((store.get_agent_memory("m1").unwrap().unwrap().score - SCORE_MAX).abs() < 1e-6);
        assert_eq!(store.list_agent_feedback(None, Some(FEEDBACK_TARGET_MEMORY), None, 50).unwrap().len(), 31);

        let fb = store
            .apply_agent_feedback(feedback(FEEDBACK_TARGET_SKILL, "s1", FEEDBACK_OUTCOME_FAILURE))
            .expect("skill feedback");
        assert!(fb.delta < 0.0);
        assert!((store.get_agent_skill("s1").unwrap().unwrap().score - 0.65).abs() < 1e-6);
    }
}
