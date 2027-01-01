//! M11 主动澄清与显式假设管理。
//!
//! 目标含糊时（指代不明、形容词无量化标准、缺少交付物/验收口径），
//! 不阻塞自动执行，而是生成澄清问题与保守假设：
//! - 澄清问题写入 `adaptive.clarify` 审计，供 UI/调用方后续追问；
//! - 显式假设注入子任务上下文，并在自我反思与评审时可被核对；
//! - 纯确定性启发式，不调用模型、不出网、不突破任何隐私链。

#[derive(Debug, Clone, PartialEq)]
pub struct Clarification {
    pub question: String,
    pub assumption: String,
}

/// 分析目标歧义，返回最多 3 条澄清项；具体目标返回空列表。
pub fn analyze(goal: &str) -> Vec<Clarification> {
    let lower = goal.to_lowercase();
    let mut out = Vec::new();

    const REFERENTS: [&str; 6] = ["这个", "那个", "上述", "它", "this", "that"];
    if REFERENTS.iter().any(|m| lower.contains(m)) {
        out.push(Clarification {
            question: "目标中的指代对象具体是什么？".to_owned(),
            assumption: "按当前会话上下文或最近一次任务输出作为指代对象，若不匹配请在评审时驳回".to_owned(),
        });
    }

    const VAGUE: [&str; 12] = [
        "更好", "优化", "合适", "一些", "尽快", "尽量", "改善", "提升",
        "better", "improve", "faster", "as needed",
    ];
    if VAGUE.iter().any(|m| lower.contains(m)) {
        out.push(Clarification {
            question: "“更好/优化”的量化指标、阈值或验收口径是什么？".to_owned(),
            assumption: "按可量化且保守的改进执行，不擅自扩大改动范围".to_owned(),
        });
    }

    const DELIVERABLES: [&str; 14] = [
        "报告", "文件", "清单", "代码", "脚本", "方案", "结果", "表格", "摘要",
        "report", "file", "list", "csv", "json",
    ];
    let chars = goal.chars().count();
    if chars < 10 || !DELIVERABLES.iter().any(|m| lower.contains(m)) {
        out.push(Clarification {
            question: "期望的具体交付物与验收标准是什么？".to_owned(),
            assumption: "按最小可验证交付执行，并在评审阶段核对交付范围".to_owned(),
        });
    }

    out.truncate(3);
    out
}

/// 将假设拼为可注入子任务输入的紧凑文本。
pub fn assumptions_brief(items: &[Clarification]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut out = String::from("# 目标假设（如与用户意图不符请在评审中驳回）\n");
    for (idx, c) in items.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", idx + 1, c.assumption));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vague_goal_yields_clarifications_and_concrete_goal_does_not() {
        let vague = analyze("优化一下这个");
        assert_eq!(vague.len(), 3);
        assert!(vague[0].question.contains("指代"));
        assert!(assumptions_brief(&vague).contains("目标假设"));

        assert!(analyze("检查服务健康并输出报告").is_empty());
        assert!(analyze("Generate CSV report of daily usage").is_empty());
    }
}
