//! M12 Coding Agent 研发闭环：需求 → 设计 → 编码 → 测试 → 验收。
//!
//! 对齐 WorkBuddy Code 等智能编码智能体的工作形态：读代码、多文件改动、
//! 运行命令与自动测试、浏览器/构建预览与验收，且全程保留 NexusAgent
//! 的 TASK-CARD/v1 协议、角色权限位、审批门禁、隐私链与租户隔离。

use nexus_protocol::{Role, SubTask};

use crate::planner::PlanHints;

pub const CODING_PHASES: [&str; 5] = [
    "requirements",
    "design",
    "implement",
    "verify",
    "review",
];

/// 识别研发类目标（编码、修复、重构、测试、构建、部署等）。
pub fn is_coding_goal(goal: &str) -> bool {
    let g = goal.to_lowercase();
    const MARKERS: [&str; 24] = [
        "实现", "开发", "修复", "重构", "编码", "补测试", "单元测试", "构建", "部署",
        "脚本", "函数", "模块", "接口", "缺陷", "编译", "代码", "改代码", "加测试",
        "implement", "refactor", "build", "deploy", "debug", "unit test",
    ];
    if MARKERS.iter().any(|m| g.contains(m)) {
        return true;
    }
    // 英文单词边界：避免 "code" 误命中 "decode" 之类。
    const WORDS: [&str; 5] = ["code", "fix", "test", "bug", "patch"];
    WORDS.iter().any(|w| {
        g.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part == *w)
    })
}

/// 候选 DAG 是否包含独立的测试/构建验证阶段。
pub fn has_verification_phase(dag: &[SubTask]) -> bool {
    dag.iter().any(|st| {
        let id = st.id.to_lowercase();
        let input = st.input.to_lowercase();
        ["verify", "test", "build", "check"]
            .iter()
            .any(|m| id.contains(m))
            || ["测试", "构建", "unit test", "cargo test", "pytest", "npm test"]
                .iter()
                .any(|m| input.contains(m))
    })
}

/// 生成研发闭环 DAG：只读需求与设计 → 受控多文件编码 → 自动测试 → 证据验收。
pub fn coding_dag(goal: &str, hints: &PlanHints) -> Vec<SubTask> {
    let brief = hints.brief(700);
    let hint_block = if brief.is_empty() {
        String::new()
    } else {
        format!("\n\n# 记忆、案例与已审批技能\n{brief}")
    };
    vec![
        SubTask {
            id: "requirements".to_owned(),
            role: Role::Researcher,
            depends_on: vec![],
            input: format!(
                "阅读现有代码与需求，明确验收口径、受影响文件与约束：{goal}{hint_block}"
            ),
            budget: Default::default(),
        },
        SubTask {
            id: "design".to_owned(),
            role: Role::Planner,
            depends_on: vec!["requirements".to_owned()],
            input: format!(
                "基于需求清单给出最小改动方案、文件级变更与风险点：{goal}{hint_block}"
            ),
            budget: Default::default(),
        },
        SubTask {
            id: "implement".to_owned(),
            role: Role::Executor,
            depends_on: vec!["design".to_owned()],
            input: format!(
                "按设计方案完成多文件编辑与实现，仅在工作区内改动：{goal}{hint_block}"
            ),
            budget: Default::default(),
        },
        SubTask {
            id: "verify".to_owned(),
            role: Role::Executor,
            depends_on: vec!["implement".to_owned()],
            input: format!(
                "运行构建与自动化测试并汇总命令退出码、失败用例与日志证据：{goal}{hint_block}"
            ),
            budget: Default::default(),
        },
        SubTask {
            id: "review".to_owned(),
            role: Role::Reviewer,
            depends_on: vec!["verify".to_owned()],
            input: format!(
                "核对需求、代码改动与测试证据：{goal}\n通过第一行输出 REVIEW:PASS 并附上测试证据；否则 REVIEW:REJECT 并列出返工要求。{hint_block}"
            ),
            budget: Default::default(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coding_goal_detection_and_five_phase_loop() {
        assert!(is_coding_goal("修复登录接口的 bug"));
        assert!(is_coding_goal("implement unit test for parser"));
        assert!(!is_coding_goal("decode base64 string"));
        assert!(!is_coding_goal("检查服务健康并输出报告"));

        let dag = coding_dag("实现配置热加载", &PlanHints::default());
        assert_eq!(dag.len(), 5);
        let ids: Vec<&str> = dag.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, CODING_PHASES);
        assert!(has_verification_phase(&dag));
        assert_eq!(dag[1].role, Role::Planner);
        assert_eq!(dag[2].role, Role::Executor);
        assert_eq!(dag[4].role, Role::Reviewer);
    }
}
