//! M13 代码库上下文与变更集账本：持久化确定性 RepoMap 与变更影响/验证计划。
//!
//! 设计边界：
//! - 索引与影响分析均为本地只读结果，绝不代替文件沙箱与 Exec 审批门禁；
//! - 按 `tenant_id` 隔离多租户记录，全局记录（`tenant_id = ''`）对所有租户可见；
//! - 变更集只记录受影响文件与建议验证命令，实际命令执行仍须走角色权限位与审批。

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::{Store, now_ms};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoFile {
    pub path: String,
    pub language: String,
    pub symbols: Vec<String>,
    pub imports: Vec<String>,
    pub hash: String,
    pub lines: usize,
    pub tenant_id: String,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
pub struct RepoFileInput {
    pub path: String,
    pub language: String,
    pub symbols: Vec<String>,
    pub imports: Vec<String>,
    pub hash: String,
    pub lines: usize,
    pub tenant_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeSet {
    pub id: String,
    pub task_code: String,
    pub round: i64,
    pub files: Vec<String>,
    pub impact: Vec<String>,
    pub verification: Vec<String>,
    pub status: String,
    pub tenant_id: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ChangeSetInput {
    pub id: String,
    pub task_code: String,
    pub round: i64,
    pub files: Vec<String>,
    pub impact: Vec<String>,
    pub verification: Vec<String>,
    pub status: String,
    pub tenant_id: String,
}

const FILE_COLUMNS: &str =
    "path, language, symbols_json, imports_json, hash, lines, tenant_id, updated_ms";
const CHANGE_COLUMNS: &str =
    "id, task_code, round, files_json, impact_json, verification_json, status, tenant_id, created_ms";

fn parse_list(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

fn row_to_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<RepoFile> {
    Ok(RepoFile {
        path: row.get(0)?,
        language: row.get(1)?,
        symbols: parse_list(&row.get::<_, String>(2)?),
        imports: parse_list(&row.get::<_, String>(3)?),
        hash: row.get(4)?,
        lines: row.get::<_, i64>(5)? as usize,
        tenant_id: row.get(6)?,
        updated_ms: row.get(7)?,
    })
}

fn row_to_change(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChangeSet> {
    Ok(ChangeSet {
        id: row.get(0)?,
        task_code: row.get(1)?,
        round: row.get(2)?,
        files: parse_list(&row.get::<_, String>(3)?),
        impact: parse_list(&row.get::<_, String>(4)?),
        verification: parse_list(&row.get::<_, String>(5)?),
        status: row.get(6)?,
        tenant_id: row.get(7)?,
        created_ms: row.get(8)?,
    })
}

impl Store {
    /// 批量 upsert 代码文件索引（同路径幂等覆盖）。
    pub fn save_repo_files(&self, items: &[RepoFileInput]) -> Result<Vec<RepoFile>> {
        let now = now_ms();
        self.with_conn(|c| {
            for item in items {
                let symbols =
                    serde_json::to_string(&item.symbols).unwrap_or_else(|_| "[]".to_owned());
                let imports =
                    serde_json::to_string(&item.imports).unwrap_or_else(|_| "[]".to_owned());
                c.execute(
                    "INSERT INTO agent_repo_files(path, language, symbols_json, imports_json,
                        hash, lines, tenant_id, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(path) DO UPDATE SET
                       language = excluded.language, symbols_json = excluded.symbols_json,
                       imports_json = excluded.imports_json, hash = excluded.hash,
                       lines = excluded.lines, tenant_id = excluded.tenant_id,
                       updated_ms = excluded.updated_ms",
                    rusqlite::params![
                        item.path,
                        item.language,
                        symbols,
                        imports,
                        item.hash,
                        item.lines as i64,
                        item.tenant_id,
                        now
                    ],
                )?;
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let mut stmt = c.prepare(&format!(
                    "SELECT {FILE_COLUMNS} FROM agent_repo_files WHERE path = ?1"
                ))?;
                out.push(stmt.query_row([&item.path], row_to_file)?);
            }
            Ok(out)
        })
    }

    /// 查询代码文件索引；`tenant_id` 非空时仅返回全局或本租户记录。
    pub fn list_repo_files(
        &self,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RepoFile>> {
        let limit = limit.clamp(1, 500) as i64;
        self.with_conn(|c| {
            let mut sql = format!("SELECT {FILE_COLUMNS} FROM agent_repo_files WHERE 1=1");
            let mut args: Vec<String> = Vec::new();
            if let Some(tenant) = tenant_id {
                sql.push_str(" AND (tenant_id = '' OR tenant_id = ?)");
                args.push(tenant.to_owned());
            }
            sql.push_str(" ORDER BY updated_ms DESC, path ASC LIMIT ?");
            let mut stmt = c.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::ToSql> = args
                .iter()
                .map(|s| s as &dyn rusqlite::ToSql)
                .chain(std::iter::once(&limit as &dyn rusqlite::ToSql))
                .collect();
            let rows = stmt.query_map(params.as_slice(), row_to_file)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 读取单文件索引。
    pub fn get_repo_file(&self, path: &str, tenant_id: Option<&str>) -> Result<Option<RepoFile>> {
        self.with_conn(|c| {
            let mut sql = format!("SELECT {FILE_COLUMNS} FROM agent_repo_files WHERE path = ?1");
            let mut args: Vec<String> = vec![path.to_owned()];
            if let Some(tenant) = tenant_id {
                sql.push_str(" AND (tenant_id = '' OR tenant_id = ?)");
                args.push(tenant.to_owned());
            }
            let mut stmt = c.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::ToSql> =
                args.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let mut rows = stmt.query_map(params.as_slice(), row_to_file)?;
            match rows.next() {
                Some(row) => Ok(Some(row?)),
                None => Ok(None),
            }
        })
    }

    /// 落账一轮变更集（幂等 upsert）。
    pub fn save_change_set(&self, item: &ChangeSetInput) -> Result<ChangeSet> {
        let now = now_ms();
        self.with_conn(|c| {
            let files = serde_json::to_string(&item.files).unwrap_or_else(|_| "[]".to_owned());
            let impact = serde_json::to_string(&item.impact).unwrap_or_else(|_| "[]".to_owned());
            let verification =
                serde_json::to_string(&item.verification).unwrap_or_else(|_| "[]".to_owned());
            c.execute(
                "INSERT INTO agent_change_sets(id, task_code, round, files_json, impact_json,
                    verification_json, status, tenant_id, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   files_json = excluded.files_json, impact_json = excluded.impact_json,
                   verification_json = excluded.verification_json, status = excluded.status",
                rusqlite::params![
                    item.id,
                    item.task_code,
                    item.round,
                    files,
                    impact,
                    verification,
                    item.status,
                    item.tenant_id,
                    now
                ],
            )?;
            let mut stmt = c.prepare(&format!(
                "SELECT {CHANGE_COLUMNS} FROM agent_change_sets WHERE id = ?1"
            ))?;
            Ok(stmt.query_row([&item.id], row_to_change)?)
        })
    }

    /// 查询变更集账本。
    pub fn list_change_sets(
        &self,
        task_code: Option<&str>,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChangeSet>> {
        let limit = limit.clamp(1, 200) as i64;
        self.with_conn(|c| {
            let mut sql = format!("SELECT {CHANGE_COLUMNS} FROM agent_change_sets WHERE 1=1");
            let mut args: Vec<String> = Vec::new();
            if let Some(code) = task_code {
                sql.push_str(" AND task_code = ?");
                args.push(code.to_owned());
            }
            if let Some(tenant) = tenant_id {
                sql.push_str(" AND (tenant_id = '' OR tenant_id = ?)");
                args.push(tenant.to_owned());
            }
            sql.push_str(" ORDER BY created_ms DESC, round DESC, id DESC LIMIT ?");
            let mut stmt = c.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::ToSql> = args
                .iter()
                .map(|s| s as &dyn rusqlite::ToSql)
                .chain(std::iter::once(&limit as &dyn rusqlite::ToSql))
                .collect();
            let rows = stmt.query_map(params.as_slice(), row_to_change)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repo_files_and_change_sets_roundtrip_and_tenant_isolation() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.user_version().expect("version"), 14);

        let saved = store
            .save_repo_files(&[
                RepoFileInput {
                    path: "crates/nexus-runtime/src/planner.rs".into(),
                    language: "rust".into(),
                    symbols: vec!["DynamicPlanner".into(), "select_plan".into()],
                    imports: vec!["crate::coding".into()],
                    hash: "abc".into(),
                    lines: 1223,
                    tenant_id: "t-a".into(),
                },
                RepoFileInput {
                    path: "crates/nexus-runtime/src/coding.rs".into(),
                    language: "rust".into(),
                    symbols: vec!["coding_dag".into()],
                    imports: vec!["crate::planner::PlanHints".into()],
                    hash: "def".into(),
                    lines: 100,
                    tenant_id: "t-b".into(),
                },
            ])
            .expect("save files");
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].symbols.len(), 2);

        let a = store.list_repo_files(Some("t-a"), 20).expect("list a");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].path, "crates/nexus-runtime/src/planner.rs");
        let one = store
            .get_repo_file("crates/nexus-runtime/src/planner.rs", Some("t-b"))
            .expect("get");
        assert!(one.is_none(), "tenant isolation on direct lookup");

        let cs = store
            .save_change_set(&ChangeSetInput {
                id: "cs-1".into(),
                task_code: "T-1".into(),
                round: 1,
                files: vec!["crates/nexus-runtime/src/coding.rs".into()],
                impact: vec!["crates/nexus-runtime/src/planner.rs".into()],
                verification: vec!["cargo test -p nexus-runtime".into()],
                status: "planned".into(),
                tenant_id: "t-a".into(),
            })
            .expect("save change set");
        assert_eq!(cs.verification, vec!["cargo test -p nexus-runtime"]);

        let changes = store
            .list_change_sets(Some("T-1"), Some("t-a"), 20)
            .expect("list changes");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].impact.len(), 1);
        let other = store
            .list_change_sets(None, Some("t-b"), 20)
            .expect("list b");
        assert!(other.is_empty());
        assert_eq!(serde_json::to_value(&changes[0]).unwrap()["status"], json!("planned"));
    }
}
