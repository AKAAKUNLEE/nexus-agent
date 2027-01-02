//! 内置代码编辑器后端：工作区文件树、文本读写与只追加审计。
//!
//! 与 `TerminalLoop` 的 `fs_read` / `fs_write` 共用 [`nexus_tools::sandbox::resolve_within`]，
//! 保证人工编辑与自主循环受同一路径沙箱、符号链接解析与工作区挂载根约束。

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use nexus_store::Store;
use nexus_tools::sandbox::{canonical_root, resolve_within};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// 编辑器单文件上限（2 MiB，避免把二进制/大日志塞进浏览器）。
pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ENTRIES: usize = 3000;
const MAX_DEPTH: usize = 10;
const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".nexus",
    "dist",
    "__pycache__",
    ".venv",
    ".idea",
    ".vscode",
    "Data",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub dir: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContent {
    pub path: String,
    pub content: String,
    pub size: usize,
    pub language: String,
    pub modified_ms: u64,
}

pub struct EditorService {
    root: PathBuf,
    /// 数据库及其 WAL/SHM/日志副本，禁止从编辑器覆盖。
    protected: Vec<PathBuf>,
}

impl EditorService {
    pub fn new(workspace_root: &Path, db_path: &Path) -> Result<Self, String> {
        let root = canonical_root(workspace_root)
            .map_err(|e| format!("editor workspace root: {e}"))?;
        let mut protected = Vec::new();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let candidate = if suffix.is_empty() {
                db_path.to_path_buf()
            } else {
                PathBuf::from(format!("{}{suffix}", db_path.to_string_lossy()))
            };
            if let Ok(p) = resolve_within(&root, &candidate.to_string_lossy()) {
                protected.push(p);
            }
        }
        Ok(Self { root, protected })
    }

    pub fn workspace_root(&self) -> &Path {
        &self.root
    }

    /// 工作区文件树（扁平列表，前端按 `/` 还原层级；忽略构建产物与数据库目录）。
    pub fn list(&self) -> Result<Vec<FileEntry>, String> {
        let mut out = Vec::new();
        self.walk(&self.root, 0, &mut out)?;
        Ok(out)
    }

    fn walk(&self, dir: &Path, depth: usize, out: &mut Vec<FileEntry>) -> Result<(), String> {
        if out.len() >= MAX_ENTRIES || depth > MAX_DEPTH {
            return Ok(());
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("read dir {}: {e}", dir.display()))?;
        let mut items: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        items.sort();
        for path in items {
            if out.len() >= MAX_ENTRIES {
                break;
            }
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let is_dir = path.is_dir();
            if is_dir && IGNORED_DIRS.iter().any(|skip| name == *skip) {
                continue;
            }
            let rel = self.rel(&path);
            if is_dir {
                out.push(FileEntry {
                    path: rel,
                    name,
                    dir: true,
                    size: None,
                    language: None,
                });
                self.walk(&path, depth + 1, out)?;
            } else {
                let size = std::fs::metadata(&path).ok().map(|m| m.len());
                if size.is_some_and(|s| s as usize > MAX_FILE_BYTES) {
                    continue;
                }
                out.push(FileEntry {
                    language: Some(language_of(&rel)),
                    path: rel,
                    name,
                    dir: false,
                    size,
                });
            }
        }
        Ok(())
    }

    /// 读取 UTF-8 文本文件。
    pub fn read(&self, path: &str) -> Result<FileContent, String> {
        let resolved = self.resolve(path)?;
        if resolved.is_dir() {
            return Err(format!("path is a directory: {path}"));
        }
        let meta = std::fs::metadata(&resolved)
            .map_err(|e| format!("stat {}: {e}", resolved.display()))?;
        if meta.len() as usize > MAX_FILE_BYTES {
            return Err(format!("file too large (max {} bytes)", MAX_FILE_BYTES));
        }
        let content = std::fs::read_to_string(&resolved)
            .map_err(|e| format!("read UTF-8 text {}: {e}", resolved.display()))?;
        let rel = self.rel(&resolved);
        Ok(FileContent {
            modified_ms: modified_ms(&meta),
            language: language_of(&rel),
            size: content.len(),
            path: rel,
            content,
        })
    }

    /// 保存（覆盖写）工作区文件；写操作写入只追加审计。
    pub fn save(
        &self,
        path: &str,
        content: &str,
        actor: Option<&str>,
        store: &Store,
    ) -> Result<FileContent, String> {
        self.write_inner(path, content, false, actor, store)
    }

    /// 新建文件；目标已存在时拒绝。
    pub fn create(
        &self,
        path: &str,
        content: &str,
        actor: Option<&str>,
        store: &Store,
    ) -> Result<FileContent, String> {
        self.write_inner(path, content, true, actor, store)
    }

    fn write_inner(
        &self,
        path: &str,
        content: &str,
        create_only: bool,
        actor: Option<&str>,
        store: &Store,
    ) -> Result<FileContent, String> {
        if content.len() > MAX_FILE_BYTES {
            return Err(format!("content too large (max {} bytes)", MAX_FILE_BYTES));
        }
        let resolved = self.resolve(path)?;
        if resolved == self.root || resolved.is_dir() {
            return Err(format!("cannot write directory: {path}"));
        }
        if self.protected.contains(&resolved) {
            return Err(format!("protected file: {path}"));
        }
        if create_only && resolved.exists() {
            return Err(format!("file already exists: {path}"));
        }
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        std::fs::write(&resolved, content)
            .map_err(|e| format!("write {}: {e}", resolved.display()))?;
        let rel = self.rel(&resolved);
        let language = language_of(&rel);
        let _ = store.append_audit(
            "editor_write",
            None,
            actor,
            &json!({
                "path": rel,
                "language": language,
                "bytes": content.len(),
                "created": create_only,
            }),
        );
        let modified_ms = std::fs::metadata(&resolved)
            .ok()
            .as_ref()
            .map(modified_ms)
            .unwrap_or(0);
        Ok(FileContent {
            path: rel,
            content: content.to_owned(),
            size: content.len(),
            language,
            modified_ms,
        })
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        resolve_within(&self.root, path).map_err(|e| e.to_string())
    }

    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

fn modified_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 依据扩展名给出语言标识（前端据此选择轻量语法高亮词表）。
pub fn language_of(path: &str) -> String {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" | "tsx" => "typescript",
        "ts" => "typescript",
        "json" => "json",
        "toml" => "toml",
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "css" | "scss" => "css",
        "sql" => "sql",
        "sh" | "bash" | "ps1" | "cmd" | "bat" => "shell",
        "yaml" | "yml" => "yaml",
        "go" => "go",
        "java" => "java",
        "c" | "h" => "c",
        "cpp" | "cc" | "hpp" => "cpp",
        "cs" => "csharp",
        "xml" => "xml",
        _ => "text",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn setup() -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!(
            "nexus-editor-unit-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target").join("ignored.o"), "binary").unwrap();
        let db = dir.join("Data").join("nexus.db");
        std::fs::create_dir_all(dir.join("Data")).unwrap();
        let store = Store::open(&db).unwrap();
        (dir, store)
    }

    #[test]
    fn editor_lists_reads_and_saves_within_sandbox() {
        let (dir, store) = setup();
        let svc = EditorService::new(&dir, &dir.join("Data").join("nexus.db")).unwrap();
        let items = svc.list().unwrap();
        assert!(items.iter().any(|e| e.path == "src/main.rs" && !e.dir));
        assert!(!items.iter().any(|e| e.path == "target/ignored.o"));
        assert!(!items.iter().any(|e| e.path.starts_with("Data/")));

        let file = svc.read("src/main.rs").unwrap();
        assert_eq!(file.content, "fn main() {}\n");
        assert_eq!(file.language, "rust");

        let saved = svc.save("src/main.rs", "fn main() { println!(\"hi\"); }\n", Some("web"), &store).unwrap();
        assert_eq!(svc.read("src/main.rs").unwrap().content, saved.content);
        assert!(svc.create("src/new.py", "print(1)\n", Some("web"), &store).is_ok());
        assert!(svc.create("src/new.py", "x", Some("web"), &store).is_err());

        let entries = store.query_audit(None, None, 100).unwrap();
        assert!(entries.iter().any(|e| e.kind == "editor_write" && e.payload["path"] == "src/main.rs"));
        assert!(entries.iter().any(|e| e.kind == "editor_write" && e.payload["created"] == true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_rejects_escape_and_protected_db() {
        let (dir, store) = setup();
        let db = dir.join("Data").join("nexus.db");
        let svc = EditorService::new(&dir, &db).unwrap();
        assert!(svc.read("../outside.txt").is_err());
        assert!(svc.save("../outside.txt", "x", None, &store).is_err());
        assert!(svc.save("Data/nexus.db", "corrupt", None, &store).is_err());
        assert!(store.journal_mode().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn language_detection() {
        assert_eq!(language_of("a/b.rs"), "rust");
        assert_eq!(language_of("a/b.py"), "python");
        assert_eq!(language_of("a/b.unknown"), "text");
    }
}
