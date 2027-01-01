//! SQLite 在线备份与恢复（M4-C）。
//!
//! 基于 `rusqlite::backup::Backup`（sqlite3_backup_*）：
//! - 在线备份对 WAL 库安全，按页增量复制，无需停服或拷贝 -wal/-shm；
//! - 备份产物为单文件 `journal_mode=DELETE`，可直接跨机拷贝；
//! - 备份前/后均执行 `PRAGMA integrity_check` 与 `user_version` 校验；
//! - 恢复目标保持 WAL 模式，运行中服务连接可继续访问恢复后的数据。

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::error::{Result, StoreError};
use crate::Store;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BackupReport {
    pub schema_version: i64,
    pub pages: i64,
    pub integrity: String,
}

fn integrity_check(conn: &Connection) -> Result<String> {
    let value: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if value != "ok" {
        return Err(StoreError::Conflict(format!("database integrity check failed: {value}")));
    }
    Ok(value)
}

fn user_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

fn page_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA page_count", [], |r| r.get(0))?)
}

impl Store {
    /// 在线备份当前数据库到单文件 `out`，返回校验报告。
    pub fn backup_to(&self, out: &Path) -> Result<BackupReport> {
        if let Some(parent) = out.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        // 单文件产物：先清掉旧文件及可能残留的 WAL 伴生文件，避免页混入。
        for suffix in ["", "-wal", "-shm"] {
            let p = out.with_file_name(format!("{}{}", out.file_name().unwrap_or_default().to_string_lossy(), suffix));
            if p.exists() {
                std::fs::remove_file(&p)?;
            }
        }
        let mut dst = Connection::open(out)?;
        dst.pragma_update(None, "journal_mode", "DELETE")?;
        let report = self.with_conn(|src| {
            integrity_check(src)?;
            let schema_version = user_version(src)?;
            if schema_version <= 0 {
                return Err(StoreError::NotFound("source database is not initialized".into()));
            }
            {
                let backup = rusqlite::backup::Backup::new(src, &mut dst)?;
                backup.run_to_completion(100, Duration::from_millis(5), None)?;
            }
            let dst_integrity = integrity_check(&dst)?;
            let dst_version = user_version(&dst)?;
            if dst_version != schema_version {
                return Err(StoreError::Conflict(format!(
                    "backup schema mismatch: {dst_version} != {schema_version}"
                )));
            }
            Ok(BackupReport {
                schema_version,
                pages: page_count(&dst)?,
                integrity: dst_integrity,
            })
        })?;
        drop(dst);
        Ok(report)
    }

    /// 从备份文件恢复到当前数据库；仅接受通过完整性检查且已迁移的 NexusAgent 备份。
    pub fn restore_from(&self, src_path: &Path) -> Result<BackupReport> {
        if !src_path.exists() {
            return Err(StoreError::NotFound(format!("backup file: {}", src_path.display())));
        }
        let src = Connection::open_with_flags(src_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        integrity_check(&src)?;
        let schema_version = user_version(&src)?;
        if schema_version <= 0 {
            return Err(StoreError::NotFound("backup file is not a NexusAgent database".into()));
        }
        let report = self.with_conn(|dst| {
            {
                let backup = rusqlite::backup::Backup::new(&src, dst)?;
                backup.run_to_completion(100, Duration::from_millis(5), None)?;
            }
            let dst_integrity = integrity_check(dst)?;
            let dst_version = user_version(dst)?;
            if dst_version != schema_version {
                return Err(StoreError::Conflict(format!(
                    "restore schema mismatch: {dst_version} != {schema_version}"
                )));
            }
            Ok(BackupReport {
                schema_version,
                pages: page_count(dst)?,
                integrity: dst_integrity,
            })
        })?;
        drop(src);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ROLE_OWNER;

    #[test]
    fn online_backup_and_restore_roundtrip() {
        let dir = std::env::temp_dir().join(format!("nexus-backup-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("live.db");
        let backup = dir.join("snapshot.db");
        let restored = dir.join("restored.db");

        let store = Store::open(&db).unwrap();
        let tenant = store.create_tenant("BackupCo", "pro").unwrap();
        let user = store.create_user(&tenant.id, "owner", ROLE_OWNER).unwrap();
        let (_, raw) = store.issue_token(&user.id, "cli").unwrap();

        let report = store.backup_to(&backup).unwrap();
        assert_eq!(report.integrity, "ok");
        assert_eq!(report.schema_version, 12);
        assert!(report.pages > 0);
        assert!(!backup.with_extension("db-wal").exists());

        // 破坏 live 库后从备份恢复
        store.with_conn(|c| {
            c.execute_batch("DELETE FROM api_tokens; DELETE FROM users; DELETE FROM tenants;")?;
            Ok(())
        })
        .unwrap();
        assert!(store.authenticate_token(&raw).unwrap().is_none());

        let target = Store::open(&restored).unwrap();
        let restore_report = target.restore_from(&backup).unwrap();
        assert_eq!(restore_report.integrity, "ok");
        assert_eq!(restore_report.schema_version, 12);
        let p = target.authenticate_token(&raw).unwrap().unwrap();
        assert_eq!(p.username, "owner");
        assert_eq!(p.tenant_id, tenant.id);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
