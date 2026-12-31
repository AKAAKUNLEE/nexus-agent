//! 告警规则与告警事件账本（M6-A）。
//!
//! 规则按 `metric` 评估运行态指标；`cooldown_sec` 与最近一次事件时间共同构成冷却窗口，
//! 避免持续超阈值时的告警风暴。事件账本只增不改（webhook 投递状态回填除外），
//! 规则删除不会抹除历史事件。

use serde::Serialize;
use serde_json::Value;

use crate::error::Result;
use crate::{Store, now_ms};

pub const ALERT_RATE_LIMITED: &str = "rate_limited_total";
pub const ALERT_HTTP_5XX: &str = "http_5xx_total";
pub const ALERT_EXPIRED_TOKENS: &str = "expired_tokens";
pub const ALERT_PAST_DUE_SUBS: &str = "past_due_subscriptions";
pub const ALERT_PENDING_APPROVALS: &str = "pending_approvals";
pub const ALERT_RECENT_BUFFER: &str = "recent_buffer_usage";

pub const ALERT_METRICS: &[&str] = &[
    ALERT_RATE_LIMITED,
    ALERT_HTTP_5XX,
    ALERT_EXPIRED_TOKENS,
    ALERT_PAST_DUE_SUBS,
    ALERT_PENDING_APPROVALS,
    ALERT_RECENT_BUFFER,
];

pub fn valid_alert_metric(metric: &str) -> bool {
    ALERT_METRICS.contains(&metric)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertRule {
    pub id: String,
    pub name: String,
    pub metric: String,
    pub threshold: f64,
    pub cooldown_sec: i64,
    pub enabled: bool,
    pub webhook_url: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertEvent {
    pub seq: i64,
    pub ts_ms: i64,
    pub rule_id: String,
    pub rule_name: String,
    pub metric: String,
    pub value: f64,
    pub threshold: f64,
    pub severity: String,
    pub message: String,
    pub webhook_status: i64,
    pub detail: Value,
}

#[derive(Debug, Clone)]
pub struct AlertRuleInput {
    pub id: String,
    pub name: String,
    pub metric: String,
    pub threshold: f64,
    pub cooldown_sec: i64,
    pub enabled: bool,
    pub webhook_url: String,
}

impl Store {
    /// 播种一套保守的默认规则（幂等，不覆盖用户修改）。
    pub fn seed_default_alert_rules(&self) -> Result<usize> {
        let now = now_ms();
        let defaults = [
            ("default-rate-limit", "租户限流触发", ALERT_RATE_LIMITED, 5.0, 300),
            ("default-server-errors", "服务端 5xx 错误", ALERT_HTTP_5XX, 1.0, 300),
            ("default-expired-tokens", "过期令牌待清理", ALERT_EXPIRED_TOKENS, 1.0, 3600),
        ];
        self.with_conn(|c| {
            let mut inserted = 0;
            for (id, name, metric, threshold, cooldown_sec) in defaults {
                inserted += c.execute(
                    "INSERT OR IGNORE INTO alert_rules(id, name, metric, threshold, cooldown_sec, enabled, webhook_url, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, '', ?6, ?6)",
                    rusqlite::params![id, name, metric, threshold, cooldown_sec, now],
                )?;
            }
            Ok(inserted)
        })
    }

    pub fn save_alert_rule(&self, input: AlertRuleInput) -> Result<AlertRule> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO alert_rules(id, name, metric, threshold, cooldown_sec, enabled, webhook_url, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name, metric = excluded.metric, threshold = excluded.threshold,
                   cooldown_sec = excluded.cooldown_sec, enabled = excluded.enabled,
                   webhook_url = excluded.webhook_url, updated_ms = excluded.updated_ms",
                rusqlite::params![
                    input.id,
                    input.name,
                    input.metric,
                    input.threshold,
                    input.cooldown_sec,
                    i64::from(input.enabled),
                    input.webhook_url,
                    now
                ],
            )?;
            let rule = c.query_row(
                "SELECT id, name, metric, threshold, cooldown_sec, enabled, webhook_url, created_ms, updated_ms
                 FROM alert_rules WHERE id = ?1",
                [&input.id],
                row_to_rule,
            )?;
            Ok(rule)
        })
    }

    pub fn list_alert_rules(&self) -> Result<Vec<AlertRule>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, name, metric, threshold, cooldown_sec, enabled, webhook_url, created_ms, updated_ms
                 FROM alert_rules ORDER BY id",
            )?;
            let rows = stmt.query_map([], row_to_rule)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }

    pub fn delete_alert_rule(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| Ok(c.execute("DELETE FROM alert_rules WHERE id = ?1", [id])? > 0))
    }

    pub fn last_alert_event_ms(&self, rule_id: &str) -> Result<Option<i64>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("SELECT MAX(ts_ms) FROM alert_events WHERE rule_id = ?1")?;
            let value: Option<i64> = stmt.query_row([rule_id], |r| r.get(0))?;
            Ok(value)
        })
    }

    /// 冷却窗口内已触发则返回 `None`；否则原子写入一条待投递事件。
    pub fn try_reserve_alert(
        &self,
        rule: &AlertRule,
        value: f64,
        severity: &str,
        message: &str,
        detail: &Value,
    ) -> Result<Option<AlertEvent>> {
        let now = now_ms();
        self.with_conn(|c| {
            let last: Option<i64> =
                c.query_row("SELECT MAX(ts_ms) FROM alert_events WHERE rule_id = ?1", [&rule.id], |r| r.get(0))?;
            if let Some(last_ms) = last
                && now.saturating_sub(last_ms) < rule.cooldown_sec.saturating_mul(1000)
            {
                return Ok(None);
            }
            let detail_str = serde_json::to_string(detail).unwrap_or_else(|_| "{}".into());
            c.execute(
                "INSERT INTO alert_events(ts_ms, rule_id, rule_name, metric, value, threshold, severity, message, webhook_status, detail_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
                rusqlite::params![
                    now,
                    rule.id,
                    rule.name,
                    rule.metric,
                    value,
                    rule.threshold,
                    severity,
                    message,
                    detail_str
                ],
            )?;
            let seq = c.last_insert_rowid();
            Ok(Some(AlertEvent {
                seq,
                ts_ms: now,
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
                metric: rule.metric.clone(),
                value,
                threshold: rule.threshold,
                severity: severity.to_owned(),
                message: message.to_owned(),
                webhook_status: 0,
                detail: detail.clone(),
            }))
        })
    }

    /// Webhook 投递状态回填：`0`=未配置，`>0`=HTTP 状态码，`-1`=投递失败。
    pub fn set_alert_webhook_status(&self, seq: i64, status: i64) -> Result<()> {
        self.with_conn(|c| {
            c.execute("UPDATE alert_events SET webhook_status = ?1 WHERE seq = ?2", rusqlite::params![status, seq])?;
            Ok(())
        })
    }

    pub fn list_alert_events(&self, rule_id: Option<&str>, limit: usize) -> Result<Vec<AlertEvent>> {
        self.list_alert_events_impl(rule_id, limit.clamp(1, 500) as i64)
    }

    /// 合规导出：单次最多 50_000 条事件。
    pub fn export_alert_events(&self, rule_id: Option<&str>, limit: usize) -> Result<Vec<AlertEvent>> {
        self.list_alert_events_impl(rule_id, limit.clamp(1, 50_000) as i64)
    }

    fn list_alert_events_impl(&self, rule_id: Option<&str>, limit: i64) -> Result<Vec<AlertEvent>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, ts_ms, rule_id, rule_name, metric, value, threshold, severity, message, webhook_status, detail_json
                 FROM alert_events ORDER BY seq DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit], row_to_event)?;
            let events: Vec<AlertEvent> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(match rule_id {
                Some(id) => events.into_iter().filter(|e| e.rule_id == id).collect(),
                None => events,
            })
        })
    }

    pub fn alert_events_count(&self) -> Result<i64> {
        self.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM alert_events", [], |r| r.get(0))?))
    }
}

fn row_to_rule(r: &rusqlite::Row<'_>) -> rusqlite::Result<AlertRule> {
    Ok(AlertRule {
        id: r.get(0)?,
        name: r.get(1)?,
        metric: r.get(2)?,
        threshold: r.get(3)?,
        cooldown_sec: r.get(4)?,
        enabled: r.get::<_, i64>(5)? != 0,
        webhook_url: r.get(6)?,
        created_ms: r.get(7)?,
        updated_ms: r.get(8)?,
    })
}

fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<AlertEvent> {
    let detail: String = r.get(10)?;
    Ok(AlertEvent {
        seq: r.get(0)?,
        ts_ms: r.get(1)?,
        rule_id: r.get(2)?,
        rule_name: r.get(3)?,
        metric: r.get(4)?,
        value: r.get(5)?,
        threshold: r.get(6)?,
        severity: r.get(7)?,
        message: r.get(8)?,
        webhook_status: r.get(9)?,
        detail: serde_json::from_str(&detail).unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn alert_rules_crud_cooldown_and_events() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.seed_default_alert_rules().unwrap(), 3);
        assert_eq!(store.seed_default_alert_rules().unwrap(), 0);
        assert_eq!(store.list_alert_rules().unwrap().len(), 3);

        let rule = store
            .save_alert_rule(AlertRuleInput {
                id: "custom".into(),
                name: "自定义限流".into(),
                metric: ALERT_RATE_LIMITED.into(),
                threshold: 2.0,
                cooldown_sec: 600,
                enabled: true,
                webhook_url: "http://127.0.0.1:9999/hook".into(),
            })
            .unwrap();
        assert_eq!(rule.threshold, 2.0);
        assert!(rule.enabled);
        assert!(valid_alert_metric(&rule.metric));
        assert!(!valid_alert_metric("unknown"));

        let first = store
            .try_reserve_alert(&rule, 3.0, "warning", "触发 3 次", &json!({"tenant": "t1"}))
            .unwrap()
            .unwrap();
        assert_eq!(first.webhook_status, 0);
        assert_eq!(first.detail["tenant"], "t1");
        assert!(store
            .try_reserve_alert(&rule, 4.0, "warning", "冷却中", &json!({}))
            .unwrap()
            .is_none());
        store.set_alert_webhook_status(first.seq, 200).unwrap();

        let events = store.list_alert_events(Some("custom"), 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].webhook_status, 200);
        assert_eq!(store.alert_events_count().unwrap(), 1);
        assert!(store.delete_alert_rule("custom").unwrap());
        assert!(!store.delete_alert_rule("custom").unwrap());
        assert_eq!(store.list_alert_events(Some("custom"), 10).unwrap().len(), 1, "历史事件保留");
    }
}
