//! 阶段二 stdio MCP Server：JSON-RPC 2.0 over stdin/stdout，工作台级工具面。
//!
//! 与 CLI / Web / 桌面壳共用 [`Workbench`]（即同一 [`nexus_runtime::TerminalLoop`]），
//! 通过 `ChannelGate` + `ApprovalResponder` 收发 `notifications/approval_request`
//! 并接受宿主 `approvals/respond` 通知或 `approval_decide` 工具调用。

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::thread;

use serde_json::{Value, json};

use crate::VERSION;
use crate::workbench::{ApprovalDecisionRequest, Workbench, approval_json};

pub const MCP_PROTOCOL: &str = "2024-11-05";
pub const APPROVAL_NOTICE: &str = "notifications/approval_request";

const TOOLS: &[(&str, &str)] = &[
    ("session_start", "启动一次终端自主循环会话（后台运行）"),
    ("session_status", "查询会话状态与摘要"),
    ("session_list", "列出任务工作台中的会话"),
    ("session_cancel", "请求取消会话"),
    ("session_events", "读取会话事件流（与 CLI --json 同源）"),
    ("session_audit", "读取会话只追加审计账本"),
    ("approval_list", "列出待决审批"),
    ("approval_decide", "批准或拒绝一条待决审批"),
    ("doctor", "查看内核与配置诊断"),
];

pub fn serve(workbench: Arc<Workbench>) -> Result<(), String> {
    let responder = workbench.engine().approval_responder.clone();
    let (out_tx, out_rx) = std::sync::mpsc::channel::<String>();

    // 审批上行通知中继：仅 Channel 模式启用，独立线程不阻塞 RPC 主循环。
    if let Some(responder) = responder {
        let tx = out_tx.clone();
        thread::Builder::new()
            .name("nexus-mcp-approval-relay".into())
            .spawn(move || {
                while let Some(req) = responder.recv_request() {
                    let frame = json!({
                        "jsonrpc": "2.0",
                        "method": APPROVAL_NOTICE,
                        "params": {
                            "code": req.code,
                            "session_id": req.session_id,
                            "kind": req.kind.as_str(),
                            "risk": req.risk.as_str(),
                            "tool": req.tool,
                            "detail": req.detail,
                        }
                    });
                    if tx.send(frame.to_string()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn approval relay: {e}"))?;
    }

    // 单写者线程：保证 stdout 不会有交错帧。
    let writer = thread::Builder::new()
        .name("nexus-mcp-writer".into())
        .spawn(move || {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            for line in out_rx {
                if writeln!(out, "{line}").is_err() || out.flush().is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("spawn writer: {e}"))?;

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(req) = serde_json::from_str::<Value>(trimmed) {
            if let Some(response) = dispatch(&workbench, &req) {
                if out_tx.send(response.to_string()).is_err() {
                    break;
                }
                if req.get("method").and_then(Value::as_str) == Some("shutdown") {
                    break;
                }
            }
        } else {
            let err = json!({
                "jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": "parse error"}
            });
            if out_tx.send(err.to_string()).is_err() {
                break;
            }
        }
    }
    drop(out_tx);
    let _ = writer.join();
    Ok(())
}

/// 纯函数式单帧分发（便于单测）。
pub fn dispatch(workbench: &Workbench, req: &Value) -> Option<Value> {
    let method = req.get("method")?.as_str()?;
    let id = req.get("id").cloned();
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // 通知（无 id）：只执行副作用，不回帧。
    if id.is_none() {
        if method == "approvals/respond" {
            let decision = ApprovalDecisionRequest {
                code: params["code"].as_str().unwrap_or("").to_owned(),
                approved: params["approved"].as_bool().unwrap_or(false),
                actor: params["actor"]
                    .as_str()
                    .unwrap_or("mcp-notification")
                    .to_owned(),
                reason: params["reason"].as_str().map(str::to_owned),
            };
            let _ = workbench.decide_approval(&decision);
        }
        return None;
    }

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "nexus-agent", "version": VERSION}
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({
            "tools": TOOLS.iter().map(|(name, desc)| json!({
                "name": name,
                "description": desc,
                "inputSchema": input_schema(name),
            })).collect::<Vec<_>>()
        })),
        "tools/call" => call_tool(workbench, &params),
        "shutdown" => Ok(json!({})),
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    Some(match result {
        Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    })
}

fn call_tool(
    workbench: &Workbench,
    params: &Value,
) -> Result<Value, (i32, String)> {
    let name = params["name"]
        .as_str()
        .ok_or((-32602, "tools/call requires name".to_owned()))?;
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    if !args.is_object() {
        return Err((-32602, "arguments must be an object".to_owned()));
    }
    let outcome = match name {
        "session_start" => {
            let req: crate::workbench::StartRequest = serde_json::from_value(args)
                .map_err(|e| (-32602, format!("invalid session_start args: {e}")))?;
            workbench.start(req).map(|s| serde_json::to_value(s).unwrap())
        }
        "session_status" => {
            let id = require_str(&args, "session_id")?;
            workbench.get(id).map(|s| serde_json::to_value(s).unwrap())
        }
        "session_list" => {
            let limit = args["limit"].as_i64().unwrap_or(200);
            workbench.list(limit).map(|v| serde_json::to_value(v).unwrap())
        }
        "session_cancel" => {
            let id = require_str(&args, "session_id")?;
            workbench.cancel(id).map(|s| serde_json::to_value(s).unwrap())
        }
        "session_events" => {
            let id = require_str(&args, "session_id")?;
            let limit = args["limit"].as_i64().unwrap_or(500);
            workbench.events(id, limit).map(Value::Array)
        }
        "session_audit" => {
            let id = require_str(&args, "session_id")?;
            let limit = args["limit"].as_i64().unwrap_or(500);
            workbench
                .audit(id, limit)
                .map(|v| serde_json::to_value(v).unwrap())
        }
        "approval_list" => workbench
            .pending_approvals()
            .map(|v| Value::Array(v.iter().map(approval_json).collect())),
        "approval_decide" => {
            let decision: ApprovalDecisionRequest = serde_json::from_value(args)
                .map_err(|e| (-32602, format!("invalid approval_decide args: {e}")))?;
            workbench.decide_approval(&decision)
        }
        "doctor" => Ok(workbench.doctor()),
        _ => return Err((-32602, format!("unknown tool: {name}"))),
    };
    match outcome {
        Ok(value) => Ok(json!({
            "content": [{"type": "text", "text": value.to_string()}],
            "isError": false
        })),
        Err(message) => Ok(json!({
            "content": [{"type": "text", "text": message}],
            "isError": true
        })),
    }
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, (i32, String)> {
    args[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or((-32602, format!("missing argument: {key}")))
}

fn input_schema(name: &str) -> Value {
    match name {
        "session_start" => json!({
            "type": "object",
            "required": ["goal"],
            "properties": {
                "goal": {"type": "string"},
                "session_id": {"type": "string"},
                "verify_command": {"type": "array", "items": {"type": "string"}},
                "source": {"type": "string"},
                "mode": {"type": "string", "enum": ["normal", "plan", "ask"]},
                "model": {"type": "string"},
                "resume": {"type": "boolean"}
            }
        }),
        "session_status" | "session_cancel" | "session_events" | "session_audit" => json!({
            "type": "object", "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string"},
                "limit": {"type": "integer"}
            }
        }),
        "approval_decide" => json!({
            "type": "object", "required": ["code", "approved"],
            "properties": {
                "code": {"type": "string"},
                "approved": {"type": "boolean"},
                "actor": {"type": "string"},
                "reason": {"type": "string"}
            }
        }),
        _ => json!({"type": "object", "properties": {}}),
    }
}
