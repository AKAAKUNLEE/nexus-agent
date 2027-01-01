//! M13 确定性代码库索引（RepoMap）：纯本地只读解析文件符号、导入与内容指纹。
//!
//! 设计边界：
//! - 仅索引工作区内文本源码，跳过 `.git`/`target`/`node_modules`/`dist` 等构建产物与隐藏目录；
//! - 不跟随符号链接、不执行任何外部命令、不出网；
//! - 索引结果用于给规划与编码阶段提供项目上下文，不替代路径沙箱或审批门禁。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use nexus_store::RepoFileInput;

const MAX_FILES: usize = 400;
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_SYMBOLS: usize = 30;
const MAX_IMPORTS: usize = 40;
const SKIP_DIRS: [&str; 9] = [
    ".git",
    "target",
    "node_modules",
    "dist",
    "dist-portable",
    "build",
    ".venv",
    "__pycache__",
    ".next",
];

/// 语言识别；未知后缀返回空字符串（仍记录路径与指纹，但不解析符号）。
pub fn language_of(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "rs" => "rust",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" => "javascript",
        "py" => "python",
        "sql" => "sql",
        "toml" => "toml",
        "json" => "json",
        "md" => "markdown",
        "html" | "htm" => "html",
        "css" => "css",
        "sh" | "cmd" | "ps1" => "shell",
        _ => "",
    }
}

fn is_code(language: &str) -> bool {
    matches!(language, "rust" | "typescript" | "javascript" | "python")
}

/// FNV-1a 64-bit 指纹，避免新增哈希依赖。
pub fn content_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn id_at(text: &str) -> Option<&str> {
    let s = text.trim_start();
    let mut chars = s.char_indices();
    let first = chars.next()?;
    if !(first.1.is_ascii_alphabetic() || first.1 == '_') {
        return None;
    }
    let mut end = first.0 + first.1.len_utf8();
    for (idx, ch) in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    Some(&s[..end])
}

/// 从单行源码中提取声明符号与导入路径（确定性，不依赖外部解析器）。
pub fn extract_line(line: &str, language: &str) -> (Vec<String>, Vec<String>) {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
        return (Vec::new(), Vec::new());
    }
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    match language {
        "rust" => {
            if let Some(rest) = trimmed.strip_prefix("use ") {
                let raw = rest.trim().trim_end_matches(';').trim();
                if !raw.is_empty() && raw.len() <= 120 {
                    imports.push(raw.replace("::", "/").replace(" as ", "/"));
                }
            }
            let mut words = trimmed.split_whitespace();
            let mut prefix = Vec::new();
            while let Some(w) = words.next() {
                if matches!(
                    w,
                    "pub" | "pub(crate)" | "pub(super)" | "async" | "unsafe" | "extern" | "const"
                ) && prefix.len() < 4
                {
                    prefix.push(w);
                    continue;
                }
                if matches!(w, "fn" | "struct" | "enum" | "trait" | "mod" | "type")
                    && let Some(word) = words.next()
                    && let Some(id) = id_at(word.trim_start_matches('<'))
                {
                    symbols.push(id.to_owned());
                }
                break;
            }
        }
        "python" => {
            let mut words = trimmed.split_whitespace();
            match words.next() {
                Some("import" | "from") => {
                    let raw = trimmed
                        .trim_start_matches("from ")
                        .trim_start_matches("import ")
                        .split(" import ")
                        .next()
                        .unwrap_or("")
                        .replace('.', "/");
                    if !raw.is_empty() && raw.len() <= 120 {
                        imports.push(raw);
                    }
                }
                Some("def" | "class") => {
                    if let Some(id) = words.next().and_then(|w| id_at(w)) {
                        symbols.push(id.to_owned());
                    }
                }
                _ => {}
            }
        }
        "typescript" | "javascript" => {
            if let Some(idx) = trimmed.find("from ") {
                let after = trimmed[idx + 5..].trim();
                let quote = after.chars().next();
                if matches!(quote, Some('\'') | Some('"')) {
                    let rest = &after[1..];
                if let Some(q) = quote {
                    let end = rest.find(q).unwrap_or(rest.len());
                    let raw = &rest[..end];
                    if !raw.is_empty() && raw.len() <= 120 {
                        imports.push(raw.trim_start_matches("./").trim_start_matches("../").to_owned());
                    }
                }
                }
            }
            let mut words = trimmed.split_whitespace();
            let mut prefix = Vec::new();
            while let Some(w) = words.next() {
                if matches!(w, "export" | "default" | "async" | "declare") && prefix.len() < 3 {
                    prefix.push(w);
                    continue;
                }
                if matches!(w, "function" | "class" | "interface" | "type" | "const" | "let" | "var")
                    && let Some(id) = words.next().and_then(|w| id_at(w))
                {
                    symbols.push(id.to_owned());
                }
                break;
            }
        }
        _ => {}
    }
    (symbols, imports)
}

fn parse_file(rel: &str, bytes: &[u8], language: &str, tenant_id: &str) -> RepoFileInput {
    let text = String::from_utf8_lossy(bytes);
    let mut symbols = BTreeSet::new();
    let mut imports = BTreeSet::new();
    if is_code(language) {
        for line in text.lines() {
            let (s, i) = extract_line(line, language);
            for item in s {
                if symbols.len() < MAX_SYMBOLS {
                    symbols.insert(item);
                }
            }
            for item in i {
                if imports.len() < MAX_IMPORTS {
                    imports.insert(item);
                }
            }
        }
    }
    RepoFileInput {
        path: rel.to_owned(),
        language: language.to_owned(),
        symbols: symbols.into_iter().collect(),
        imports: imports.into_iter().collect(),
        hash: content_hash(bytes),
        lines: text.lines().count(),
        tenant_id: tenant_id.to_owned(),
    }
}

/// 递归索引工作区；返回按路径排序的文件索引列表（最多 `MAX_FILES` 个）。
pub fn index_workspace(root: &Path, tenant_id: &str) -> Vec<RepoFileInput> {
    if !root.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        children.sort();
        for path in children {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with('.') && name != ".env" {
                continue;
            }
            if meta.is_dir() {
                if !SKIP_DIRS.contains(&name) {
                    stack.push(path);
                }
                continue;
            }
            if !meta.is_file() || meta.len() as usize > MAX_FILE_BYTES || out.len() >= MAX_FILES {
                continue;
            }
            let language = language_of(&path);
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            // 过滤明显的二进制内容。
            if bytes.iter().take(512).any(|&b| b == 0) {
                continue;
            }
            out.push(parse_file(&rel, &bytes, language, tenant_id));
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// 从目标或交付文本中提取工作区相对路径（排除 `..` 穿越）。
pub fn paths_in_text(text: &str) -> Vec<String> {
    const EXTS: [&str; 12] = [
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".sql", ".toml", ".json", ".html", ".css",
        ".ps1",
    ];
    let mut out = BTreeSet::new();
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut BTreeSet<String>| {
        let t = token
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '/' | '_' | '.' | '-'));
        let lower = t.to_ascii_lowercase();
        if EXTS.iter().any(|e| lower.ends_with(e))
            && !t.contains("..")
            && !t.starts_with('/')
            && t.contains('/')
            && t.len() <= 160
        {
            out.insert(t.to_owned());
        }
        token.clear();
    };
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '/' | '_' | '.' | '-') {
            token.push(ch);
        } else {
            flush(&mut token, &mut out);
        }
    }
    flush(&mut token, &mut out);
    out.into_iter().collect()
}

/// 生成可注入模型上下文的紧凑项目摘要。
pub fn context_summary(files: &[nexus_store::RepoFile], limit: usize) -> String {
    let mut out = String::new();
    for file in files.iter().take(60) {
        let symbols = if file.symbols.is_empty() {
            "-".to_owned()
        } else {
            file.symbols.iter().take(8).cloned().collect::<Vec<_>>().join(",")
        };
        let imports = if file.imports.is_empty() {
            "-".to_owned()
        } else {
            file.imports.iter().take(5).cloned().collect::<Vec<_>>().join(",")
        };
        let line = format!(
            "{} [{} {}行] 符号:{} 导入:{}\n",
            file.path, file.language, file.lines, symbols, imports
        );
        if out.len() + line.len() > limit {
            break;
        }
        out.push_str(&line);
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_workspace_extracts_symbols_imports_and_skips_build_dirs() {
        let root = std::env::temp_dir().join(format!("nexus-codemap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("crates/nexus-runtime/src")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("apps/web/src")).unwrap();
        fs::write(
            root.join("crates/nexus-runtime/src/coding.rs"),
            "use crate::planner::PlanHints;\npub fn coding_dag(goal: &str) -> Vec<SubTask> { vec![] }\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/nexus-runtime/src/planner.rs"),
            "use crate::coding::coding_dag;\npub struct DynamicPlanner;\n",
        )
        .unwrap();
        fs::write(
            root.join("apps/web/src/App.tsx"),
            "import Tasks from './views/Tasks';\nexport function App() { return null; }\n",
        )
        .unwrap();
        fs::write(root.join("target/debug/generated.rs"), "pub fn ignored() {}\n").unwrap();

        let items = index_workspace(&root, "t-1");
        assert_eq!(items.len(), 3);
        let coding = items
            .iter()
            .find(|i| i.path == "crates/nexus-runtime/src/coding.rs")
            .unwrap();
        assert_eq!(coding.language, "rust");
        assert!(coding.symbols.contains(&"coding_dag".to_owned()));
        assert!(coding.imports.iter().any(|i| i.contains("planner")));
        assert_eq!(
            coding.hash,
            content_hash(b"use crate::planner::PlanHints;\npub fn coding_dag(goal: &str) -> Vec<SubTask> { vec![] }\n")
        );
        let app = items.iter().find(|i| i.path == "apps/web/src/App.tsx").unwrap();
        assert!(app.symbols.contains(&"App".to_owned()));
        assert!(paths_in_text("修改 crates/nexus-runtime/src/coding.rs 与 apps/web/src/App.tsx").len() == 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_line_handles_python_and_rust() {
        let (s, i) = extract_line("from app.core import config", "python");
        assert!(i.contains(&"app/core".to_owned()));
        assert!(s.is_empty());
        let (s, _) = extract_line("pub async fn run_task() -> Result<()>", "rust");
        assert_eq!(s, vec!["run_task"]);
    }
}
