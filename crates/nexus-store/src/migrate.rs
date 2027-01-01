//! 基于 `PRAGMA user_version` 的迁移执行器。
//!
//! 规则：静态列表按 version 升序应用；schema 全部 `IF NOT EXISTS` 保证幂等，
//! `user_version` 在事务提交后回写——即使回写失败，下次重跑也只会重复幂等建表。

use rusqlite::Connection;

use crate::error::{Result, StoreError};

pub struct Migration {
    pub version: i64,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: SCHEMA_V1,
    },
    Migration {
        version: 2,
        sql: SCHEMA_V2,
    },
    Migration {
        version: 3,
        sql: SCHEMA_V3,
    },
    Migration {
        version: 4,
        sql: SCHEMA_V4,
    },
    Migration {
        version: 5,
        sql: SCHEMA_V5,
    },
    Migration {
        version: 6,
        sql: SCHEMA_V6,
    },
    Migration {
        version: 7,
        sql: SCHEMA_V7,
    },
    Migration {
        version: 8,
        sql: SCHEMA_V8,
    },
    Migration {
        version: 9,
        sql: SCHEMA_V9,
    },
    Migration {
        version: 10,
        sql: SCHEMA_V10,
    },
    Migration {
        version: 11,
        sql: SCHEMA_V11,
    },
    Migration {
        version: 12,
        sql: SCHEMA_V12,
    },
    Migration {
        version: 13,
        sql: SCHEMA_V13,
    },
    Migration {
        version: 14,
        sql: SCHEMA_V14,
    },
];

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id         TEXT PRIMARY KEY,
    title      TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tasks (
    id         TEXT PRIMARY KEY,
    code       TEXT NOT NULL UNIQUE,
    goal       TEXT NOT NULL,
    card_json  TEXT NOT NULL,
    status     TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS subtasks (
    task_code       TEXT NOT NULL,
    subtask_id      TEXT NOT NULL,
    role            TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'pending',
    attempt         INTEGER NOT NULL DEFAULT 0,
    input           TEXT NOT NULL DEFAULT '',
    result_json     TEXT,
    depends_on_json TEXT NOT NULL DEFAULT '[]',
    budget_json     TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (task_code, subtask_id)
);
CREATE TABLE IF NOT EXISTS checkpoints (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    task_code     TEXT NOT NULL,
    subtask_id    TEXT NOT NULL,
    seq           INTEGER NOT NULL,
    snapshot_json TEXT NOT NULL,
    created_ms    INTEGER NOT NULL,
    UNIQUE (task_code, subtask_id, seq)
);
CREATE TABLE IF NOT EXISTS audit_log (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms        INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    task_code    TEXT,
    subtask_id   TEXT,
    actor        TEXT,
    payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS kv (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_subtasks_task ON subtasks(task_code);
CREATE INDEX IF NOT EXISTS idx_checkpoints_task ON checkpoints(task_code, subtask_id);
CREATE INDEX IF NOT EXISTS idx_audit_task ON audit_log(task_code, ts_ms);
"#;

/// v2：待决审批落库（T8）。
///
/// 动机：审批待办此前只存在于运行中进程的内存通道，进程重启即消失，
/// 桌面壳刷新后无法呈现「还有哪些在等我决定」。落库后 UI 可查询、
/// 重启后可按 fail-safe 策略结清，避免「有审批但无人能答」。
///
/// `code` 为宿主对接句柄（`approval/respond` 入参）；`status` 取值见
/// [`crate::approval_repo`] 的 `APPROVAL_*` 常量。
const SCHEMA_V2: &str = r#"
CREATE TABLE IF NOT EXISTS approvals (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    code         TEXT NOT NULL UNIQUE,
    task_code    TEXT NOT NULL,
    subtask_id   TEXT,
    kind         TEXT NOT NULL,
    risk         TEXT NOT NULL,
    tool         TEXT,
    detail_json  TEXT NOT NULL DEFAULT '{}',
    status       TEXT NOT NULL DEFAULT 'pending',
    actor        TEXT,
    reason       TEXT,
    requested_ms INTEGER NOT NULL,
    decided_ms   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_approvals_status ON approvals(status);
CREATE INDEX IF NOT EXISTS idx_approvals_task ON approvals(task_code);
"#;

/// v3：云端多租户与用户级鉴权（M3-A）。
///
/// 设计要点：
/// - `api_tokens` 只存 SHA-256 摘要，明文令牌仅在签发时返回一次；
/// - 任务归属单独落在 `task_tenants`，不改动 v1 `tasks` 表结构，
///   从而保证 TASK-BUNDLE/v1 与四形态语义指纹完全不受影响；
/// - 未绑定租户的历史任务视为本地单租户数据，仅在单令牌模式可见。
const SCHEMA_V3: &str = r#"
CREATE TABLE IF NOT EXISTS tenants (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    plan       TEXT NOT NULL DEFAULT 'free',
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS users (
    id         TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL REFERENCES tenants(id),
    username   TEXT NOT NULL UNIQUE,
    role       TEXT NOT NULL DEFAULT 'member',
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_users_tenant ON users(tenant_id);
CREATE TABLE IF NOT EXISTS api_tokens (
    id           TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES users(id),
    tenant_id    TEXT NOT NULL REFERENCES tenants(id),
    token_hash   TEXT NOT NULL UNIQUE,
    label        TEXT NOT NULL DEFAULT '',
    created_ms   INTEGER NOT NULL,
    last_used_ms INTEGER,
    revoked_ms   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_tokens_tenant ON api_tokens(tenant_id);
CREATE TABLE IF NOT EXISTS task_tenants (
    task_code  TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL REFERENCES tenants(id),
    bound_ms   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_task_tenants_tenant ON task_tenants(tenant_id);
"#;

/// v4：套餐配额与每日用量账本（M3-B）。
///
/// - `plan_quotas` 定义套餐日任务数 / 月 token / 月费用上限（`-1` 表示不限）；
/// - `tenant_usage_daily` 以 `(tenant_id, day, task_code)` 为主键，按任务幂等记账，
///   任务重复回放或重试不会重复计费；
/// - 与 `subtasks.result_json` 中的 usage 一致，按任务完成后的 `Usage` 落账。
const SCHEMA_V4: &str = r#"
CREATE TABLE IF NOT EXISTS plan_quotas (
    plan                      TEXT PRIMARY KEY,
    max_tasks_per_day         INTEGER NOT NULL DEFAULT 20,
    max_tokens_per_month      INTEGER NOT NULL DEFAULT 200000,
    max_cost_micros_per_month INTEGER NOT NULL DEFAULT -1
);
CREATE TABLE IF NOT EXISTS tenant_usage_daily (
    tenant_id    TEXT NOT NULL,
    day          TEXT NOT NULL,
    task_code    TEXT NOT NULL,
    tokens_in    INTEGER NOT NULL DEFAULT 0,
    tokens_out   INTEGER NOT NULL DEFAULT 0,
    cost_micros  INTEGER NOT NULL DEFAULT 0,
    recorded_ms  INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, day, task_code)
);
CREATE INDEX IF NOT EXISTS idx_usage_daily_tenant_day ON tenant_usage_daily(tenant_id, day);
"#;

/// v5：订阅生命周期与转化/续费事件账本（M3-C）。
///
/// - `subscriptions` 每租户一行，状态 `trial|active|past_due|canceled`；
///   `past_due` / `canceled` 时配额自动降级到 `free`，不影响历史用量账本；
/// - `billing_events` 记录订阅变更与续费事件，供转化、续费与流失指标观测；
/// - 兼容老库：没有订阅行的租户按 `tenants.plan` 合成默认订阅（只读）。
const SCHEMA_V5: &str = r#"
CREATE TABLE IF NOT EXISTS subscriptions (
    tenant_id                TEXT PRIMARY KEY,
    plan                     TEXT NOT NULL DEFAULT 'free',
    status                   TEXT NOT NULL DEFAULT 'trial',
    price_micros_per_month   INTEGER NOT NULL DEFAULT 0,
    started_ms               INTEGER NOT NULL,
    current_period_start_ms  INTEGER NOT NULL,
    current_period_end_ms    INTEGER NOT NULL,
    cancel_at_period_end     INTEGER NOT NULL DEFAULT 0,
    renewed_count            INTEGER NOT NULL DEFAULT 0,
    updated_ms               INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_subscriptions_status ON subscriptions(status);
CREATE TABLE IF NOT EXISTS billing_events (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    tenant_id     TEXT NOT NULL,
    kind          TEXT NOT NULL,
    from_plan     TEXT NOT NULL DEFAULT '',
    to_plan       TEXT NOT NULL DEFAULT '',
    amount_micros INTEGER NOT NULL DEFAULT 0,
    ts_ms         INTEGER NOT NULL,
    detail        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_billing_events_tenant ON billing_events(tenant_id, id);
CREATE INDEX IF NOT EXISTS idx_billing_events_kind ON billing_events(kind);
"#;

/// v6：令牌有效期与轮换（M4-A）+ 管理操作审计账本（M4-B）。
///
/// - `api_tokens.expires_ms` 为 Unix 毫秒时间戳，`NULL` 表示永不过期；
///   鉴权时以 `expires_ms > now` 拒绝过期令牌，轮换时旧令牌原子撤销；
/// - `admin_audit` 独立记录管理面写操作（租户/用户/令牌/订阅/结算），
///   与任务级 `audit_log` 分离，便于按角色与租户范围追溯合规事件。
const SCHEMA_V6: &str = r#"
ALTER TABLE api_tokens ADD COLUMN expires_ms INTEGER;
CREATE TABLE IF NOT EXISTS admin_audit (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms          INTEGER NOT NULL,
    actor_user_id  TEXT NOT NULL,
    actor_username TEXT NOT NULL,
    actor_role     TEXT NOT NULL,
    tenant_id      TEXT NOT NULL,
    action         TEXT NOT NULL,
    target_type    TEXT NOT NULL,
    target_id      TEXT NOT NULL DEFAULT '',
    detail_json    TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_admin_audit_tenant ON admin_audit(tenant_id, seq);
CREATE INDEX IF NOT EXISTS idx_admin_audit_action ON admin_audit(action, seq);
CREATE INDEX IF NOT EXISTS idx_admin_audit_ts ON admin_audit(ts_ms);
"#;

/// v7：告警规则与告警事件账本（M6-A）。
///
/// - `alert_rules` 保存可编辑阈值、冷却时间与可选 webhook 覆盖地址；
/// - `alert_events` 记录每次真实触发的指标值、阈值与 webhook 投递状态，
///   与冷却窗口配合避免告警风暴；规则删除不级联删除历史事件，保留审计轨迹。
const SCHEMA_V7: &str = r#"
CREATE TABLE IF NOT EXISTS alert_rules (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    metric        TEXT NOT NULL,
    threshold     REAL NOT NULL,
    cooldown_sec  INTEGER NOT NULL DEFAULT 300,
    enabled       INTEGER NOT NULL DEFAULT 1,
    webhook_url   TEXT NOT NULL DEFAULT '',
    created_ms    INTEGER NOT NULL,
    updated_ms    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_alert_rules_metric ON alert_rules(metric, enabled);
CREATE TABLE IF NOT EXISTS alert_events (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms           INTEGER NOT NULL,
    rule_id         TEXT NOT NULL,
    rule_name       TEXT NOT NULL,
    metric          TEXT NOT NULL,
    value           REAL NOT NULL,
    threshold       REAL NOT NULL,
    severity        TEXT NOT NULL,
    message         TEXT NOT NULL,
    webhook_status  INTEGER NOT NULL DEFAULT 0,
    detail_json     TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_alert_events_ts ON alert_events(ts_ms);
CREATE INDEX IF NOT EXISTS idx_alert_events_rule ON alert_events(rule_id, seq);
"#;

/// v8：告警维护静默窗口与失败 Webhook 重试队列（M7-A）。
///
/// - `alert_silences` 支持按规则或全平台在指定时间窗口内抑制告警触发；
/// - `alert_deliveries` 持久化失败投递的 JSON 载荷，按指数退避 `next_try_ms`
///   重试，最多 `max_attempts` 次，`UNIQUE(event_seq, url)` 防止重复排队。
const SCHEMA_V8: &str = r#"
CREATE TABLE IF NOT EXISTS alert_silences (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    rule_id     TEXT NOT NULL DEFAULT '',
    starts_ms   INTEGER NOT NULL,
    ends_ms     INTEGER NOT NULL,
    reason      TEXT NOT NULL DEFAULT '',
    enabled     INTEGER NOT NULL DEFAULT 1,
    created_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_alert_silences_window ON alert_silences(enabled, starts_ms, ends_ms);
CREATE TABLE IF NOT EXISTS alert_deliveries (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    event_seq     INTEGER NOT NULL,
    url           TEXT NOT NULL,
    payload_json  TEXT NOT NULL,
    attempts      INTEGER NOT NULL DEFAULT 0,
    max_attempts  INTEGER NOT NULL DEFAULT 5,
    next_try_ms   INTEGER NOT NULL,
    last_status   INTEGER NOT NULL DEFAULT 0,
    last_error    TEXT NOT NULL DEFAULT '',
    created_ms    INTEGER NOT NULL,
    updated_ms    INTEGER NOT NULL,
    UNIQUE(event_seq, url)
);
CREATE INDEX IF NOT EXISTS idx_alert_deliveries_due ON alert_deliveries(next_try_ms, attempts);
"#;

/// v9：自适应智能层——跨任务记忆、轨迹经验、可复用技能与重规划记录（M8-A）。
///
/// - `agent_memories`：可检索的事实/教训/偏好/工具提示，供上下文注入；
/// - `agent_experiences`：按成败提炼的轨迹经验，供动态规划与自修复诊断；
/// - `agent_skills`：从成功轨迹沉淀的技能；`enabled=0` 表示待审批，绝不自动放行；
/// - `agent_replans`：每次重规划的轮次、触发原因与生成计划，用于审计与回放。
const SCHEMA_V9: &str = r#"
CREATE TABLE IF NOT EXISTS agent_memories (
    id          TEXT PRIMARY KEY,
    scope       TEXT NOT NULL DEFAULT 'global',
    tenant_id   TEXT NOT NULL DEFAULT '',
    task_code   TEXT NOT NULL DEFAULT '',
    kind        TEXT NOT NULL DEFAULT 'lesson',
    title       TEXT NOT NULL,
    content     TEXT NOT NULL,
    tags_json   TEXT NOT NULL DEFAULT '[]',
    score       REAL NOT NULL DEFAULT 1.0,
    hits        INTEGER NOT NULL DEFAULT 0,
    created_ms  INTEGER NOT NULL,
    updated_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_memories_scope ON agent_memories(scope, tenant_id, updated_ms);
CREATE TABLE IF NOT EXISTS agent_experiences (
    id          TEXT PRIMARY KEY,
    task_code   TEXT NOT NULL,
    goal        TEXT NOT NULL,
    role        TEXT NOT NULL DEFAULT '',
    outcome     TEXT NOT NULL,
    diagnostic  TEXT NOT NULL DEFAULT '',
    lesson      TEXT NOT NULL DEFAULT '',
    tags_json   TEXT NOT NULL DEFAULT '[]',
    created_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_experiences_outcome ON agent_experiences(outcome, created_ms);
CREATE TABLE IF NOT EXISTS agent_skills (
    id                 TEXT PRIMARY KEY,
    name               TEXT NOT NULL UNIQUE,
    description        TEXT NOT NULL DEFAULT '',
    trigger_tags_json  TEXT NOT NULL DEFAULT '[]',
    steps_json         TEXT NOT NULL DEFAULT '[]',
    required_perms     TEXT NOT NULL DEFAULT 'read',
    risk               TEXT NOT NULL DEFAULT 'low',
    approval_required  INTEGER NOT NULL DEFAULT 1,
    source_task_code   TEXT NOT NULL DEFAULT '',
    success_count      INTEGER NOT NULL DEFAULT 0,
    enabled            INTEGER NOT NULL DEFAULT 0,
    created_ms         INTEGER NOT NULL,
    updated_ms         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_skills_enabled ON agent_skills(enabled, name);
CREATE TABLE IF NOT EXISTS agent_replans (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_code   TEXT NOT NULL,
    round       INTEGER NOT NULL,
    trigger     TEXT NOT NULL,
    reason      TEXT NOT NULL DEFAULT '',
    plan_json   TEXT NOT NULL DEFAULT '{}',
    created_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_replans_task ON agent_replans(task_code, round);
"#;

/// M9 认知闭环账本：
/// - `agent_reflections`：每轮自适应运行的自我评估，作为下一轮诊断输入；
/// - `agent_plan_templates`：成功轨迹沉淀的可复用 DAG 模板，`enabled=0` 表示待审批，绝不自动放行。
const SCHEMA_V10: &str = r#"
CREATE TABLE IF NOT EXISTS agent_reflections (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    task_code     TEXT NOT NULL,
    round         INTEGER NOT NULL,
    goal          TEXT NOT NULL,
    verdict       TEXT NOT NULL DEFAULT 'mixed',
    quality       REAL NOT NULL DEFAULT 0.0,
    findings_json TEXT NOT NULL DEFAULT '[]',
    lesson        TEXT NOT NULL DEFAULT '',
    created_ms    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_reflections_task ON agent_reflections(task_code, round);
CREATE TABLE IF NOT EXISTS agent_plan_templates (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE,
    pattern_key    TEXT NOT NULL DEFAULT '',
    title          TEXT NOT NULL,
    goal_hint      TEXT NOT NULL DEFAULT '',
    tags_json      TEXT NOT NULL DEFAULT '[]',
    dag_json       TEXT NOT NULL DEFAULT '{}',
    required_perms TEXT NOT NULL DEFAULT 'read',
    scope          TEXT NOT NULL DEFAULT 'global',
    tenant_id      TEXT NOT NULL DEFAULT '',
    success_count  INTEGER NOT NULL DEFAULT 0,
    hits           INTEGER NOT NULL DEFAULT 0,
    enabled        INTEGER NOT NULL DEFAULT 0,
    created_ms     INTEGER NOT NULL,
    updated_ms     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_templates_scope ON agent_plan_templates(scope, tenant_id, updated_ms);
"#;

/// M10 经验加权与反馈账本：
/// - `agent_feedback` 记录每轮任务结果对记忆/技能/计划模板的权重调整，
///   用于审计与排名回溯，按 `tenant_id` 隔离多租户数据；
/// - 为 `agent_skills` / `agent_plan_templates` 追加 `score` 列（默认 1.0），
///   使检索排名能按成功/失败反馈动态升降，但不改变审批与权限门禁。
const SCHEMA_V11: &str = r#"
ALTER TABLE agent_skills ADD COLUMN score REAL NOT NULL DEFAULT 1.0;
ALTER TABLE agent_plan_templates ADD COLUMN score REAL NOT NULL DEFAULT 1.0;
CREATE TABLE IF NOT EXISTS agent_feedback (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_code   TEXT NOT NULL,
    round       INTEGER NOT NULL,
    tenant_id   TEXT NOT NULL DEFAULT '',
    target_type TEXT NOT NULL,
    target_id   TEXT NOT NULL,
    outcome     TEXT NOT NULL,
    delta       REAL NOT NULL DEFAULT 0.0,
    reason      TEXT NOT NULL DEFAULT '',
    created_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_feedback_target ON agent_feedback(target_type, target_id, seq);
CREATE INDEX IF NOT EXISTS idx_agent_feedback_tenant ON agent_feedback(tenant_id, seq);
CREATE INDEX IF NOT EXISTS idx_agent_feedback_task ON agent_feedback(task_code, round);
"#;

/// M11 案例推理账本：
/// - `agent_cases` 沉淀成功/失败目标的完整案例（澄清问题、显式假设、DAG 结构模式、教训），
///   供规划器按相似度复用历史案例，降低模糊目标下的规划偏差；
/// - `score` 与 M10 反馈账本联动，成功提权、失败降权；案例只影响上下文参考，
///   绝不绕过计划审批、角色权限位、工具门禁与隐私链。
const SCHEMA_V12: &str = r#"
CREATE TABLE IF NOT EXISTS agent_cases (
    id                 TEXT PRIMARY KEY,
    goal               TEXT NOT NULL,
    tags_json          TEXT NOT NULL DEFAULT '[]',
    outcome            TEXT NOT NULL DEFAULT 'success',
    clarifications_json TEXT NOT NULL DEFAULT '[]',
    assumptions_json   TEXT NOT NULL DEFAULT '[]',
    dag_pattern_json   TEXT NOT NULL DEFAULT '[]',
    lesson             TEXT NOT NULL DEFAULT '',
    scope              TEXT NOT NULL DEFAULT 'global',
    tenant_id          TEXT NOT NULL DEFAULT '',
    hits               INTEGER NOT NULL DEFAULT 0,
    score              REAL NOT NULL DEFAULT 1.0,
    created_ms         INTEGER NOT NULL,
    updated_ms         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_cases_scope ON agent_cases(scope, tenant_id, updated_ms);
CREATE INDEX IF NOT EXISTS idx_agent_cases_outcome ON agent_cases(outcome, created_ms);
"#;

/// M12 候选计划博弈账本：每轮规划的多策略候选 DAG、确定性评分与选择理由留痕。
/// 候选只影响规划择优，所有候选复用仍走协议校验、计划审批、角色权限位与工具门禁。
const SCHEMA_V13: &str = r#"
CREATE TABLE IF NOT EXISTS agent_plan_candidates (
    id           TEXT PRIMARY KEY,
    task_code    TEXT NOT NULL,
    round        INTEGER NOT NULL,
    strategy     TEXT NOT NULL,
    dag_json     TEXT NOT NULL,
    score        REAL NOT NULL DEFAULT 0.0,
    reasons_json TEXT NOT NULL DEFAULT '[]',
    selected     INTEGER NOT NULL DEFAULT 0,
    tenant_id    TEXT NOT NULL DEFAULT '',
    created_ms   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_plan_candidates_task ON agent_plan_candidates(task_code, round);
CREATE INDEX IF NOT EXISTS idx_agent_plan_candidates_tenant ON agent_plan_candidates(tenant_id, created_ms);
"#;

/// M13 代码库上下文与变更集账本：确定性索引文件符号/导入，按改动追踪影响面与验证计划。
/// 仅记录本地只读分析结果与计划，文件写入与命令执行仍受沙箱与审批门禁约束。
const SCHEMA_V14: &str = r#"
CREATE TABLE IF NOT EXISTS agent_repo_files (
    path         TEXT PRIMARY KEY,
    language     TEXT NOT NULL DEFAULT '',
    symbols_json TEXT NOT NULL DEFAULT '[]',
    imports_json TEXT NOT NULL DEFAULT '[]',
    hash         TEXT NOT NULL DEFAULT '',
    lines        INTEGER NOT NULL DEFAULT 0,
    tenant_id    TEXT NOT NULL DEFAULT '',
    updated_ms   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_repo_files_tenant ON agent_repo_files(tenant_id, updated_ms);

CREATE TABLE IF NOT EXISTS agent_change_sets (
    id                TEXT PRIMARY KEY,
    task_code         TEXT NOT NULL,
    round             INTEGER NOT NULL,
    files_json        TEXT NOT NULL DEFAULT '[]',
    impact_json       TEXT NOT NULL DEFAULT '[]',
    verification_json TEXT NOT NULL DEFAULT '[]',
    status            TEXT NOT NULL DEFAULT 'planned',
    tenant_id         TEXT NOT NULL DEFAULT '',
    created_ms        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_change_sets_task ON agent_change_sets(task_code, round);
CREATE INDEX IF NOT EXISTS idx_agent_change_sets_tenant ON agent_change_sets(tenant_id, created_ms);
"#;

/// 读取当前 schema 版本。
pub fn current_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// 应用所有高于当前版本的迁移，返回最终版本。
pub fn run(conn: &mut Connection) -> Result<i64> {
    let mut version = current_version(conn)?;
    // 先收集待应用迁移，避免 filter 闭包借用 version 与循环内赋值冲突
    let pending: Vec<&Migration> = MIGRATIONS.iter().filter(|m| m.version > version).collect();
    for migration in pending {
        {
            let tx = conn.transaction()?;
            tx.execute_batch(migration.sql)
                .map_err(|e| StoreError::Migration(migration.version, e.to_string()))?;
            tx.commit()?;
        }
        // version 为自有静态常量，无注入面
        conn.execute_batch(&format!("PRAGMA user_version = {};", migration.version))
            .map_err(|e| StoreError::Migration(migration.version, e.to_string()))?;
        version = migration.version;
    }
    Ok(version)
}
