//! 阶段三 TRAE 式 IDE 原生集成桥：stdio JSON-RPC 2.0（NDJSON）。
//!
//! IDE 插件通过 `nexus-server ide --gate channel` 启动本桥，获得：
//! - 工作区/能力握手（`initialize`）与 workspace 一致性校验（沙箱不随消息漂移）；
//! - 编辑器上下文注入（`editor/context`：当前文件、选区、诊断）与文件读写
//!   （`editor/list|content|save|create`，与 Web 工作台共用同一路径沙箱）；
//! - 会话启动/状态/取消/事件/审计（与 CLI / MCP / Web 同一 [`Workbench`] 与 [`TerminalLoop`]）；
//! - 审批上行通知 `notifications/approval_request` 与宿主答复 `approval/decide`；
//! - 事件流上行通知 `notifications/ide_event`，由轮询只追加审计实现，不引入新协议层。

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::VERSION;
use crate::workbench::{ApprovalDecisionRequest, AssistantMode, StartRequest, Workbench, approval_json};

pub const IDE_PROTOCOL: &str = "nexus-ide/1";
pub const APPROVAL_NOTICE: &str = "notifications/approval_request";
pub const EVENT_NOTICE: &str = "notifications/ide_event";

/// IDE 编辑器上下文快照，下一次 `session/start` 自动拼入目标。
#[derive(Debug, Clone, Default)]
pub struct EditorContext {
    pub file: Option<String>,
    pub language: Option<String>,
    pub selection: Option<String>,
    pub diagnostics: Vec<String>,
}

pub struct IdeBridge {
    workbench: Arc<Workbench>,
    context: Mutex<EditorContext>,
}

impl IdeBridge {
    pub fn new(workbench: Arc<Workbench>) -> Self {
        Self {
            workbench,
            context: Mutex::new(EditorContext::default()),
        }
    }

    pub fn set_context(&self, ctx: EditorContext) {
        *self.context.lock().unwrap_or_else(|e| e.into_inner()) = ctx;
    }

    pub fn context_prompt(&self) -> String {
        let ctx = self.context.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if ctx.file.is_none()
            && ctx.selection.is_none()
            && ctx.diagnostics.is_empty()
        {
            return String::new();
        }
        let mut out = String::from("[IDE 编辑器上下文]\n");
        if let Some(file) = ctx.file {
            out.push_str(&format!("- 当前文件: {file}"));
            if let Some(lang) = ctx.language {
                out.push_str(&format!(" ({lang})"));
            }
            out.push('\n');
        }
        if let Some(sel) = ctx.selection {
            out.push_str(&format!("- 当前选区:\n{sel}\n"));
        }
        if !ctx.diagnostics.is_empty() {
            out.push_str("- 诊断:\n");
            for d in &ctx.diagnostics {
                out.push_str(&format!("  * {d}\n"));
            }
        }
        out
    }
}

/// 标准输出单写者：防止审批通知、事件通知与 RPC 响应交错。
fn spawn_writer() -> (
    std::sync::mpsc::Sender<String>,
    thread::JoinHandle<()>,
) {
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let handle = thread::Builder::new()
        .name("nexus-ide-writer".into())
        .spawn(move || {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            for line in rx {
                if writeln!(out, "{line}").is_err() || out.flush().is_err() {
                    break;
                }
            }
        })
        .expect("spawn IDE writer");
    (tx, handle)
}

pub fn serve(workbench: Arc<Workbench>) -> Result<(), String> {
    let bridge = Arc::new(IdeBridge::new(Arc::clone(&workbench)));
    let (out_tx, writer) = spawn_writer();

    if let Some(responder) = workbench.engine().approval_responder.clone() {
        let tx = out_tx.clone();
        thread::Builder::new()
            .name("nexus-ide-approval-relay".into())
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
            .map_err(|e| format!("spawn IDE approval relay: {e}"))?;
    }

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
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let err = json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}});
                if out_tx.send(err.to_string()).is_err() {
                    break;
                }
                continue;
            }
        };
        if let Some(response) = dispatch(&bridge, &out_tx, &req)
            && out_tx.send(response.to_string()).is_err()
        {
            break;
        }
        if req.get("method").and_then(Value::as_str) == Some("shutdown") {
            break;
        }
    }
    drop(out_tx);
    let _ = writer.join();
    Ok(())
}

/// 单帧分发（事件通知通过 `out_tx` 上行，RPC 响应作为返回值）。
pub fn dispatch(
    bridge: &IdeBridge,
    out_tx: &std::sync::mpsc::Sender<String>,
    req: &Value,
) -> Option<Value> {
    let method = req.get("method")?.as_str()?;
    let id = req.get("id").cloned();
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let wb = &bridge.workbench;

    if id.is_none() {
        if method == "approvals/respond" {
            let decision = ApprovalDecisionRequest {
                code: params["code"].as_str().unwrap_or("").to_owned(),
                approved: params["approved"].as_bool().unwrap_or(false),
                actor: params["actor"].as_str().unwrap_or("ide").to_owned(),
                reason: params["reason"].as_str().map(str::to_owned),
            };
            let _ = wb.decide_approval(&decision);
        }
        return None;
    }

    let result: Result<Value, (i64, String)> = match method {
        "initialize" => {
            let workspace = params["workspace"].as_str();
            let expected = wb
                .engine()
                .options
                .workspace_root
                .to_string_lossy()
                .into_owned();
            if let Some(ws) = workspace
                && std::path::Path::new(ws).canonicalize().ok()
                    != std::path::Path::new(&expected).canonicalize().ok()
            {
                Err((-32002, format!("workspace mismatch: bridge is locked to {expected}")))
            } else {
                Ok(json!({
                    "protocol": IDE_PROTOCOL,
                    "version": VERSION,
                    "workspace": expected,
                    "capabilities": {
                        "terminalLoop": true,
                        "editorContext": true,
                        "approvalChannel": wb.engine().approval_responder.is_some(),
                        "eventNotifications": true,
                        "verification": true,
                        "assistantModes": ["normal", "plan", "ask"],
                        "codeEditor": true,
                        "embeddedTerminals": true,
                        "compact": wb.engine().options.compact,
                    },
                }))
            }
        }
        "editor/context" => {
            let diagnostics = params["diagnostics"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            bridge.set_context(EditorContext {
                file: params["file"].as_str().map(str::to_owned),
                language: params["language"].as_str().map(str::to_owned),
                selection: params["selection"].as_str().map(str::to_owned),
                diagnostics,
            });
            Ok(json!({"stored": true}))
        }
        // 内置代码编辑器：与 Web 工作台共用 EditorService 与路径沙箱。
        "editor/list" => wb
            .editor()
            .list()
            .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
            .map_err(|e| (-32004, e)),
        "editor/content" => {
            let path = params["path"].as_str().unwrap_or("");
            wb.editor()
                .read(path)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
                .map_err(|e| (-32602, e))
        }
        "editor/save" => {
            let path = params["path"].as_str().unwrap_or("");
            let content = params["content"].as_str().unwrap_or("");
            wb.editor()
                .save(path, content, Some("ide"), &wb.engine().store)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
                .map_err(|e| (-32602, e))
        }
        "editor/create" => {
            let path = params["path"].as_str().unwrap_or("");
            let content = params["content"].as_str().unwrap_or("");
            wb.editor()
                .create(path, content, Some("ide"), &wb.engine().store)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
                .map_err(|e| (-32602, e))
        }
        // 内嵌多终端：与 Web 工作台共用 TerminalManager 与命令白名单。
        "terminal/list" => Ok(json!({
            "items": wb.terminal().list(),
            "shells": crate::terminal::SHELLS,
            "compact": wb.terminal().compact(),
        })),
        "terminal/open" => wb
            .terminal()
            .open(params["shell"].as_str())
            .map_err(|e| (-32602, e)),
        "terminal/exec" => wb
            .terminal()
            .exec(
                params["terminalId"].as_str().unwrap_or(""),
                params["command"].as_str().unwrap_or(""),
                &wb.engine().store,
                Some("ide"),
            )
            .map_err(|e| (-32602, e)),
        "terminal/close" => match wb.terminal().close(params["terminalId"].as_str().unwrap_or("")) {
            true => Ok(json!({"closed": true})),
            false => Err((-32602, "terminal not found".into())),
        },
        "session/start" => {
            let mut goal = params["goal"].as_str().unwrap_or("").trim().to_owned();
            let ctx = bridge.context_prompt();
            if !ctx.is_empty() {
                goal = format!("{ctx}\n{goal}");
            }
            let verify_command = params["verify_command"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mode = match params["mode"].as_str() {
                None => AssistantMode::Normal,
                Some(raw) => match AssistantMode::parse(raw) {
                    Some(m) => m,
                    None => {
                        return Some(json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": -32602, "message": "mode must be normal|plan|ask"}
                        }));
                    }
                },
            };
            let req = StartRequest {
                goal,
                session_id: params["session_id"].as_str().map(str::to_owned),
                verify_command,
                source: "ide".to_owned(),
                tenant_id: None,
                model: params["model"].as_str().map(str::to_owned),
                resume: params["resume"].as_bool().unwrap_or(false),
                mode,
            };
            match wb.start(req) {
                Ok(row) => {
                    spawn_event_relay(Arc::clone(wb), out_tx.clone(), row.id.clone());
                    serde_json::to_value(row)
                        .map_err(|e| (-32603, format!("serialize session: {e}")))
                }
                Err(e) => Err((-32000, e)),
            }
        }
        "session/status" | "session/get" => {
            let sid = params["session_id"].as_str().unwrap_or("");
            wb.get(sid)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
                .map_err(|e| (-32004, e))
        }
        "session/list" => {
            let limit = params["limit"].as_i64().unwrap_or(200);
            wb.list(limit)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
                .map_err(|e| (-32004, e))
        }
        "session/cancel" => {
            let sid = params["session_id"].as_str().unwrap_or("");
            wb.cancel(sid)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
                .map_err(|e| (-32004, e))
        }
        "session/events" => {
            let sid = params["session_id"].as_str().unwrap_or("");
            let limit = params["limit"].as_i64().unwrap_or(500);
            wb.events(sid, limit)
                .map(|v| serde_json::to_value(v).unwrap())
                .map_err(|e| (-32004, e))
        }
        "session/audit" => {
            let sid = params["session_id"].as_str().unwrap_or("");
            let limit = params["limit"].as_i64().unwrap_or(500);
            wb.audit(sid, limit)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
                .map_err(|e| (-32004, e))
        }
        "approval/list" => match wb.pending_approvals() {
            Ok(rows) => Ok(json!({"items": rows.iter().map(approval_json).collect::<Vec<_>>()})),
            Err(e) => Err((-32004, e)),
        },
        "approval/decide" => {
            let decision = ApprovalDecisionRequest {
                code: params["code"].as_str().unwrap_or("").to_owned(),
                approved: params["approved"].as_bool().unwrap_or(false),
                actor: params["actor"].as_str().unwrap_or("ide").to_owned(),
                reason: params["reason"].as_str().map(str::to_owned),
            };
            wb.decide_approval(&decision).map_err(|e| (-32004, e))
        }
        "doctor" => Ok(wb.doctor()),
        "shutdown" => Ok(json!({"shutdown": true})),
        other => Err((-32601, format!("method not found: {other}"))),
    };

    Some(match result {
        Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
        Err((code, message)) => json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": code, "message": message}
        }),
    })
}

/// 增量轮询只追加审计并上行 `notifications/ide_event`，直到会话进入终态。
fn spawn_event_relay(
    wb: Arc<Workbench>,
    tx: std::sync::mpsc::Sender<String>,
    session_id: String,
) {
    let _ = thread::Builder::new()
        .name("nexus-ide-events".into())
        .spawn(move || {
            let mut cursor: Option<i64> = None;
            let deadline = Instant::now() + Duration::from_secs(3600);
            while Instant::now() < deadline {
                let entries = match wb.audit(&session_id, 500) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let after = cursor;
                for e in entries
                    .into_iter()
                    .filter(|e| after.is_none_or(|c| e.seq > c))
                {
                    cursor = Some(e.seq);
                    if e.kind == "loop_event" {
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "method": EVENT_NOTICE,
                            "params": {"session_id": session_id, "seq": e.seq, "event": e.payload}
                        });
                        if tx.send(frame.to_string()).is_err() {
                            return;
                        }
                    }
                }
                if wb
                    .get(&session_id)
                    .ok()
                    .is_some_and(|row| row.status != "running")
                {
                    // 终态后再拉一轮，确保 loop_end 已上行。
                    let tail = wb.audit(&session_id, 500).unwrap_or_default();
                    for e in tail
                        .into_iter()
                        .filter(|e| cursor.is_none_or(|c| e.seq > c) && e.kind == "loop_event")
                    {
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "method": EVENT_NOTICE,
                            "params": {"session_id": session_id, "seq": e.seq, "event": e.payload}
                        });
                        if tx.send(frame.to_string()).is_err() {
                            return;
                        }
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(120));
            }
        });
}
