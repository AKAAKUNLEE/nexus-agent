//! 阶段三企业级治理仓储：租户、API 令牌、配额、日用量与备份记录。
//!
//! 令牌仅以 SHA-256 摘要落库，明文只在签发时返回一次；配额按自然日统计，
//! 所有租户隔离通过 SQL `WHERE tenant_id = ?` 强制执行，不依赖调用方自过滤。

use std::path::Path;
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::{Store, now_ms};

pub const TENANT_ACTIVE: &str = "active";
pub const TENANT_SUSPENDED: &str = "suspended";
pub const ROLE_ADMIN: &str = "admin";
pub const ROLE_MEMBER: &str = "member";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TenantRow {
    pub id: String,
    pub name: String,
    pub status: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaRow {
    pub tenant_id: String,
    pub max_sessions_per_day: i64,
    pub max_tokens_per_day: i64,
    pub max_cost_micros_per_day: i64,
}

impl Default for QuotaRow {
    fn default() -> Self {
        Self {
            tenant_id: String::new(),
            max_sessions_per_day: 100,
            max_tokens_per_day: 1_000_000,
            max_cost_micros_per_day: 100_000_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageDailyRow {
    pub tenant_id: String,
    pub day: String,
    pub sessions: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_micros: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BackupRow {
    pub id: String,
    pub tenant_id: String,
    pub path: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuthPrincipal {
    pub token_id: String,
    pub tenant_id: String,
    pub role: String,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn today_utc() -> String {
    let secs = now_ms() / 1000;
    // 纯整数 civil-from-days 算法（UTC），避免额外日期依赖。
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

impl Store {
    pub fn create_tenant(&self, id: &str, name: &str) -> Result<()> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO tenants(id, name, status, created_ms) VALUES (?1, ?2, ?3, ?4)",
                params![id, name, TENANT_ACTIVE, now],
            )?;
            c.execute(
                "INSERT OR IGNORE INTO quotas(tenant_id) VALUES (?1)",
                params![id],
            )?;
            Ok(())
        })
    }

    pub fn set_tenant_status(&self, id: &str, status: &str) -> Result<bool> {
        self.with_conn(|c| {
            Ok(c.execute("UPDATE tenants SET status = ?2 WHERE id = ?1", params![id, status])? > 0)
        })
    }

    pub fn get_tenant(&self, id: &str) -> Result<Option<TenantRow>> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT id, name, status, created_ms FROM tenants WHERE id = ?1",
                params![id],
                |row| {
                    Ok(TenantRow {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        status: row.get(2)?,
                        created_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn list_tenants(&self) -> Result<Vec<TenantRow>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("SELECT id, name, status, created_ms FROM tenants ORDER BY created_ms, id")?;
            let rows = stmt.query_map([], |row| {
                Ok(TenantRow {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    status: row.get(2)?,
                    created_ms: row.get(3)?,
                })
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        })
    }

    /// 签发令牌：返回明文（仅此一次）与 token_id；库内只存 SHA-256 摘要。
    pub fn issue_token(&self, tenant_id: &str, role: &str) -> Result<(String, String)> {
        let now = now_ms();
        let token_id = format!(
            "TOK-{}-{:08x}",
            now,
            std::process::id() ^ now as u32
        );
        let secret = format!(
            "nx_{}_{}",
            token_id,
            sha256_hex(format!("{token_id}:{tenant_id}:{now}").as_bytes())
        );
        let hash = sha256_hex(secret.as_bytes());
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO api_tokens(id, token_hash, tenant_id, role, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![token_id, hash, tenant_id, role, now],
            )?;
            Ok(())
        })?;
        Ok((token_id, secret))
    }

    pub fn verify_token(&self, secret: &str) -> Result<Option<AuthPrincipal>> {
        let hash = sha256_hex(secret.as_bytes());
        let now = now_ms();
        self.with_conn(|c| {
            let principal = c
                .query_row(
                    "SELECT t.id, t.tenant_id, t.role
                     FROM api_tokens t JOIN tenants n ON n.id = t.tenant_id
                     WHERE t.token_hash = ?1 AND t.revoked_ms IS NULL AND n.status = 'active'",
                    params![hash],
                    |row| {
                        Ok(AuthPrincipal {
                            token_id: row.get(0)?,
                            tenant_id: row.get(1)?,
                            role: row.get(2)?,
                        })
                    },
                )
                .optional()?;
            if let Some(p) = &principal {
                c.execute(
                    "UPDATE api_tokens SET last_used_ms = ?2 WHERE id = ?1",
                    params![p.token_id, now],
                )?;
            }
            Ok(principal)
        })
    }

    pub fn revoke_token(&self, token_id: &str) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE api_tokens SET revoked_ms = ?2 WHERE id = ?1 AND revoked_ms IS NULL",
                params![token_id, now],
            )? > 0)
        })
    }

    pub fn set_quota(
        &self,
        tenant_id: &str,
        max_sessions_per_day: i64,
        max_tokens_per_day: i64,
        max_cost_micros_per_day: i64,
    ) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO quotas(tenant_id, max_sessions_per_day, max_tokens_per_day, max_cost_micros_per_day)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(tenant_id) DO UPDATE SET
                   max_sessions_per_day = excluded.max_sessions_per_day,
                   max_tokens_per_day = excluded.max_tokens_per_day,
                   max_cost_micros_per_day = excluded.max_cost_micros_per_day",
                params![tenant_id, max_sessions_per_day, max_tokens_per_day, max_cost_micros_per_day],
            )?;
            Ok(())
        })
    }

    pub fn get_quota(&self, tenant_id: &str) -> Result<QuotaRow> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT tenant_id, max_sessions_per_day, max_tokens_per_day, max_cost_micros_per_day
                 FROM quotas WHERE tenant_id = ?1",
                params![tenant_id],
                |row| {
                    Ok(QuotaRow {
                        tenant_id: row.get(0)?,
                        max_sessions_per_day: row.get(1)?,
                        max_tokens_per_day: row.get(2)?,
                        max_cost_micros_per_day: row.get(3)?,
                    })
                },
            )
            .optional()
            .map(|v| v.unwrap_or_else(|| QuotaRow { tenant_id: tenant_id.to_owned(), ..QuotaRow::default() }))
            .map_err(Into::into)
        })
    }

    pub fn usage_today(&self, tenant_id: &str) -> Result<UsageDailyRow> {
        self.usage_on(tenant_id, &today_utc())
    }

    pub fn usage_on(&self, tenant_id: &str, day: &str) -> Result<UsageDailyRow> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT tenant_id, day, sessions, tokens_in, tokens_out, cost_micros
                 FROM usage_daily WHERE tenant_id = ?1 AND day = ?2",
                params![tenant_id, day],
                |row| {
                    Ok(UsageDailyRow {
                        tenant_id: row.get(0)?,
                        day: row.get(1)?,
                        sessions: row.get(2)?,
                        tokens_in: row.get(3)?,
                        tokens_out: row.get(4)?,
                        cost_micros: row.get(5)?,
                    })
                },
            )
            .optional()
            .map(|v| {
                v.unwrap_or(UsageDailyRow {
                    tenant_id: tenant_id.to_owned(),
                    day: day.to_owned(),
                    sessions: 0,
                    tokens_in: 0,
                    tokens_out: 0,
                    cost_micros: 0,
                })
            })
            .map_err(Into::into)
        })
    }

    /// 配额与用量核对；`Ok` 表示允许启动新会话。
    pub fn check_quota(&self, tenant_id: &str) -> Result<std::result::Result<(), String>> {
        let quota = self.get_quota(tenant_id)?;
        let usage = self.usage_today(tenant_id)?;
        if usage.sessions >= quota.max_sessions_per_day {
            return Ok(Err(format!(
                "daily session quota exceeded ({}/{})",
                usage.sessions, quota.max_sessions_per_day
            )));
        }
        if usage.tokens_in + usage.tokens_out >= quota.max_tokens_per_day {
            return Ok(Err(format!(
                "daily token quota exceeded ({}/{})",
                usage.tokens_in + usage.tokens_out,
                quota.max_tokens_per_day
            )));
        }
        if usage.cost_micros >= quota.max_cost_micros_per_day {
            return Ok(Err(format!(
                "daily cost quota exceeded ({}/{})",
                usage.cost_micros, quota.max_cost_micros_per_day
            )));
        }
        Ok(Ok(()))
    }

    /// 启动会话时预占一次日会话配额。
    pub fn charge_session_start(&self, tenant_id: &str) -> Result<()> {
        let day = today_utc();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO usage_daily(tenant_id, day, sessions) VALUES (?1, ?2, 1)
                 ON CONFLICT(tenant_id, day) DO UPDATE SET sessions = sessions + 1",
                params![tenant_id, day],
            )?;
            Ok(())
        })
    }

    /// 会话结束后累计模型用量。
    pub fn charge_usage(
        &self,
        tenant_id: &str,
        tokens_in: i64,
        tokens_out: i64,
        cost_micros: i64,
    ) -> Result<()> {
        let day = today_utc();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO usage_daily(tenant_id, day, tokens_in, tokens_out, cost_micros)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(tenant_id, day) DO UPDATE SET
                   tokens_in = tokens_in + excluded.tokens_in,
                   tokens_out = tokens_out + excluded.tokens_out,
                   cost_micros = cost_micros + excluded.cost_micros",
                params![tenant_id, day, tokens_in, tokens_out, cost_micros],
            )?;
            Ok(())
        })
    }

    /// SQLite 在线备份（不停服、不阻塞读），落盘后登记备份账本。
    pub fn backup_to(&self, path: &Path, tenant_id: &str) -> Result<BackupRow> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let now = now_ms();
        self.with_conn(|src| {
            let mut dst = Connection::open(path)?;
            Backup::new(src, &mut dst)?.run_to_completion(100, Duration::from_millis(10), None)?;
            Ok(())
        })?;
        let bytes = std::fs::read(path)?;
        let row = BackupRow {
            id: format!("BAK-{now}-{:08x}", std::process::id() ^ now as u32),
            tenant_id: tenant_id.to_owned(),
            path: path.to_string_lossy().into_owned(),
            size_bytes: bytes.len() as i64,
            sha256: sha256_hex(&bytes),
            created_ms: now,
        };
        self.record_backup(&row)?;
        Ok(row)
    }

    /// 从已校验的 SQLite 备份在线恢复当前库（覆盖，需由调用方鉴权并审计）。
    pub fn restore_from(&self, path: &Path) -> Result<()> {
        let bytes = std::fs::read(path)?;
        let expected = sha256_hex(&bytes);
        let src = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        self.with_conn(|dst| {
            Backup::new(&src, dst)?.run_to_completion(100, Duration::from_millis(10), None)?;
            Ok(())
        })?;
        self.append_audit(
            "governance_restore",
            None,
            Some("admin"),
            &serde_json::json!({"path": path.to_string_lossy(), "sha256": expected, "size_bytes": bytes.len()}),
        )?;
        Ok(())
    }

    pub fn record_backup(&self, row: &BackupRow) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO backups(id, tenant_id, path, size_bytes, sha256, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![row.id, row.tenant_id, row.path, row.size_bytes, row.sha256, row.created_ms],
            )?;
            Ok(())
        })
    }

    pub fn list_backups(&self, tenant_id: Option<&str>, limit: i64) -> Result<Vec<BackupRow>> {
        let limit = if limit <= 0 { 50 } else { limit.min(500) };
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, tenant_id, path, size_bytes, sha256, created_ms
                 FROM backups WHERE (?1 IS NULL OR tenant_id = ?1)
                 ORDER BY created_ms DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![tenant_id, limit], |row| {
                Ok(BackupRow {
                    id: row.get(0)?,
                    tenant_id: row.get(1)?,
                    path: row.get(2)?,
                    size_bytes: row.get(3)?,
                    sha256: row.get(4)?,
                    created_ms: row.get(5)?,
                })
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn today_utc_is_iso_date() {
        let day = today_utc();
        assert_eq!(day.len(), 10);
        assert_eq!(day.as_bytes()[4], b'-');
        assert_eq!(day.as_bytes()[7], b'-');
    }

    #[test]
    fn token_issue_verify_revoke_and_quota() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.user_version().unwrap(), 3);
        store.create_tenant("acme", "Acme").unwrap();
        let (id, secret) = store.issue_token("acme", ROLE_ADMIN).unwrap();
        assert!(secret.starts_with("nx_"));
        let p = store.verify_token(&secret).unwrap().unwrap();
        assert_eq!(p.tenant_id, "acme");
        assert_eq!(p.role, ROLE_ADMIN);
        assert_eq!(store.get_quota("acme").unwrap().max_sessions_per_day, 100);
        store.set_quota("acme", 2, 1000, 5000).unwrap();
        assert!(store.check_quota("acme").unwrap().is_ok());
        store.charge_session_start("acme").unwrap();
        store.charge_session_start("acme").unwrap();
        assert!(store.check_quota("acme").unwrap().is_err());
        assert_eq!(store.usage_today("acme").unwrap().sessions, 2);
        assert!(store.revoke_token(&id).unwrap());
        assert!(store.verify_token(&secret).unwrap().is_none());
        store.set_tenant_status("acme", TENANT_SUSPENDED).unwrap();
        assert_eq!(store.get_tenant("acme").unwrap().unwrap().status, TENANT_SUSPENDED);
    }

    #[test]
    fn online_backup_and_restore_roundtrip() {
        let dir = std::env::temp_dir().join(format!("nexus-gov-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("live.db");
        let bak = dir.join("backup.db");
        let store = Store::open(&db).unwrap();
        store.put_kv("probe", "before").unwrap();
        let row = store.backup_to(&bak, "local").unwrap();
        assert_eq!(row.sha256, sha256_hex(&std::fs::read(&bak).unwrap()));
        assert_eq!(store.list_backups(None, 10).unwrap().len(), 1);
        store.put_kv("probe", "after").unwrap();
        store.restore_from(&bak).unwrap();
        assert_eq!(store.get_kv("probe").unwrap().as_deref(), Some("before"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
