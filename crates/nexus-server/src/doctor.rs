//! 健康巡检 CLI（M6-C）：`nexus-server doctor [--db PATH] [--config PATH] [--json]`。
//!
//! 只读检查数据库完整性、schema 版本、WAL 状态、过期令牌、欠费订阅、
//! 待决审批、告警规则与事件、静默窗口与失败投递队列、模型配置；stdout 输出单行 JSON 报告，
//! 退出码 `0`=正常、`1`=警告、`2`=错误，适合接入 cron / 计划任务与监控探针。

use std::path::{Path, PathBuf};

use nexus_model::ModelConfig;
use serde::Serialize;
use serde_json::json;

use crate::engine::EngineOptions;

const EXPECTED_SCHEMA: i64 = 14;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
struct Check {
    name: &'static str,
    status: &'static str,
    message: String,
}

pub fn dispatch(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("usage: nexus-server doctor [--db PATH] [--config PATH] [--json]");
        return 0;
    }
    let defaults = EngineOptions::portable_defaults();
    let mut db = defaults.db_path;
    let mut config = defaults.config_path;
    let mut index = 0;
    while index < args.len() {
        let Some(flag) = args[index].strip_prefix("--") else {
            eprintln!("unexpected argument: {}", args[index]);
            return 2;
        };
        if flag == "json" {
            index += 1;
            continue;
        }
        let Some(value) = args.get(index + 1) else {
            eprintln!("--{flag} requires a value");
            return 2;
        };
        match flag {
            "db" => db = PathBuf::from(value),
            "config" => config = Some(PathBuf::from(value)),
            _ => {
                eprintln!("unknown option --{flag} for doctor");
                return 2;
            }
        }
        index += 2;
    }
    let (status, checks) = inspect(&db, config.as_deref());
    println!(
        "{}",
        json!({
            "ok": status == "ok",
            "status": status,
            "schema_version": EXPECTED_SCHEMA,
            "checks": checks,
        })
    );
    match status {
        "ok" => 0,
        "warn" => 1,
        _ => 2,
    }
}

fn inspect(db: &Path, config: Option<&Path>) -> (&'static str, Vec<Check>) {
    let mut checks = Vec::new();
    if !db.is_file() {
        checks.push(Check {
            name: "database",
            status: "error",
            message: format!("database file missing: {}", db.display()),
        });
        return ("error", checks);
    }
    checks.push(Check {
        name: "database",
        status: "ok",
        message: format!("present: {}", db.display()),
    });

    let Ok(conn) = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        checks.push(Check {
            name: "integrity",
            status: "error",
            message: "cannot open database".into(),
        });
        return ("error", checks);
    };
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap_or_else(|e| format!("error: {e}"));
    checks.push(Check {
        name: "integrity",
        status: if integrity == "ok" { "ok" } else { "error" },
        message: integrity,
    });

    let schema: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    checks.push(Check {
        name: "schema_version",
        status: if schema == EXPECTED_SCHEMA { "ok" } else { "error" },
        message: format!("user_version={schema}, expected={EXPECTED_SCHEMA}"),
    });

    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap_or_else(|_| "unknown".into());
    checks.push(Check {
        name: "journal_mode",
        status: if journal.eq_ignore_ascii_case("wal") { "ok" } else { "warn" },
        message: journal,
    });

    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap_or(0);
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap_or(0);
    let db_bytes = std::fs::metadata(db).map(|m| m.len()).unwrap_or(0);
    let wal_bytes = PathBuf::from(format!("{}-wal", db.display()))
        .metadata()
        .map(|m| m.len())
        .unwrap_or(0);
    checks.push(Check {
        name: "storage",
        status: "info",
        message: format!(
            "db={} bytes, wal={} bytes, pages={pages}, page_size={page_size}",
            db_bytes, wal_bytes
        ),
    });
    checks.push(Check {
        name: "wal_size",
        status: if db_bytes > 0 && wal_bytes > 8 * db_bytes { "warn" } else { "ok" },
        message: format!("wal/db ratio={:.2}", if db_bytes > 0 { wal_bytes as f64 / db_bytes as f64 } else { 0.0 }),
    });
    // 全程只读：不调用 Store::open（会触发自动迁移与 journal_mode 写入），
    // 仅用只读连接查询业务表，避免巡检本身改变被检数据库。
    let count = |sql: &str| -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap_or(0)
    };
    let now = now_ms();
    let expired = conn
        .query_row(
            "SELECT COUNT(*) FROM api_tokens WHERE expires_ms IS NOT NULL AND expires_ms <= ?1",
            rusqlite::params![now],
            |r| r.get(0),
        )
        .unwrap_or(0);
    checks.push(Check {
        name: "expired_tokens",
        status: if expired > 0 { "warn" } else { "ok" },
        message: format!("{expired} expired token(s) (expires_ms <= now)"),
    });

    let past_due = count("SELECT COUNT(*) FROM subscriptions WHERE status = 'past_due'");
    checks.push(Check {
        name: "subscriptions",
        status: if past_due > 0 { "warn" } else { "ok" },
        message: format!("{past_due} past_due subscription(s) downgraded to free quota"),
    });

    let pending = count("SELECT COUNT(*) FROM approvals WHERE status = 'pending'");
    checks.push(Check {
        name: "pending_approvals",
        status: if pending > 0 { "warn" } else { "ok" },
        message: format!("{pending} pending approval(s)"),
    });

    let rules = count("SELECT COUNT(*) FROM alert_rules");
    let events = count("SELECT COUNT(*) FROM alert_events");
    checks.push(Check {
        name: "alerts",
        status: "info",
        message: format!("{rules} rule(s), {events} event(s)"),
    });

    let silences = count("SELECT COUNT(*) FROM alert_silences");
    let active_silences: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alert_silences WHERE enabled = 1 AND starts_ms <= ?1 AND ends_ms > ?1",
            rusqlite::params![now],
            |r| r.get(0),
        )
        .unwrap_or(0);
    checks.push(Check {
        name: "alert_silences",
        status: "info",
        message: format!("{silences} configured, {active_silences} active now"),
    });

    let deliveries_pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alert_deliveries WHERE attempts < max_attempts",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let deliveries_exhausted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alert_deliveries WHERE attempts >= max_attempts",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    checks.push(Check {
        name: "alert_deliveries",
        status: if deliveries_exhausted > 0 {
            "warn"
        } else {
            "ok"
        },
        message: format!(
            "{deliveries_pending} pending retry, {deliveries_exhausted} exhausted"
        ),
    });

    let memories = count("SELECT COUNT(*) FROM agent_memories");
    let experiences = count("SELECT COUNT(*) FROM agent_experiences");
    let replans = count("SELECT COUNT(*) FROM agent_replans");
    checks.push(Check {
        name: "agent_memory",
        status: "info",
        message: format!("{memories} memories, {experiences} experiences, {replans} replans"),
    });
    let skills = count("SELECT COUNT(*) FROM agent_skills");
    let skills_pending = count("SELECT COUNT(*) FROM agent_skills WHERE enabled = 0");
    checks.push(Check {
        name: "agent_skills",
        status: if skills_pending > 0 { "warn" } else { "ok" },
        message: format!("{skills} distilled, {skills_pending} awaiting approval"),
    });
    let reflections = count("SELECT COUNT(*) FROM agent_reflections");
    let templates = count("SELECT COUNT(*) FROM agent_plan_templates");
    let templates_pending = count("SELECT COUNT(*) FROM agent_plan_templates WHERE enabled = 0");
    checks.push(Check {
        name: "agent_cognition",
        status: "info",
        message: format!(
            "{reflections} reflections, {templates} plan templates ({templates_pending} awaiting approval)"
        ),
    });
    let feedback = count("SELECT COUNT(*) FROM agent_feedback");
    let negative = count("SELECT COUNT(*) FROM agent_feedback WHERE delta < 0");
    checks.push(Check {
        name: "agent_feedback",
        status: "info",
        message: format!("{feedback} feedback entries ({negative} downweights)"),
    });
    let cases = count("SELECT COUNT(*) FROM agent_cases");
    let failed_cases = count("SELECT COUNT(*) FROM agent_cases WHERE outcome = 'failure'");
    checks.push(Check {
        name: "agent_cases",
        status: "info",
        message: format!("{cases} cases ({failed_cases} failure lessons)"),
    });
    let candidates = count("SELECT COUNT(*) FROM agent_plan_candidates");
    let coding_selected = count(
        "SELECT COUNT(*) FROM agent_plan_candidates WHERE strategy = 'coding' AND selected = 1",
    );
    checks.push(Check {
        name: "agent_plan_candidates",
        status: "info",
        message: format!(
            "{candidates} plan candidates ({coding_selected} selected coding loops)"
        ),
    });
    let repo_files = count("SELECT COUNT(*) FROM agent_repo_files");
    let rust_files = count("SELECT COUNT(*) FROM agent_repo_files WHERE language = 'rust'");
    checks.push(Check {
        name: "agent_repo_files",
        status: "info",
        message: format!("{repo_files} indexed repo files ({rust_files} rust)"),
    });
    let change_sets = count("SELECT COUNT(*) FROM agent_change_sets");
    let completed_changes = count("SELECT COUNT(*) FROM agent_change_sets WHERE status = 'completed'");
    checks.push(Check {
        name: "agent_change_sets",
        status: "info",
        message: format!(
            "{change_sets} change sets ({completed_changes} completed)"
        ),
    });
    drop(conn);

    match config {
        Some(path) if path.is_file() => match ModelConfig::load(path) {
            Ok(cfg) => {
                let skipped = cfg.skipped.len();
                checks.push(Check {
                    name: "config",
                    status: if skipped > 0 { "warn" } else { "ok" },
                    message: if skipped > 0 {
                        format!("{} provider/local entry skipped (check api_key_env)", skipped)
                    } else {
                        format!("loaded: {}", path.display())
                    },
                });
            }
            Err(e) => checks.push(Check {
                name: "config",
                status: "error",
                message: e.to_string(),
            }),
        },
        Some(path) => checks.push(Check {
            name: "config",
            status: "warn",
            message: format!("config file missing: {}", path.display()),
        }),
        None => checks.push(Check {
            name: "config",
            status: "info",
            message: "no --config specified".into(),
        }),
    }

    let status = if checks.iter().any(|c| c.status == "error") {
        "error"
    } else if checks.iter().any(|c| c.status == "warn") {
        "warn"
    } else {
        "ok"
    };
    (status, checks)
}
