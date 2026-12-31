//! `http_fetch`：HTTP GET 抓取（[Network]）。仅 http/https；审计记录**最终响应
//! URL 的域名**（跟随重定向后），防域名规避（策划案 L148）。

use std::io::Read;
use std::time::Duration;

use nexus_protocol::{Permission, PermissionSet, ToolSpec};
use serde_json::{Value, json};

use crate::Tool;
use crate::context::ToolContext;
use crate::error::{Result, ToolError, ToolErrorKind};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_BYTES: u64 = 1 << 20;

pub struct HttpFetch;

impl Tool for HttpFetch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "http_fetch".into(),
            description: "HTTP GET 抓取（仅 http/https；跟随重定向并审计最终响应域名）".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "timeout_ms": {"type": "integer", "description": "默认 30000"},
                    "max_bytes": {"type": "integer", "description": "响应体上限，默认 1 MiB"}
                },
                "required": ["url"]
            }),
            permissions: PermissionSet::from_permissions(&[Permission::Network]),
        }
    }

    fn execute(&self, args: &Value, _ctx: &ToolContext) -> Result<Value> {
        let url_str = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::new(ToolErrorKind::InvalidArgs, "missing 'url'"))?;
        let url = reqwest::Url::parse(url_str).map_err(|e| {
            ToolError::new(
                ToolErrorKind::InvalidArgs,
                format!("invalid url '{url_str}': {e}"),
            )
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ToolError::new(
                ToolErrorKind::InvalidArgs,
                format!(
                    "unsupported scheme '{}' (only http/https allowed)",
                    url.scheme()
                ),
            ));
        }
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_BYTES) as usize;

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .map_err(|e| ToolError::new(ToolErrorKind::Http, format!("build client: {e}")))?;
        let mut resp = client
            .get(url)
            .send()
            .map_err(|e| ToolError::new(ToolErrorKind::Http, format!("GET failed: {e}")))?;
        let final_url = resp.url().clone();
        let status = resp.status();

        if !status.is_success() {
            return Err(ToolError::new(
                ToolErrorKind::Http,
                format!("HTTP {} from {final_url}", status.as_u16()),
            ));
        }

        let mut body = Vec::new();
        (&mut resp)
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| ToolError::new(ToolErrorKind::Http, format!("read body: {e}")))?;
        let truncated = body.len() > max_bytes;
        if truncated {
            body.truncate(max_bytes);
        }

        Ok(json!({
            "status": status.as_u16(),
            "url": final_url.as_str(),
            "body": String::from_utf8_lossy(&body),
            "truncated": truncated,
            "bytes": body.len(),
        }))
    }

    fn audit_extra(&self, args: &Value, result: &Result<Value>) -> Value {
        // 成功记最终响应 URL 域名；失败退回请求 URL 域名（至少留痕尝试目标）。
        let domain = match result {
            Ok(output) => host_of(output.get("url").and_then(Value::as_str)),
            Err(_) => host_of(args.get("url").and_then(Value::as_str)),
        };
        match domain {
            Some(d) => json!({ "domain": d }),
            None => Value::Null,
        }
    }
}

fn host_of(url: Option<&str>) -> Option<String> {
    url.and_then(|u| reqwest::Url::parse(u).ok())
        .and_then(|u| u.host_str().map(str::to_owned))
}
