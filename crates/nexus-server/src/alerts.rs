//! 告警指标采样与轻量 Webhook 投递（M6-B，零新依赖）。
//!
//! 只支持 `http://` 明文端点（内网/本机 Webhook 与测试 mock 足够；不引入 TLS 栈），
//! 严格校验 URL 中无凭据、空白与控制字符；投递失败仅记 `-1`，绝不阻塞主服务。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use nexus_store::{
    ALERT_EXPIRED_TOKENS, ALERT_HTTP_5XX, ALERT_PAST_DUE_SUBS, ALERT_PENDING_APPROVALS,
    ALERT_RATE_LIMITED, ALERT_RECENT_BUFFER, AlertEvent,
};
use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
pub struct AlertSample {
    pub rate_limited_total: f64,
    pub http_5xx_total: f64,
    pub expired_tokens: f64,
    pub past_due_subscriptions: f64,
    pub pending_approvals: f64,
    pub recent_buffer_usage: f64,
}

impl AlertSample {
    pub fn value_for(&self, metric: &str) -> Option<f64> {
        match metric {
            ALERT_RATE_LIMITED => Some(self.rate_limited_total),
            ALERT_HTTP_5XX => Some(self.http_5xx_total),
            ALERT_EXPIRED_TOKENS => Some(self.expired_tokens),
            ALERT_PAST_DUE_SUBS => Some(self.past_due_subscriptions),
            ALERT_PENDING_APPROVALS => Some(self.pending_approvals),
            ALERT_RECENT_BUFFER => Some(self.recent_buffer_usage),
            _ => None,
        }
    }
}

/// 校验 Webhook 地址；仅允许无凭据的 `http://host[:port][/path]`。
pub fn valid_webhook_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    if rest.is_empty()
        || rest.len() > 512
        || rest.contains('@')
        || rest.contains(char::is_whitespace)
        || rest.chars().any(|c| c.is_control())
        || !rest.is_ascii()
    {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit_once(':').map(|(h, p)| {
        p.parse::<u16>().ok().map(|_| h)
    }).unwrap_or(Some(authority));
    host.is_some_and(|h| !h.is_empty() && !h.starts_with('.'))
}

/// 构造告警 Webhook JSON 载荷（M7 重试队列复用同一载荷）。
pub fn alert_payload(event: &AlertEvent) -> Value {
    json!({
        "type": "nexus.alert",
        "seq": event.seq,
        "ts_ms": event.ts_ms,
        "rule_id": event.rule_id,
        "rule_name": event.rule_name,
        "metric": event.metric,
        "value": event.value,
        "threshold": event.threshold,
        "severity": event.severity,
        "message": event.message,
        "detail": event.detail,
    })
}

/// 投递单条告警 JSON；返回 HTTP 状态码，`0` 表示未配置，`-1` 表示失败。
pub fn post_webhook(url: &str, event: &AlertEvent) -> i64 {
    if url.is_empty() {
        return 0;
    }
    if !valid_webhook_url(url) {
        return -1;
    }
    post_payload(url, &alert_payload(event), "nexus.alert")
}

/// 直接投递已构造的 JSON 载荷（重试队列使用）。
pub fn post_payload(url: &str, payload: &Value, event_header: &str) -> i64 {
    if !valid_webhook_url(url) {
        return -1;
    }
    post_json(url, payload, event_header)
}

/// 投递测试 Webhook；返回 HTTP 状态码，`-1` 表示失败。
pub fn post_test_webhook(url: &str) -> i64 {
    if !valid_webhook_url(url) {
        return -1;
    }
    post_json(url, &json!({"type": "nexus.alert.test", "ok": true}), "nexus.alert.test")
}

fn post_json(url: &str, payload: &Value, event_header: &str) -> i64 {
    let rest = url.trim_start_matches("http://");
    let (authority, path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().unwrap_or(80)),
        None => (authority, 80),
    };
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return -1;
    };
    let Some(addr) = addrs.next() else {
        return -1;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else {
        return -1;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nX-Nexus-Event: {event_header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&body).is_err() {
        return -1;
    }
    let mut buf = [0u8; 512];
    let Ok(n) = stream.read(&mut buf) else {
        return -1;
    };
    let line = String::from_utf8_lossy(&buf[..n]);
    line.lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<i64>().ok())
        .unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_url_validation() {
        assert!(valid_webhook_url("http://127.0.0.1:8080/hook"));
        assert!(valid_webhook_url("http://localhost/alert"));
        assert!(!valid_webhook_url("https://127.0.0.1/hook"));
        assert!(!valid_webhook_url("http://user:pass@127.0.0.1/hook"));
        assert!(!valid_webhook_url("http://127.0.0.1/\r\nX-Evil: 1"));
        assert!(!valid_webhook_url(""));
    }
}
