//! 告警维护静默窗口与失败 Webhook 重试队列（M7-A）。
//!
//! 静默窗口按 `starts_ms <= now < ends_ms` 判定，空 `rule_id` 表示全局静默；
//! 失败投递以 `UNIQUE(event_seq, url)` 入队，按 `next_try_ms` 指数退避重试，
//! 超过 `max_attempts` 后保留最后一次状态供 owner 排查，不静默丢弃记录。

use serde::Serialize;
use serde_json::Value;

use crate::error::Result;
use crate::{Store, now_ms};

pub const DEFAULT_MAX_DELIVERY_ATTEMPTS: i64 = 5;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertSilence {
    pub id: String,
    pub name: String,
    pub rule_id: String,
    pub starts_ms: i64,
    pub ends_ms: i64,
    pub reason: String,
    pub enabled: bool,
    pub created_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AlertSilenceInput {
    pub id: String,
    pub name: String,
    pub rule_id: String,
    pub starts_ms: i64,
    pub ends_ms: i64,
    pub reason: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertDelivery {
    pub seq: i64,
    pub event_seq: i64,
    pub url: String,
    pub payload: Value,
    pub attempts: i64,
    pub max_attempts: i64,
    pub next_try_ms: i64,
    pub last_status: i64,
    pub last_error: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AlertDeliveryStats {
    pub pending: i64,
    pub exhausted: i64,
}

impl Store {
    pub fn save_alert_silence(&self, input: AlertSilenceInput) -> Result<AlertSilence> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO alert_silences(id, name, rule_id, starts_ms, ends_ms, reason, enabled, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name, rule_id = excluded.rule_id,
                   starts_ms = excluded.starts_ms, ends_ms = excluded.ends_ms,
                   reason = excluded.reason, enabled = excluded.enabled",
                rusqlite::params![
                    input.id,
                    input.name,
                    input.rule_id,
                    input.starts_ms,
                    input.ends_ms,
                    input.reason,
                    i64::from(input.enabled),
                    now
                ],
            )?;
            c.query_row(
                "SELECT id, name, rule_id, starts_ms, ends_ms, reason, enabled, created_ms
                 FROM alert_silences WHERE id = ?1",
                [&input.id],
                row_to_silence,
            )
            .map_err(Into::into)
        })
    }

    pub fn list_alert_silences(&self) -> Result<Vec<AlertSilence>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, name, rule_id, starts_ms, ends_ms, reason, enabled, created_ms
                 FROM alert_silences ORDER BY starts_ms, id",
            )?;
            let rows = stmt.query_map([], row_to_silence)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }

    pub fn delete_alert_silence(&self, id: &str) -> Result<bool> {
        self.with_conn(|c| Ok(c.execute("DELETE FROM alert_silences WHERE id = ?1", [id])? > 0))
    }

    /// 命中静默窗口的优先顺序：规则专属 > 全平台。
    pub fn active_alert_silence(&self, rule_id: &str, now: i64) -> Result<Option<AlertSilence>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT id, name, rule_id, starts_ms, ends_ms, reason, enabled, created_ms
                 FROM alert_silences
                 WHERE enabled = 1 AND starts_ms <= ?1 AND ends_ms > ?1
                   AND (rule_id = ?2 OR rule_id = '')
                 ORDER BY CASE WHEN rule_id = ?2 THEN 0 ELSE 1 END, starts_ms DESC LIMIT 1",
            )?;
            let mut rows = stmt.query(rusqlite::params![now, rule_id])?;
            match rows.next()? {
                Some(row) => Ok(Some(row_to_silence(row)?)),
                None => Ok(None),
            }
        })
    }

    /// 失败投递入队（幂等）；`delay_ms` 为首轮重试延迟。
    pub fn enqueue_alert_delivery(
        &self,
        event_seq: i64,
        url: &str,
        payload: &Value,
        delay_ms: i64,
        max_attempts: i64,
    ) -> Result<bool> {
        let now = now_ms();
        let payload_json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
        let max_attempts = max_attempts.clamp(1, 20);
        self.with_conn(|c| {
            Ok(c.execute(
                "INSERT OR IGNORE INTO alert_deliveries
                 (event_seq, url, payload_json, attempts, max_attempts, next_try_ms, last_status, last_error, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5, 0, '', ?6, ?6)",
                rusqlite::params![
                    event_seq,
                    url,
                    payload_json,
                    max_attempts,
                    now.saturating_add(delay_ms.max(0)),
                    now
                ],
            )? > 0)
        })
    }

    /// 取到期待重试投递，按 `next_try_ms` 升序。
    pub fn list_due_alert_deliveries(&self, now: i64, limit: usize) -> Result<Vec<AlertDelivery>> {
        let limit = limit.clamp(1, 100) as i64;
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, event_seq, url, payload_json, attempts, max_attempts,
                        next_try_ms, last_status, last_error, created_ms, updated_ms
                 FROM alert_deliveries
                 WHERE attempts < max_attempts AND next_try_ms <= ?1
                 ORDER BY next_try_ms, seq LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![now, limit], row_to_delivery)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
    }

    /// 记录一次重试结果并计算下一次退避时间。
    pub fn record_alert_delivery_attempt(
        &self,
        seq: i64,
        status: i64,
        next_try_ms: i64,
        error: &str,
    ) -> Result<()> {
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "UPDATE alert_deliveries
                 SET attempts = attempts + 1, last_status = ?1, last_error = ?2,
                     next_try_ms = ?3, updated_ms = ?4
                 WHERE seq = ?5",
                rusqlite::params![status, error, next_try_ms, now, seq],
            )?;
            Ok(())
        })
    }

    /// 投递成功后移出队列，保留 `alert_events.webhook_status` 作为账本。
    pub fn complete_alert_delivery(&self, seq: i64) -> Result<bool> {
        self.with_conn(|c| Ok(c.execute("DELETE FROM alert_deliveries WHERE seq = ?1", [seq])? > 0))
    }

    /// 手动重试时重置退避计数，立即生效。
    pub fn reset_alert_delivery_for_retry(&self, seq: i64) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE alert_deliveries SET attempts = 0, next_try_ms = ?1, updated_ms = ?1 WHERE seq = ?2",
                rusqlite::params![now, seq],
            )? > 0)
        })
    }

    pub fn list_alert_deliveries(&self, status: Option<&str>, limit: usize) -> Result<Vec<AlertDelivery>> {
        let limit = limit.clamp(1, 100) as i64;
        self.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, event_seq, url, payload_json, attempts, max_attempts,
                        next_try_ms, last_status, last_error, created_ms, updated_ms
                 FROM alert_deliveries ORDER BY seq DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit], row_to_delivery)?;
            let all: Vec<AlertDelivery> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(match status {
                Some("pending") => all.into_iter().filter(|d| d.attempts < d.max_attempts).collect(),
                Some("exhausted") => all.into_iter().filter(|d| d.attempts >= d.max_attempts).collect(),
                _ => all,
            })
        })
    }

    pub fn alert_deliveries_stats(&self) -> Result<AlertDeliveryStats> {
        self.with_conn(|c| {
            let pending: i64 = c.query_row(
                "SELECT COUNT(*) FROM alert_deliveries WHERE attempts < max_attempts",
                [],
                |r| r.get(0),
            )?;
            let exhausted: i64 = c.query_row(
                "SELECT COUNT(*) FROM alert_deliveries WHERE attempts >= max_attempts",
                [],
                |r| r.get(0),
            )?;
            Ok(AlertDeliveryStats { pending, exhausted })
        })
    }

    /// 删除已成功或耗尽重试的投递记录（保留在途与失败待重试）。
    pub fn prune_alert_deliveries(&self, older_than_ms: i64) -> Result<i64> {
        self.with_conn(|c| {
                Ok(c.execute(
                    "DELETE FROM alert_deliveries WHERE updated_ms < ?1 AND attempts >= max_attempts",
                    [older_than_ms],
                )? as i64)
        })
    }
}

fn row_to_silence(r: &rusqlite::Row<'_>) -> rusqlite::Result<AlertSilence> {
    Ok(AlertSilence {
        id: r.get(0)?,
        name: r.get(1)?,
        rule_id: r.get(2)?,
        starts_ms: r.get(3)?,
        ends_ms: r.get(4)?,
        reason: r.get(5)?,
        enabled: r.get::<_, i64>(6)? != 0,
        created_ms: r.get(7)?,
    })
}

fn row_to_delivery(r: &rusqlite::Row<'_>) -> rusqlite::Result<AlertDelivery> {
    let payload: String = r.get(3)?;
    Ok(AlertDelivery {
        seq: r.get(0)?,
        event_seq: r.get(1)?,
        url: r.get(2)?,
        payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
        attempts: r.get(4)?,
        max_attempts: r.get(5)?,
        next_try_ms: r.get(6)?,
        last_status: r.get(7)?,
        last_error: r.get(8)?,
        created_ms: r.get(9)?,
        updated_ms: r.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn alert_silences_and_delivery_retry_queue() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.user_version().unwrap(), 10);
        let now = now_ms();

        assert!(store.active_alert_silence("r1", now).unwrap().is_none());
        store
            .save_alert_silence(AlertSilenceInput {
                id: "global-maint".into(),
                name: "全局维护".into(),
                rule_id: "".into(),
                starts_ms: now - 1000,
                ends_ms: now + 60_000,
                reason: "升级窗口".into(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(
            store.active_alert_silence("r1", now).unwrap().unwrap().id,
            "global-maint"
        );
        // 规则专属静默优先
        store
            .save_alert_silence(AlertSilenceInput {
                id: "r1-maint".into(),
                name: "规则维护".into(),
                rule_id: "r1".into(),
                starts_ms: now - 500,
                ends_ms: now + 30_000,
                reason: "".into(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(
            store.active_alert_silence("r1", now).unwrap().unwrap().id,
            "r1-maint"
        );
        assert_eq!(store.list_alert_silences().unwrap().len(), 2);
        assert!(store.delete_alert_silence("r1-maint").unwrap());
        assert!(!store.delete_alert_silence("r1-maint").unwrap());
        assert!(store.active_alert_silence("r1", now + 60_000).unwrap().is_none());

        let payload = json!({"type": "nexus.alert", "seq": 1});
        assert!(store.enqueue_alert_delivery(1, "http://127.0.0.1:9999/h", &payload, 1000, 3).unwrap());
        assert!(!store.enqueue_alert_delivery(1, "http://127.0.0.1:9999/h", &payload, 1000, 3).unwrap());
        assert!(store.list_due_alert_deliveries(now + 500, 10).unwrap().is_empty());
        let due = store.list_due_alert_deliveries(now + 2000, 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].payload, payload);
        assert_eq!(store.alert_deliveries_stats().unwrap().pending, 1);

        for _ in 0..3 {
            store.record_alert_delivery_attempt(due[0].seq, -1, now, "connection refused").unwrap();
        }
        let stats = store.alert_deliveries_stats().unwrap();
        assert_eq!(stats.pending, 0);
        assert_eq!(stats.exhausted, 1);
        assert!(store.list_due_alert_deliveries(now + 100_000, 10).unwrap().is_empty());
        assert_eq!(store.list_alert_deliveries(Some("exhausted"), 10).unwrap().len(), 1);

        assert!(store.reset_alert_delivery_for_retry(due[0].seq).unwrap());
        assert_eq!(store.alert_deliveries_stats().unwrap().pending, 1);
        assert_eq!(store.list_due_alert_deliveries(now + 100_000, 10).unwrap().len(), 1);
        assert_eq!(store.prune_alert_deliveries(now + 1000).unwrap(), 0);
    }
}
