//! 云端多租户与用户级鉴权仓储（M3-A）。
//!
//! 设计要点：
//! - `api_tokens.token_hash` 只存 SHA-256 摘要，明文令牌仅在 `issue_token` 返回一次；
//! - 纯 Rust SHA-256 与 OS 种子随机数，零新增依赖，保持内核单二进制便携性；
//! - 任务归属存 `task_tenants`，不改动 `tasks` 表结构，保证 TASK-BUNDLE/v1 与
//!   四形态语义指纹不受多租户改造影响；
//! - 令牌鉴权成功后更新 `last_used_ms`，撤销令牌立即失效（fail-safe）。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::error::{Result, StoreError};
use crate::{Store, now_ms};

pub const ROLE_OWNER: &str = "owner";
pub const ROLE_ADMIN: &str = "admin";
pub const ROLE_MEMBER: &str = "member";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tenant {
    pub id: String,
    pub name: String,
    pub plan: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct User {
    pub id: String,
    pub tenant_id: String,
    pub username: String,
    pub role: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenRow {
    pub id: String,
    pub user_id: String,
    pub tenant_id: String,
    pub label: String,
    pub created_ms: i64,
    pub last_used_ms: Option<i64>,
    pub revoked_ms: Option<i64>,
    /// `None` 表示永不过期；否则 Unix 毫秒时间戳，过期即 401。
    pub expires_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthPrincipal {
    pub token_id: String,
    pub user_id: String,
    pub tenant_id: String,
    pub username: String,
    pub role: String,
    pub plan: String,
}

impl AuthPrincipal {
    /// 只有 owner/admin 可访问管理端点。
    pub fn is_admin(&self) -> bool {
        matches!(self.role.as_str(), ROLE_OWNER | ROLE_ADMIN)
    }
}

fn random_hex(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes * 2);
    for round in 0..bytes.div_ceil(8) {
        // RandomState::new() 每次从 OS 取新随机种子，单独 write 混入时间与 PID 增加熵。
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(now_ms() as u64);
        hasher.write_u64(std::process::id() as u64);
        hasher.write_u64(round as u64);
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out.truncate(bytes * 2);
    out
}

/// 标准 SHA-256（FIPS 180-4），用于令牌摘要，避免引入外部加密依赖。
fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn validate_role(role: &str) -> Result<()> {
    if matches!(role, ROLE_OWNER | ROLE_ADMIN | ROLE_MEMBER) {
        Ok(())
    } else {
        Err(StoreError::NotFound(format!("invalid role: {role}")))
    }
}

impl Store {
    // ---------- tenants ----------

    pub fn create_tenant(&self, name: &str, plan: &str) -> Result<Tenant> {
        let name = name.trim();
        if name.is_empty() {
            return Err(StoreError::NotFound("tenant name is empty".into()));
        }
        let plan = if plan.trim().is_empty() { "free" } else { plan.trim() };
        let tenant = Tenant {
            id: format!("tn_{}", random_hex(8)),
            name: name.to_owned(),
            plan: plan.to_owned(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
        };
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO tenants(id, name, plan, created_ms, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![tenant.id, tenant.name, tenant.plan, tenant.created_ms, tenant.updated_ms],
            )?;
            Ok(())
        })?;
        Ok(tenant)
    }

    pub fn get_tenant(&self, id: &str) -> Result<Option<Tenant>> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT id, name, plan, created_ms, updated_ms FROM tenants WHERE id = ?1",
                params![id],
                |row| {
                    Ok(Tenant {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        plan: row.get(2)?,
                        created_ms: row.get(3)?,
                        updated_ms: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn list_tenants(&self) -> Result<Vec<Tenant>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, name, plan, created_ms, updated_ms FROM tenants ORDER BY created_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(Tenant {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    plan: row.get(2)?,
                    created_ms: row.get(3)?,
                    updated_ms: row.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    // ---------- users ----------

    pub fn create_user(&self, tenant_id: &str, username: &str, role: &str) -> Result<User> {
        validate_role(role)?;
        let username = username.trim();
        if username.is_empty() {
            return Err(StoreError::NotFound("username is empty".into()));
        }
        let user = User {
            id: format!("usr_{}", random_hex(8)),
            tenant_id: tenant_id.to_owned(),
            username: username.to_owned(),
            role: role.to_owned(),
            created_ms: now_ms(),
        };
        self.with_conn(|c| {
            if c.query_row("SELECT 1 FROM tenants WHERE id = ?1", params![tenant_id], |_| Ok(()))
                .optional()?
                .is_none()
            {
                return Err(StoreError::NotFound(format!("tenant {tenant_id}")));
            }
            match c.execute(
                "INSERT INTO users(id, tenant_id, username, role, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![user.id, user.tenant_id, user.username, user.role, user.created_ms],
            ) {
                Ok(_) => Ok(()),
                Err(e) => Err(StoreError::Conflict(format!("username {username}: {e}"))),
            }
        })?;
        Ok(user)
    }

    pub fn list_users(&self, tenant_id: Option<&str>) -> Result<Vec<User>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, tenant_id, username, role, created_ms FROM users
                 WHERE (?1 IS NULL OR tenant_id = ?1)
                 ORDER BY created_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![tenant_id], |row| {
                Ok(User {
                    id: row.get(0)?,
                    tenant_id: row.get(1)?,
                    username: row.get(2)?,
                    role: row.get(3)?,
                    created_ms: row.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    // ---------- api tokens ----------

    /// 签发用户令牌；返回 `(令牌元数据, 明文令牌)`，明文只返回这一次（永不过期）。
    pub fn issue_token(&self, user_id: &str, label: &str) -> Result<(TokenRow, String)> {
        self.issue_token_with_ttl(user_id, label, None)
    }

    /// 签发带有效期（毫秒）的用户令牌；`ttl_ms=None` 表示永不过期。
    pub fn issue_token_with_ttl(
        &self,
        user_id: &str,
        label: &str,
        ttl_ms: Option<i64>,
    ) -> Result<(TokenRow, String)> {
        let raw = format!("nt_{}", random_hex(32));
        let hash = sha256_hex(raw.as_bytes());
        let now = now_ms();
        let row = TokenRow {
            id: format!("tok_{}", random_hex(8)),
            user_id: user_id.to_owned(),
            tenant_id: String::new(),
            label: label.trim().to_owned(),
            created_ms: now,
            last_used_ms: None,
            revoked_ms: None,
            expires_ms: ttl_ms.map(|ttl| now.saturating_add(ttl.max(1))),
        };
        self.with_conn(|c| {
            let tenant_id: Option<String> = c
                .query_row("SELECT tenant_id FROM users WHERE id = ?1", params![user_id], |r| r.get(0))
                .optional()?;
            let Some(tenant_id) = tenant_id else {
                return Err(StoreError::NotFound(format!("user {user_id}")));
            };
            let mut row = row;
            row.tenant_id = tenant_id;
            c.execute(
                "INSERT INTO api_tokens(id, user_id, tenant_id, token_hash, label, created_ms, expires_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    row.id,
                    row.user_id,
                    row.tenant_id,
                    hash,
                    row.label,
                    row.created_ms,
                    row.expires_ms,
                ],
            )?;
            Ok((row, raw))
        })
    }

    /// 原子轮换令牌：旧令牌立即撤销，新令牌继承用户与标签并按 `ttl_ms` 设置有效期。
    /// 旧令牌不存在、已撤销或已过期时返回 `None`（不签发新令牌）。
    pub fn rotate_token(
        &self,
        token_id: &str,
        ttl_ms: Option<i64>,
    ) -> Result<Option<(TokenRow, String)>> {
        let now = now_ms();
        let old = self.with_conn(|c| {
            let found: Option<(String, String, String, Option<i64>)> = c
                .query_row(
                    "SELECT user_id, label, tenant_id, expires_ms
                     FROM api_tokens WHERE id = ?1 AND revoked_ms IS NULL
                       AND (expires_ms IS NULL OR expires_ms > ?2)",
                    params![token_id, now],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((user_id, label, tenant_id, expires_ms)) = found else {
                return Ok(None);
            };
            c.execute(
                "UPDATE api_tokens SET revoked_ms = ?2 WHERE id = ?1 AND revoked_ms IS NULL",
                params![token_id, now],
            )?;
            Ok(Some((user_id, label, tenant_id, expires_ms)))
        })?;
        let Some((user_id, label, _tenant_id, old_expires)) = old else {
            return Ok(None);
        };
        // 未显式指定 TTL 时沿用旧令牌剩余有效期（永不过期令牌仍为永不过期）。
        let effective_ttl = ttl_ms.or_else(|| old_expires.map(|end| (end - now).max(1)));
        let (row, raw) = self.issue_token_with_ttl(&user_id, &label, effective_ttl)?;
        Ok(Some((row, raw)))
    }

    pub fn list_tokens(&self, tenant_id: Option<&str>) -> Result<Vec<TokenRow>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, user_id, tenant_id, label, created_ms, last_used_ms, revoked_ms, expires_ms
                 FROM api_tokens WHERE (?1 IS NULL OR tenant_id = ?1)
                 ORDER BY created_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![tenant_id], |row| {
                Ok(TokenRow {
                    id: row.get(0)?,
                    user_id: row.get(1)?,
                    tenant_id: row.get(2)?,
                    label: row.get(3)?,
                    created_ms: row.get(4)?,
                    last_used_ms: row.get(5)?,
                    revoked_ms: row.get(6)?,
                    expires_ms: row.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 撤销令牌；返回是否存在该令牌（已撤销返回 true）。
    pub fn revoke_token(&self, token_id: &str) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            let changed = c.execute(
                "UPDATE api_tokens SET revoked_ms = ?2 WHERE id = ?1 AND revoked_ms IS NULL",
                params![token_id, now],
            )?;
            if changed > 0 {
                return Ok(true);
            }
            let exists: Option<i64> = c
                .query_row("SELECT 1 FROM api_tokens WHERE id = ?1", params![token_id], |r| r.get(0))
                .optional()?;
            Ok(exists.is_some())
        })
    }

    /// 校验明文令牌并解析用户/租户主体；无效、已撤销或已过期返回 `None`。
    pub fn authenticate_token(&self, raw: &str) -> Result<Option<AuthPrincipal>> {
        if !raw.starts_with("nt_") {
            return Ok(None);
        }
        let hash = sha256_hex(raw.as_bytes());
        let now = now_ms();
        self.with_conn(|c| {
            let found: Option<(String, String, String, String, String, String)> = c
                .query_row(
                    "SELECT t.id, t.user_id, t.tenant_id, u.username, u.role, tn.plan
                     FROM api_tokens t
                     JOIN users u ON u.id = t.user_id
                     JOIN tenants tn ON tn.id = t.tenant_id
                     WHERE t.token_hash = ?1 AND t.revoked_ms IS NULL
                       AND (t.expires_ms IS NULL OR t.expires_ms > ?2)",
                    params![hash, now],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()?;
            let Some((token_id, user_id, tenant_id, username, role, plan)) = found else {
                return Ok(None);
            };
            c.execute(
                "UPDATE api_tokens SET last_used_ms = ?2 WHERE id = ?1",
                params![token_id, now],
            )?;
            Ok(Some(AuthPrincipal {
                token_id,
                user_id,
                tenant_id,
                username,
                role,
                plan,
            }))
        })
    }

    // ---------- task tenancy ----------

    /// 绑定任务归属；若任务已归属其他租户返回 `false`（拒绝跨租户抢占）。
    pub fn claim_task_tenant(&self, task_code: &str, tenant_id: &str) -> Result<bool> {
        self.with_conn(|c| {
            let existing: Option<String> = c
                .query_row(
                    "SELECT tenant_id FROM task_tenants WHERE task_code = ?1",
                    params![task_code],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(owner) = existing {
                return Ok(owner == tenant_id);
            }
            c.execute(
                "INSERT INTO task_tenants(task_code, tenant_id, bound_ms) VALUES (?1, ?2, ?3)",
                params![task_code, tenant_id, now_ms()],
            )?;
            Ok(true)
        })
    }

    pub fn task_tenant(&self, task_code: &str) -> Result<Option<String>> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT tenant_id FROM task_tenants WHERE task_code = ?1",
                params![task_code],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn list_task_codes_for_tenant(&self, tenant_id: &str) -> Result<Vec<String>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT tt.task_code FROM task_tenants tt
                 JOIN tasks t ON t.code = tt.task_code
                 WHERE tt.tenant_id = ?1
                 ORDER BY t.created_ms ASC, t.code ASC",
            )?;
            let rows = stmt.query_map(params![tenant_id], |r| r.get::<_, String>(0))?;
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

    #[test]
    fn sha256_matches_fips_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn tenant_user_token_lifecycle_and_task_claim() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.user_version().unwrap(), 10);
        let t1 = store.create_tenant("Alpha", "pro").unwrap();
        let t2 = store.create_tenant("Beta", "free").unwrap();
        let owner = store.create_user(&t1.id, "owner", ROLE_OWNER).unwrap();
        let member = store.create_user(&t1.id, "member", ROLE_MEMBER).unwrap();
        assert!(store.create_user(&t1.id, "owner", ROLE_MEMBER).is_err());
        assert!(store.create_user("tn_missing", "x", ROLE_MEMBER).is_err());

        let (row, raw1) = store.issue_token(&owner.id, "admin-cli").unwrap();
        let (_, raw2) = store.issue_token(&member.id, "member-cli").unwrap();
        assert_ne!(raw1, raw2);
        assert!(raw1.starts_with("nt_"));
        assert_eq!(row.tenant_id, t1.id);
        assert_eq!(store.list_tokens(Some(&t1.id)).unwrap().len(), 2);
        // 数据库中绝不保存明文令牌
        let raw_count: i64 = store
            .with_conn(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM api_tokens WHERE token_hash = ?1",
                    params![raw1],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)
            })
            .unwrap();
        assert_eq!(raw_count, 0);

        let p = store.authenticate_token(&raw1).unwrap().unwrap();
        assert_eq!(p.tenant_id, t1.id);
        assert_eq!(p.username, "owner");
        assert!(p.is_admin());
        let p2 = store.authenticate_token(&raw2).unwrap().unwrap();
        assert!(!p2.is_admin());
        assert!(store.authenticate_token("nt_invalid").unwrap().is_none());

        assert!(store.claim_task_tenant("T1", &t1.id).unwrap());
        assert!(store.claim_task_tenant("T1", &t1.id).unwrap());
        assert!(!store.claim_task_tenant("T1", &t2.id).unwrap());
        assert_eq!(store.task_tenant("T1").unwrap(), Some(t1.id.clone()));

        assert!(store.revoke_token(&row.id).unwrap());
        assert!(store.authenticate_token(&raw1).unwrap().is_none());
        assert!(store.authenticate_token(&raw2).unwrap().is_some());
    }

    #[test]
    fn token_ttl_expiry_and_atomic_rotation() {
        let store = Store::open_in_memory().unwrap();
        let t = store.create_tenant("TTL", "free").unwrap();
        let user = store.create_user(&t.id, "ttl-owner", ROLE_OWNER).unwrap();
        let (row, raw) = store.issue_token_with_ttl(&user.id, "short", Some(60_000)).unwrap();
        assert!(row.expires_ms.is_some());
        assert!(store.authenticate_token(&raw).unwrap().is_some());
        store
            .with_conn(|c| {
                c.execute(
                    "UPDATE api_tokens SET expires_ms = ?2 WHERE id = ?1",
                    params![row.id, now_ms() - 1],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(store.authenticate_token(&raw).unwrap().is_none());
        assert!(store.rotate_token(&row.id, None).unwrap().is_none());

        let (imm, raw_imm) = store.issue_token(&user.id, "immortal").unwrap();
        assert_eq!(imm.expires_ms, None);
        let (rot, raw_rot) = store.rotate_token(&imm.id, Some(30_000)).unwrap().unwrap();
        assert_ne!(raw_rot, raw_imm);
        assert!(rot.expires_ms.is_some());
        assert!(store.authenticate_token(&raw_imm).unwrap().is_none());
        assert!(store.authenticate_token(&raw_rot).unwrap().is_some());

        let (rot2, raw_rot2) = store.rotate_token(&rot.id, None).unwrap().unwrap();
        assert!(rot2.expires_ms.is_some());
        assert!(rot2.expires_ms.unwrap() >= rot.expires_ms.unwrap());
        assert!(store.authenticate_token(&raw_rot).unwrap().is_none());
        assert!(store.authenticate_token(&raw_rot2).unwrap().is_some());
        assert!(store.rotate_token("tok_missing", None).unwrap().is_none());
    }
}
