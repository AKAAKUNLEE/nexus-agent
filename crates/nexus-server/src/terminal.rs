//! 内嵌多终端：受控 shell 会话、cwd 沙箱、输出上限与只追加审计。
//!
//! 与 `TerminalLoop` 的 `shell_exec` 共用 `CommandRunner` 白名单/超时/输出截断，
//! 并复用 `resolve_within` 将每个终端的工作目录钉在工作区挂载根内。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nexus_store::Store;
use nexus_tools::command::CommandRunner;
use nexus_tools::sandbox::{canonical_root, resolve_within};
use serde_json::{Value, json};

pub const SHELLS: &[&str] = &["powershell", "cmd", "bash", "python", "nexus"];
pub const MAX_COMMAND_LEN: usize = 4096;
const MAX_SESSIONS: usize = 8;
const MAX_SESSIONS_COMPACT: usize = 4;
const MAX_HISTORY: usize = 50;
const MAX_BUFFER: usize = 64 * 1024;
const MAX_BUFFER_COMPACT: usize = 16 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

struct Session {
    id: String,
    shell: String,
    cwd: PathBuf,
    history: Vec<String>,
    output: String,
}

pub struct TerminalManager {
    root: PathBuf,
    whitelist: Vec<String>,
    compact: AtomicBool,
    sessions: Mutex<HashMap<String, Session>>,
}

impl TerminalManager {
    pub fn new(workspace_root: &Path, shell_whitelist: Vec<String>, compact: bool) -> Result<Self, String> {
        let root = canonical_root(workspace_root)
            .map_err(|e| format!("terminal workspace root: {e}"))?;
        Ok(Self {
            root,
            whitelist: shell_whitelist,
            compact: AtomicBool::new(compact),
            sessions: Mutex::new(HashMap::new()),
        })
    }

    pub fn compact(&self) -> bool {
        self.compact.load(Ordering::Relaxed)
    }

    pub fn set_compact(&self, compact: bool) {
        self.compact.store(compact, Ordering::Relaxed);
    }

    pub fn max_terminals(&self) -> usize {
        if self.compact() { MAX_SESSIONS_COMPACT } else { MAX_SESSIONS }
    }

    pub fn list(&self) -> Vec<Value> {
        let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<&String> = map.keys().collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| map.get(id).map(|s| self.snapshot(s)))
            .collect()
    }

    pub fn get(&self, id: &str) -> Result<Value, String> {
        let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id)
            .map(|s| self.snapshot(s))
            .ok_or_else(|| format!("terminal not found: {id}"))
    }

    pub fn open(&self, shell: Option<&str>) -> Result<Value, String> {
        let shell = normalize_shell(shell.unwrap_or("powershell"))?;
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let cap = self.max_terminals();
        if map.len() >= cap {
            return Err(format!("terminal limit reached ({cap})"));
        }
        let mut n = 1;
        while map.contains_key(&format!("t{n}")) {
            n += 1;
        }
        let id = format!("t{n}");
        let session = Session {
            id: id.clone(),
            shell,
            cwd: self.root.clone(),
            history: Vec::new(),
            output: String::new(),
        };
        let snap = self.snapshot(&session);
        map.insert(id, session);
        Ok(snap)
    }

    pub fn close(&self, id: &str) -> bool {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(id).is_some()
    }

    pub fn switch_shell(&self, id: &str, shell: &str) -> Result<Value, String> {
        let shell = normalize_shell(shell)?;
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = map.get_mut(id).ok_or_else(|| format!("terminal not found: {id}"))?;
        session.shell = shell;
        Ok(self.snapshot(session))
    }

    /// 执行一条终端命令；内置命令由后端直接处理，外部命令走白名单子进程。
    pub fn exec(
        &self,
        id: &str,
        command: &str,
        store: &Store,
        actor: Option<&str>,
    ) -> Result<Value, String> {
        let command = command.trim();
        if command.is_empty() {
            return Err("command must not be empty".into());
        }
        if command.len() > MAX_COMMAND_LEN {
            return Err(format!("command too long (max {MAX_COMMAND_LEN} chars)"));
        }
        let (argv, builtin_out) = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let session = map.get_mut(id).ok_or_else(|| format!("terminal not found: {id}"))?;
            let shell = session.shell.clone();
            let (argv, output) = match builtin(command, session, &self.root)? {
                Some(out) => (None, Some(out)),
                None => (Some(build_argv(&shell, command)), None),
            };
            (argv, output)
        };

        let (stdout, stderr, exit_code, truncated) = if let Some(out) = builtin_out {
            (out, String::new(), 0, false)
        } else {
            let argv = argv.expect("external command argv");
            if argv.is_empty() {
                return Err("nexus 内置终端仅支持内置命令与 run <goal>；其他命令请切换 shell".into());
            }
            let program = argv[0].clone();
            if !self.whitelist.iter().any(|w| w == &program) {
                return Err(format!("executable '{program}' is not in whitelist"));
            }
            let cap = self.buffer_cap();
            let runner = CommandRunner::new(self.whitelist.clone(), DEFAULT_TIMEOUT, cap);
            let cwd = {
                let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                map.get(id).map(|s| s.cwd.clone()).unwrap_or_else(|| self.root.clone())
            };
            match runner.run(&argv, Some(&cwd), Some(DEFAULT_TIMEOUT)) {
                Ok(out) => (out.stdout, out.stderr, out.exit_code.unwrap_or(-1), out.truncated),
                Err(e) => (String::new(), e.to_string(), -1, false),
            }
        };

        self.record(id, command, &stdout, &stderr, exit_code, truncated, store, actor)
    }

    /// 记录一次由工作台侧处理的终端命令（例如 nexus 终端的 `run <goal>`），
    /// 统一写入终端输出缓冲与只追加审计。
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        id: &str,
        command: &str,
        stdout: &str,
        stderr: &str,
        exit_code: i32,
        truncated: bool,
        store: &Store,
        actor: Option<&str>,
    ) -> Result<Value, String> {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = map.get_mut(id) {
            session.history.push(command.to_owned());
            if session.history.len() > MAX_HISTORY {
                session.history.remove(0);
            }
            let prompt = format!(
                "[{}] {}$ {}\n",
                session.shell,
                self.rel(&session.cwd),
                command
            );
            let mut chunk = prompt;
            if !stdout.is_empty() {
                chunk.push_str(stdout);
                if !chunk.ends_with('\n') {
                    chunk.push('\n');
                }
            }
            if !stderr.is_empty() {
                chunk.push_str(stderr);
                if !chunk.ends_with('\n') {
                    chunk.push('\n');
                }
            }
            append_capped(&mut session.output, &chunk, self.buffer_cap());
        }
        let _ = store.append_audit(
            "terminal_exec",
            None,
            actor,
            &json!({
                "terminal_id": id,
                "shell": map.get(id).map(|s| s.shell.clone()).unwrap_or_default(),
                "cwd": map.get(id).map(|s| self.rel(&s.cwd)).unwrap_or_default(),
                "command": command,
                "exit_code": exit_code,
                "truncated": truncated,
            }),
        );
        Ok(json!({
            "terminal_id": id,
            "shell": map.get(id).map(|s| s.shell.clone()).unwrap_or_default(),
            "cwd": map.get(id).map(|s| self.rel(&s.cwd)).unwrap_or_default(),
            "command": command,
            "stdout": stdout,
            "stderr": stderr,
            "exit_code": exit_code,
            "truncated": truncated,
        }))
    }

    fn buffer_cap(&self) -> usize {
        if self.compact() { MAX_BUFFER_COMPACT } else { MAX_BUFFER }
    }

    fn snapshot(&self, s: &Session) -> Value {
        json!({
            "id": s.id,
            "shell": s.shell,
            "cwd": self.rel(&s.cwd),
            "history": s.history,
            "output": s.output,
        })
    }

    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

fn normalize_shell(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    if SHELLS.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(format!("shell must be one of: {}", SHELLS.join(", ")))
    }
}

fn build_argv(shell: &str, command: &str) -> Vec<String> {
    match shell {
        "powershell" => vec!["powershell".into(), "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), command.to_owned()],
        "cmd" => vec!["cmd".into(), "/d".into(), "/c".into(), command.to_owned()],
        "bash" => vec!["bash".into(), "-lc".into(), command.to_owned()],
        "python" => vec!["python".into(), "-B".into(), "-c".into(), command.to_owned()],
        _ => vec![],
    }
}

/// 内置命令在任意 shell 下可用：help / clear / pwd / cd / shell / history。
fn builtin(command: &str, session: &mut Session, root: &Path) -> Result<Option<String>, String> {
    let (head, rest) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
    let arg = rest.trim();
    match head.to_ascii_lowercase().as_str() {
        "help" => Ok(Some(
            "内置命令：help | clear | pwd | cd <dir> | shell <powershell|cmd|bash|python|nexus> | history\n\
             nexus 内置终端可用 run <goal> 启动自主循环；其他终端外部命令受 --shell-allow 白名单、\n\
             60s 超时与输出上限约束，工作目录限制在工作区内。\n"
                .to_owned(),
        )),
        "clear" => {
            session.output.clear();
            Ok(Some(String::new()))
        }
        "pwd" => Ok(Some(format!("{}\n", root_str(session, root)))),
        "cd" => {
            let target = if arg.is_empty() { "." } else { arg };
            let joined = if Path::new(target).is_absolute() {
                PathBuf::from(target)
            } else {
                session.cwd.join(target)
            };
            let resolved = resolve_within(root, &joined.to_string_lossy())
                .map_err(|e| e.to_string())?;
            if !resolved.is_dir() {
                return Err(format!("not a directory: {target}"));
            }
            session.cwd = resolved;
            Ok(Some(format!("{}\n", root_str(session, root))))
        }
        "shell" => {
            if arg.is_empty() {
                return Ok(Some(format!("当前 shell: {}\n", session.shell)));
            }
            session.shell = normalize_shell(arg)?;
            Ok(Some(format!("已切换 shell: {}\n", session.shell)))
        }
        "history" => Ok(Some(
            session
                .history
                .iter()
                .rev()
                .take(20)
                .enumerate()
                .map(|(i, c)| format!("{:>3}  {c}", session.history.len() - i))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )),
        _ => Ok(None),
    }
}

fn root_str(session: &Session, root: &Path) -> String {
    session
        .cwd
        .strip_prefix(root)
        .unwrap_or(&session.cwd)
        .to_string_lossy()
        .replace('\\', "/")
}

fn append_capped(buf: &mut String, chunk: &str, cap: usize) {
    if buf.len() + chunk.len() > cap {
        let keep = cap.saturating_sub(chunk.len());
        let start = buf.len().saturating_sub(keep);
        let mut next = if start < buf.len() {
            let mut pos = start;
            while pos < buf.len() && !buf.is_char_boundary(pos) {
                pos += 1;
            }
            buf[pos..].to_owned()
        } else {
            String::new()
        };
        next.push_str(chunk);
        *buf = next;
    } else {
        buf.push_str(chunk);
    }
}

#[cfg(test)]
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(compact: bool) -> (PathBuf, Store, TerminalManager) {
        let dir = std::env::temp_dir().join(format!(
            "nexus-terminal-unit-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let db = dir.join("Data").join("term.db");
        std::fs::create_dir_all(dir.join("Data")).unwrap();
        let store = Store::open(&db).unwrap();
        let mgr = TerminalManager::new(
            &dir,
            vec!["powershell".into(), "cmd".into(), "bash".into(), "python".into()],
            compact,
        )
        .unwrap();
        (dir, store, mgr)
    }

    #[test]
    fn builtins_cd_sandbox_and_audit() {
        let (dir, store, mgr) = setup(false);
        let term = mgr.open(Some("powershell")).unwrap();
        let id = term["id"].as_str().unwrap();
        assert_eq!(term["shell"], "powershell");
        assert_eq!(mgr.get(id).unwrap()["cwd"], "");

        let out = mgr.exec(id, "cd sub", &store, Some("web")).unwrap();
        assert_eq!(out["cwd"], "sub");
        assert!(mgr.exec(id, "cd ..\\..\\escape", &store, None).is_err());
        assert_eq!(mgr.get(id).unwrap()["cwd"], "sub");
        assert_eq!(mgr.exec(id, "pwd", &store, None).unwrap()["stdout"], "sub\n");
        assert!(mgr.exec(id, "shell bogus", &store, None).is_err());
        assert_eq!(mgr.exec(id, "shell nexus", &store, None).unwrap()["shell"], "nexus");

        let entries = store.query_audit(None, None, 100).unwrap();
        assert!(entries.iter().any(|e| e.kind == "terminal_exec"));
        assert!(mgr.close(id));
        assert!(mgr.get(id).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_mode_limits_terminals() {
        let (dir, _store, mgr) = setup(true);
        for _ in 0..4 {
            assert!(mgr.open(None).is_ok());
        }
        assert!(mgr.open(None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
