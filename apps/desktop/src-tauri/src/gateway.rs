//! 环回 HTTP 网关（T8-D）：控制台前端的唯一入口。
//!
//! 只绑 `127.0.0.1` + 启动时生成 token；手写 HTTP/1.1（不引入 web 框架，
//! 与全仓库零 web 依赖的现状一致）。路由：
//!
//! - `POST /rpc`    JSON-RPC 请求透传到内核 stdio 会话（响应帧原样回传）
//! - `GET  /state`  快照：内核存活状态 + drain 未消费通知（审批请求等）
//! - `GET  /healthz` 存活探针（免 token）
//!
//! 安全：Bearer token 校验 + CORS 白名单（Tauri 自定义协议来源与 dev 端口）
//! + 仅接受环回对端。响应一律 `Connection: close`（无 keep-alive，简化实现）。

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::kernel::KernelSession;

/// 请求体上限（任务卡 JSON 远小于此；防恶意/异常大请求）。
const MAX_BODY: usize = 1024 * 1024;
/// 请求头上限。
const MAX_HEADERS: usize = 64 * 1024;
/// CORS 白名单：Tauri 各平台自定义协议来源 + dev 模式 Vite 端口。
const CORS_ALLOWED: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:1420",
    "http://127.0.0.1:1420",
];

/// 网关启动配置。
pub struct GatewayConfig {
    /// 绑定端口；`0` = 随机。
    pub port: u16,
    /// Bearer token；空串 = 启动时随机生成。
    pub token: String,
    /// `POST /rpc` 等待内核应答的上限（`task_run` 可能长耗时）。
    pub rpc_timeout: Duration,
}

impl GatewayConfig {
    /// 构建期策略：`NEXUS_GATEWAY_PORT` 覆盖 > dev 固定端口（Vite 代理回退）
    /// > release 随机端口。token 由 [`Gateway::start`] 生成。
    pub fn for_build() -> Self {
        let port = std::env::var("NEXUS_GATEWAY_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(if cfg!(debug_assertions) { 17624 } else { 0 });
        Self {
            port,
            token: String::new(),
            rpc_timeout: Duration::from_secs(120),
        }
    }
}

/// 已启动的环回网关。
pub struct Gateway {
    addr: SocketAddr,
    token: String,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Gateway {
    /// 绑定监听并启动 accept 循环（每连接一线程）。
    pub fn start(
        session: Arc<KernelSession>,
        mut config: GatewayConfig,
    ) -> Result<Gateway, String> {
        if config.token.is_empty() {
            config.token = generate_token();
        }
        let listener = match TcpListener::bind(("127.0.0.1", config.port)) {
            Ok(listener) => listener,
            Err(first) => {
                // 首选端口被占（如第二个 dev 实例）：回退随机端口。
                if config.port != 0 {
                    TcpListener::bind(("127.0.0.1", 0))
                        .map_err(|e| format!("bind loopback gateway: {e} ({first})"))?
                } else {
                    return Err(format!("bind loopback gateway: {first}"));
                }
            }
        };
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set listener nonblocking: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("listener local_addr: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let stop = Arc::clone(&stop);
            let token = config.token.clone();
            std::thread::spawn(move || {
                accept_loop(listener, session, stop, token, config.rpc_timeout);
            })
        };
        Ok(Gateway {
            addr,
            token: config.token,
            stop,
            accept: Some(accept),
        })
    }

    /// 监听地址（测试与未来多窗口/多实例场景使用）。
    #[allow(dead_code)]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// 停止 accept 循环（非阻塞轮询 ≤20ms 内退出）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    session: Arc<KernelSession>,
    stop: Arc<AtomicBool>,
    token: String,
    rpc_timeout: Duration,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                // 纵深防御：监听已绑环回，仍拒绝非环回对端。
                if !peer.ip().is_loopback() {
                    drop(stream);
                    continue;
                }
                let session = Arc::clone(&session);
                let token = token.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    handle_connection(stream, &session, &token, rpc_timeout);
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
}

/// 解析后的 HTTP 请求（只取路由所需字段）。
struct ParsedRequest {
    method: String,
    path: String,
    origin: Option<String>,
    authorization: Option<String>,
    body: Vec<u8>,
}

fn handle_connection(
    mut stream: TcpStream,
    session: &KernelSession,
    token: &str,
    rpc_timeout: Duration,
) {
    let req = match read_request(&mut stream) {
        Ok(req) => req,
        Err((status, reason)) => {
            write_response(&mut stream, status, reason, &None, None);
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    };
    let origin = req.origin.clone();
    // CORS 预检：浏览器预检不带 Authorization，先行应答。
    if req.method == "OPTIONS" {
        write_response(&mut stream, 204, "No Content", &origin, None);
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    let outcome = match req.path.as_str() {
        "/healthz" => Ok(json!({ "ok": true, "kernel_alive": !session.is_dead() })),
        "/state" | "/rpc" => {
            let expected = format!("Bearer {token}");
            if req.authorization.as_deref() != Some(expected.as_str()) {
                Err((401, "Unauthorized"))
            } else if req.path == "/state" {
                Ok(state_snapshot(session))
            } else {
                Ok(rpc_dispatch(session, &req.body, rpc_timeout))
            }
        }
        _ => Err((404, "Not Found")),
    };
    match outcome {
        Ok(payload) => write_response(&mut stream, 200, "OK", &origin, Some(&payload)),
        Err((status, reason)) => write_response(&mut stream, status, reason, &origin, None),
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn state_snapshot(session: &KernelSession) -> Value {
    json!({
        "ok": true,
        "kernel": { "alive": !session.is_dead() },
        "notifications": session.drain_notifications(),
    })
}

/// `POST /rpc`：解析 JSON-RPC 请求 → 透传内核 → 原样回传响应帧。
/// 网关级失败（坏 JSON / 缺 method / 内核死 / 超时）也包成 JSON-RPC error 帧。
fn rpc_dispatch(session: &KernelSession, body: &[u8], rpc_timeout: Duration) -> Value {
    let msg: Value = match serde_json::from_slice(body) {
        Ok(msg) => msg,
        Err(e) => return error_frame(Value::Null, -32700, &format!("parse error: {e}")),
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return error_frame(
            msg.get("id").cloned().unwrap_or(Value::Null),
            -32600,
            "invalid request: missing method",
        );
    };
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    // 内核把无 id 消息当通知（不应答）：网关补 id 确保有来有回。
    let id = msg
        .get("id")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!(0));
    match session.call_with_timeout(method, params, rpc_timeout) {
        Ok(mut frame) => {
            // JSON-RPC 2.0：响应 id 必须与请求 id 一致。内核响应带的是
            // 会话内部序号（不对外暴露），网关以请求 id 覆写后再回传。
            frame["id"] = id;
            frame
        }
        Err(e) => error_frame(id, -32000, &format!("kernel unavailable: {e}")),
    }
}

fn error_frame(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

fn read_request(stream: &mut TcpStream) -> Result<ParsedRequest, (u16, &'static str)> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos + 4;
        }
        if buf.len() > MAX_HEADERS {
            return Err((431, "Request Header Fields Too Large"));
        }
        let n = stream.read(&mut tmp).map_err(|_| (400, "Bad Request"))?;
        if n == 0 {
            return Err((400, "Bad Request"));
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    let mut origin = None;
    let mut authorization = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.parse().unwrap_or(0),
            "origin" => origin = Some(value.to_string()),
            "authorization" => authorization = Some(value.to_string()),
            _ => {}
        }
    }
    if content_length > MAX_BODY {
        return Err((413, "Payload Too Large"));
    }

    // 请求体（头块后可能已带部分字节）。
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).map_err(|_| (400, "Bad Request"))?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Ok(ParsedRequest {
        method,
        path,
        origin,
        authorization,
        body,
    })
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn cors_allowed(origin: Option<&str>) -> Option<String> {
    let origin = origin?;
    CORS_ALLOWED.contains(&origin).then(|| origin.to_string())
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    origin: &Option<String>,
    body: Option<&Value>,
) {
    let payload = body
        .map(|v| serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec()))
        .unwrap_or_default();
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(origin) = cors_allowed(origin.as_deref()) {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"
        ));
        if status == 204 {
            head.push_str("Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n");
            head.push_str("Access-Control-Allow-Headers: Authorization, Content-Type\r\n");
            head.push_str("Access-Control-Max-Age: 600\r\n");
        }
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}

/// 环回场景 token：进程内随机哈希种子（SipHash key 每进程随机）+ 时间 + pid + 栈地址。
/// 非密码学强度，但配合「仅环回 + Origin 白名单」足以防本机其他进程冒用。
fn generate_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let seed = RandomState::new();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let stack_probe = 0u64;
    let mut h1 = seed.build_hasher();
    h1.write_usize(std::process::id() as usize);
    h1.write_u64(nanos);
    h1.write_usize(&stack_probe as *const u64 as usize);
    let mut h2 = seed.build_hasher();
    h2.write_u64(nanos ^ 0x9e37_79b9_7f4a_7c15);
    h2.write_usize((std::process::id() as usize) ^ 0xff51_afd7_ed55_8ccd);
    h2.write_u64(nanos.rotate_left(17));
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpStream;

    const TOKEN: &str = "test-token-0123456789abcdef";

    /// 测试台：假内核（回显 method）+ 已启动网关。
    struct Harness {
        gateway: Gateway,
        /// 保活：会话句柄必须存活到测试结束（drop 会断管道）。
        #[allow(dead_code)]
        session: Arc<KernelSession>,
        addr: SocketAddr,
    }

    impl Harness {
        fn new() -> Harness {
            Self::with_config(GatewayConfig {
                port: 0,
                token: TOKEN.to_string(),
                rpc_timeout: Duration::from_secs(5),
            })
        }

        fn with_config(config: GatewayConfig) -> Harness {
            // 环回 TCP 连接模拟内核 stdin/stdout（同一连接全双工两半）。
            // 测试侧先 connect 再 accept（否则 accept 无人连接时永久阻塞）。
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let client = TcpStream::connect(addr).expect("connect");
            let (server, _) = listener.accept().expect("accept");
            let session = KernelSession::from_io(
                Box::new(server.try_clone().expect("clone")),
                Box::new(server.try_clone().expect("clone")),
                None,
            );
            // 假内核：启动即推送一条审批通知（验证 /state drain），
            // 随后回显每个请求的 method/params，`shutdown` 照常应答。
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(client.try_clone().expect("clone"));
                let mut writer = client;
                let notice = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/approval_request",
                    "params": { "code": "APR-TEST", "kind": "tool", "risk": "high" }
                });
                let _ = writeln!(writer, "{notice}");
                let _ = writer.flush();
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                                continue;
                            };
                            let frame = json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": { "echo": req["method"], "params": req["params"] }
                            });
                            if writeln!(writer, "{frame}").is_err() || writer.flush().is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let gateway = Gateway::start(Arc::clone(&session), config).expect("gateway start");
            Harness {
                addr: gateway.addr(),
                session,
                gateway,
            }
        }

        fn stop(mut self) {
            self.gateway.stop();
        }
    }

    /// 手写 HTTP/1.1 客户端：返回 (status, 响应头文本, 响应体)。
    fn http(
        addr: SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        origin: Option<&str>,
        body: &[u8],
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).expect("connect");
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(token) = token {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(origin) = origin {
            req.push_str(&format!("Origin: {origin}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        stream.write_all(req.as_bytes()).expect("write request");
        stream.write_all(body).expect("write body");
        stream.flush().expect("flush");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).expect("read response");
        let text = String::from_utf8_lossy(&resp).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .expect("status line");
        (status, head.to_string(), body.to_string())
    }

    fn rpc_body(method: &str, params: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 7, "method": method, "params": params
        }))
        .unwrap()
    }

    #[test]
    fn rpc_passthrough_with_valid_token() {
        let h = Harness::new();
        let (status, _head, body) = http(
            h.addr,
            "POST",
            "/rpc",
            Some(TOKEN),
            None,
            &rpc_body("tools/list", json!({})),
        );
        assert_eq!(status, 200);
        let frame: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(frame["id"], 7);
        assert_eq!(frame["result"]["echo"], "tools/list");
        h.stop();
    }

    #[test]
    fn rpc_requires_token() {
        let h = Harness::new();
        let body = rpc_body("tools/list", json!({}));
        let (no_token, _, _) = http(h.addr, "POST", "/rpc", None, None, &body);
        let (bad_token, _, _) = http(h.addr, "POST", "/rpc", Some("wrong"), None, &body);
        assert_eq!(no_token, 401);
        assert_eq!(bad_token, 401);
        h.stop();
    }

    #[test]
    fn unknown_path_is_404() {
        let h = Harness::new();
        let (status, _, _) = http(h.addr, "GET", "/nope", Some(TOKEN), None, b"");
        assert_eq!(status, 404);
        h.stop();
    }

    #[test]
    fn healthz_needs_no_token() {
        let h = Harness::new();
        let (status, _, body) = http(h.addr, "GET", "/healthz", None, None, b"");
        assert_eq!(status, 200);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["kernel_alive"], true);
        h.stop();
    }

    #[test]
    fn state_snapshot_drains_notifications() {
        let h = Harness::new();
        // 假内核启动即推送一条审批通知；轮询 /state 直至取到，
        // 再查一次应为空（drain 语义：UI 轮询即增量推送）。
        let mut seen = None;
        for _ in 0..100 {
            let (status, _, body) = http(h.addr, "GET", "/state", Some(TOKEN), None, b"");
            assert_eq!(status, 200);
            let value: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(value["ok"], true);
            assert_eq!(value["kernel"]["alive"], true);
            let notices = value["notifications"].as_array().unwrap().len();
            if notices > 0 {
                seen = Some(value);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let value = seen.expect("notification should arrive via /state");
        assert_eq!(
            value["notifications"][0]["method"],
            "notifications/approval_request"
        );
        assert_eq!(value["notifications"][0]["params"]["code"], "APR-TEST");
        let (_, _, body) = http(h.addr, "GET", "/state", Some(TOKEN), None, b"");
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["notifications"], json!([]));
        h.stop();
    }

    #[test]
    fn malformed_rpc_json_yields_parse_error_frame() {
        let h = Harness::new();
        let (status, _, body) = http(h.addr, "POST", "/rpc", Some(TOKEN), None, b"{not json");
        assert_eq!(status, 200);
        let frame: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(frame["error"]["code"], -32700);
        h.stop();
    }

    #[test]
    fn rpc_missing_method_yields_invalid_request_frame() {
        let h = Harness::new();
        let body = serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": 1 })).unwrap();
        let (status, _, body) = http(h.addr, "POST", "/rpc", Some(TOKEN), None, &body);
        assert_eq!(status, 200);
        let frame: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(frame["error"]["code"], -32600);
        h.stop();
    }

    #[test]
    fn cors_preflight_allows_tauri_origin() {
        let h = Harness::new();
        let (status, head, _) = http(
            h.addr,
            "OPTIONS",
            "/rpc",
            None,
            Some("http://tauri.localhost"),
            b"",
        );
        assert_eq!(status, 204);
        assert!(head.contains("Access-Control-Allow-Origin: http://tauri.localhost"));
        assert!(head.contains("Access-Control-Allow-Methods: GET, POST, OPTIONS"));
        assert!(head.contains("Access-Control-Allow-Headers: Authorization, Content-Type"));
        h.stop();
    }

    #[test]
    fn cors_disallows_foreign_origin() {
        let h = Harness::new();
        let (status, head, _) = http(
            h.addr,
            "OPTIONS",
            "/rpc",
            None,
            Some("http://evil.example"),
            b"",
        );
        assert_eq!(status, 204);
        assert!(!head.contains("Access-Control-Allow-Origin"));
        h.stop();
    }

    #[test]
    fn generated_token_is_32_hex() {
        let token = generate_token();
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(token, generate_token());
    }
}
