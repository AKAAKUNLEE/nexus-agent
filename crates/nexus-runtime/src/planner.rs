//! 自适应规划器与自修复诊断（M8-B）。
//!
//! 设计边界（面向「更聪明」但不放松安全）：
//! - 从自然语言目标生成 `TASK-CARD/v1`：优先由当前隐私链内的模型输出 DAG JSON，
//!   解析/校验失败则退回确定性启发式分解，保证离线可用且绝不越隐私链；
//! - 失败/评审不通过时，从子任务账本提取错误诊断并喂回重规划；
//! - 所有重规划生成的 DAG 仍走原本的计划审批、角色权限位与工具审批门禁；
//! - 检索本地记忆/经验/技能并注入子任务输入，不因记忆复用引入出网。

use std::sync::Arc;

use nexus_model::{ChatMessage, ChatRequest, Router};
use nexus_protocol::{
    ApprovalPolicy, Constraints, PROTOCOL_VERSION, Privacy, Role, SubTask, TaskCard, validate,
};
use nexus_store::{
    AgentCase, AgentCaseInput, AgentExperience, AgentFeedback, AgentFeedbackInput, AgentMemory,
    AgentPlanTemplate, AgentPlanTemplateInput, AgentReflection, AgentSkill, CASE_OUTCOME_FAILURE,
    CASE_OUTCOME_SUCCESS, CASE_SCOPE_TENANT, FEEDBACK_OUTCOME_FAILURE, FEEDBACK_OUTCOME_SUCCESS,
    FEEDBACK_TARGET_CASE, FEEDBACK_TARGET_MEMORY, FEEDBACK_TARGET_SKILL,
    FEEDBACK_TARGET_TEMPLATE, MEMORY_SCOPE_TASK, OUTCOME_SUCCESS, PlanCandidateInput,
    REFLECTION_VERDICT_FAILURE, REFLECTION_VERDICT_PARTIAL, REFLECTION_VERDICT_SUCCESS, Store,
    TEMPLATE_SCOPE_GLOBAL, TEMPLATE_SCOPE_TENANT,
};
use serde_json::{Value, json};

/// 自适应执行策略（有界自修复，避免无限重规划烧预算）。
#[derive(Debug, Clone)]
pub struct AdaptiveOptions {
    /// 允许的最大重规划轮次（总轮次 = 1 + max_replans）。
    pub max_replans: u8,
    /// 评审不通过允许的最大返工轮次。
    pub max_review_rounds: u8,
    /// 是否允许模型在隐私链内生成 DAG（false = 强制确定性启发式规划）。
    pub allow_llm_plan: bool,
    /// 检索并注入记忆/经验/技能。
    pub inject_memory: bool,
    /// 自一致性候选数（1 = 关闭；>1 时最终答复由多候选择优）。
    pub self_consistency: u8,
    /// 工具调用失败时是否回喂诊断提示让模型自纠错。
    pub tool_self_correct: bool,
    /// 成功后是否从轨迹沉淀候选技能（始终待审批，不自动启用）。
    pub distill_skills: bool,
    /// 是否检索并复用经审批启用的计划模板（M9）。
    pub reuse_templates: bool,
    /// 是否每轮生成结构化自我反思（M9）。
    pub reflect: bool,
    /// 成功后是否沉淀候选计划模板（默认禁用，须显式审批启用）。
    pub distill_templates: bool,
    /// 是否按任务成败反向调整记忆/技能/模板权重（M10）。
    pub feedback_weighting: bool,
    /// 是否在工具执行前做参数有效性预判（M10）。
    pub preflight_tools: bool,
    /// 连续两轮反思质量停滞时提前停止重规划（M10，只收缩不扩张轮次）。
    pub stall_early_stop: bool,
    /// 是否检索并复用历史目标案例（M11）。
    pub reuse_cases: bool,
    /// 是否对模糊目标生成澄清问题与显式假设（M11）。
    pub clarify_goals: bool,
    /// 是否生成多策略候选 DAG 并按案例/模板/目标匹配度择优（M12）。
    pub tournament_plans: bool,
    /// 是否对显式假设与交付证据做自批评并在有缺口时触发有界复核（M12）。
    pub evidence_critique: bool,
    /// 是否对研发类目标启用「需求→设计→编码→测试→验收」闭环候选（M12 Coding Agent）。
    pub coding_loop: bool,
    /// 是否为研发类目标建立本地 RepoMap、变更影响与定向验证计划（M13）。
    pub repo_context: bool,
    /// 自动写入记忆的作用域：`global` / `tenant` / `task`。
    pub memory_scope: String,
    /// 可选的基础任务码（服务侧需预先登记租户归属时传入）。
    pub base_code: Option<String>,
    /// 租户隔离标识（多租户服务传入当前租户 id）。
    pub tenant_id: String,
}

impl Default for AdaptiveOptions {
    fn default() -> Self {
        Self {
            max_replans: 2,
            max_review_rounds: 2,
            allow_llm_plan: true,
            inject_memory: true,
            self_consistency: 1,
            tool_self_correct: true,
            distill_skills: true,
            reuse_templates: true,
            reflect: true,
            distill_templates: true,
            feedback_weighting: true,
            preflight_tools: true,
            stall_early_stop: true,
            reuse_cases: true,
            clarify_goals: true,
            tournament_plans: true,
            evidence_critique: true,
            coding_loop: true,
            repo_context: true,
            memory_scope: "global".to_owned(),
            base_code: None,
            tenant_id: String::new(),
        }
    }
}

/// 将接口面传入的布尔旗标解析为 `Some(bool)`；无法识别时返回 `None`
/// （调用方以 `Option` 区分「未传（用默认）」与「显式传入」）。
/// 兼容 `true/false`、`1/0`、`on/off`、`yes/no`（大小写不敏感）。
pub fn parse_bool_flag(raw: Option<&str>) -> Option<bool> {
    match raw.map(str::to_lowercase) {
        Some(v) if v == "true" || v == "1" || v == "on" || v == "yes" => Some(true),
        Some(v) if v == "false" || v == "0" || v == "off" || v == "no" => Some(false),
        _ => None,
    }
}

/// 自修复触发诊断。
#[derive(Debug, Clone, Default)]
pub struct RepairDiagnosis {
    pub trigger: String,
    pub round: i64,
    pub reason: String,
    pub failed_subtasks: Vec<String>,
}

/// 规划时检索到的上下文提示。
#[derive(Debug, Clone, Default)]
pub struct PlanHints {
    pub memories: Vec<AgentMemory>,
    pub experiences: Vec<AgentExperience>,
    pub skills: Vec<AgentSkill>,
    pub templates: Vec<AgentPlanTemplate>,
    /// 按相似度检索的历史目标案例（M11）。
    pub cases: Vec<AgentCase>,
}

impl PlanHints {
    /// 拼成供子任务输入引用的紧凑文本（有字符上限，防止撑爆上下文）。
    pub fn brief(&self, max_chars: usize) -> String {
        let mut out = String::new();
        for c in &self.cases {
            push_line(
                &mut out,
                max_chars,
                &format!("- 历史案例[{}]：{} → {}；{}", c.outcome, c.goal, c.lesson,
                    if c.assumptions.is_empty() {
                        String::new()
                    } else {
                        format!("沿用假设：{}", c.assumptions.join("；"))
                    }),
            );
        }
        for t in &self.templates {
            push_line(&mut out, max_chars, &format!("- 计划模板[{}]：{}", t.title, t.goal_hint));
        }
        for m in &self.memories {
            push_line(&mut out, max_chars, &format!("- 记忆[{}]：{}：{}", m.title, m.content, m.kind));
        }
        for e in self.experiences.iter().rev().take(3) {
            push_line(&mut out, max_chars, &format!("- 经验[{}]：{}", e.outcome, e.lesson));
        }
        for s in &self.skills {
            push_line(&mut out, max_chars, &format!("- 技能[{}]：{}", s.name, s.description));
        }
        out
    }
}

fn push_line(out: &mut String, max_chars: usize, line: &str) {
    if out.len() + line.len() > max_chars {
        return;
    }
    out.push_str(line);
    out.push('\n');
}

pub struct DynamicPlanner {
    store: Option<Arc<Store>>,
    router: Option<Arc<Router>>,
}

/// 多候选计划择优结果（M12）。
#[derive(Debug)]
pub struct PlanChoice {
    pub card: TaskCard,
    pub candidates: Vec<PlanCandidateInput>,
    pub strategy: String,
}

impl DynamicPlanner {
    pub fn new(store: Option<Arc<Store>>, router: Option<Arc<Router>>) -> Self {
        Self { store, router }
    }

    /// 检索与当前目标相关的记忆/经验/技能，并累计记忆命中次数。
    pub fn hints(&self, goal: &str, options: &AdaptiveOptions) -> PlanHints {
        let Some(store) = &self.store else {
            return PlanHints::default();
        };
        if !options.inject_memory {
            return PlanHints::default();
        }
        let tenant = (!options.tenant_id.is_empty()).then_some(options.tenant_id.as_str());
        let memories = store
            .search_agent_memories(goal, tenant, 4)
            .unwrap_or_default();
        for m in &memories {
            let _ = store.record_agent_memory_hit(&m.id);
        }
        let experiences = store
            .search_agent_experiences(goal, None, 4)
            .unwrap_or_default();
        let skills = store.match_agent_skills(goal, 4).unwrap_or_default();
        let templates = if options.reuse_templates {
            let matched = store
                .match_agent_plan_templates(goal, tenant, 2)
                .unwrap_or_default();
            for t in &matched {
                let _ = store.record_agent_plan_template_hit(&t.id);
            }
            matched
        } else {
            Vec::new()
        };
        let cases = if options.reuse_cases {
            let matched = store.match_agent_cases(goal, tenant, 2).unwrap_or_default();
            for c in &matched {
                let _ = store.record_agent_case_hit(&c.id);
            }
            matched
        } else {
            Vec::new()
        };
        PlanHints {
            memories,
            experiences,
            skills,
            templates,
            cases,
        }
    }

    /// 生成一轮任务卡。`diagnosis=None` 为初始规划，否则为针对性自修复计划。
    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &self,
        goal: &str,
        code: &str,
        constraints: Constraints,
        approval_policy: ApprovalPolicy,
        diagnosis: Option<&RepairDiagnosis>,
        hints: &PlanHints,
        allow_llm: bool,
    ) -> TaskCard {
        let dag = if let Some(diag) = diagnosis {
            repair_dag(goal, diag, hints)
        } else if let Some(dag) = template_dag(goal, hints) {
            dag
        } else if allow_llm
            && let Some(dag) = self.llm_plan(goal, code, constraints.privacy, hints)
        {
            dag
        } else {
            fresh_dag(goal, hints)
        };
        let context_refs = hints
            .memories
            .iter()
            .map(|m| format!("memory:{}", m.id))
            .chain(hints.skills.iter().map(|s| format!("skill:{}", s.name)))
            .chain(hints.templates.iter().map(|t| format!("template:{}", t.id)))
            .chain(hints.cases.iter().map(|c| format!("case:{}", c.id)))
            .collect();
        TaskCard {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: code.to_owned(),
            goal: goal.to_owned(),
            dag,
            constraints,
            approval_policy,
            context_refs,
        }
    }

    /// 多候选计划博弈（M12）：生成模板/模型/完整/精简等候选 DAG，按目标性质、
    /// 已审批模板权重与历史案例结构匹配度确定性打分择优；所有候选仍走协议校验。
    #[allow(clippy::too_many_arguments)]
    pub fn select_plan(
        &self,
        goal: &str,
        code: &str,
        round: i64,
        constraints: Constraints,
        approval_policy: ApprovalPolicy,
        diagnosis: Option<&RepairDiagnosis>,
        hints: &PlanHints,
        allow_llm: bool,
        options: &AdaptiveOptions,
    ) -> PlanChoice {
        let context_refs = hints
            .memories
            .iter()
            .map(|m| format!("memory:{}", m.id))
            .chain(hints.skills.iter().map(|s| format!("skill:{}", s.name)))
            .chain(hints.templates.iter().map(|t| format!("template:{}", t.id)))
            .chain(hints.cases.iter().map(|c| format!("case:{}", c.id)))
            .collect();
        if !options.tournament_plans {
            let card = self.plan(
                goal,
                code,
                constraints,
                approval_policy,
                diagnosis,
                hints,
                allow_llm,
            );
            let strategy = if diagnosis.is_some() { "repair" } else { "baseline" };
            let candidate = PlanCandidateInput {
                id: format!("cand-{code}-r{round}-{strategy}"),
                task_code: code.to_owned(),
                round,
                strategy: strategy.to_owned(),
                dag: serde_json::to_value(&card.dag).unwrap_or(Value::Null),
                score: 1.0,
                reasons: vec!["单候选模式".to_owned()],
                selected: true,
                tenant_id: options.tenant_id.clone(),
            };
            return PlanChoice {
                card,
                candidates: vec![candidate],
                strategy: strategy.to_owned(),
            };
        }

        let mut specs: Vec<(&str, Vec<SubTask>)> = Vec::new();
        if let Some(diag) = diagnosis {
            specs.push(("repair", repair_dag(goal, diag, hints)));
        } else {
            if options.coding_loop && crate::coding::is_coding_goal(goal) {
                specs.push(("coding", crate::coding::coding_dag(goal, hints)));
            }
            if let Some(dag) = template_dag(goal, hints) {
                specs.push(("template", dag));
            }
            if allow_llm
                && let Some(dag) = self.llm_plan(goal, code, constraints.privacy, hints)
            {
                specs.push(("llm", dag));
            }
            specs.push(("baseline", fresh_dag(goal, hints)));
            specs.push(("lean", lean_dag(goal, hints)));
        }

        let recent_quality = self
            .store
            .as_ref()
            .and_then(|s| {
                s.list_agent_reflections(Some(options.base_code.as_deref().unwrap_or(code)), 2)
                    .ok()
            })
            .and_then(|list| list.first().map(|r| r.quality));

        let mut evaluated: Vec<(&str, Vec<SubTask>, f64, Vec<String>)> = Vec::new();
        for (strategy, dag) in specs {
            let probe = TaskCard {
                protocol_version: PROTOCOL_VERSION.to_owned(),
                code: code.to_owned(),
                goal: goal.to_owned(),
                dag: dag.clone(),
                constraints: constraints.clone(),
                approval_policy,
                context_refs: Vec::new(),
            };
            if validate(&probe).is_err() {
                continue;
            }
            let (score, reasons) = score_candidate(goal, hints, strategy, &dag, recent_quality);
            evaluated.push((strategy, dag, score, reasons));
        }
        if evaluated.is_empty() {
            let card = self.plan(
                goal,
                code,
                constraints,
                approval_policy,
                diagnosis,
                hints,
                allow_llm,
            );
            let strategy = "baseline".to_owned();
            let candidate = PlanCandidateInput {
                id: format!("cand-{code}-r{round}-{strategy}"),
                task_code: code.to_owned(),
                round,
                strategy: strategy.clone(),
                dag: serde_json::to_value(&card.dag).unwrap_or(Value::Null),
                score: 1.0,
                reasons: vec!["候选择优回退启发式".to_owned()],
                selected: true,
                tenant_id: options.tenant_id.clone(),
            };
            return PlanChoice {
                card,
                candidates: vec![candidate],
                strategy,
            };
        }

        let mut best = 0usize;
        for i in 1..evaluated.len() {
            if evaluated[i].2 > evaluated[best].2 {
                best = i;
            }
        }
        let card = TaskCard {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: code.to_owned(),
            goal: goal.to_owned(),
            dag: evaluated[best].1.clone(),
            constraints,
            approval_policy,
            context_refs,
        };
        let candidates = evaluated
            .iter()
            .enumerate()
            .map(|(i, (strategy, dag, score, reasons))| PlanCandidateInput {
                id: format!("cand-{code}-r{round}-{strategy}"),
                task_code: code.to_owned(),
                round,
                strategy: (*strategy).to_owned(),
                dag: serde_json::to_value(dag).unwrap_or(Value::Null),
                score: *score,
                reasons: reasons.clone(),
                selected: i == best,
                tenant_id: options.tenant_id.clone(),
            })
            .collect();
        PlanChoice {
            card,
            candidates,
            strategy: evaluated[best].0.to_owned(),
        }
    }

    /// 用当前隐私链内的模型生成 DAG；失败/非法则退回启发式（返回 None）。
    fn llm_plan(
        &self,
        goal: &str,
        code: &str,
        privacy: Privacy,
        hints: &PlanHints,
    ) -> Option<Vec<SubTask>> {
        let router = self.router.as_ref()?;
        if !router.has_provider_for(privacy) {
            return None;
        }
        let system = format!(
            "你是 NexusAgent 的规划器。把用户目标拆为 1~6 个子任务 DAG，仅输出 JSON，不要解释。\n\
             格式：{{\"dag\":[{{\"id\":\"snake_id\",\"role\":\"researcher|executor|reviewer\",\"depends_on\":[],\"input\":\"具体指令\"}}]}}\n\
             角色权限：researcher(读/联网)、executor(读/写/执行)、reviewer(只读验收)。\n\
             最后一个子任务必须是 reviewer，且评审结论须以 REVIEW:PASS 或 REVIEW:REJECT 开头。\n\
             依赖只能引用已定义的 id，禁止环。隐私级别：{privacy:?}。"
        );
        let mut user = format!("目标：{goal}");
        let brief = hints.brief(600);
        if !brief.is_empty() {
            user.push_str("\n\n可用记忆与技能：\n");
            user.push_str(&brief);
        }
        let req = ChatRequest::new(
            privacy,
            vec![ChatMessage::system(system), ChatMessage::user(user)],
        );
        let result = router.chat(&req, None).ok()?;
        let raw = extract_json_object(&result.response.content)?;
        let parsed: Value = serde_json::from_str(&raw).ok()?;
        let items = parsed.get("dag")?.as_array()?;
        if items.is_empty() || items.len() > 6 {
            return None;
        }
        let mut dag = Vec::with_capacity(items.len());
        for item in items {
            let role = match item.get("role").and_then(Value::as_str)? {
                "researcher" => Role::Researcher,
                "executor" => Role::Executor,
                "reviewer" => Role::Reviewer,
                "planner" => Role::Planner,
                _ => return None,
            };
            dag.push(SubTask {
                id: item.get("id")?.as_str()?.to_owned(),
                role,
                depends_on: item
                    .get("depends_on")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                input: item
                    .get("input")
                    .and_then(Value::as_str)
                    .unwrap_or(goal)
                    .to_owned(),
                budget: Default::default(),
            });
        }
        if dag.last().is_none_or(|st| st.role != Role::Reviewer) {
            dag.push(SubTask {
                id: "review".to_owned(),
                role: Role::Reviewer,
                depends_on: dag.last().map(|st| st.id.clone()).into_iter().collect(),
                input: format!("验收目标是否达成：{goal}。通过输出 REVIEW:PASS，否则输出 REVIEW:REJECT 及原因。"),
                budget: Default::default(),
            });
        }
        let card = TaskCard {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: code.to_owned(),
            goal: goal.to_owned(),
            dag,
            constraints: Constraints {
                privacy,
                ..Default::default()
            },
            approval_policy: ApprovalPolicy::OnHighRisk,
            context_refs: Vec::new(),
        };
        validate(&card).ok()?;
        Some(card.dag)
    }
}

/// 复用已审批启用的计划模板，适配当前目标后重新走协议校验。
/// 任何不合法模板一律跳过，退回模型或启发式规划。
fn template_dag(goal: &str, hints: &PlanHints) -> Option<Vec<SubTask>> {
    let template = hints.templates.first()?;
    let mut dag: Vec<SubTask> = serde_json::from_value(template.dag.clone()).ok()?;
    if dag.is_empty() {
        return None;
    }
    let brief = hints.brief(500);
    for (idx, st) in dag.iter_mut().enumerate() {
        st.input = st.input.replace("{goal}", goal);
        if idx == 0 && !brief.is_empty() {
            st.input.push_str("\n\n# 记忆与经验参考\n");
            st.input.push_str(&brief);
        }
    }
    let card = TaskCard {
        protocol_version: PROTOCOL_VERSION.to_owned(),
        code: "template-check".to_owned(),
        goal: goal.to_owned(),
        dag: dag.clone(),
        constraints: Constraints::default(),
        approval_policy: ApprovalPolicy::Never,
        context_refs: Vec::new(),
    };
    validate(&card).ok()?;
    Some(dag)
}

/// 确定性启发式规划：离线/模型不可用时仍能生成合理 DAG。
fn fresh_dag(goal: &str, hints: &PlanHints) -> Vec<SubTask> {
    let brief = hints.brief(900);
    let hint_block = if brief.is_empty() {
        String::new()
    } else {
        format!("\n\n# 记忆与经验参考\n{brief}")
    };
    let skill_block = if hints.skills.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n# 已启用技能（沿用前先核对权限）\n{}",
            hints
                .skills
                .iter()
                .map(|s| format!("- {}: {}", s.name, s.description))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    let read_only = is_read_only(goal);
    let review_input = format!(
        "复核交付是否满足目标：{goal}\n若已达成，第一行输出 REVIEW:PASS 并简述证据；\
         若未达成，第一行输出 REVIEW:REJECT 并列出具体返工要求。{hint_block}"
    );
    if read_only {
        vec![
            SubTask {
                id: "research".to_owned(),
                role: Role::Researcher,
                depends_on: vec![],
                input: format!("收集信息并分析目标：{goal}{hint_block}{skill_block}"),
                budget: Default::default(),
            },
            SubTask {
                id: "review".to_owned(),
                role: Role::Reviewer,
                depends_on: vec!["research".to_owned()],
                input: review_input,
                budget: Default::default(),
            },
        ]
    } else {
        vec![
            SubTask {
                id: "research".to_owned(),
                role: Role::Researcher,
                depends_on: vec![],
                input: format!("收集执行所需上下文与约束：{goal}{hint_block}{skill_block}"),
                budget: Default::default(),
            },
            SubTask {
                id: "deliver".to_owned(),
                role: Role::Executor,
                depends_on: vec!["research".to_owned()],
                input: format!("执行并交付目标：{goal}{hint_block}{skill_block}"),
                budget: Default::default(),
            },
            SubTask {
                id: "review".to_owned(),
                role: Role::Reviewer,
                depends_on: vec!["deliver".to_owned()],
                input: review_input,
                budget: Default::default(),
            },
        ]
    }
}

/// 精简候选 DAG：直接执行并评审，省去独立上下文收集（低风险目标更省步骤）。
fn lean_dag(goal: &str, hints: &PlanHints) -> Vec<SubTask> {
    let brief = hints.brief(500);
    let hint_block = if brief.is_empty() {
        String::new()
    } else {
        format!("\n\n# 记忆与经验参考\n{brief}")
    };
    vec![
        SubTask {
            id: "deliver".to_owned(),
            role: Role::Executor,
            depends_on: vec![],
            input: format!("直接执行并交付目标：{goal}{hint_block}"),
            budget: Default::default(),
        },
        SubTask {
            id: "review".to_owned(),
            role: Role::Reviewer,
            depends_on: vec!["deliver".to_owned()],
            input: format!(
                "复核交付是否满足目标：{goal}\n通过第一行输出 REVIEW:PASS 并简述证据，否则 REVIEW:REJECT 并列出返工要求。{hint_block}"
            ),
            budget: Default::default(),
        },
    ]
}

/// 确定性候选评分：目标性质、审批模板权重、历史案例结构匹配与复杂度成本。
/// 分数只决定规划顺序，绝不绕过任何审批与权限门禁。
fn score_candidate(
    goal: &str,
    hints: &PlanHints,
    strategy: &str,
    dag: &[SubTask],
    recent_quality: Option<f64>,
) -> (f64, Vec<String>) {
    let mut score = 1.0;
    let mut reasons = vec!["基线 1.00".to_owned()];
    let read_only = is_read_only(goal);
    let has_executor = dag.iter().any(|st| st.role == Role::Executor);
    if strategy == "coding" {
        // 研发闭环天然包含受控执行角色，不按「只读目标」惩罚；
        // 独立测试验证阶段给予明确加成，保证研发类目标优先进入闭环。
        score += 0.55;
        reasons.push("研发闭环含独立测试验证阶段".to_owned());
    } else if read_only {
        if has_executor {
            score -= 0.35;
            reasons.push("只读目标包含执行角色".to_owned());
        } else {
            score += 0.20;
            reasons.push("只读目标无副作用".to_owned());
        }
    } else if has_executor {
        score += 0.20;
        reasons.push("交付目标包含执行角色".to_owned());
    } else {
        score -= 0.30;
        reasons.push("交付目标缺少执行角色".to_owned());
    }
    if strategy == "template"
        && let Some(t) = hints.templates.first()
    {
        score += 0.20 * t.score;
        reasons.push(format!("已审批模板权重 {:.2}", t.score));
    }
    if strategy == "lean" && !read_only {
        score -= 0.10;
        reasons.push("精简计划跳过独立上下文收集".to_owned());
    }
    let sig = role_signature(dag);
    for c in &hints.cases {
        if role_signature_from_value(&c.dag_pattern) == sig {
            if c.outcome == CASE_OUTCOME_SUCCESS {
                score += 0.45 * c.score;
                reasons.push(format!("匹配成功案例 {} 结构", c.id));
            } else {
                score -= 0.30;
                reasons.push(format!("匹配失败案例 {} 结构", c.id));
            }
            break;
        }
    }
    if dag.len() > 3 {
        score -= 0.08 * (dag.len() - 3) as f64;
        reasons.push("多步骤复杂度成本".to_owned());
    }
    if let Some(q) = recent_quality
        && q < 0.5
        && dag.len() > 3
    {
        score -= 0.10;
        reasons.push("上轮质量偏低，避免扩大步骤".to_owned());
    }
    ((score * 1000.0).round() / 1000.0, reasons)
}

fn role_signature(dag: &[SubTask]) -> Vec<String> {
    dag.iter()
        .map(|st| format!("{:?}", st.role).to_lowercase())
        .collect()
}

fn role_signature_from_value(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.get("role").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// 自修复 DAG：按失败/评审原因生成有针对性的返工步骤。
fn repair_dag(goal: &str, diag: &RepairDiagnosis, hints: &PlanHints) -> Vec<SubTask> {
    let brief = hints.brief(700);
    let hint_block = if brief.is_empty() {
        String::new()
    } else {
        format!("\n\n# 相关记忆与经验\n{brief}")
    };
    let failed = if diag.failed_subtasks.is_empty() {
        String::new()
    } else {
        format!("\n失败子任务：{}", diag.failed_subtasks.join(", "))
    };
    let context = format!(
        "目标：{goal}\n第 {} 轮自修复（{}）：{}\n诊断依据：{}{}{}",
        diag.round, diag.trigger, diag.reason, failed, hint_block,
        if diag.trigger == "review" {
            "\n注意：上一轮评审未通过，必须针对评审意见修正后再次交付。"
        } else {
            "\n注意：上一轮执行失败，必须换用修正后的策略，不要重复相同错误。"
        }
    );
    if diag.trigger == "critique" {
        vec![
            SubTask {
                id: "verify_assumptions".to_owned(),
                role: Role::Researcher,
                depends_on: vec![],
                input: format!("逐条核对显式假设与交付证据，补齐缺口。\n{context}"),
                budget: Default::default(),
            },
            SubTask {
                id: "revise_deliver".to_owned(),
                role: Role::Executor,
                depends_on: vec!["verify_assumptions".to_owned()],
                input: format!("按证据核对结果修订交付并明确列出已验证的证据。\n{context}"),
                budget: Default::default(),
            },
            SubTask {
                id: "re_review".to_owned(),
                role: Role::Reviewer,
                depends_on: vec!["revise_deliver".to_owned()],
                input: format!(
                    "复核修订后的交付与证据链：{goal}\n通过第一行输出 REVIEW:PASS 并列出已验证证据，否则 REVIEW:REJECT 并说明剩余缺口。{hint_block}"
                ),
                budget: Default::default(),
            },
        ]
    } else if diag.trigger == "review" {
        vec![
            SubTask {
                id: "rework".to_owned(),
                role: Role::Executor,
                depends_on: vec![],
                input: format!("按评审意见返工并给出修正后的完整交付。\n{context}"),
                budget: Default::default(),
            },
            SubTask {
                id: "re_review".to_owned(),
                role: Role::Reviewer,
                depends_on: vec!["rework".to_owned()],
                input: format!(
                    "复核返工结果：{goal}\n通过第一行输出 REVIEW:PASS，否则 REVIEW:REJECT 并说明剩余问题。{hint_block}"
                ),
                budget: Default::default(),
            },
        ]
    } else {
        vec![
            SubTask {
                id: "diagnose".to_owned(),
                role: Role::Researcher,
                depends_on: vec![],
                input: format!("分析失败根因并给出可执行的修正方案。\n{context}"),
                budget: Default::default(),
            },
            SubTask {
                id: "retry_deliver".to_owned(),
                role: Role::Executor,
                depends_on: vec!["diagnose".to_owned()],
                input: format!("按诊断方案重新执行并交付目标（改变方法而非盲目重试）。\n{context}"),
                budget: Default::default(),
            },
            SubTask {
                id: "re_review".to_owned(),
                role: Role::Reviewer,
                depends_on: vec!["retry_deliver".to_owned()],
                input: format!(
                    "复核修正后的交付：{goal}\n通过第一行输出 REVIEW:PASS，否则 REVIEW:REJECT 并说明剩余问题。{hint_block}"
                ),
                budget: Default::default(),
            },
        ]
    }
}

fn is_read_only(goal: &str) -> bool {
    let g = goal.to_lowercase();
    const MARKERS: [&str; 12] = [
        "检查", "分析", "调研", "总结", "查询", "审阅", "报告", "诊断",
        "inspect", "analyze", "research", "summarize",
    ];
    MARKERS.iter().any(|m| g.contains(m))
}

/// 从模型输出中截取首个完整 JSON 对象（容忍 ```json 围栏与前后说明）。
fn extract_json_object(text: &str) -> Option<String> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    Some(text[start..=end].to_owned())
}

/// 从子任务账本提取失败诊断。
pub fn failure_diagnosis(store: &Store, code: &str) -> Vec<String> {
    let rows = store.list_subtasks(code).unwrap_or_default();
    rows.into_iter()
        .filter(|r| r.status == "failed")
        .map(|r| {
            let detail = r
                .result
                .as_ref()
                .and_then(|v| v.get("error").or_else(|| v.get("summary")))
                .and_then(Value::as_str)
                .unwrap_or("unknown failure");
            format!("{}: {}", r.subtask_id, detail)
        })
        .collect()
}

/// 评审结论识别：仅当 reviewer 明确拒绝时返回原因（触发返工）。
pub fn review_rejected(store: &Store, code: &str) -> Option<String> {
    let rows = store.list_subtasks(code).unwrap_or_default();
    let reviewer = rows
        .iter()
        .find(|r| r.role == "reviewer" && r.status == "done")?;
    let summary = reviewer
        .result
        .as_ref()?
        .get("summary")
        .and_then(Value::as_str)?;
    if summary.contains("REVIEW:REJECT") || summary.contains("评审不通过") || summary.contains("需要返工")
    {
        Some(summary.to_owned())
    } else {
        None
    }
}

/// 从成功轨迹提炼候选经验与记忆（不自动启用技能）。
pub fn record_success_learning(
    store: &Store,
    goal: &str,
    code: &str,
    options: &AdaptiveOptions,
    used_tools: &[String],
) -> Vec<AgentSkill> {
    let _ = store.save_agent_experience(nexus_store::AgentExperienceInput {
        id: format!("exp-{code}"),
        task_code: code.to_owned(),
        goal: goal.to_owned(),
        role: "adaptive".to_owned(),
        outcome: OUTCOME_SUCCESS.to_owned(),
        diagnostic: String::new(),
        lesson: format!("成功完成目标「{goal}」，使用了工具：{}", used_tools.join(", ")),
        tags: keyword_tags(goal),
    });
    let scope = normalize_memory_scope(&options.memory_scope);
    let _ = store.save_agent_memory(nexus_store::AgentMemoryInput {
        id: format!("mem-{code}"),
        scope: scope.clone(),
        tenant_id: if scope == "tenant" {
            options.tenant_id.clone()
        } else {
            String::new()
        },
        task_code: if scope == "task" {
            code.to_owned()
        } else {
            String::new()
        },
        kind: nexus_store::MEMORY_KIND_LESSON.to_owned(),
        title: truncate(goal, 60),
        content: format!("目标「{goal}」已完成；有效工具链：{}", used_tools.join(" → ")),
        tags: keyword_tags(goal),
        score: 1.0,
    });
    if !options.distill_skills || used_tools.is_empty() {
        return Vec::new();
    }
    let skill_id = format!("skill-{code}");
    let skill = match store.save_agent_skill(nexus_store::AgentSkillInput {
        id: skill_id,
        name: format!("auto-{}", short_hash(goal)),
        description: truncate(&format!("完成目标：{goal}"), 160),
        trigger_tags: keyword_tags(goal),
        steps: used_tools.to_vec(),
        required_perms: "read".to_owned(),
        risk: "low".to_owned(),
        approval_required: true,
        source_task_code: code.to_owned(),
        // 永不自动启用：技能复用前须经显式审批与权限核对。
        enabled: false,
    }) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    vec![skill]
}

/// 从成功轨迹提炼候选计划模板（默认禁用，须经显式审批启用）。
pub fn distill_plan_template(
    store: &Store,
    goal: &str,
    card: &TaskCard,
    options: &AdaptiveOptions,
) -> Option<AgentPlanTemplate> {
    if !options.distill_templates || card.dag.is_empty() {
        return None;
    }
    let tags = keyword_tags(goal);
    let scope = if options.memory_scope == "tenant" && !options.tenant_id.is_empty() {
        TEMPLATE_SCOPE_TENANT
    } else {
        TEMPLATE_SCOPE_GLOBAL
    };
    let required_perms = if card
        .dag
        .iter()
        .any(|st| matches!(st.role, Role::Executor | Role::Researcher))
    {
        "exec"
    } else {
        "read"
    };
    store
        .save_agent_plan_template(AgentPlanTemplateInput {
            id: format!("tpl-{}", short_hash(goal)),
            name: format!("auto-{}", short_hash(goal)),
            pattern_key: tags.first().cloned().unwrap_or_default(),
            title: truncate(goal, 60),
            goal_hint: goal.to_owned(),
            tags,
            dag: serde_json::to_value(&card.dag).unwrap_or(Value::Null),
            required_perms: required_perms.to_owned(),
            scope: scope.to_owned(),
            tenant_id: if scope == TEMPLATE_SCOPE_TENANT {
                options.tenant_id.clone()
            } else {
                String::new()
            },
        })
        .ok()
}

/// 从一次目标执行（成/败均可）沉淀案例，保留澄清问题、显式假设与 DAG 结构模式。
/// 案例仅作后续规划参考，复用仍走完整协议校验与审批门禁。
#[allow(clippy::too_many_arguments)]
pub fn distill_agent_case(
    store: &Store,
    goal: &str,
    card: &TaskCard,
    clarifications: &[crate::clarify::Clarification],
    options: &AdaptiveOptions,
    success: bool,
    lesson: &str,
) -> Option<AgentCase> {
    if card.dag.is_empty() {
        return None;
    }
    let scope = if options.memory_scope == "tenant" && !options.tenant_id.is_empty() {
        CASE_SCOPE_TENANT
    } else {
        "global"
    };
    let pattern: Vec<Value> = card
        .dag
        .iter()
        .map(|st| {
            json!({
                "id": st.id,
                "role": st.role,
                "depends_on": st.depends_on,
            })
        })
        .collect();
    store
        .save_agent_case(AgentCaseInput {
            id: format!("case-{}", short_hash(goal)),
            goal: goal.to_owned(),
            tags: keyword_tags(goal),
            outcome: if success {
                CASE_OUTCOME_SUCCESS
            } else {
                CASE_OUTCOME_FAILURE
            }
            .to_owned(),
            clarifications: clarifications.iter().map(|c| c.question.clone()).collect(),
            assumptions: clarifications.iter().map(|c| c.assumption.clone()).collect(),
            dag_pattern: Value::Array(pattern),
            lesson: truncate(lesson, 200),
            scope: scope.to_owned(),
            tenant_id: if scope == CASE_SCOPE_TENANT {
                options.tenant_id.clone()
            } else {
                String::new()
            },
        })
        .ok()
}

/// 生成结构化自我反思，作为下一轮的诊断输入与审计留痕。
#[allow(clippy::too_many_arguments)]
pub fn write_reflection(
    store: &Store,
    code: &str,
    round: i64,
    goal: &str,
    done: usize,
    total: usize,
    failed: usize,
    replans: usize,
    tool_corrections: usize,
    review_rejection: Option<&str>,
    extra_findings: &[String],
) -> Option<AgentReflection> {
    let base = if total > 0 {
        done as f64 / total as f64
    } else {
        0.0
    };
    let penalty = 0.05 * replans as f64
        + 0.03 * tool_corrections as f64
        + if review_rejection.is_some() { 0.25 } else { 0.0 };
    let quality = (base - penalty).clamp(0.0, 1.0);
    let verdict = if review_rejection.is_some() {
        if done > 0 {
            REFLECTION_VERDICT_PARTIAL
        } else {
            REFLECTION_VERDICT_FAILURE
        }
    } else if failed == 0 && done == total {
        REFLECTION_VERDICT_SUCCESS
    } else if done > 0 {
        REFLECTION_VERDICT_PARTIAL
    } else {
        REFLECTION_VERDICT_FAILURE
    };
    let mut findings = vec![format!("{done}/{total} 子任务完成")];
    if let Some(reason) = review_rejection {
        findings.push(format!("评审未通过：{}", truncate(reason, 120)));
    }
    if replans > 0 {
        findings.push(format!("累计 {replans} 次重规划"));
    }
    if tool_corrections > 0 {
        findings.push(format!("工具失败自纠错 {tool_corrections} 次"));
    }
    findings.extend_from_slice(extra_findings);
    let lesson = match verdict {
        REFLECTION_VERDICT_SUCCESS if replans == 0 => "首轮即达成目标，可沉淀为计划模板候选".to_owned(),
        REFLECTION_VERDICT_SUCCESS => "经自修复后达成目标，保留失败诊断以避免同类返工".to_owned(),
        REFLECTION_VERDICT_PARTIAL => "仍有未完成或评审不通过的子任务，下轮优先缩小范围并针对失败点改动方法".to_owned(),
        _ => "本轮未达成目标，下轮重新分解并优先使用只读诊断子任务".to_owned(),
    };
    store
        .save_agent_reflection(
            code,
            round,
            goal,
            verdict,
            quality,
            findings,
            &lesson,
        )
        .ok()
}

/// 按本轮成败对参与检索的记忆/技能/模板施加经验反馈并落账（M10）。
/// 成功提权、失败降权；仅影响后续检索排序，不改变任何审批与权限门禁。
pub fn apply_round_feedback(
    store: &Store,
    code: &str,
    round: i64,
    options: &AdaptiveOptions,
    hints: &PlanHints,
    success: bool,
    reason: &str,
) -> Vec<AgentFeedback> {
    if !options.feedback_weighting {
        return Vec::new();
    }
    let outcome = if success {
        FEEDBACK_OUTCOME_SUCCESS
    } else {
        FEEDBACK_OUTCOME_FAILURE
    };
    let reason = truncate(reason, 160);
    let targets = hints
        .memories
        .iter()
        .map(|m| (FEEDBACK_TARGET_MEMORY, m.id.as_str()))
        .chain(
            hints
                .skills
                .iter()
                .map(|s| (FEEDBACK_TARGET_SKILL, s.id.as_str())),
        )
        .chain(
            hints
                .templates
                .iter()
                .map(|t| (FEEDBACK_TARGET_TEMPLATE, t.id.as_str())),
        )
        .chain(
            hints
                .cases
                .iter()
                .map(|c| (FEEDBACK_TARGET_CASE, c.id.as_str())),
        );
    let mut out = Vec::new();
    for (target_type, target_id) in targets {
        if let Ok(fb) = store.apply_agent_feedback(AgentFeedbackInput {
            task_code: code.to_owned(),
            round,
            tenant_id: options.tenant_id.clone(),
            target_type: target_type.to_owned(),
            target_id: target_id.to_owned(),
            outcome: outcome.to_owned(),
            reason: reason.clone(),
        }) {
            out.push(fb);
        }
    }
    out
}

fn normalize_memory_scope(scope: &str) -> String {
    match scope {
        "tenant" | MEMORY_SCOPE_TASK => scope.to_owned(),
        _ => "global".to_owned(),
    }
}

pub(crate) fn keyword_tags(text: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for chunk in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if chunk.is_empty() {
            continue;
        }
        let lower = chunk.to_lowercase();
        if lower.chars().count() >= 2 && !tags.contains(&lower) {
            tags.push(lower.clone());
        }
        // 中文长词附 2-gram，提高后续关键词检索命中率。
        let chars: Vec<char> = lower.chars().collect();
        if chars.len() > 3 && lower.chars().all(|c| !c.is_ascii()) {
            for w in chars.windows(2) {
                let tag: String = w.iter().collect();
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
    }
    tags.truncate(10);
    tags
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub fn short_hash(text: &str) -> String {
    // FNV-1a 64bit：仅供生成可读短码，无安全用途。
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")[..10].to_owned()
}
