//! 验收③：超时进程被杀（含进程树）+ 白名单拒绝 + 输出截断 + 非零退出码为数据。
//!
//! 直接用 [`CommandRunner`] 验证机制；shell_exec 工具的 Exec 权限门禁见
//! `sandbox_gate.rs`。

mod common;

use std::time::{Duration, Instant};

use common::TempWorkspace;
use nexus_tools::{CommandRunner, ToolErrorKind};

const ONE_MIB: usize = 1 << 20;

#[cfg(windows)]
#[test]
fn timeout_kills_process() {
    // ping -n 3 ≈ 2.5s，远超 300ms 超时窗口。
    let runner = CommandRunner::new(vec!["ping".to_string()], Duration::from_secs(30), ONE_MIB);
    let argv = vec![
        "ping".to_string(),
        "-n".into(),
        "3".into(),
        "127.0.0.1".into(),
    ];
    let start = Instant::now();
    let err = runner
        .run(&argv, None, Some(Duration::from_millis(300)))
        .unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Timeout);
    // 超时路径应在收尾有界等待内返回，远小于 ping 本身时长。
    assert!(start.elapsed() < Duration::from_secs(15));
}

#[cfg(windows)]
#[test]
fn timeout_kills_process_tree() {
    let ws = TempWorkspace::new("shell-tree");
    let marker = ws.root.join("marker.txt");
    let runner = CommandRunner::new(vec!["cmd".to_string()], Duration::from_secs(30), ONE_MIB);
    // cmd 先跑 ~2.5s 的 ping，随后才写 marker；超时杀树后 echo 永不执行。
    let command = format!(
        "ping -n 3 127.0.0.1 >nul & echo done > {}",
        marker.display()
    );
    let argv = vec!["cmd".to_string(), "/c".into(), command];
    let err = runner
        .run(&argv, None, Some(Duration::from_millis(300)))
        .unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Timeout);
    // 等待超过 ping 时长：若杀树失败，cmd 会在 ~2.5s 后写 marker。
    std::thread::sleep(Duration::from_millis(3500));
    assert!(
        !marker.exists(),
        "process tree was not killed: marker file was created"
    );
}

#[test]
fn whitelist_rejects_unlisted() {
    // 白名单仅 ping；cmd 不在内 → 拒绝（spawn 之前即拦截）。
    let runner = CommandRunner::new(vec!["ping".to_string()], Duration::from_secs(5), ONE_MIB);
    let argv = vec!["cmd".to_string(), "/c".into(), "echo hi".into()];
    let err = runner.run(&argv, None, None).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
}

#[cfg(windows)]
#[test]
fn output_truncated() {
    let ws = TempWorkspace::new("shell-trunc");
    let big = ws.root.join("big.txt");
    std::fs::write(&big, vec![b'a'; 2 * ONE_MIB]).expect("write big file");
    // 输出上限 4 KiB，远小于 2 MiB 文件 → 截断。
    let runner = CommandRunner::new(vec!["cmd".to_string()], Duration::from_secs(30), 4096);
    let argv = vec![
        "cmd".to_string(),
        "/c".into(),
        format!("type {}", big.display()),
    ];
    let out = runner
        .run(&argv, None, Some(Duration::from_secs(20)))
        .expect("type should succeed");
    assert!(out.truncated);
    assert!(out.stdout.len() <= 4096);
}

#[cfg(windows)]
#[test]
fn nonzero_exit_is_data_not_error() {
    let runner = CommandRunner::new(vec!["cmd".to_string()], Duration::from_secs(5), ONE_MIB);
    let argv = vec!["cmd".to_string(), "/c".into(), "exit 3".into()];
    let out = runner
        .run(&argv, None, None)
        .expect("nonzero exit is data, not an error");
    assert_eq!(out.exit_code, Some(3));
}

#[cfg(unix)]
#[test]
fn timeout_kills_process_unix() {
    let runner = CommandRunner::new(vec!["sleep".to_string()], Duration::from_secs(30), ONE_MIB);
    let argv = vec!["sleep".to_string(), "2".into()];
    let err = runner
        .run(&argv, None, Some(Duration::from_millis(300)))
        .unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Timeout);
}
