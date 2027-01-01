//! NexusAgent SQLite 仓储层（T2）：迁移、任务/步骤账本、检查点、审计账本。
//!
//! 设计要点：
//! - `Store` 内部 `Mutex<Connection>`，`Send + Sync`，供 T3 调度器跨线程共享；
//! - 单连接 + WAL 足够单机负载；锁中毒时恢复守卫继续使用（库本身仍可用）；
//! - 任务卡/子任务直接复用 `nexus-protocol` 类型，serde_json 落库。

mod admin_audit_repo;
mod agent_candidate_repo;
mod repo_context_repo;
mod agent_case_repo;
mod agent_cognition_repo;
mod agent_feedback_repo;
mod agent_memory_repo;
mod alert_ops_repo;
mod alert_repo;
mod approval_repo;
mod audit;
mod backup_repo;
mod billing_repo;
mod bundle;
mod checkpoint;
mod error;
mod gc_repo;
mod migrate;
mod subscription_repo;
mod task_repo;
mod tenant_repo;

pub use admin_audit_repo::AdminAuditEntry;
pub use agent_candidate_repo::{PlanCandidate, PlanCandidateInput};
pub use repo_context_repo::{ChangeSet, ChangeSetInput, RepoFile, RepoFileInput};
pub use agent_case_repo::{
    AgentCase, AgentCaseInput, CASE_OUTCOME_FAILURE, CASE_OUTCOME_SUCCESS, CASE_SCOPE_GLOBAL,
    CASE_SCOPE_TENANT,
};
pub use agent_cognition_repo::{
    AgentPlanTemplate, AgentPlanTemplateInput, AgentReflection, REFLECTION_VERDICT_FAILURE,
    REFLECTION_VERDICT_PARTIAL, REFLECTION_VERDICT_SUCCESS, TEMPLATE_SCOPE_GLOBAL,
    TEMPLATE_SCOPE_TENANT,
};
pub use agent_feedback_repo::{
    FEEDBACK_DELTA_FAILURE, FEEDBACK_DELTA_SUCCESS, FEEDBACK_OUTCOME_FAILURE,
    FEEDBACK_OUTCOME_SUCCESS, FEEDBACK_TARGET_CASE, FEEDBACK_TARGET_MEMORY, FEEDBACK_TARGET_SKILL,
    FEEDBACK_TARGET_TEMPLATE, SCORE_MAX, SCORE_MIN, AgentFeedback, AgentFeedbackInput,
    clamp_score, feedback_delta,
};
pub use agent_memory_repo::{
    AgentExperience, AgentExperienceInput, AgentMemory, AgentMemoryInput, AgentReplan, AgentSkill,
    AgentSkillInput, MEMORY_KIND_FACT, MEMORY_KIND_LESSON, MEMORY_KIND_PREFERENCE,
    MEMORY_KIND_TOOL_HINT, MEMORY_SCOPE_GLOBAL, MEMORY_SCOPE_TASK, MEMORY_SCOPE_TENANT,
    OUTCOME_FAILURE, OUTCOME_SUCCESS,
};
pub use alert_ops_repo::{
    AlertDelivery, AlertDeliveryStats, AlertSilence, AlertSilenceInput,
    DEFAULT_MAX_DELIVERY_ATTEMPTS,
};
pub use alert_repo::{
    ALERT_EXPIRED_TOKENS, ALERT_HTTP_5XX, ALERT_METRICS, ALERT_PAST_DUE_SUBS,
    ALERT_PENDING_APPROVALS, ALERT_RATE_LIMITED, ALERT_RECENT_BUFFER, AlertEvent, AlertRule,
    AlertRuleInput, valid_alert_metric,
};
pub use backup_repo::BackupReport;
pub use approval_repo::{
    APPROVAL_APPROVED, APPROVAL_PENDING, APPROVAL_REJECTED, ApprovalInput, ApprovalRow,
};
pub use audit::AuditEntry;
pub use billing_repo::{
    PLAN_ENTERPRISE, PLAN_FREE, PLAN_PRO, PlanQuota, UsageEntry, UsageWindow, default_quota,
    utc_day_month,
};
pub use error::{Result, StoreError};
pub use gc_repo::{GcOptions, GcReport};
pub use subscription_repo::{
    DAY_MS, EVENT_ACTIVATED, EVENT_CANCELED, EVENT_PAST_DUE, EVENT_PLAN_CHANGED, EVENT_RENEWAL_DUE,
    EVENT_RENEWED, EVENT_TRIAL_EXPIRED, EVENT_TRIAL_STARTED, MetricsSnapshot, SettlementReport,
    SUB_ACTIVE, SUB_CANCELED, SUB_PAST_DUE, SUB_TRIAL, Subscription, BillingEvent,
    default_price_micros, valid_status,
};
pub use task_repo::{Session, SubTaskRow, TaskSummary};
pub use tenant_repo::{
    ROLE_ADMIN, ROLE_MEMBER, ROLE_OWNER, AuthPrincipal, Tenant, TokenRow, User,
};

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, params};

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// 打开（或创建）文件数据库：WAL + synchronous=NORMAL + 自动迁移。
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// 内存库（测试便捷入口；journal_mode 对内存库为 no-op）。
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let mut conn = conn;
        migrate::run(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        // 锁中毒意味着某线程曾在持锁期间 panic；SQLite 连接本身仍可用，
        // 恢复守卫继续服务，避免单点 panic 拖垮整个存储层。
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut conn)
    }

    pub fn journal_mode(&self) -> Result<String> {
        self.with_conn(|c| Ok(c.query_row("PRAGMA journal_mode", [], |row| row.get(0))?))
    }

    pub fn user_version(&self) -> Result<i64> {
        self.with_conn(|c| migrate::current_version(c))
    }

    /// 通用键值状态（upsert）。
    pub fn put_kv(&self, key: &str, value: &str) -> Result<()> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO kv(key, value, updated_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_ms = excluded.updated_ms",
                params![key, value, now],
            )?;
            Ok(())
        })
    }

    pub fn get_kv(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("SELECT value FROM kv WHERE key = ?1")?;
            let mut rows = stmt.query_map(params![key], |row| row.get::<_, String>(0))?;
            match rows.next() {
                Some(value) => Ok(Some(value?)),
                None => Ok(None),
            }
        })
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
