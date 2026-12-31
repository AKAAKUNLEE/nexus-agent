//! 数据库在线备份与恢复子命令（M4-C）。
//!
//! 用法：
//!   nexus-server backup --out FILE [--db PATH]
//!   nexus-server restore --from FILE [--db PATH]
//!
//! 基于 `nexus-store::backup_repo` 的 SQLite Backup API，运行中的 WAL 库无需停服；
//! 成功时 stdout 输出单行 JSON 报告，失败时 stderr 输出原因并返回退出码 2。

use std::path::{Path, PathBuf};

use nexus_store::Store;
use serde_json::json;

use crate::engine::EngineOptions;

pub fn dispatch(args: &[String]) -> i32 {
    let Some(command) = args.first().map(String::as_str) else {
        eprintln!("missing backup/restore command");
        return 2;
    };
    if !matches!(command, "backup" | "restore") {
        eprintln!("unknown command: {command}");
        return 2;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage(command);
        return 0;
    }
    let mut out: Option<PathBuf> = None;
    let mut from: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;
    let mut index = 1;
    while index < args.len() {
        let Some(key) = args[index].strip_prefix("--") else {
            eprintln!("unexpected argument: {}", args[index]);
            usage(command);
            return 2;
        };
        let Some(value) = args.get(index + 1) else {
            eprintln!("--{key} requires a value");
            usage(command);
            return 2;
        };
        match (command, key) {
            ("backup", "out") => out = Some(PathBuf::from(value)),
            ("restore", "from") => from = Some(PathBuf::from(value)),
            (_, "db") => db = Some(PathBuf::from(value)),
            _ => {
                eprintln!("unknown option --{key} for {command}");
                usage(command);
                return 2;
            }
        }
        index += 2;
    }
    let target = match command {
        "backup" => match out.as_deref() {
            Some(p) => p,
            None => {
                eprintln!("backup requires --out FILE");
                return 2;
            }
        },
        _ => match from.as_deref() {
            Some(p) => p,
            None => {
                eprintln!("restore requires --from FILE");
                return 2;
            }
        },
    };
    let db_path = db
        .clone()
        .unwrap_or_else(|| EngineOptions::portable_defaults().db_path);
    let store = match Store::open(&db_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("open database {} failed: {e}", db_path.display());
            return 2;
        }
    };
    let result = match command {
        "backup" => store.backup_to(target),
        _ => store.restore_from(target),
    };
    let report = match result {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{command} failed: {e}");
            return 2;
        }
    };
    println!(
        "{}",
        json!({
            "ok": true,
            "operation": command,
            "db": display_path(&db_path),
            "file": display_path(target),
            "schema_version": report.schema_version,
            "pages": report.pages,
            "integrity": report.integrity,
        })
    );
    0
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn usage(command: &str) {
    match command {
        "backup" => eprintln!("usage: nexus-server backup --out FILE [--db PATH]"),
        _ => eprintln!("usage: nexus-server restore --from FILE [--db PATH]"),
    }
}
