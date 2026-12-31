//! 受控终端执行：白名单 + 超时 + 输出截断 + 进程树终止。
//!
//! 安全约束（策划案 L150）：
//! - argv 直 spawn，**不经 shell**（杜绝字符串注入）；
//! - 白名单按 argv[0] 精确匹配，空白名单 = 全拒（最小权限默认）；
//! - 超时进程树终止（Windows：`taskkill /T /F`；unix：新进程组 + kill 整组）；
//! - stdout/stderr 读线程排空并按字节上限截断（防管道满死锁），lossy 解码。

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use crate::error::{Result, ToolError, ToolErrorKind};

/// 子进程输出（截断标记）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    /// 退出码；被信号终止时为 `None`。
    pub exit_code: Option<i32>,
    pub truncated: bool,
}

/// 受控终端执行器（shell_exec 与测试共用；配置由 T6/配置层注入）。
#[derive(Debug, Clone)]
pub struct CommandRunner {
    /// 可执行文件白名单（argv[0] 精确匹配，如 `"ping"`/`"cmd"`）；空 = 全拒。
    pub whitelist: Vec<String>,
    pub default_timeout: Duration,
    /// 单路输出上限（字节）；超出截断并标记 `truncated=true`。
    pub max_output_bytes: usize,
}

impl CommandRunner {
    pub fn new(whitelist: Vec<String>, default_timeout: Duration, max_output_bytes: usize) -> Self {
        Self {
            whitelist,
            default_timeout,
            max_output_bytes,
        }
    }

    /// 执行一次 argv。白名单外 → [`ToolErrorKind::Denied`]；
    /// 超时 → 进程树终止后 [`ToolErrorKind::Timeout`]；
    /// 非零退出码不是错误（作为 `exit_code` 数据返回，由 Agent 判断）。
    pub fn run(
        &self,
        argv: &[String],
        cwd: Option<&Path>,
        timeout: Option<Duration>,
    ) -> Result<CommandOutput> {
        let Some(program) = argv.first() else {
            return Err(ToolError::new(ToolErrorKind::InvalidArgs, "empty argv"));
        };
        let program = program.as_str();

        // 白名单按 argv[0] 精确匹配；空白名单 = 全拒（最小权限默认）。
        if !self.whitelist.iter().any(|w| w == program) {
            return Err(ToolError::new(
                ToolErrorKind::Denied,
                format!("executable '{program}' is not in whitelist"),
            ));
        }

        let mut command = Command::new(program);
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            command.current_dir(dir);
        }
        // unix：新进程组，超时时按组杀；windows：taskkill /T 等效。
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.process_group(0);
            }
        }
        let mut child = command
            .spawn()
            .map_err(|e| ToolError::new(ToolErrorKind::Exec, format!("spawn '{program}': {e}")))?;
        let pid = child.id() as i64;

        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let cap = self.max_output_bytes;
        let out_handle = std::thread::spawn(move || drain(stdout, cap));
        let err_handle = std::thread::spawn(move || drain(stderr, cap));

        // 守护线程接管 child.wait()，主线程 recv_timeout 控制超时。
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait());
        });

        let timeout = timeout.unwrap_or(self.default_timeout);
        let status = match rx.recv_timeout(timeout) {
            Ok(Ok(status)) => status,
            Ok(Err(e)) => {
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(ToolError::new(
                    ToolErrorKind::Exec,
                    format!("wait '{program}': {e}"),
                ));
            }
            Err(RecvTimeoutError::Timeout) => {
                // 超时：进程树终止，随后有界等待守护线程收尾。
                kill_tree(pid);
                let _ = rx.recv_timeout(Duration::from_secs(5));
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(ToolError::new(
                    ToolErrorKind::Timeout,
                    format!(
                        "'{program}' timed out after {} ms; process tree killed",
                        timeout.as_millis()
                    ),
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(ToolError::new(
                    ToolErrorKind::Exec,
                    format!("waiter thread for '{program}' died unexpectedly"),
                ));
            }
        };

        let (stdout, out_trunc) = out_handle.join().unwrap_or_default();
        let (stderr, err_trunc) = err_handle.join().unwrap_or_default();
        Ok(CommandOutput {
            stdout,
            stderr,
            exit_code: status.code(),
            truncated: out_trunc || err_trunc,
        })
    }
}

/// 读取管道直到 EOF，按 `cap` 字节截断；截断后仍继续排空防子进程管道阻塞。
fn drain<R: Read>(mut reader: R, cap: usize) -> (String, bool) {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(buf.len());
                if room == 0 {
                    // 已满：继续排空防管道阻塞，但标记截断。
                    truncated = true;
                    continue;
                }
                let take = n.min(room);
                buf.extend_from_slice(&chunk[..take]);
                if take < n {
                    truncated = true;
                }
            }
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

/// 终止进程树：Windows `taskkill /T /F`；unix 按进程组 `kill -9`。失败静默
/// （调用方已按超时处理，此处仅尽力回收）。`pub(crate)`：插件宿主超时树杀复用。
pub(crate) fn kill_tree(pid: i64) {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-9", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
