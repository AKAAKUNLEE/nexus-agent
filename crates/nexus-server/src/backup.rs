//! 数据库在线备份、恢复与数据保留清理子命令（M4-C / M5-C）。
//!
//! 用法：
//!   nexus-server backup --out FILE [--db PATH]
//!   nexus-server restore --from FILE [--db PATH]
//!   nexus-server gc --older-than-days N [--dry-run] [--include-audit] [--include-billing] [--db PATH]
//!
//! 基于 `nexus-store::backup_repo` 的 SQLite Backup API，运行中的 WAL 库无需停服；
//! 成功时 stdout 输出单行 JSON 报告，失败时 stderr 输出原因并返回退出码 2。

use std::path::{Path, PathBuf};

use nexus_store::{GcOptions, Store};
use serde_json::json;

use crate::engine::EngineOptions;

pub fn dispatch(args: &[String]) -> i32 {
    let Some(command) = args.first().map(String::as_str) else {
        eprintln!("missing backup/restore command");
        return 2;
    };
    if !matches!(command, "backup" | "restore" | "gc") {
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
    let mut older_than_days: Option<i64> = None;
    let mut dry_run = false;
    let mut include_audit = false;
    let mut include_billing = false;
    let mut index = 1;
    while index < args.len() {
        let key = args[index].as_str();
        let Some(flag) = key.strip_prefix("--") else {
            eprintln!("unexpected argument: {key}");
            usage(command);
            return 2;
        };
        if matches!(flag, "dry-run" | "include-audit" | "include-billing") {
            if command != "gc" {
                eprintln!("unknown option {key} for {command}");
                usage(command);
                return 2;
            }
            match flag {
                "dry-run" => dry_run = true,
                "include-audit" => include_audit = true,
                "include-billing" => include_billing = true,
                _ => {}
            }
            index += 1;
            continue;
        }
        let Some(value) = args.get(index + 1) else {
            eprintln!("--{flag} requires a value");
            usage(command);
            return 2;
        };
        match (command, flag) {
            ("backup", "out") => out = Some(PathBuf::from(value)),
            ("restore", "from") => from = Some(PathBuf::from(value)),
            ("gc", "older-than-days") => match value.parse::<i64>() {
                Ok(n) if n >= 1 => older_than_days = Some(n),
                _ => {
                    eprintln!("invalid --older-than-days {value} (must be >= 1)");
                    return 2;
                }
            },
            (_, "db") => db = Some(PathBuf::from(value)),
            _ => {
                eprintln!("unknown option --{flag} for {command}");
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
        "restore" => match from.as_deref() {
            Some(p) => p,
            None => {
                eprintln!("restore requires --from FILE");
                return 2;
            }
        },
        _ => Path::new(""),
    };
    let days = if command == "gc" {
        match older_than_days {
            Some(n) => n,
            None => {
                eprintln!("gc requires --older-than-days N");
                return 2;
            }
        }
    } else {
        0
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
        "restore" => store.restore_from(target),
        _ => {
            let report = match store.gc_expired(GcOptions {
                older_than_days: days,
                dry_run,
                include_audit,
                include_billing,
            }) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("gc failed: {e}");
                    return 2;
                }
            };
            println!(
                "{}",
                json!({
                    "ok": true,
                    "operation": "gc",
                    "db": display_path(&db_path),
                    "cutoff_ms": report.cutoff_ms,
                    "dry_run": report.dry_run,
                    "deleted": report.deleted,
                    "total_deleted": report.total_deleted,
                })
            );
            return 0;
        }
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
        "gc" => eprintln!(
            "usage: nexus-server gc --older-than-days N [--dry-run] [--include-audit] [--include-billing] [--db PATH]"
        ),
        _ => eprintln!("usage: nexus-server restore --from FILE [--db PATH]"),
    }
}
