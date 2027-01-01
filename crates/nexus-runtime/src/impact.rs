//! M13 变更影响分析与增量验证计划：基于本地 RepoMap 的导入/符号反向依赖传播。
//!
//! 纯确定性只读分析：只给出「哪些文件可能受影响、应优先跑哪些验证命令」，
//! 绝不自动执行写文件或命令；实际执行仍须角色权限位、路径沙箱与审批门禁。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use nexus_store::RepoFile;

use crate::codemap::{content_hash, paths_in_text};

#[derive(Debug, Clone, PartialEq)]
pub struct ImpactReport {
    pub changed: Vec<String>,
    pub impacted: Vec<String>,
    pub verification: Vec<String>,
    pub reasons: Vec<String>,
}

/// 稳定的变更集 ID（同目标/轮次/文件集合幂等）。
pub fn change_set_id(code: &str, round: i64, files: &[String]) -> String {
    let key = format!("{code}:{round}:{}", files.join(","));
    format!("cs-{code}-r{round}-{}", &content_hash(key.as_bytes())[..8])
}

fn stem_of(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn import_segments(imp: &str) -> Vec<String> {
    imp.replace('\\', "/")
        .split('/')
        .map(|s| s.trim().trim_matches(|c: char| c == '\'' || c == '"'))
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .filter(|s| !matches!(*s, "crate" | "super" | "self" | "src" | "use"))
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

/// 将一条导入解析到 RepoMap 中可能对应的源文件（路径后缀或符号命中）。
fn resolve_import(from: &str, imp: &str, files: &[RepoFile]) -> Vec<(String, String)> {
    let segs = import_segments(imp);
    if segs.is_empty() {
        return Vec::new();
    }
    let from_dir = Path::new(from).parent().and_then(|p| p.to_str()).unwrap_or("");
    let last = segs.last().map(String::as_str).unwrap_or("");
    let parent = if segs.len() >= 2 {
        Some(segs[segs.len() - 2].as_str())
    } else {
        None
    };
    let mut hits = Vec::new();
    for f in files {
        if f.path == from {
            continue;
        }
        let low = f.path.to_ascii_lowercase();
        let stem = stem_of(&f.path);
        let mut reason = None;
        let rel_from = if from_dir.is_empty() {
            segs.join("/")
        } else {
            format!("{from_dir}/{}", segs.join("/"))
        };
        if low.ends_with(&format!("/{rel_from}")) || low == rel_from {
            reason = Some(format!("{from} -> {}（相对路径）", f.path));
        } else if parent.is_some_and(|p| low.contains(&format!("/{p}/")) || low.ends_with(&format!("/{p}.rs")))
            && (stem == last || last == "mod")
        {
            reason = Some(format!("{from} -> {}（模块路径）", f.path));
        } else if stem == last || (last == "mod" && stem == "mod") {
            reason = Some(format!("{from} -> {}（文件 basename）", f.path));
        } else if f
            .symbols
            .iter()
            .any(|s| s.eq_ignore_ascii_case(last))
        {
            reason = Some(format!("{from} -> {}（导入符号 {last}）", f.path));
        }
        if let Some(r) = reason {
            hits.push((f.path.clone(), r));
            if hits.len() >= 8 {
                break;
            }
        }
    }
    hits
}

/// 反向依赖边：被依赖文件 → 依赖它的文件及原因。
type ReverseEdges = BTreeMap<String, Vec<(String, String)>>;

/// 构建反向依赖图：被依赖文件 → 依赖它的文件。
fn reverse_edges(files: &[RepoFile]) -> (ReverseEdges, BTreeSet<String>) {
    let mut edges: ReverseEdges = BTreeMap::new();
    let mut imported = BTreeSet::new();
    for f in files {
        for imp in &f.imports {
            for (target, reason) in resolve_import(&f.path, imp, files) {
                imported.insert(target.clone());
                edges.entry(target).or_default().push((f.path.clone(), reason));
            }
        }
    }
    (edges, imported)
}

/// 按改动文件计算有界影响面与增量验证命令。
pub fn analyze(files: &[RepoFile], changed: &[String]) -> ImpactReport {
    let known: BTreeSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
    let changed: Vec<String> = changed
        .iter()
        .filter(|p| known.contains(p.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if changed.is_empty() {
        return ImpactReport {
            changed: Vec::new(),
            impacted: Vec::new(),
            verification: Vec::new(),
            reasons: Vec::new(),
        };
    }
    let (edges, _imported) = reverse_edges(files);
    let mut impacted = BTreeSet::new();
    let mut reasons = Vec::new();
    let mut queue: VecDeque<(String, usize)> = changed
        .iter()
        .map(|p| (p.clone(), 0usize))
        .collect();
    while let Some((path, depth)) = queue.pop_front() {
        if depth >= 2 {
            continue;
        }
        for (dependent, reason) in edges.get(&path).into_iter().flatten() {
            if !changed.contains(dependent) && impacted.insert(dependent.clone()) {
                if reasons.len() < 30 {
                    reasons.push(reason.clone());
                }
                if queue.len() < 80 {
                    queue.push_back((dependent.clone(), depth + 1));
                }
            }
        }
    }
    let impacted: Vec<String> = impacted.into_iter().take(40).collect();
    let verification = verification_commands(&changed, &impacted);
    ImpactReport {
        changed,
        impacted,
        verification,
        reasons,
    }
}

/// 生成定向验证命令建议（只产出建议，不执行）。
pub fn verification_commands(changed: &[String], impacted: &[String]) -> Vec<String> {
    let all: Vec<&str> = changed
        .iter()
        .chain(impacted.iter())
        .map(String::as_str)
        .collect();
    let mut crates = BTreeSet::new();
    let mut web = false;
    let mut desktop = false;
    let mut store_schema = false;
    for path in &all {
        if let Some(rest) = path.strip_prefix("crates/")
            && let Some(crate_name) = rest.split('/').next()
        {
            crates.insert(crate_name.to_owned());
        }
        if path.starts_with("apps/web/") {
            web = true;
        }
        if path.starts_with("apps/desktop/") {
            desktop = true;
        }
        if path.ends_with("migrate.rs") || path.ends_with(".sql") {
            store_schema = true;
        }
    }
    if store_schema {
        crates.insert("nexus-store".to_owned());
    }
    let mut cmds: Vec<String> = crates
        .iter()
        .map(|c| format!("cargo test -p {c}"))
        .collect();
    if crates.len() > 1 {
        cmds.push("cargo clippy --workspace --all-targets -- -D warnings".to_owned());
    }
    if web {
        cmds.push("npm.cmd run --prefix apps/web build".to_owned());
    }
    if desktop {
        cmds.push("npm.cmd run --prefix apps/desktop build".to_owned());
    }
    if cmds.is_empty() && !changed.is_empty() {
        cmds.push("cargo test --workspace".to_owned());
    }
    cmds.truncate(8);
    cmds
}

/// 从目标文本选择最相关的改动文件：优先精确路径，其次 ASCII 关键词与符号匹配。
pub fn select_changed_files(files: &[RepoFile], goal: &str, max: usize) -> Vec<String> {
        let exact = paths_in_text(goal);
        let mut picked = BTreeSet::new();
    for p in &exact {
        if files.iter().any(|f| &f.path == p) {
            picked.insert(p.clone());
        }
    }
    if !picked.is_empty() {
        return picked.into_iter().take(max).collect();
    }
    let keywords: BTreeSet<String> = goal
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| w.len() >= 4)
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if keywords.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(usize, String)> = files
        .iter()
        .map(|f| {
            let hay = format!("{} {}", f.path, f.symbols.join(" ")).to_ascii_lowercase();
            let score = keywords.iter().filter(|k| hay.contains(k.as_str())).count();
            (score, f.path.clone())
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(max).map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::RepoFile;

    fn file(path: &str, symbols: &[&str], imports: &[&str]) -> RepoFile {
        RepoFile {
            path: path.into(),
            language: "rust".into(),
            symbols: symbols.iter().map(|s| s.to_string()).collect(),
            imports: imports.iter().map(|s| s.to_string()).collect(),
            hash: "h".into(),
            lines: 10,
            tenant_id: String::new(),
            updated_ms: 1,
        }
    }

    #[test]
    fn reverse_dependency_graph_propagates_impact_and_verification() {
        let files = vec![
            file("crates/nexus-runtime/src/coding.rs", &["coding_dag"], &["crate/planner/PlanHints"]),
            file("crates/nexus-runtime/src/planner.rs", &["DynamicPlanner", "PlanHints"], &["crate/coding/coding_dag"]),
            file("crates/nexus-runtime/src/runtime.rs", &["Runtime"], &["crate/planner/DynamicPlanner"]),
            file("apps/web/src/App.tsx", &["App"], &["views/Tasks"]),
            file("apps/web/src/views/Tasks.tsx", &["Tasks"], &[]),
        ];
        let report = analyze(&files, &["crates/nexus-runtime/src/coding.rs".into()]);
        assert_eq!(report.changed.len(), 1);
        assert!(report.impacted.contains(&"crates/nexus-runtime/src/planner.rs".to_owned()));
        assert!(report.impacted.contains(&"crates/nexus-runtime/src/runtime.rs".to_owned()));
        assert!(report.verification.contains(&"cargo test -p nexus-runtime".to_owned()));
        assert!(!report.reasons.is_empty());

        let web = analyze(&files, &["apps/web/src/views/Tasks.tsx".into()]);
        assert!(web.impacted.contains(&"apps/web/src/App.tsx".to_owned()));
        assert!(web.verification.contains(&"npm.cmd run --prefix apps/web build".to_owned()));
    }

    #[test]
    fn select_changed_files_prefers_exact_paths_and_keywords() {
        let files = vec![
            file("crates/nexus-runtime/src/coding.rs", &["coding_dag"], &[]),
            file("crates/nexus-store/src/migrate.rs", &["run"], &[]),
        ];
        assert_eq!(
            select_changed_files(&files, "修复 crates/nexus-runtime/src/coding.rs", 3),
            vec!["crates/nexus-runtime/src/coding.rs"]
        );
        assert_eq!(
            select_changed_files(&files, "upgrade coding_dag loop", 1),
            vec!["crates/nexus-runtime/src/coding.rs"]
        );
        assert!(change_set_id("T-1", 1, &["a.rs".into()]).starts_with("cs-T-1-r1-"));
    }
}
