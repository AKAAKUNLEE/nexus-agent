//! Runtime 门面（T6）：任务执行入口——计划审批 → 调度执行 → RESULT-BLOCK。
//!
//! 验收锚点（策划案 L174）：计划审批的拒绝与批准续跑双路径均留痕。
//! - 拒绝：`approval_requested` + `approval_decision(approved=false)` 审计
//!   + 任务置 `cancelled`（拒绝是用户意志，非执行故障，D7）；
//! - 批准：`approval_requested` + `approval_decision(approved=true)` 审计
//!   + 调度续跑至终态；
//! - 策略自动放行（Never / OnHighRisk 非高风险计划）：仅写决定审计
//!   （actor=`policy`），全程可追溯。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use nexus_core::{CancelRegistry, RunReport, Scheduler, SchedulerConfig};
use nexus_model::Router;
use nexus_protocol::{
    ApprovalPolicy, Budget, Constraints, PROTOCOL_VERSION, ResultBlock, ResultStatus, Role,
    SubTask, TaskCard, Usage,
};
use nexus_store::{
    AgentCase, AgentExperienceInput, AgentFeedback, AgentMemory, AgentPlanTemplate,
    AgentReflection, AgentReplan, AgentSkill, ChangeSet, ChangeSetInput, OUTCOME_FAILURE,
    PlanCandidate, RepoFile, Store,
};
use nexus_tools::ToolHost;
use serde_json::{Value, json};

use crate::agent_loop::{CodingAgentLoop, LoopContext, load_project_rules};
use crate::approval::{
    ApprovalDecision, ApprovalGate, ApprovalKind, ApprovalRequest, decide_with_audit,
    new_approval_code, policy_auto_approve, requires_approval,
};
use crate::budget::BudgetLedger;
use crate::clarify::{Clarification, analyze as clarify_goal, assumptions_brief};
use crate::codemap::context_summary;
use crate::config::RuntimeConfig;
use crate::critique::{AUDIT_EVIDENCE_CRITIQUE, check as critique_evidence};
use crate::error::{Result, RuntimeError};
use crate::executor::{RuntimeExecutor, TaskContext};
use crate::impact::{analyze as analyze_impact, change_set_id, select_changed_files};
use crate::planner::{
    AdaptiveOptions, DynamicPlanner, RepairDiagnosis, apply_round_feedback, distill_agent_case,
    distill_plan_template, failure_diagnosis, record_success_learning, review_rejected, short_hash,
    write_reflection,
};
use crate::roles::{RiskLevel, RoleTable, risk_of};

/// 自适应运行附加上下文（记忆注入、自修复诊断与策略）。
#[derive(Debug, Clone, Default)]
pub struct AdaptiveContext {
    pub memory_brief: String,
    pub repair_diagnosis: Option<String>,
    pub options: AdaptiveOptions,
}

/// 自适应运行结果：所有轮次、重规划账本、复用记忆与沉淀技能。
#[derive(Debug)]
pub struct AdaptiveOutcome {
    /// 自适应运行的稳定基础码（跨轮次共享，用于关联重规划账本）。
    pub base_code: String,
    /// 终态轮次的任务码。
    pub code: String,
    pub rounds: usize,
    pub status: ResultStatus,
    pub runs: Vec<RunOutcome>,
    pub replans: Vec<AgentReplan>,
    pub memories_used: Vec<AgentMemory>,
    pub skills_distilled: Vec<AgentSkill>,
    /// 每轮结构化自我反思账本（M9）。
    pub reflections: Vec<AgentReflection>,
    /// 成功后沉淀的候选计划模板（默认待审批启用，M9）。
    pub templates_distilled: Vec<AgentPlanTemplate>,
    /// 每轮经验反馈账本（M10：按成败反向调整记忆/技能/模板权重）。
    pub feedback: Vec<AgentFeedback>,
    /// 是否因反思质量停滞而提前停止重规划（M10）。
    pub stalled_early: bool,
    /// 模糊目标生成的澄清问题与显式假设（M11）。
    pub clarifications: Vec<Clarification>,
    /// 本轮沉淀的目标案例（成功或失败均可，M11）。
    pub cases_distilled: Vec<AgentCase>,
    /// 每轮多候选计划博弈的入选候选账本（M12）。
    pub candidates: Vec<PlanCandidate>,
    /// 假设-证据自批评检出的未决缺口（M12）。
    pub critique_gaps: Vec<String>,
    /// 本轮代码库上下文与变更影响/验证计划账本（M13）。
    pub change_sets: Vec<ChangeSet>,
}

/// 运行结果：调度报告 + 任务级 RESULT-BLOCK + 计划审批决定。
#[derive(Debug)]
pub struct RunOutcome {
    pub report: RunReport,
    pub result: ResultBlock,
    /// 计划审批决定；`None` = resume 路径（此前已批准，不再重复请求）。
    pub plan_approval: Option<ApprovalDecision>,
}

/// Runtime 门面：装配 store / router / tools / gate / 角色表。
pub struct Runtime {
    store: Arc<Store>,
    router: Arc<Router>,
    tools: Arc<ToolHost>,
    gate: Arc<dyn ApprovalGate>,
    roles: RoleTable,
    config: RuntimeConfig,
    /// 取消登记表（T8）：Runtime 常驻，使「取消任务」能在执行期间从外部线程生效。
    cancels: CancelRegistry,
}

impl Runtime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        router: Arc<Router>,
        tools: Arc<ToolHost>,
        gate: Arc<dyn ApprovalGate>,
        roles: RoleTable,
        config: RuntimeConfig,
    ) -> Self {
        // 工作区根归一化（沙箱挂载根；不存在时保留原值，工具调用期再报错）。
        let mut config = config;
        config.workspace_root = std::fs::canonicalize(&config.workspace_root)
            .unwrap_or_else(|_| config.workspace_root.clone());
        Self {
            store,
            router,
            tools,
            gate,
            roles,
            config,
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 请求取消任务（T8）：停止认领新子任务、pending 转 cancelled，在途 worker 收尾。
    ///
    /// 取消标志存在 Runtime 常驻的登记表里并注入调度器，因此**跨多次执行调用生效**；
    /// 对已终结的任务置标志无副作用（调度器不会再认领工作）。
    pub fn request_cancel(&self, code: &str) {
        self.cancel_flag(code).store(true, Ordering::SeqCst);
    }

    fn cancel_flag(&self, code: &str) -> Arc<AtomicBool> {
        let mut map = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(code.to_string())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone()
    }

    /// 执行任务卡：落库 → 计划审批 → 调度执行 → RESULT-BLOCK。
    pub fn run(&self, card: &TaskCard) -> Result<RunOutcome> {
        self.run_with(card, &AdaptiveContext::default())
    }

    fn run_with(&self, card: &TaskCard, extra: &AdaptiveContext) -> Result<RunOutcome> {
        self.store.insert_task(card)?; // 含协议校验（版本/编码/DAG/预算）
        let approval = self.approve_plan(card)?;
        if !approval.approved {
            // D7：拒绝 → 任务置 cancelled（审批双审计已由 decide_with_audit 写入）。
            self.store.set_task_status(&card.code, "cancelled")?;
            return Err(RuntimeError::PlanRejected(
                approval
                    .reason
                    .unwrap_or_else(|| "rejected by approver".to_owned()),
            ));
        }
        self.execute(card, Some(approval), extra)
    }

    /// 断点续跑：跳过计划审批（此前已批准），工具级/预算门禁保留。
    pub fn resume(&self, code: &str) -> Result<RunOutcome> {
        let card = self.store.get_task(code)?;
        self.execute(&card, None, &AdaptiveContext::default())
    }

    /// 自适应执行（M8）：自然语言目标 → 动态规划 → 执行 → 失败/评审自修复，
    /// 有界重规划；产出记忆/经验复用与待审批技能候选。
    ///
    /// 安全边界：每轮生成的新任务卡仍完整经过协议校验、计划审批、角色权限位
    /// 和工具级审批；技能沉淀默认 `enabled=false`，不自动获得权限。
    pub fn run_adaptive(
        &self,
        goal: &str,
        constraints: Constraints,
        approval_policy: ApprovalPolicy,
        options: &AdaptiveOptions,
    ) -> Result<AdaptiveOutcome> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let base_code = options.base_code.clone().unwrap_or_else(|| {
            format!("adaptive-{}", short_hash(&format!("{goal}:{stamp}")))
        });
        let planner = DynamicPlanner::new(Some(self.store.clone()), Some(self.router.clone()));
        let mut runs = Vec::new();
        let mut replans = Vec::new();
        let mut reflections: Vec<AgentReflection> = Vec::new();
        let mut templates_distilled = Vec::new();
        let mut feedback = Vec::new();
        let mut stalled_early = false;
        let mut cases_distilled = Vec::new();
        let mut candidates = Vec::new();
        let mut critique_gaps = Vec::new();
        let mut change_sets = Vec::new();
        let wants_coding = options.coding_loop && crate::coding::is_coding_goal(goal);
        // M13：仅对研发类目标建立本地 RepoMap 并注入项目上下文（只读、无外网）。
        let repo_files: Vec<RepoFile> = if options.repo_context && wants_coding {
            let indexed = crate::codemap::index_workspace(&self.config.workspace_root, &options.tenant_id);
            let count = indexed.len();
            let saved = self
                .store
                .save_repo_files(&indexed)
                .unwrap_or_default();
            let _ = self.store.append_audit(
                "adaptive.repo_map",
                Some(&base_code),
                None,
                Some("planner"),
                &json!({
                    "root": self.config.workspace_root.to_string_lossy(),
                    "files": count,
                    "indexed": saved.len(),
                }),
            );
            saved
        } else {
            Vec::new()
        };
        let repo_brief = if repo_files.is_empty() {
            String::new()
        } else {
            format!("[代码库 RepoMap]\n{}\n", context_summary(&repo_files, 1800))
        };
        let clarifications = if options.clarify_goals {
            clarify_goal(goal)
        } else {
            Vec::new()
        };
        if !clarifications.is_empty() {
            let _ = self.store.append_audit(
                "adaptive.clarify",
                Some(&base_code),
                None,
                Some("planner"),
                &json!({
                    "goal": goal,
                    "clarifications": clarifications.iter().map(|c| json!({
                        "question": c.question, "assumption": c.assumption
                    })).collect::<Vec<_>>(),
                }),
            );
        }
        let assumption_text = assumptions_brief(&clarifications);
        let mut diagnosis: Option<RepairDiagnosis> = None;
        let mut review_rounds = 0u8;
        let total_rounds = 1 + options.max_replans as usize;

        for round in 1..=total_rounds {
            let code = if round == 1 {
                base_code.clone()
            } else {
                format!("{base_code}-r{round}")
            };
            let hints = planner.hints(goal, options);
            // M14：编码类目标不再构建/派发 DAG，直接进入目标驱动的迭代循环；
            // 非编码目标维持原动态规划 → DAG 调度路径。
            let coding_mode = wants_coding;
            let (strategy, card) = if coding_mode {
                ("agent_loop".to_owned(), None)
            } else {
                let choice = planner.select_plan(
                    goal,
                    &code,
                    round as i64,
                    constraints.clone(),
                    approval_policy,
                    diagnosis.as_ref(),
                    &hints,
                    options.allow_llm_plan && round == 1,
                    options,
                );
                let mut card = choice.card;
                if let Ok(saved) = self.store.save_plan_candidates(&choice.candidates) {
                    candidates.extend(saved.into_iter().filter(|c| c.selected));
                }
                let _ = self.store.append_audit(
                    "adaptive.plan_select",
                    Some(&code),
                    None,
                    Some("planner"),
                    &json!({
                        "round": round,
                        "strategy": choice.strategy,
                        "candidates": choice.candidates.iter().map(|c| json!({
                            "strategy": c.strategy, "score": c.score,
                            "selected": c.selected, "reasons": c.reasons,
                            "steps": c.dag.as_array().map(|a| a.len()).unwrap_or(0),
                        })).collect::<Vec<_>>(),
                    }),
                );
                card.constraints = constraints.clone();
                card.approval_policy = approval_policy;
                (choice.strategy, Some(card))
            };
            let mut round_impact: Option<crate::impact::ImpactReport> = None;
            if wants_coding && !repo_files.is_empty() {
                let target_files = select_changed_files(&repo_files, goal, 3);
                let impact = analyze_impact(&repo_files, &target_files);
                if !impact.changed.is_empty() {
                    let id = change_set_id(&code, round as i64, &impact.changed);
                    if let Ok(saved) = self.store.save_change_set(&ChangeSetInput {
                        id: id.clone(),
                        task_code: code.clone(),
                        round: round as i64,
                        files: impact.changed.clone(),
                        impact: impact.impacted.clone(),
                        verification: impact.verification.clone(),
                        status: "planned".to_owned(),
                        tenant_id: options.tenant_id.clone(),
                    }) {
                        change_sets.push(saved);
                    }
                    let _ = self.store.append_audit(
                        "adaptive.coding_context",
                        Some(&code),
                        None,
                        Some("planner"),
                        &json!({
                            "round": round,
                            "change_set": id,
                            "changed": impact.changed,
                            "impacted": impact.impacted,
                            "verification": impact.verification,
                            "reasons": impact.reasons,
                        }),
                    );
                    round_impact = Some(impact);
                }
            }
            let verification_brief = round_impact.as_ref().map(|r| {
                let impacted = if r.impacted.is_empty() {
                    "-".to_owned()
                } else {
                    r.impacted.join(", ")
                };
                let verification = if r.verification.is_empty() {
                    "-".to_owned()
                } else {
                    r.verification.join(" ; ")
                };
                format!(
                    "[变更影响与验证计划]\n改动: {}\n影响: {impacted}\n优先验证: {verification}\n",
                    r.changed.join(", "),
                )
            }).unwrap_or_default();
            let brief = format!("{assumption_text}{repo_brief}{verification_brief}{}", hints.brief(1200));
            let mut diagnosis_text = diagnosis
                .as_ref()
                .map(|d| format!("{}: {}", d.trigger, d.reason));
            if options.reflect && let Some(last) = reflections.last() {
                let prefix = diagnosis_text.as_deref().unwrap_or("");
                diagnosis_text = Some(format!(
                    "{prefix}\n[自我反思] {}（质量 {:.2}）",
                    last.lesson, last.quality
                ));
            }
            let extra = AdaptiveContext {
                memory_brief: brief.clone(),
                repair_diagnosis: diagnosis_text,
                options: options.clone(),
            };
            let _ = self.store.append_audit(
                "adaptive.plan",
                Some(&code),
                None,
                Some("planner"),
                &json!({
                    "goal": goal,
                    "round": round,
                    "strategy": strategy,
                    "trigger": diagnosis.as_ref().map(|d| d.trigger.as_str()).unwrap_or("goal"),
                    "reason": diagnosis.as_ref().map(|d| d.reason.as_str()).unwrap_or(""),
                    "dag": card.as_ref().map(|c| c.dag.iter().map(|st| json!({
                        "id": st.id, "role": st.role, "depends_on": st.depends_on
                    })).collect::<Vec<_>>()).unwrap_or_default(),
                    "memories": hints.memories.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
                    "skills": hints.skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                    "templates": hints.templates.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                    "cases": hints.cases.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
                    "assumptions": clarifications.iter().map(|c| c.assumption.clone()).collect::<Vec<_>>(),
                }),
            );

            let outcome = if coding_mode {
                // M14：编码目标走目标驱动的迭代循环（感知→决策→编辑/执行→验证→自修→证据复核），
                // 不再构建/派发 DAG；计划审批改由 approve_goal 以编码智能体授权集风险评估。
                self.run_agent_loop(
                    &code, goal, &constraints, approval_policy, &extra,
                    &repo_brief, &verification_brief,
                )?
            } else {
                let card_ref = card.as_ref().expect("dag mode card");
                self.run_with(card_ref, &extra)?
            };
            let run_status = outcome.result.status;
            runs.push(outcome);
            let report = &runs.last().expect("just pushed").report;
            // 计划快照：DAG 路径存任务卡；编码循环路径存目标与策略（无 DAG 结构）。
            let plan_snapshot: Value = card
                .as_ref()
                .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
                .unwrap_or_else(|| json!({"goal": goal, "strategy": "agent_loop"}));
            // 编码循环路径：合成单步卡仅用于案例/模板蒸馏（不入库、不参与调度）。
            let loop_card = agent_loop_card(&code, goal, &constraints, approval_policy);
            let distill_card: &TaskCard = card.as_ref().unwrap_or(&loop_card);
            // 编码循环内部已自行完成 REVIEW 复核与自修，外层不再重复评审。
            let review_rejection = if run_status == ResultStatus::Done && !coding_mode {
                review_rejected(&self.store, &code)
            } else {
                None
            };
            if let Some(ref impact) = round_impact {
                let id = change_set_id(&code, round as i64, &impact.changed);
                let status = if run_status == ResultStatus::Done && review_rejection.is_none() {
                    "completed"
                } else {
                    "failed"
                };
                if let Ok(updated) = self.store.save_change_set(&ChangeSetInput {
                    id: id.clone(),
                    task_code: code.clone(),
                    round: round as i64,
                    files: impact.changed.clone(),
                    impact: impact.impacted.clone(),
                    verification: impact.verification.clone(),
                    status: status.to_owned(),
                    tenant_id: options.tenant_id.clone(),
                }) && let Some(entry) = change_sets.iter_mut().find(|c| c.id == id)
                {
                    *entry = updated;
                }
            }
            let tool_corrections = self
                .store
                .query_audit(Some(&code), Some("tool.self_correct"), 500)
                .map(|v| v.len())
                .unwrap_or(0);
            if options.reflect
                && let Some(refl) = write_reflection(
                    &self.store,
                    &code,
                    round as i64,
                    goal,
                    report.done,
                    report.total,
                    report.failed,
                    replans.len(),
                    tool_corrections,
                    review_rejection.as_deref(),
                    &[],
                )
            {
                let _ = self.store.append_audit(
                    "adaptive.reflection",
                    Some(&code),
                    None,
                    Some("runtime"),
                    &json!({
                        "round": round,
                        "verdict": refl.verdict,
                        "quality": refl.quality,
                        "findings": refl.findings,
                        "lesson": refl.lesson,
                    }),
                );
                reflections.push(refl);
            }

            // 经验反馈（M10）：按本轮成败升降参与检索的记忆/技能/模板权重。
            let round_success = run_status == ResultStatus::Done && review_rejection.is_none();
            let feedback_reason = review_rejection
                .as_deref()
                .unwrap_or(if round_success { "达成目标" } else { "本轮未达成目标" });
            let round_feedback = apply_round_feedback(
                &self.store,
                &code,
                round as i64,
                options,
                &hints,
                round_success,
                feedback_reason,
            );
            if !round_feedback.is_empty() {
                let _ = self.store.append_audit(
                    "adaptive.feedback",
                    Some(&code),
                    None,
                    Some("runtime"),
                    &json!({
                        "round": round,
                        "outcome": if round_success { "success" } else { "failure" },
                        "targets": round_feedback.iter().map(|f| json!({
                            "type": f.target_type, "id": f.target_id, "delta": f.delta
                        })).collect::<Vec<_>>(),
                    }),
                );
                feedback.extend(round_feedback);
            }

            // 停滞早停（M10）：连续两轮反思均未达成且质量几乎无提升时，
            // 提前结束重规划（只收缩轮次，绝不突破 max_replans 上限）。
            if options.stall_early_stop
                && round < total_rounds
                && reflections.len() >= 2
                && let (Some(prev), Some(last)) =
                    (reflections.get(reflections.len() - 2), reflections.last())
                && prev.verdict != nexus_store::REFLECTION_VERDICT_SUCCESS
                && last.verdict != nexus_store::REFLECTION_VERDICT_SUCCESS
                && (last.quality - prev.quality).abs() < 0.02
            {
                stalled_early = true;
                let _ = self.store.append_audit(
                    "adaptive.exhausted",
                    Some(&code),
                    None,
                    Some("runtime"),
                    &json!({
                        "round": round,
                        "reason": "stall",
                        "quality": last.quality,
                        "prev_quality": prev.quality,
                    }),
                );
                if let Some(c) = distill_agent_case(
                    &self.store, goal, distill_card, &clarifications, options, false,
                    &format!("停滞早停：{}", last.lesson),
                ) {
                    cases_distilled.push(c);
                }
                return Ok(AdaptiveOutcome {
                    base_code: base_code.clone(),
                    code,
                    rounds: round,
                    status: ResultStatus::Failed,
                    runs,
                    replans,
                    memories_used: hints.memories,
                    skills_distilled: Vec::new(),
                    reflections,
                    templates_distilled,
                    feedback,
                    stalled_early,
                    clarifications,
                    cases_distilled,
                    candidates: candidates.clone(),
critique_gaps: critique_gaps.clone(),
change_sets: change_sets.clone(),
                });
            }

            // 假设-证据自批评（M12）：交付文本出现未决标记或显式假设缺少证据覆盖时，
            // 触发一次有界复核；仍受总轮次上限与完整审批门禁约束。
            if options.evidence_critique && round_success {
                // 编码循环路径无子任务账本，语料取本轮循环交付文本。
                let critique = if coding_mode {
                    let text = runs.last().map(|r| r.result.summary.clone()).unwrap_or_default();
                    crate::critique::check_texts(&text, &clarifications)
                } else {
                    critique_evidence(&self.store, &code, &clarifications)
                };
                let _ = self.store.append_audit(
                    AUDIT_EVIDENCE_CRITIQUE,
                    Some(&code),
                    None,
                    Some("runtime"),
                    &json!({
                        "round": round,
                        "verdict": critique.verdict,
                        "gaps": critique.gaps,
                        "checked_assumptions": critique.checked_assumptions,
                    }),
                );
                if critique.verdict == "gap" && round < total_rounds {
                    critique_gaps.extend(critique.gaps.clone());
                    let reason = critique.gaps.join("; ");
                    self.save_failure_experience(goal, &code, "critique", &reason);
                    diagnosis = Some(RepairDiagnosis {
                        trigger: "critique".to_owned(),
                        round: round as i64,
                        reason: reason.clone(),
                        failed_subtasks: vec!["evidence".to_owned()],
                    });
                    replans.push(self.store.save_agent_replan(
                        &base_code, round as i64, "critique", &reason, &plan_snapshot,
                    )?);
                    continue;
                }
            }

            if run_status == ResultStatus::Done {
                match review_rejection {
                    None => {
                        let used_tools = self.used_tools(&code);
                        let skills = record_success_learning(&self.store, goal, &code, options, &used_tools);
                        if let Some(tpl) = hints.templates.first() {
                            let _ = self.store.record_agent_plan_template_success(&tpl.id);
                        }
                        if let Some(tpl) = distill_plan_template(&self.store, goal, distill_card, options) {
                            templates_distilled.push(tpl);
                        }
                        if let Some(c) = distill_agent_case(
                            &self.store,
                            goal,
                            distill_card,
                            &clarifications,
                            options,
                            true,
                            reflections.last().map(|r| r.lesson.as_str()).unwrap_or("达成目标"),
                        ) {
                            cases_distilled.push(c);
                        }
                        let _ = self.store.append_audit(
                            "adaptive.done",
                            Some(&code),
                            None,
                            Some("runtime"),
                            &json!({
                                "round": round,
                                "skills_distilled": skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                                "templates_distilled": templates_distilled.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
                                "cases_distilled": cases_distilled.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
                            }),
                        );
                        return Ok(AdaptiveOutcome {
                            base_code: base_code.clone(),
                            code,
                            rounds: round,
                            status: ResultStatus::Done,
                            runs,
                            replans,
                            memories_used: hints.memories,
                            skills_distilled: skills,
                            reflections,
                            templates_distilled,
                            feedback,
                            stalled_early,
                            clarifications,
                            cases_distilled,
                            candidates: candidates.clone(),
        critique_gaps: critique_gaps.clone(),
        change_sets: change_sets.clone(),
                        });
                    }
                    Some(rejection) if review_rounds < options.max_review_rounds => {
                        review_rounds += 1;
                        self.save_failure_experience(goal, &code, "review", &rejection);
                        diagnosis = Some(RepairDiagnosis {
                            trigger: "review".to_owned(),
                            round: round as i64,
                            reason: rejection.clone(),
                            failed_subtasks: vec!["review".to_owned()],
                        });
                        replans.push(self.store.save_agent_replan(
                            &base_code, round as i64, "review", &rejection, &plan_snapshot,
                        )?);
                    }
                    Some(rejection) => {
                        let _ = self.store.append_audit(
                            "adaptive.exhausted",
                            Some(&code),
                            None,
                            Some("runtime"),
                            &json!({"round": round, "reason": rejection}),
                        );
                        if let Some(c) = distill_agent_case(
                            &self.store, goal, distill_card, &clarifications, options, false, &rejection,
                        ) {
                            cases_distilled.push(c);
                        }
                        return Ok(AdaptiveOutcome {
                            base_code: base_code.clone(),
                            code,
                            rounds: round,
                            status: ResultStatus::Failed,
                            runs,
                            replans,
                            memories_used: hints.memories,
                            skills_distilled: Vec::new(),
                            reflections,
                            templates_distilled,
                            feedback,
                            stalled_early,
                            clarifications,
                            cases_distilled,
                            candidates: candidates.clone(),
        critique_gaps: critique_gaps.clone(),
        change_sets: change_sets.clone(),
                        });
                    }
                }
            } else {
                let failed = failure_diagnosis(&self.store, &code);
                let reason = if !failed.is_empty() {
                    failed.join("; ")
                } else if let Some(err) = runs.last().and_then(|r| r.result.error.as_deref()) {
                    err.to_owned()
                } else {
                    format!("{} subtask(s) failed", runs.last().map(|r| r.report.failed).unwrap_or(0))
                };
                self.save_failure_experience(goal, &code, "failure", &reason);
                diagnosis = Some(RepairDiagnosis {
                    trigger: "failure".to_owned(),
                    round: round as i64,
                    reason: reason.clone(),
                    failed_subtasks: failed,
                });
                replans.push(self.store.save_agent_replan(
                    &base_code, round as i64, "failure", &reason, &plan_snapshot,
                )?);
            }
        }
        let last_card = runs
            .last()
            .and_then(|_| self.store.get_task(&base_code).ok())
            // 编码循环路径不入库任务卡（无 DAG 结构），回退为合成单步卡供案例蒸馏。
            .or_else(|| Some(agent_loop_card(&base_code, goal, &constraints, approval_policy)));
        if let Some(card) = last_card
            && let Some(c) = distill_agent_case(
                &self.store, goal, &card, &clarifications, options, false, "重规划预算耗尽",
            )
        {
            cases_distilled.push(c);
        }
        Ok(AdaptiveOutcome {
            base_code: base_code.clone(),
            code: base_code,
            rounds: runs.len(),
            status: ResultStatus::Failed,
            runs,
            replans,
            memories_used: Vec::new(),
            skills_distilled: Vec::new(),
            reflections,
            templates_distilled,
            feedback,
            stalled_early,
            clarifications,
            cases_distilled,
            candidates: candidates.clone(),
            critique_gaps: critique_gaps.clone(),
            change_sets: change_sets.clone(),
        })
    }

    fn save_failure_experience(&self, goal: &str, code: &str, trigger: &str, diagnostic: &str) {
        let _ = self.store.save_agent_experience(AgentExperienceInput {
            id: format!("exp-fail-{code}"),
            task_code: code.to_owned(),
            goal: goal.to_owned(),
            role: trigger.to_owned(),
            outcome: OUTCOME_FAILURE.to_owned(),
            diagnostic: diagnostic.to_owned(),
            lesson: format!("触发 {trigger} 自修复：{diagnostic}"),
            tags: crate::planner::keyword_tags(goal),
        });
    }

    fn used_tools(&self, code: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = self.store.query_audit(Some(code), Some("tool_call"), 500) {
            for e in entries {
                let ok = e.payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if ok
                    && let Some(tool) = e.payload.get("tool").and_then(Value::as_str)
                    && !out.iter().any(|t| t == tool)
                {
                    out.push(tool.to_owned());
                }
            }
        }
        out
    }

    fn execute(
        &self,
        card: &TaskCard,
        plan_approval: Option<ApprovalDecision>,
        extra: &AdaptiveContext,
    ) -> Result<RunOutcome> {
        let budgets: HashMap<String, Budget> = card
            .dag
            .iter()
            .map(|st| (st.id.clone(), st.budget))
            .collect();
        let ledger = Arc::new(BudgetLedger::new());
        let executor = RuntimeExecutor::new(
            self.router.clone(),
            self.tools.clone(),
            Some(self.store.clone()),
            self.gate.clone(),
            self.roles.clone(),
            budgets,
            ledger.clone(),
            self.config.clone(),
            TaskContext {
                task_code: card.code.clone(),
                goal: card.goal.clone(),
                privacy: card.constraints.privacy,
                approval_policy: card.approval_policy,
                constraints: card.constraints.clone(),
                memory_brief: extra.memory_brief.clone(),
                repair_diagnosis: extra.repair_diagnosis.clone(),
                adaptive: extra.options.clone(),
            },
        );
        // 注入常驻取消登记表：壳层可在执行期间随时请求取消（T8）。
        let scheduler = Scheduler::with_cancels(
            self.store.clone(),
            SchedulerConfig::default(),
            Arc::clone(&self.cancels),
        );
        let report = scheduler.run_task(&card.code, &executor)?;

        let total = ledger.total();
        let status = match report.status.as_str() {
            "done" => ResultStatus::Done,
            "cancelled" => ResultStatus::Cancelled,
            _ => ResultStatus::Failed,
        };
        let error = match status {
            ResultStatus::Failed => Some(format!("{} subtask(s) failed", report.failed)),
            ResultStatus::Cancelled => Some(format!("{} subtask(s) cancelled", report.cancelled)),
            ResultStatus::Done => None,
        };
        let result = ResultBlock {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: card.code.clone(),
            status,
            summary: format!(
                "{} subtask(s): {} done, {} failed, {} cancelled",
                report.total, report.done, report.failed, report.cancelled
            ),
            artifacts: Vec::new(),
            usage: Usage {
                tokens_in: total.tokens_in,
                tokens_out: total.tokens_out,
                cost_micros: total.cost_micros,
                elapsed_ms: report.elapsed_ms,
            },
            error,
        };
        Ok(RunOutcome {
            report,
            result,
            plan_approval,
        })
    }

    /// 目标审批（M14 编码循环路径，无 DAG）：计划风险 = 编码智能体授权集
    /// （Executor：读/写/执行）的风险级别，走与 DAG 路径等价的审批双审计。
    fn approve_goal(&self, code: &str, goal: &str, approval_policy: ApprovalPolicy) -> Result<ApprovalDecision> {
        let policy = self.roles.get(Role::Executor);
        let plan_risk = risk_of(policy.permissions);
        let req = ApprovalRequest {
            code: new_approval_code(),
            kind: ApprovalKind::Plan,
            task_code: code.to_owned(),
            subtask_id: None,
            risk: plan_risk,
            tool: None,
            detail: json!({
                "goal": goal,
                "approval_policy": serde_json::to_value(approval_policy).unwrap_or(Value::Null),
                "mode": "agent_loop",
                "permissions": serde_json::to_value(policy.permissions).unwrap_or(Value::Null),
            }),
        };
        if !requires_approval(approval_policy, plan_risk) {
            return Ok(policy_auto_approve(Some(self.store.as_ref()), &req));
        }
        Ok(decide_with_audit(
            &*self.gate,
            Some(self.store.as_ref()),
            &req,
        ))
    }

    /// 编码智能体迭代循环执行（M14）：目标 → 目标审批 → `CodingAgentLoop` →
    /// 映射为 `RunOutcome`。循环内部完成感知→决策→编辑/执行→验证→自修→证据复核，
    /// 映射结果供外层 M8–M13 智能层（反思/反馈/蒸馏/影响分析）复用。
    #[allow(clippy::too_many_arguments)]
    fn run_agent_loop(
        &self,
        code: &str,
        goal: &str,
        constraints: &Constraints,
        approval_policy: ApprovalPolicy,
        extra: &AdaptiveContext,
        repo_brief: &str,
        verification_brief: &str,
    ) -> Result<RunOutcome> {
        let approval = self.approve_goal(code, goal, approval_policy)?;
        if !approval.approved {
            // D7：拒绝是用户意志（审批双审计已由 decide_with_audit 写入）。
            let _ = self.store.set_task_status(code, "cancelled");
            return Err(RuntimeError::PlanRejected(
                approval
                    .reason
                    .clone()
                    .unwrap_or_else(|| "rejected by approver".to_owned()),
            ));
        }
        let ledger = Arc::new(BudgetLedger::new());
        let agent = CodingAgentLoop::new(
            self.router.clone(),
            self.tools.clone(),
            Some(self.store.clone()),
            self.gate.clone(),
            self.roles.clone(),
            ledger.clone(),
            self.config.clone(),
        );
        let ctx = LoopContext {
            task_code: code.to_owned(),
            goal: goal.to_owned(),
            constraints: constraints.clone(),
            privacy: constraints.privacy,
            approval_policy,
            memory_brief: extra.memory_brief.clone(),
            repo_brief: repo_brief.to_owned(),
            rules_brief: load_project_rules(&self.config.workspace_root),
            verification_brief: verification_brief.to_owned(),
            repair_diagnosis: extra.repair_diagnosis.clone(),
            coding_goal: true,
            options: extra.options.clone(),
            cancel_flag: Some(self.cancel_flag(code)),
        };
        let outcome = agent.run(&ctx)?;
        let _ = self.store.append_audit(
            "adaptive.agent_loop",
            Some(code),
            None,
            Some("runtime"),
            &json!({
                "rounds": outcome.rounds.len(),
                "status": serde_json::to_value(outcome.status).unwrap_or(Value::Null),
                "changed_files": outcome.changed_files.iter().cloned().collect::<Vec<_>>(),
                "verification": {
                    "ran": outcome.verification.ran,
                    "passed": outcome.verification.passed,
                    "commands": outcome.verification.commands,
                },
                "elapsed_ms": outcome.elapsed_ms,
            }),
        );
        let total = outcome.rounds.len();
        let done = outcome.rounds.iter().filter(|r| r.status == ResultStatus::Done).count();
        let failed = outcome.rounds.iter().filter(|r| r.status == ResultStatus::Failed).count();
        let cancelled = outcome.rounds.iter().filter(|r| r.status == ResultStatus::Cancelled).count();
        let report = RunReport {
            task_code: code.to_owned(),
            status: match outcome.status {
                ResultStatus::Done => "done".to_owned(),
                ResultStatus::Cancelled => "cancelled".to_owned(),
                ResultStatus::Failed => "failed".to_owned(),
            },
            total,
            done,
            failed,
            cancelled,
            attempts_total: total as u64,
            elapsed_ms: outcome.elapsed_ms,
        };
        let result = ResultBlock {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: code.to_owned(),
            status: outcome.status,
            summary: outcome.summary,
            artifacts: outcome.artifacts,
            usage: outcome.usage,
            error: outcome.error,
        };
        Ok(RunOutcome {
            report,
            result,
            plan_approval: Some(approval),
        })
    }

    /// 计划审批（D3 策略映射 + 留痕）。计划风险 = 所有子任务角色风险的最高级。
    fn approve_plan(&self, card: &TaskCard) -> Result<ApprovalDecision> {
        let plan_risk = card
            .dag
            .iter()
            .map(|st| self.roles.risk_of_role(st.role))
            .max()
            .unwrap_or(RiskLevel::Low);
        let req = ApprovalRequest {
            code: new_approval_code(),
            kind: ApprovalKind::Plan,
            task_code: card.code.clone(),
            subtask_id: None,
            risk: plan_risk,
            tool: None,
            detail: plan_summary(card, &self.roles),
        };
        if !requires_approval(card.approval_policy, plan_risk) {
            return Ok(policy_auto_approve(Some(self.store.as_ref()), &req));
        }
        Ok(decide_with_audit(
            &*self.gate,
            Some(self.store.as_ref()),
            &req,
        ))
    }
}

/// 计划摘要（审批明细）：目标 + 策略 + 各子任务角色/依赖/风险/预算。
fn plan_summary(card: &TaskCard, roles: &RoleTable) -> Value {
    json!({
        "goal": card.goal,
        "approval_policy": serde_json::to_value(card.approval_policy).unwrap_or(Value::Null),
        "privacy": serde_json::to_value(card.constraints.privacy).unwrap_or(Value::Null),
        "subtasks": card.dag.iter().map(|st| json!({
            "id": st.id,
            "role": serde_json::to_value(st.role).unwrap_or(Value::Null),
            "depends_on": st.depends_on,
            "risk": risk_of(roles.get(st.role).permissions).as_str(),
            "budget": {
                "max_tokens": st.budget.max_tokens,
                "max_cost_micros": st.budget.max_cost_micros,
                "max_retries": st.budget.max_retries,
            },
        })).collect::<Vec<_>>(),
    })
}

/// 编码循环路径的合成单步卡：仅用于案例/模板蒸馏的结构化记录，
/// 不入库、不参与调度（协议校验拒绝空 DAG，编码循环本就无 DAG 结构）。
fn agent_loop_card(code: &str, goal: &str, constraints: &Constraints, approval_policy: ApprovalPolicy) -> TaskCard {
    TaskCard {
        protocol_version: PROTOCOL_VERSION.to_owned(),
        code: code.to_owned(),
        goal: goal.to_owned(),
        dag: vec![SubTask {
            id: "agent_loop".to_owned(),
            role: Role::Executor,
            depends_on: vec![],
            input: goal.to_owned(),
            budget: Budget::default(),
        }],
        constraints: constraints.clone(),
        approval_policy,
        context_refs: vec![],
    }
}
