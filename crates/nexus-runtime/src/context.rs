//! 上下文构建与裁剪（T6）。
//!
//! 布局（前两条恒保护，后续工具轮历史可裁剪）：
//! - `[0]` system：角色提示词 + 任务目标 + 约束 + 工具使用说明；
//! - `[1]` user：子任务输入 + 断点续跑检查点说明；
//! - `[2]` user：依赖子任务快照（构建时按字符预算截断）；
//! - `[3..]` agent 循环追加的 assistant(tool_calls) / tool 结果消息。
//!
//! 裁剪启发式（设计决策 D8）：token≈chars/4，不引入分词器依赖；
//! [`fit_to_budget`] 只截断内容、绝不删消息——tool_calls/tool_result
//! 配对被拆散会导致 provider wire 校验失败。

use nexus_model::ChatMessage;
use nexus_protocol::{Constraints, Privacy};
use serde_json::Value;

use crate::roles::RolePolicy;

/// 上下文构建输入。
pub struct ContextInput<'a> {
    pub goal: &'a str,
    pub constraints: &'a Constraints,
    pub subtask_id: &'a str,
    pub input: &'a str,
    /// 认领后的尝试序号（1 起）；携带检查点时说明断点续跑上下文。
    pub attempt: i64,
    pub checkpoint: Option<&'a Value>,
    /// 依赖子任务快照（id + checkpoint 值），按依赖声明顺序。
    pub dependencies: &'a [(String, Value)],
    /// 本角色是否有可见工具（决定 system 是否附工具使用说明）。
    pub has_tools: bool,
    /// 检索到的跨任务记忆/经验/技能摘要（M8-C，注入 system）。
    pub memory_brief: &'a str,
    /// 自修复诊断（M8-B，注入 user）。
    pub repair_diagnosis: Option<&'a str>,
}

/// 构建初始消息列表（不含工具轮历史），已在字符预算内。
pub fn build_initial(
    input: &ContextInput,
    policy: &RolePolicy,
    max_context_chars: usize,
) -> Vec<ChatMessage> {
    let mut messages = vec![
        ChatMessage::system(format_system(input, policy)),
        ChatMessage::user(format_task(input)),
    ];
    if !input.dependencies.is_empty() {
        let fixed: usize = messages.iter().map(|m| char_len(&m.content)).sum();
        let deps_budget = max_context_chars.saturating_sub(fixed);
        messages.push(ChatMessage::user(format_dependencies(
            input.dependencies,
            deps_budget,
        )));
    }
    messages
}

/// 每次模型调用前复裁：工具轮历史可能超预算。
///
/// 保护前两条（system / 子任务消息）；预算按**新→旧**分配（最近的
/// 工具结果最重要，更早的依赖快照/结果先让位）；超限消息截断并打标，
/// 消息数量与顺序不变（配对完整）。
pub fn fit_to_budget(messages: &[ChatMessage], max_chars: usize) -> Vec<ChatMessage> {
    const PROTECTED: usize = 2;
    let total: usize = messages.iter().map(|m| char_len(&m.content)).sum();
    if total <= max_chars {
        return messages.to_vec();
    }
    let fixed: usize = messages
        .iter()
        .take(PROTECTED.min(messages.len()))
        .map(|m| char_len(&m.content))
        .sum();
    let mut left = max_chars.saturating_sub(fixed);
    // 从新到旧分配预算。
    let mut allowed = vec![0usize; messages.len()];
    for i in (PROTECTED.min(messages.len())..messages.len()).rev() {
        let size = char_len(&messages[i].content);
        let take = size.min(left);
        allowed[i] = take;
        left = left.saturating_sub(take);
    }
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i < PROTECTED || char_len(&m.content) <= allowed[i] {
                return m.clone();
            }
            let kept: String = m.content.chars().take(allowed[i]).collect();
            let mut trimmed = m.clone();
            trimmed.content = format!("{kept}…[context trimmed]");
            trimmed
        })
        .collect()
}

/// 按字符数截断（超出附省略标记）。
pub fn truncate_chars(s: &str, max: usize) -> String {
    if char_len(s) <= max {
        s.to_owned()
    } else {
        let kept: String = s.chars().take(max).collect();
        format!("{kept}…[truncated]")
    }
}

fn format_system(input: &ContextInput, policy: &RolePolicy) -> String {
    let mut s = format!(
        "{}\n\n# 任务目标\n{}\n\n# 约束\n- 隐私级别：{}\n- 最大并行：{}",
        policy.system_prompt,
        input.goal,
        privacy_label(input.constraints.privacy),
        input.constraints.max_parallel,
    );
    if let Some(secs) = input.constraints.deadline_secs {
        s.push_str(&format!("\n- 截止时间：{secs} 秒"));
    }
    if input.has_tools {
        s.push_str(
            "\n\n# 工具使用说明\n你可以按需请求工具调用：一轮可请求多个调用；收到结果后继续，\
直到能给出最终答案。完成后直接输出最终答案文本，不要再请求工具调用。",
        );
    }
    if !input.memory_brief.is_empty() {
        s.push_str("\n\n# 相关记忆与历史经验（仅供参考，须遵守当前权限与约束）\n");
        s.push_str(&truncate_chars(input.memory_brief, 1200));
    }
    s
}

/// 工具调用失败自纠错提示（M8-C）：把失败诊断回喂模型并给出具体修正建议，
/// 避免盲目重复同一错误参数。
pub fn tool_correction_message(tool: &str, code: &str, error: &str) -> ChatMessage {
    ChatMessage::user(format!(
        "# 工具调用纠错\n刚才调用 `{tool}` 失败（{code}）：{error}\n\
         请先诊断失败原因，修正参数或改用可见的替代工具；若属权限不足，请说明限制并给出不越权的方案。\
         不要原样重复相同的失败调用。"
    ))
}

fn format_task(input: &ContextInput) -> String {
    let mut s = format!(
        "# 子任务\n- id: {}\n- 输入：{}",
        input.subtask_id, input.input
    );
    if let Some(diag) = input.repair_diagnosis {
        s.push_str(&format!(
            "\n\n# 自修复诊断（务必换用修正策略）\n{}",
            truncate_chars(diag, 800)
        ));
    }
    if let Some(cp) = input.checkpoint {
        s.push_str(&format!(
            "\n\n# 断点续跑（第 {} 次尝试）\n上次留下的检查点：{}",
            input.attempt, cp
        ));
    }
    s
}

/// 依赖快照段：逐个累加，超出预算的最后一个依赖截断收尾
/// （保留更早的、更基础的依赖信息）。
fn format_dependencies(deps: &[(String, Value)], budget_chars: usize) -> String {
    let mut out = String::from("# 依赖子任务结果\n");
    let mut used = char_len(&out);
    for (i, (id, snapshot)) in deps.iter().enumerate() {
        let json = serde_json::to_string_pretty(snapshot).unwrap_or_else(|_| "{}".to_owned());
        let section = if i == 0 {
            json
        } else {
            format!("\n\n## 依赖子任务 {id}\n{json}")
        };
        let room = budget_chars.saturating_sub(used);
        if char_len(&section) <= room {
            out.push_str(&section);
            used += char_len(&section);
        } else {
            out.push_str(&truncate_chars(&section, room));
            break;
        }
    }
    out
}

fn privacy_label(p: Privacy) -> &'static str {
    match p {
        Privacy::Local => "local（本地硬约束，绝不出网）",
        Privacy::Byok => "byok（用户自备 key）",
        Privacy::Cloud => "cloud（平台兜底允许）",
    }
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}
