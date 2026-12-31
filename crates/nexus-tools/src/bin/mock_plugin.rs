//! 测试用 mock 插件：NDJSON JSON-RPC 2.0 over stdio（仅测试夹具，非生产组件）。
//!
//! 由 `tests/plugin_host.rs` 经 `CARGO_BIN_EXE_mock_plugin` spawn。行为由环境变量微调：
//! - `MOCK_PLUGIN_STDERR_NOISE=1`：启动时向 stderr 写噪声（不应破坏 stdout 协议）；
//! - `MOCK_PLUGIN_MALFORMED=1`：对首个请求回一行非 JSON（测宿主容错 → Plugin 错误）。
//!
//! 声明工具 `echo`（回显参数）与 `slow`（睡眠 30s，供超时树杀测试）。

use std::io::{BufRead, Write};
use std::time::Duration;

use serde_json::{Value, json};

fn main() {
    if std::env::var("MOCK_PLUGIN_STDERR_NOISE").is_ok() {
        eprintln!("mock-plugin: noise line 1");
        eprintln!("mock-plugin: noise line 2");
    }
    let malformed = std::env::var("MOCK_PLUGIN_MALFORMED").is_ok();
    let mut stdout = std::io::stdout();
    let mut first = true;

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }

        // 非法 stdout 注入：首个请求回非 JSON 行（宿主应解析失败 → Plugin 错误）。
        if malformed && first {
            first = false;
            let _ = writeln!(stdout, "this-is-not-json");
            let _ = stdout.flush();
            continue;
        }
        first = false;

        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {"name": "mock-plugin", "version": "0.1.0"}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {"tools": [
                    {"name": "echo", "description": "echo arguments", "permissions": {}},
                    {"name": "slow", "description": "sleeps", "permissions": {}}
                ]}
            }),
            "tools/call" => {
                let params = req.get("params");
                let name = params
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = params
                    .and_then(|p| p.get("arguments"))
                    .cloned()
                    .unwrap_or(json!({}));
                match name {
                    "echo" => json!({"jsonrpc": "2.0", "id": id, "result": {"echoed": args}}),
                    "slow" => {
                        std::thread::sleep(Duration::from_secs(30));
                        json!({"jsonrpc": "2.0", "id": id, "result": {"slept": true}})
                    }
                    other => json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": -32601, "message": format!("unknown tool '{other}'")}
                    }),
                }
            }
            "shutdown" => json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}}),
            other => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("unknown method '{other}'")}
            }),
        };

        let _ = writeln!(stdout, "{resp}");
        let _ = stdout.flush();
        if method == "shutdown" {
            break;
        }
    }
}
