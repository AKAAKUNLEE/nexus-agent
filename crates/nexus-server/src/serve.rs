//! 本地 Web / 云端服务壳（M2）：`nexus-server --serve` / `--cloud`，与桌面/CLI/MCP 共用同一 Engine。
//!
//! std::net 手写 HTTP/1.1（零新依赖），提供：
//! - 任务/审批/账本/用量/TASK-BUNDLE REST 端点（/api/*）
//! - `GET /api/events/{code}`：EVENT/v1 SSE 事件流（轮询审计增量，推送 `data:` 帧）
//! - `--web-dir` 静态托管 `apps/web/dist` SPA（含路径回退到 index.html）
//!
//! 安全：默认绑 127.0.0.1；非环回绑定（局域网/云端）强制 Bearer token，
//! 未显式指定时自动生成并输出到 stderr；`/healthz` 免鉴权。
//! 审批走 ChannelGate（待决落库 + 审计），UI 经 `/api/approvals/*` 答复。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nexus_protocol::{Event, PROTOCOL_VERSION, TaskBundle, TaskCard, bundle_fingerprint, validate};
use nexus_runtime::{ApprovalDecision, ApprovalDecisionSink, Runtime};
use nexus_store::Store;
use serde_json::{Value, json};

use crate::cli::status_json;
use crate::engine::{EngineOptions, open_with_channel_gate};
use crate::mcp::{audit_json, subtask_json, usage_summary_json};

#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub web_dir: Option<PathBuf>,
    pub engine: EngineOptions,
    pub service: &'static str,
}

struct Server {
    store: Arc<Store>,
    runtime: Arc<Runtime>,
    decision_sink: ApprovalDecisionSink,
    token: Option<String>,
    web_dir: Option<PathBuf>,
    service: &'static str,
    stop: Arc<AtomicBool>,
}

/// 已启动的服务句柄（供集成测试精确停止，无需杀进程）。
pub struct RunningServer {
    pub port: u16,
    pub token: Option<String>,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl RunningServer {
    pub fn shutdown(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.handle.join();
    }

    pub fn wait(self) {
        let _ = self.handle.join();
    }
}

/// 启动 HTTP 服务并阻塞直到进程退出。返回实际监听端口（port=0 时由系统分配）。
pub fn serve(options: ServeOptions) -> Result<u16, String> {
    let running = spawn(options)?;
    let port = running.port;
    running.wait();
    Ok(port)
}

/// 非阻塞启动，返回实际监听端口与关停句柄。
pub fn spawn(options: ServeOptions) -> Result<RunningServer, String> {
    let host: IpAddr = options
        .host
        .parse()
        .map_err(|e| format!("invalid --host {}: {e}", options.host))?;
    let loopback = host.is_loopback();
    let token = if !loopback {
        Some(options.token.clone().unwrap_or_else(random_token))
    } else {
        options.token.clone()
    };
    if !loopback && options.token.is_none() {
        eprintln!("[{}] LAN binding requires bearer token (auto-generated)", options.service);
    }

    let mut engine = open_with_channel_gate(&options.engine).map_err(|e| e.to_string())?;
    let responder = engine
        .take_responder()
        .ok_or("channel gate responder unavailable")?;
    let decision_sink = responder.decision_sink();
    // 上行审批通知中继：待决审批已由 ChannelGate 落库，控制台经 /api/approvals/pending 拉取。
    std::thread::spawn(move || {
        while responder.recv_request().is_some() {}
    });
    let recovered = engine.recover_pending_approvals();
    if recovered > 0 {
        eprintln!("recovered {recovered} stale approval(s): denied fail-safe");
    }
    // 拆出 Send+Sync 组件供 HTTP 工作线程共享（Engine 整体含 mpsc::Receiver 非 Sync）。
    let store = Arc::clone(engine.store());
    let runtime = Arc::clone(engine.runtime());
    drop(engine);

    let listener = TcpListener::bind((host, options.port))
        .map_err(|e| format!("bind {}:{} failed: {e}", options.host, options.port))?;
    listener.set_nonblocking(true).map_err(|e| format!("nonblocking: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("local addr: {e}"))?
        .port();
    if let Some(tok) = &token {
        eprintln!("[{}] listening on http://{}:{}/ token={tok}", options.service, host, port);
    } else {
        eprintln!("[{}] listening on http://{}:{}/", options.service, host, port);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let server = Arc::new(Server {
        store,
        runtime,
        decision_sink,
        token: token.clone(),
        web_dir: options.web_dir,
        service: options.service,
        stop: Arc::clone(&stop),
    });
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let srv = Arc::clone(&server);
                    std::thread::spawn(move || {
                        let _ = srv.handle(stream);
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => eprintln!("accept failed: {err}"),
            }
        }
    });
    Ok(RunningServer {
        port,
        token,
        stop,
        handle,
    })
}

/// `--serve` / `--cloud` 入口参数解析与阻塞运行；返回进程退出码。
///
/// 用法：
///   nexus-server serve [--host 127.0.0.1] [--port 17625] [--token T]
///                     [--web-dir DIR] [--db PATH] [--config PATH] [--workspace DIR]
///   nexus-server cloud [--host 0.0.0.0] [--port 17626] ...（非环回强制 Bearer token）
pub fn dispatch(args: &[String], service: &'static str) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage(service);
        return 0;
    }
    let is_cloud = service == "cloud";
    let mut host = if is_cloud { "0.0.0.0" } else { "127.0.0.1" }.to_owned();
    let mut port: u16 = if is_cloud { 17626 } else { 17625 };
    let mut token = None;
    let mut web_dir = None;
    let mut engine = EngineOptions::portable_defaults();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let Some(key) = arg.strip_prefix("--") else {
            eprintln!("unexpected argument: {arg}");
            usage(service);
            return 2;
        };
        let Some(value) = args.get(index + 1) else {
            eprintln!("--{key} requires a value");
            usage(service);
            return 2;
        };
        match key {
            "host" => host = value.clone(),
            "port" => match value.parse::<u16>() {
                Ok(p) => port = p,
                Err(_) => {
                    eprintln!("invalid --port {value}");
                    return 2;
                }
            },
            "token" => token = Some(value.clone()),
            "web-dir" => web_dir = Some(PathBuf::from(value)),
            "db" => engine.db_path = PathBuf::from(value),
            "config" => engine.config_path = Some(PathBuf::from(value)),
            "workspace" => engine.workspace_root = PathBuf::from(value),
            _ => {
                eprintln!("unknown option --{key}");
                usage(service);
                return 2;
            }
        }
        index += 2;
    }
    match serve(ServeOptions {
        host,
        port,
        token,
        web_dir,
        engine,
        service,
    }) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("[{service}] serve failed: {e}");
            2
        }
    }
}

fn usage(service: &str) {
    eprintln!(
        "usage: nexus-server {service} [--host HOST] [--port PORT] [--token TOKEN]\n  \
         [--web-dir DIR] [--db PATH] [--config PATH] [--workspace DIR]"
    );
}

fn random_token() -> String {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    format!("{:016x}{:016x}", seed, pid.wrapping_mul(0x9e3779b97f4a7c15))
}

// ---------------------------------------------------------------------------
// HTTP/1.1 解析与响应
// ---------------------------------------------------------------------------

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
    fn query(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let (path, query) = split_target(&target);
    let mut headers = HashMap::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if len > (4 << 20) {
        return None;
    }
    let mut body = vec![0u8; len];
    if !body.is_empty() {
        reader.read_exact(&mut body).ok()?;
    }
    Some(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let Some((path, qs)) = target.split_once('?') else {
        return (target.to_owned(), HashMap::new());
    };
    let mut query = HashMap::new();
    for pair in qs.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            query.insert(k.to_owned(), percent_decode(v));
        }
    }
    (path.to_owned(), query)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "Unknown",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Authorization,Content-Type\r\nAccess-Control-Allow-Methods: GET,POST,OPTIONS\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_json(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(stream, status, "application/json; charset=utf-8", &body)
}

fn json_error(stream: &mut TcpStream, status: u16, msg: &str) -> std::io::Result<()> {
    write_json(stream, status, &json!({"ok": false, "error": msg}))
}

fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

impl Server {
    fn authorized(&self, req: &Request) -> bool {
        let Some(expected) = &self.token else {
            return true;
        };
        req.header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            == Some(expected.as_str())
    }

    fn handle(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let Some(req) = read_request(&mut stream) else {
            return Ok(());
        };
        if req.method == "OPTIONS" {
            return write_response(&mut stream, 204, "text/plain", &[]);
        }
        if req.path == "/healthz" {
            return write_json(
                &mut stream,
                200,
                &json!({"ok": true, "kernel_alive": true, "service": self.service}),
            );
        }
        if !self.authorized(&req) {
            return json_error(&mut stream, 401, "missing or invalid bearer token");
        }
        if req.path.starts_with("/api/") {
            return self.handle_api(&mut stream, &req);
        }
        self.handle_static(&mut stream, &req)
    }

    fn handle_static(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        if req.method != "GET" {
            return json_error(stream, 405, "method not allowed");
        }
        let Some(root) = &self.web_dir else {
            return json_error(stream, 404, "web assets not configured (--web-dir)");
        };
        let rel = req.path.trim_start_matches('/');
        let candidate = if rel.is_empty() {
            root.join("index.html")
        } else {
            root.join(rel)
        };
        // 防路径穿越：仅允许读 web_dir 内的常规文件
        let Ok(canonical_root) = std::fs::canonicalize(root) else {
            return json_error(stream, 404, "web dir not found");
        };
        let path = if candidate.is_file()
            && let Ok(c) = std::fs::canonicalize(&candidate)
            && c.starts_with(&canonical_root)
        {
            c
        } else {
            // SPA 路由回退
            canonical_root.join("index.html")
        };
        match std::fs::read(&path) {
            Ok(bytes) => write_response(stream, 200, mime_for(&path), &bytes),
            Err(_) => json_error(stream, 404, "index.html not found"),
        }
    }

    fn handle_api(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        let path = req.path.as_str();
        let store = self.store.as_ref();
        match (req.method.as_str(), path) {
            ("GET", "/api/tasks") => match store.list_tasks(None) {
                Ok(tasks) => write_json(
                    stream,
                    200,
                    &json!({"tasks": tasks.iter().map(|t| json!({
                        "code": t.code, "goal": t.goal, "status": t.status, "created_ms": t.created_ms
                    })).collect::<Vec<_>>()}),
                ),
                Err(e) => json_error(stream, 500, &e.to_string()),
            },
            ("POST", "/api/tasks") => self.submit_task(stream, req),
            ("GET", "/api/usage") => match usage_summary_json(store, req.query("code")) {
                Ok(value) => write_json(stream, 200, &value),
                Err(e) => json_error(stream, 500, &e),
            },
            ("GET", "/api/approvals/pending") => match store.list_pending_approvals() {
                Ok(rows) => write_json(
                    stream,
                    200,
                    &json!({"approvals": rows.iter().map(|r| json!({
                        "code": r.code, "kind": r.kind, "task_code": r.task_code,
                        "subtask_id": r.subtask_id, "risk": r.risk, "tool": r.tool,
                        "detail": r.detail,
                    })).collect::<Vec<_>>()}),
                ),
                Err(e) => json_error(stream, 500, &e.to_string()),
            },
            ("POST", "/api/approvals/respond") => self.respond_approval(stream, req),
            ("GET", "/api/bundles") => {
                let Some(code) = req.query("code") else {
                    return json_error(stream, 400, "missing code");
                };
                match store.export_bundle(code) {
                    Ok(bundle) => {
                        write_json(stream, 200, &serde_json::to_value(bundle).unwrap_or_default())
                    }
                    Err(e) => json_error(stream, 404, &e.to_string()),
                }
            }
            ("POST", "/api/bundles") => self.import_bundle(stream, req),
            ("GET", path) if path.starts_with("/api/events/") => {
                let code = path.trim_start_matches("/api/events/");
                let after = req.query("after_seq").and_then(|v| v.parse().ok()).unwrap_or(0);
                self.stream_events(stream, code, after)
            }
            ("GET", path) if path.starts_with("/api/tasks/") => {
                let code = path.trim_start_matches("/api/tasks/");
                match status_json(store, code) {
                    Ok(value) => write_json(stream, 200, &value),
                    Err(e) => json_error(stream, 404, &e),
                }
            }
            ("GET", path) if path.starts_with("/api/audit/") => {
                let code = path.trim_start_matches("/api/audit/");
                let limit = req
                    .query("limit")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(200)
                    .clamp(1, 1000);
                let after = req.query("after_seq").and_then(|v| v.parse().ok());
                match store.query_audit_since(Some(code), req.query("kind"), after, limit) {
                    Ok(entries) => write_json(
                        stream,
                        200,
                        &json!({"code": code, "count": entries.len(),
                            "entries": entries.iter().map(audit_json).collect::<Vec<_>>()}),
                    ),
                    Err(e) => json_error(stream, 500, &e.to_string()),
                }
            }
            ("GET", path) if path.starts_with("/api/subtasks/") => {
                let code = path.trim_start_matches("/api/subtasks/");
                match store.list_subtasks(code) {
                    Ok(rows) => write_json(
                        stream,
                        200,
                        &json!({"code": code, "subtasks": rows.iter().map(subtask_json).collect::<Vec<_>>()}),
                    ),
                    Err(e) => json_error(stream, 500, &e.to_string()),
                }
            }
            _ => json_error(stream, 404, "unknown endpoint"),
        }
    }

    fn submit_task(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        let card: TaskCard = match serde_json::from_slice(&req.body) {
            Ok(card) => card,
            Err(e) => return json_error(stream, 400, &format!("invalid card json: {e}")),
        };
        if let Err(e) = validate(&card) {
            return json_error(stream, 400, &format!("invalid card: {e}"));
        }
        let code = card.code.clone();
        let log_code = code.clone();
        let runtime = Arc::clone(&self.runtime);
        let service = self.service;
        std::thread::spawn(move || {
            if let Err(e) = runtime.run(&card) {
                eprintln!("[{service}] task {log_code} run failed: {e}");
            }
        });
        write_json(stream, 202, &json!({"ok": true, "code": code, "status": "accepted"}))
    }

    fn respond_approval(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(code) = body.get("code").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing code");
        };
        let approved = body.get("approved").and_then(Value::as_bool).unwrap_or(false);
        let reason = body.get("reason").and_then(Value::as_str).unwrap_or("");
        let decision = if approved {
            ApprovalDecision::approved("web")
        } else {
            ApprovalDecision::rejected("web", reason)
        };
        if self.decision_sink.respond(code, decision) {
            write_json(stream, 200, &json!({"ok": true, "code": code, "approved": approved}))
        } else {
            json_error(stream, 404, "approval not found or already decided")
        }
    }

    fn import_bundle(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        let bundle: TaskBundle = match serde_json::from_slice(&req.body) {
            Ok(b) => b,
            Err(e) => return json_error(stream, 400, &format!("invalid bundle json: {e}")),
        };
        match self.store.import_bundle(&bundle) {
            Ok(()) => write_json(
                stream,
                200,
                &json!({"ok": true, "task_code": bundle.task.code, "fingerprint": bundle_fingerprint(&bundle)}),
            ),
            Err(e) => json_error(stream, 400, &e.to_string()),
        }
    }

    /// SSE 事件流：把 `audit_log` 增量包装为 EVENT/v1 帧推送。客户端断开即退出。
    fn stream_events(&self, stream: &mut TcpStream, code: &str, mut after: i64) -> std::io::Result<()> {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        )?;
        stream.flush()?;
        let store = self.store.as_ref();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let entries = store
                .query_audit_since(Some(code), None, Some(after), 200)
                .unwrap_or_default();
            for entry in &entries {
                let event = Event {
                    protocol_version: PROTOCOL_VERSION.into(),
                    seq: entry.seq as u64,
                    ts_ms: entry.ts_ms,
                    task_code: entry.task_code.clone().unwrap_or_default(),
                    subtask_id: entry.subtask_id.clone(),
                    kind: entry.kind.clone(),
                    payload: entry.payload.clone(),
                };
                let data = serde_json::to_string(&event).unwrap_or_default();
                stream.write_all(format!("id: {}\nevent: event\ndata: {data}\n\n", entry.seq).as_bytes())?;
                after = entry.seq;
            }
            stream.flush()?;
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}
