//! M12 假设-证据自批评：在终答前核对交付文本是否残留未决标记。
//!
//! 设计边界：
//! - 纯确定性文本核对，不增发出网请求、不改变隐私链；
//! - 只有出现明确未决标记（如「未验证」「证据不足」「待确认」）时才触发有界复核，
//!   避免措辞差异导致无谓的重规划；
//! - 复核仍走完整计划审批、角色权限位与工具审批门禁。

use nexus_store::Store;
use serde_json::Value;

use crate::clarify::Clarification;

pub const AUDIT_EVIDENCE_CRITIQUE: &str = "adaptive.critique";

#[derive(Debug, Clone, PartialEq)]
pub struct Critique {
    pub verdict: &'static str,
    pub gaps: Vec<String>,
    pub checked_assumptions: usize,
}

/// 汇总本轮子任务结果文本，检查未决标记。
pub fn check(store: &Store, code: &str, clarifications: &[Clarification]) -> Critique {
    let mut corpus = String::new();
    if let Ok(rows) = store.list_subtasks(code) {
        for row in rows {
            let Some(result) = row.result else { continue };
            for key in ["summary", "output", "evidence"] {
                if let Some(text) = result.get(key).and_then(Value::as_str) {
                    corpus.push_str(text);
                    corpus.push('\n');
                }
            }
        }
    }
    check_texts(&corpus, clarifications)
}

/// 对给定文本语料检查未决标记（编码循环路径无子任务账本，语料取自循环交付文本）。
pub fn check_texts(corpus: &str, clarifications: &[Clarification]) -> Critique {
    let lower = corpus.to_lowercase();
    let mut gaps = Vec::new();

    const UNRESOLVED: [&str; 9] = [
        "未验证",
        "无法确认",
        "待确认",
        "证据不足",
        "测试失败",
        "构建失败",
        "tests failed",
        "build failed",
        "review:reject",
    ];
    for marker in UNRESOLVED {
        if lower.contains(marker) {
            gaps.push(format!("交付文本出现未决标记：{marker}"));
        }
    }

    gaps.truncate(4);
    Critique {
        verdict: if gaps.is_empty() { "grounded" } else { "gap" },
        gaps,
        checked_assumptions: clarifications.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_protocol::{ApprovalPolicy, Constraints, PROTOCOL_VERSION, Role, SubTask, TaskCard};
    use serde_json::json;

    #[test]
    fn critique_detects_unresolved_markers_and_grounded_evidence() {
        let store = Store::open_in_memory().expect("open");
        let card = TaskCard {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: "critique-test".into(),
            goal: "核对交付".into(),
            dag: vec![SubTask {
                id: "review".into(),
                role: Role::Reviewer,
                depends_on: vec![],
                input: "核对".into(),
                budget: Default::default(),
            }],
            constraints: Constraints::default(),
            approval_policy: ApprovalPolicy::Never,
            context_refs: vec![],
        };
        store.insert_task(&card).expect("insert task");
        store
            .set_subtask_status(
                "critique-test",
                "review",
                "done",
                1,
                Some(&json!({"summary": "REVIEW:PASS 但部分结论未验证"})),
            )
            .expect("set result");

        let assumptions = vec![Clarification {
            question: "q".into(),
            assumption: "按最小可验证交付执行".into(),
        }];
        let gapped = check(&store, "critique-test", &assumptions);
        assert_eq!(gapped.verdict, "gap");
        assert_eq!(gapped.gaps, vec!["交付文本出现未决标记：未验证"]);
        assert_eq!(gapped.checked_assumptions, 1);

        store
            .set_subtask_status(
                "critique-test",
                "review",
                "done",
                2,
                Some(&json!({"summary": "REVIEW:PASS 已核对证据"})),
            )
            .expect("update result");
        let grounded = check(&store, "critique-test", &assumptions);
        assert_eq!(grounded.verdict, "grounded");
        assert!(grounded.gaps.is_empty());
    }
}
