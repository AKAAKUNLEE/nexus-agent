//! 终端循环上下文：项目规则感知、工作区地图、预算裁剪与工具纠错。
//!
//! 裁剪只截断内容、绝不删消息——tool_calls/tool_result 配对被拆散会导致
//! provider wire 校验失败。

use std::path::Path;

use nexus_model::ChatMessage;

/// 读取项目规则文件（对标 Claude Code `CLAUDE.md` / `AGENTS.md`）：
/// 按序查找 `.nexus/rules.md`、`CLAUDE.md`、`AGENTS.md`。
pub fn load_project_rules(workspace_root: &Path) -> String {
    for rel in [".nexus/rules.md", "CLAUDE.md", "AGENTS.md"] {
        let path = workspace_root.join(rel);
        if let Ok(content) = std::fs::read_to_string(&path)
            && !content.trim().is_empty()
        {
            return content;
        }
    }
    String::new()
}

/// 只读工作区地图（顶层目录/文件摘要，最多 80 项，不递归大目录）。
pub fn workspace_map(workspace_root: &Path) -> String {
    const MAX_ENTRIES: usize = 80;
    let Ok(rd) = std::fs::read_dir(workspace_root) else {
        return String::new();
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten().take(MAX_ENTRIES * 2) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && name != ".nexus" {
            continue;
        }
        if entry.path().is_dir() {
            dirs.push(format!("{name}/"));
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    let mut out = Vec::new();
    for d in dirs.iter().take(MAX_ENTRIES) {
        out.push(d.clone());
    }
    for f in files.iter().take(MAX_ENTRIES.saturating_sub(out.len())) {
        out.push(f.clone());
    }
    out.join("  ")
}

/// 每次模型调用前复裁：保护前两条（system + 最近用户输入），
/// 预算按**新→旧**分配，超限消息截断并打标，消息数量与顺序不变。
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

/// 压缩历史：保留 system 与最近 `keep_recent` 条消息，
/// 中间部分折叠为一条 user 摘要（`/compact` 与自动压缩共用）。
pub fn compact_messages(messages: &[ChatMessage], keep_recent: usize) -> Vec<ChatMessage> {
    if messages.len() <= keep_recent + 2 {
        return messages.to_vec();
    }
    let split = messages.len() - keep_recent;
    let mut summary = String::from("# 对话压缩摘要\n以下是此前已完成的交互要点（详细内容已省略）：\n");
    for m in messages.iter().skip(1).take(split - 1) {
        let line = truncate_chars(&m.content, 240);
        summary.push_str(&format!("- [{}] {}\n", m.role, line));
    }
    let mut out = vec![messages[0].clone(), ChatMessage::user(summary)];
    out.extend_from_slice(&messages[split..]);
    out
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

/// 工具调用失败自纠错提示：把失败诊断回喂模型，避免盲目重复同一错误参数。
pub fn tool_correction_message(tool: &str, code: &str, error: &str) -> ChatMessage {
    ChatMessage::user(format!(
        "# 工具调用纠错\n刚才调用 `{tool}` 失败（{code}）：{error}\n\
         请先诊断失败原因，修正参数或改用可见的替代工具；若属权限不足，请说明限制并给出不越权的方案。\
         不要原样重复相同的失败调用。"
    ))
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_to_budget_preserves_order_and_pairing() {
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("goal"),
            ChatMessage::with_tool_calls("", vec![]),
            ChatMessage::tool_result("c1", "x".repeat(100)),
        ];
        let fitted = fit_to_budget(&msgs, 120);
        assert_eq!(fitted.len(), msgs.len());
        assert_eq!(fitted[0].content, "sys");
        assert_eq!(fitted[1].content, "goal");
        assert_eq!(fitted[3].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn compact_keeps_system_and_recent() {
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("u1")];
        for i in 0..8 {
            msgs.push(ChatMessage::assistant(format!("a{i}")));
        }
        msgs.push(ChatMessage::user("last"));
        let compact = compact_messages(&msgs, 2);
        assert_eq!(compact[0].role, "system");
        assert!(compact[1].content.contains("对话压缩摘要"));
        assert_eq!(compact.len(), 4);
        assert_eq!(compact.last().unwrap().content, "last");
    }
}
