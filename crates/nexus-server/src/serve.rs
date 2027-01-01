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

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexus_protocol::{
    ApprovalPolicy, Constraints, Event, PROTOCOL_VERSION, Privacy, TaskBundle, TaskCard,
    bundle_fingerprint, validate,
};
use nexus_runtime::{AdaptiveOptions, ApprovalDecision, ApprovalDecisionSink, Runtime};
use nexus_store::{
    AgentMemoryInput, AlertDeliveryStats, AlertRuleInput, AlertSilenceInput, AuthPrincipal, DAY_MS,
    DEFAULT_MAX_DELIVERY_ATTEMPTS, EVENT_ACTIVATED, EVENT_CANCELED, EVENT_PAST_DUE,
    EVENT_PLAN_CHANGED, EVENT_RENEWED, EVENT_TRIAL_STARTED, ROLE_MEMBER, ROLE_OWNER, Store,
    SUB_ACTIVE, SUB_CANCELED, SUB_PAST_DUE, SUB_TRIAL, Subscription, default_price_micros,
    utc_day_month, valid_alert_metric, valid_status,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::alerts::{AlertSample, alert_payload, post_payload, post_test_webhook, post_webhook, valid_webhook_url};

use crate::cli::status_json;
use crate::engine::{EngineOptions, open_with_channel_gate};
use crate::mcp::{audit_json, subtask_json, usage_summary_json, usage_summary_json_for_tenant};

/// 订阅到期结算的请求节流间隔（毫秒）。
const SETTLE_INTERVAL_MS: i64 = 60_000;
/// 单租户默认每分钟请求上限（令牌桶；0 表示不限流）。
const DEFAULT_RATE_LIMIT_PER_MIN: i64 = 600;
/// 新签发令牌默认有效期天数（0 表示永不过期）。
const DEFAULT_TOKEN_TTL_DAYS: i64 = 90;
/// 最近请求环形缓冲容量。
const MAX_RECENT_REQUESTS: usize = 500;
/// 告警评估的请求节流间隔（毫秒）。
const ALERT_INTERVAL_MS: i64 = 60_000;
/// 失败 Webhook 投递重试的请求节流间隔（毫秒）。
const DELIVERY_RETRY_INTERVAL_MS: i64 = 30_000;
/// 投递重试指数退避基数（毫秒）。
const DELIVERY_BACKOFF_BASE_MS: i64 = 30_000;

/// 每连接线程的请求上下文，供 `X-Request-Id` 响应头、审计关联与请求诊断共用。
#[derive(Debug, Default, Clone)]
struct RequestCtx {
    id: String,
    status: u16,
    tenant: String,
    username: String,
    limited: bool,
}

thread_local! {
    static REQUEST_CTX: std::cell::RefCell<RequestCtx> = std::cell::RefCell::new(RequestCtx::default());
}

fn with_request_ctx<T>(f: impl FnOnce(&mut RequestCtx) -> T) -> T {
    REQUEST_CTX.with(|c| f(&mut c.borrow_mut()))
}

#[derive(Debug, Clone, Serialize)]
struct RequestRecord {
    request_id: String,
    ts_ms: i64,
    method: String,
    path: String,
    status: u16,
    duration_ms: i64,
    tenant_id: String,
    username: String,
    limited: bool,
}

#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub web_dir: Option<PathBuf>,
    pub engine: EngineOptions,
    pub service: &'static str,
    /// 开启 M3-A 用户级令牌鉴权与多租户隔离（默认关闭，兼容单令牌 beta）。
    pub multi_tenant: bool,
    /// 单租户每分钟请求上限（0 表示不限流）。
    pub rate_limit_per_min: i64,
    /// 新签发令牌有效期天数（0 表示永不过期）。
    pub token_ttl_days: i64,
    /// 全局告警 Webhook（http://...，空表示不投递；规则可单独覆盖）。
    pub alert_webhook: String,
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    last_ms: i64,
}

struct Server {
    store: Arc<Store>,
    runtime: Arc<Runtime>,
    decision_sink: ApprovalDecisionSink,
    token: Option<String>,
    web_dir: Option<PathBuf>,
    service: &'static str,
    multi_tenant: bool,
    rate_limit_per_min: i64,
    token_ttl_days: i64,
    started_ms: i64,
    last_settle_ms: Arc<AtomicI64>,
    settled_total: AtomicI64,
    buckets: Mutex<HashMap<String, TokenBucket>>,
    requests_total: AtomicI64,
    requests_limited: AtomicI64,
    request_seq: AtomicU64,
    status_counts: Mutex<BTreeMap<String, u64>>,
    recent_requests: Mutex<VecDeque<RequestRecord>>,
    alert_webhook: String,
    last_alert_ms: AtomicI64,
    last_delivery_ms: AtomicI64,
    stop: Arc<AtomicBool>,
}

/// 已启动的服务句柄（供集成测试精确停止，无需杀进程）。
pub struct RunningServer {
    pub port: u16,
    pub token: Option<String>,
    store: Arc<Store>,
    last_settle_ms: Arc<AtomicI64>,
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

    /// 测试辅助：让下一次请求立即触发订阅到期结算，无需等待节流窗口。
    pub fn force_settle_on_next_request(&self) {
        self.last_settle_ms.store(0, Ordering::Relaxed);
    }

    /// 测试辅助：读取底层仓储句柄（与运行中的服务共享同一 SQLite WAL 库）。
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 请求体布尔字段读取：兼容 JSON 布尔与字符串旗标（true/false/1/0/on/off/yes/no），
/// 无法识别时返回 `None`（调用方按默认处理）。
fn body_bool(body: &Value, name: &str) -> Option<bool> {
    match body.get(name) {
        Some(v) if v.is_boolean() => v.as_bool(),
        Some(v) => v.as_str().and_then(|s| nexus_runtime::planner::parse_bool_flag(Some(s))),
        None => None,
    }
}

/// 天数转毫秒 TTL；`days <= 0` 表示永不过期。
fn token_ttl_ms(days: i64) -> Option<i64> {
    if days > 0 {
        Some(days.saturating_mul(DAY_MS))
    } else {
        None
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

    // M3-A：首次以多租户模式启动时创建默认租户/owner 并输出一次性引导令牌；
    // 明文令牌仅此刻打印，库内只存 SHA-256 摘要。
    if options.multi_tenant
        && store.list_tenants().map_err(|e| e.to_string())?.is_empty()
    {
        let tenant = store
            .create_tenant("default", "pro")
            .map_err(|e| e.to_string())?;
        let owner = store
            .create_user(&tenant.id, "admin", ROLE_OWNER)
            .map_err(|e| e.to_string())?;
        let (_, bootstrap) = store
            .issue_token_with_ttl(&owner.id, "bootstrap", token_ttl_ms(options.token_ttl_days))
            .map_err(|e| e.to_string())?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut sub = Subscription::synthetic(&tenant.id, "pro", now);
        sub.status = SUB_ACTIVE.into();
        store
            .save_subscription(&sub, EVENT_ACTIVATED, "", "bootstrap")
            .map_err(|e| e.to_string())?;
        eprintln!(
            "[{}] multi-tenant bootstrap: tenant={} user=admin token={bootstrap}",
            options.service, tenant.id
        );
    }

    // M3-D：启动即结算一次到期订阅（试用/活跃过期及期末取消），保证重启后配额立即生效。
    let boot_ms = now_ms();
    let boot_settled = match store.settle_due_subscriptions(boot_ms) {
        Ok(report) => {
            if report.settled > 0 {
                eprintln!(
                    "[{}] startup settlement: {} due subscription(s)",
                    options.service, report.settled
                );
            }
            report.settled
        }
        Err(e) => {
            eprintln!("[{}] startup settlement failed: {e}", options.service);
            0
        }
    };

    // M6-A：首次启动播种默认告警规则（幂等，不覆盖用户修改）。
    if let Err(e) = store.seed_default_alert_rules() {
        eprintln!("[{}] seed default alert rules failed: {e}", options.service);
    }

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
    let last_settle_ms = Arc::new(AtomicI64::new(boot_ms));
    let server = Arc::new(Server {
        store: Arc::clone(&store),
        runtime,
        decision_sink,
        token: token.clone(),
        web_dir: options.web_dir,
        service: options.service,
        multi_tenant: options.multi_tenant,
        rate_limit_per_min: options.rate_limit_per_min,
        token_ttl_days: options.token_ttl_days,
        started_ms: boot_ms,
        last_settle_ms: Arc::clone(&last_settle_ms),
        settled_total: AtomicI64::new(boot_settled),
        buckets: Mutex::new(HashMap::new()),
        requests_total: AtomicI64::new(0),
        requests_limited: AtomicI64::new(0),
        request_seq: AtomicU64::new(0),
        status_counts: Mutex::new(BTreeMap::new()),
        recent_requests: Mutex::new(VecDeque::with_capacity(MAX_RECENT_REQUESTS)),
        alert_webhook: options.alert_webhook.clone(),
        last_alert_ms: AtomicI64::new(boot_ms),
        last_delivery_ms: AtomicI64::new(boot_ms),
        stop: Arc::clone(&stop),
    });
    // M7-B：启动时立即重试上次进程遗留的到期 Webhook 投递。
    if let Err(e) = server.retry_due_deliveries() {
        eprintln!("[{}] startup delivery retry failed: {e}", options.service);
    }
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
        store,
        last_settle_ms,
        stop,
        handle,
    })
}

/// `--serve` / `--cloud` 入口参数解析与阻塞运行；返回进程退出码。
///
/// 用法：
///   nexus-server serve [--host 127.0.0.1] [--port 17625] [--token T]
///                     [--web-dir DIR] [--db PATH] [--config PATH] [--workspace DIR]
///                     [--rate-limit-per-min N] [--token-ttl-days N]
///   nexus-server cloud [--host 0.0.0.0] [--port 17626] [--multi-tenant] ...
///                     （非环回强制 Bearer token；--multi-tenant 启用用户级令牌与租户隔离）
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
    let mut multi_tenant = false;
    let mut rate_limit_per_min = DEFAULT_RATE_LIMIT_PER_MIN;
    let mut token_ttl_days = DEFAULT_TOKEN_TTL_DAYS;
    let mut alert_webhook = String::new();
    let mut engine = EngineOptions::portable_defaults();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--multi-tenant" {
            multi_tenant = true;
            index += 1;
            continue;
        }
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
            "rate-limit-per-min" => match value.parse::<i64>() {
                Ok(n) if n >= 0 => rate_limit_per_min = n,
                _ => {
                    eprintln!("invalid --rate-limit-per-min {value}");
                    return 2;
                }
            },
            "token-ttl-days" => match value.parse::<i64>() {
                Ok(n) if n >= 0 => token_ttl_days = n,
                _ => {
                    eprintln!("invalid --token-ttl-days {value}");
                    return 2;
                }
            },
            "alert-webhook" => {
                if !valid_webhook_url(value) {
                    eprintln!("invalid --alert-webhook {value} (expect http://host[:port][/path])");
                    return 2;
                }
                alert_webhook = value.clone();
            }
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
        multi_tenant,
        rate_limit_per_min,
        token_ttl_days,
        alert_webhook,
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
        "usage: nexus-server {service} [--host HOST] [--port PORT] [--token TOKEN] [--multi-tenant]\n  \
         [--rate-limit-per-min N] [--token-ttl-days N] [--alert-webhook URL] [--web-dir DIR] [--db PATH] [--config PATH] [--workspace DIR]"
    );
}

fn token_ttl_ms_from_days(days: Option<i64>, default_days: i64) -> Option<i64> {
    token_ttl_ms(days.unwrap_or(default_days))
}

fn random_token() -> String {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    format!("{:016x}{:016x}", seed, pid.wrapping_mul(0x9e3779b97f4a7c15))
}

/// 仅保留可用于 HTTP 头与日志的 ASCII 安全字符，防响应头注入。
fn sanitize_header_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars().take(64) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        }
    }
    out
}

/// Prometheus 标签值转义。
fn metric_label(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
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
    write_response_with(stream, status, content_type, body, "")
}

/// `extra_headers`（非空时须以 `\r\n` 结尾）用于 `Retry-After`、`Content-Disposition` 等。
fn write_response_with(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Unknown",
    };
    with_request_ctx(|ctx| ctx.status = status);
    let request_id = with_request_ctx(|ctx| ctx.id.clone());
    let rid_header = if request_id.is_empty() {
        String::new()
    } else {
        format!("X-Request-Id: {}\r\n", sanitize_header_value(&request_id))
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Authorization,Content-Type,X-Request-Id\r\nAccess-Control-Allow-Methods: GET,POST,OPTIONS\r\n{rid_header}{extra_headers}Connection: close\r\n\r\n",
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

/// CSV 单元格：防公式注入（'=','+','-','@' 前置单引号）并转义引号/逗号/换行。
fn csv_text(value: &str) -> String {
    let safe = if matches!(value.chars().next(), Some('=' | '+' | '-' | '@' | '\t' | '\r')) {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    if safe.contains(',') || safe.contains('"') || safe.contains('\r') || safe.contains('\n') {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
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
    /// 解析 Bearer 主体：多租户模式查用户令牌表，单令牌模式比对服务级 token。
    fn principal(&self, req: &Request) -> Result<Option<AuthPrincipal>, String> {
        let raw = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "));
        if self.multi_tenant {
            let Some(raw) = raw else {
                return Ok(None);
            };
            return self.store.authenticate_token(raw).map_err(|e| e.to_string());
        }
        // 单令牌模式：未配置服务令牌时（本地回环）免鉴权；配置了则严格比对。
        if self.token.is_none() || raw == self.token.as_deref() {
            return Ok(Some(AuthPrincipal {
                token_id: "service".into(),
                user_id: "service".into(),
                tenant_id: "local".into(),
                username: "service".into(),
                role: ROLE_OWNER.into(),
                plan: "local".into(),
            }));
        }
        Ok(None)
    }

    /// 任务是否属于当前主体所属租户；单令牌模式全部可见。
    fn visible_task(&self, principal: &AuthPrincipal, code: &str) -> Result<bool, String> {
        if !self.multi_tenant {
            return Ok(true);
        }
        Ok(self.store.task_tenant(code).map_err(|e| e.to_string())?.as_deref()
            == Some(principal.tenant_id.as_str()))
    }

    /// M3-B/C：检查租户当前生效套餐配额（日任务数、月 token、月费用）；返回超限原因或 `None`。
    /// 订阅处于 `past_due` / `canceled` 时自动降级到 `free` 配额。
    fn quota_exceeded(&self, principal: &AuthPrincipal) -> Result<Option<String>, String> {
        let plan = if self.multi_tenant {
            self.store
                .effective_plan(&principal.tenant_id)
                .map_err(|e| e.to_string())?
        } else {
            principal.plan.clone()
        };
        let quota = self.store.get_quota(&plan).map_err(|e| e.to_string())?;
        let (day, month) = utc_day_month();
        let today = self
            .store
            .usage_window(&principal.tenant_id, &day)
            .map_err(|e| e.to_string())?;
        if quota.max_tasks_per_day >= 0 && today.tasks >= quota.max_tasks_per_day {
            return Ok(Some(format!(
                "daily task quota exceeded ({}/{})",
                today.tasks, quota.max_tasks_per_day
            )));
        }
        let current = self
            .store
            .usage_window(&principal.tenant_id, &month)
            .map_err(|e| e.to_string())?;
        let tokens = current.tokens_in.saturating_add(current.tokens_out);
        if quota.max_tokens_per_month >= 0 && tokens >= quota.max_tokens_per_month {
            return Ok(Some(format!(
                "monthly token quota exceeded ({}/{})",
                tokens, quota.max_tokens_per_month
            )));
        }
        if quota.max_cost_micros_per_month >= 0
            && current.cost_micros >= quota.max_cost_micros_per_month
        {
            return Ok(Some(format!(
                "monthly cost quota exceeded ({}/{})",
                current.cost_micros, quota.max_cost_micros_per_month
            )));
        }
        Ok(None)
    }

    /// M3-D1：请求节流的到期订阅结算（默认 60s 一次，CAS 保证只跑一个线程）。
    fn maybe_settle_due(&self) {
        let now = now_ms();
        let last = self.last_settle_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < SETTLE_INTERVAL_MS {
            return;
        }
        if self
            .last_settle_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        match self.store.settle_due_subscriptions(now) {
            Ok(report) => {
                if report.settled > 0 {
                    self.settled_total.fetch_add(report.settled, Ordering::Relaxed);
                    eprintln!(
                        "[{}] settled {} due subscription(s)",
                        self.service, report.settled
                    );
                }
            }
            Err(e) => eprintln!("[{}] settle due subscriptions failed: {e}", self.service),
        }
    }

    /// M3-D3：按租户令牌桶限流；返回 `Some(retry_after_secs)` 时应回 429。
    fn rate_limited(&self, tenant: &str) -> Option<u64> {
        if self.rate_limit_per_min <= 0 {
            return None;
        }
        let now = now_ms();
        let capacity = self.rate_limit_per_min as f64;
        let refill_per_ms = capacity / 60_000.0;
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = buckets
            .entry(tenant.to_owned())
            .or_insert(TokenBucket {
                tokens: capacity,
                last_ms: now,
            });
        let elapsed = (now - bucket.last_ms).max(0) as f64;
        bucket.tokens = (bucket.tokens + elapsed * refill_per_ms).min(capacity);
        bucket.last_ms = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            None
        } else {
            let needed = 1.0 - bucket.tokens;
            Some(((needed / refill_per_ms) / 1000.0).ceil().max(1.0) as u64)
        }
    }

    /// 生成或沿用请求追踪 ID（仅接收安全 ASCII 字符，防响应头注入）。
    fn next_request_id(&self, incoming: Option<&str>) -> String {
        let clean = incoming.map(sanitize_header_value).unwrap_or_default();
        if !clean.is_empty() {
            return clean;
        }
        let seq = self.request_seq.fetch_add(1, Ordering::Relaxed);
        let seed = now_ms() as u64;
        format!("req_{seed:016x}{seq:016x}")
    }

    fn record_request(
        &self,
        req: &Request,
        ctx: &RequestCtx,
        ts_ms: i64,
        duration_ms: i64,
    ) {
        if ctx.status == 0 {
            return;
        }
        let key = (ctx.status / 100).to_string();
        {
            let mut counts = self.status_counts.lock().unwrap_or_else(|e| e.into_inner());
            *counts.entry(key).or_insert(0) += 1;
        }
        let record = RequestRecord {
            request_id: ctx.id.clone(),
            ts_ms,
            method: req.method.clone(),
            path: req.path.clone(),
            status: ctx.status,
            duration_ms,
            tenant_id: ctx.tenant.clone(),
            username: ctx.username.clone(),
            limited: ctx.limited,
        };
        let mut recent = self.recent_requests.lock().unwrap_or_else(|e| e.into_inner());
        if recent.len() >= MAX_RECENT_REQUESTS {
            recent.pop_front();
        }
        recent.push_back(record);
    }

    fn handle(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let started = Instant::now();
        let ts_ms = now_ms();
        let Some(req) = read_request(&mut stream) else {
            return Ok(());
        };
        let request_id = self.next_request_id(req.header("x-request-id"));
        with_request_ctx(|ctx| {
            ctx.id = request_id.clone();
            ctx.status = 0;
            ctx.tenant = String::new();
            ctx.username = String::new();
            ctx.limited = false;
        });
        let result = self.dispatch_request(&mut stream, &req);
        let ctx = with_request_ctx(|ctx| ctx.clone());
        self.record_request(&req, &ctx, ts_ms, started.elapsed().as_millis() as i64);
        result
    }

    fn dispatch_request(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        if req.method == "OPTIONS" {
            return write_response(stream, 204, "text/plain", &[]);
        }
        self.maybe_settle_due();
        self.maybe_evaluate_alerts(false);
        self.maybe_retry_deliveries();
        if req.path == "/healthz" {
            return write_json(
                stream,
                200,
                &json!({
                    "ok": true,
                    "kernel_alive": true,
                    "service": self.service,
                    "schema_version": self.store.user_version().unwrap_or(0),
                }),
            );
        }
        // 管理后台静态壳免鉴权（页面本身不含数据，所有 /api/admin/* 仍需 Bearer token）
        if (req.path == "/admin" || req.path == "/admin/") && self.web_dir.is_some() {
            return self.handle_static(stream, req);
        }
        let principal = match self.principal(req) {
            Ok(Some(p)) => p,
            Ok(None) => return json_error(stream, 401, "missing or invalid bearer token"),
            Err(e) => return json_error(stream, 500, &e),
        };
        with_request_ctx(|ctx| {
            ctx.tenant = principal.tenant_id.clone();
            ctx.username = principal.username.clone();
        });
        if (req.path.starts_with("/api/admin/") || req.path == "/metrics") && !principal.is_admin() {
            return json_error(stream, 403, "admin role required");
        }
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        // 诊断端点始终可用，便于限流时排查运行态。
        if req.path != "/api/admin/health"
            && req.path != "/api/admin/requests"
            && req.path != "/api/admin/alerts/evaluate"
            && req.path != "/api/admin/alerts/test"
            && req.path != "/api/admin/alerts/silences"
            && req.path != "/api/admin/alerts/deliveries"
            && req.path != "/api/admin/alerts/retry"
            && req.path != "/api/admin/audit/export"
            && req.path != "/api/admin/alerts/events/export"
            && req.path != "/metrics"
            && let Some(retry) = self.rate_limited(&principal.tenant_id)
        {
            self.requests_limited.fetch_add(1, Ordering::Relaxed);
            with_request_ctx(|ctx| ctx.limited = true);
            let extra = format!("Retry-After: {retry}\r\n");
            let body = serde_json::to_vec(&json!({"ok": false, "error": "tenant rate limit exceeded"}))
                .unwrap_or_default();
            return write_response_with(
                stream,
                429,
                "application/json; charset=utf-8",
                &body,
                &extra,
            );
        }
        if req.path == "/metrics" {
            return self.metrics_text(stream);
        }
        if req.path.starts_with("/api/") {
            return self.handle_api(stream, req, &principal);
        }
        self.handle_static(stream, req)
    }

    fn handle_static(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        if req.method != "GET" {
            return json_error(stream, 405, "method not allowed");
        }
        let Some(root) = &self.web_dir else {
            return json_error(stream, 404, "web assets not configured (--web-dir)");
        };
        let rel = req.path.trim_start_matches('/');
        let candidate = if rel.is_empty() || rel == "admin" || rel == "admin/" {
            root.join(if rel.starts_with("admin") {
                "admin.html"
            } else {
                "index.html"
            })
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

    fn handle_api(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let path = req.path.as_str();
        let store = self.store.as_ref();
        match (req.method.as_str(), path) {
            ("GET", "/api/tasks") => {
                let mut tasks = match store.list_tasks(None) {
                    Ok(tasks) => tasks,
                    Err(e) => return json_error(stream, 500, &e.to_string()),
                };
                if self.multi_tenant {
                    match store.list_task_codes_for_tenant(&principal.tenant_id) {
                        Ok(codes) => {
                            let allowed: BTreeSet<String> = codes.into_iter().collect();
                            tasks.retain(|t| allowed.contains(&t.code));
                        }
                        Err(e) => return json_error(stream, 500, &e.to_string()),
                    }
                }
                write_json(
                    stream,
                    200,
                    &json!({"tasks": tasks.iter().map(|t| json!({
                        "code": t.code, "goal": t.goal, "status": t.status, "created_ms": t.created_ms
                    })).collect::<Vec<_>>()}),
                )
            }
            ("POST", "/api/tasks") => self.submit_task(stream, req, principal),
            ("POST", "/api/adaptive") => self.api_adaptive_run(stream, req, principal),
            ("GET", "/api/memories") => self.api_memory_search(stream, req, principal),
            ("POST", "/api/memories") => self.api_memory_save(stream, req, principal),
            ("GET", "/api/skills") => self.api_skills_list(stream, req),
            ("POST", "/api/skills/enable") => self.api_skill_enable(stream, req, principal),
            ("GET", "/api/replans") => self.api_replans(stream, req, principal),
            ("GET", "/api/reflections") => self.api_reflections(stream, req, principal),
            ("GET", "/api/templates") => self.api_templates_list(stream, req, principal),
            ("POST", "/api/templates/enable") => self.api_template_enable(stream, req, principal),
            ("GET", "/api/feedback") => self.api_feedback_list(stream, req, principal),
            ("GET", "/api/cases") => self.api_cases_list(stream, req, principal),
            ("GET", "/api/candidates") => self.api_candidates_list(stream, req, principal),
            ("GET", "/api/repo-map") => self.api_repo_map(stream, req, principal),
            ("GET", "/api/changes") => self.api_changes_list(stream, req, principal),
            ("GET", "/api/usage") => {
                if self.multi_tenant {
                    let value = match usage_summary_json_for_tenant(store, &principal.tenant_id) {
                        Ok(value) => value,
                        Err(e) => return json_error(stream, 500, &e),
                    };
                    if let Some(code) = req.query("code") {
                        if !self.visible_task(principal, code).unwrap_or(false) {
                            return json_error(stream, 404, "task not found in tenant");
                        }
                        return match usage_summary_json(store, Some(code)) {
                            Ok(v) => write_json(stream, 200, &v),
                            Err(e) => json_error(stream, 500, &e),
                        };
                    }
                    write_json(stream, 200, &value)
                } else {
                    match usage_summary_json(store, req.query("code")) {
                        Ok(value) => write_json(stream, 200, &value),
                        Err(e) => json_error(stream, 500, &e),
                    }
                }
            }
            ("GET", "/api/approvals/pending") => match store.list_pending_approvals() {
                Ok(rows) => {
                    let mut rows = rows;
                    if self.multi_tenant {
                        let mut visible = Vec::new();
                        for r in rows {
                            match self.visible_task(principal, &r.task_code) {
                                Ok(true) => visible.push(r),
                                Ok(false) => {}
                                Err(e) => return json_error(stream, 500, &e),
                            }
                        }
                        rows = visible;
                    }
                    write_json(
                        stream,
                        200,
                        &json!({"approvals": rows.iter().map(|r| json!({
                            "code": r.code, "kind": r.kind, "task_code": r.task_code,
                            "subtask_id": r.subtask_id, "risk": r.risk, "tool": r.tool,
                            "detail": r.detail,
                        })).collect::<Vec<_>>()}),
                    )
                }
                Err(e) => json_error(stream, 500, &e.to_string()),
            },
            ("POST", "/api/approvals/respond") => self.respond_approval(stream, req, principal),
            ("GET", "/api/bundles") => {
                let Some(code) = req.query("code") else {
                    return json_error(stream, 400, "missing code");
                };
                if !self.visible_task(principal, code).unwrap_or(false) {
                    return json_error(stream, 404, "task not found in tenant");
                }
                match store.export_bundle(code) {
                    Ok(bundle) => {
                        write_json(stream, 200, &serde_json::to_value(bundle).unwrap_or_default())
                    }
                    Err(e) => json_error(stream, 404, &e.to_string()),
                }
            }
            ("POST", "/api/bundles") => self.import_bundle(stream, req, principal),
            ("GET", path) if path.starts_with("/api/events/") => {
                let code = path.trim_start_matches("/api/events/");
                if !self.visible_task(principal, code).unwrap_or(false) {
                    return json_error(stream, 404, "task not found in tenant");
                }
                let after = req.query("after_seq").and_then(|v| v.parse().ok()).unwrap_or(0);
                self.stream_events(stream, code, after)
            }
            ("GET", path) if path.starts_with("/api/tasks/") => {
                let code = path.trim_start_matches("/api/tasks/");
                if !self.visible_task(principal, code).unwrap_or(false) {
                    return json_error(stream, 404, "task not found in tenant");
                }
                match status_json(store, code) {
                    Ok(value) => write_json(stream, 200, &value),
                    Err(e) => json_error(stream, 404, &e),
                }
            }
            ("GET", path) if path.starts_with("/api/audit/") => {
                let code = path.trim_start_matches("/api/audit/");
                if !self.visible_task(principal, code).unwrap_or(false) {
                    return json_error(stream, 404, "task not found in tenant");
                }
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
                if !self.visible_task(principal, code).unwrap_or(false) {
                    return json_error(stream, 404, "task not found in tenant");
                }
                match store.list_subtasks(code) {
                    Ok(rows) => write_json(
                        stream,
                        200,
                        &json!({"code": code, "subtasks": rows.iter().map(subtask_json).collect::<Vec<_>>()}),
                    ),
                    Err(e) => json_error(stream, 500, &e.to_string()),
                }
            }
            // ---------- M3-A 管理面 ----------
            ("GET", "/api/admin/tenants") => match store.list_tenants() {
                Ok(rows) => write_json(stream, 200, &json!({"tenants": rows})),
                Err(e) => json_error(stream, 500, &e.to_string()),
            },
            ("POST", "/api/admin/tenants") => self.admin_create_tenant(stream, req, principal),
            ("GET", "/api/admin/users") => {
                let tenant_id = req.query("tenant_id").unwrap_or(&principal.tenant_id);
                if tenant_id != principal.tenant_id {
                    return json_error(stream, 403, "cross-tenant admin access denied");
                }
                match store.list_users(Some(tenant_id)) {
                    Ok(rows) => write_json(stream, 200, &json!({"users": rows})),
                    Err(e) => json_error(stream, 500, &e.to_string()),
                }
            }
            ("POST", "/api/admin/users") => self.admin_create_user(stream, req, principal),
            ("GET", "/api/admin/tokens") => {
                let tenant_id = req.query("tenant_id").unwrap_or(&principal.tenant_id);
                if tenant_id != principal.tenant_id {
                    return json_error(stream, 403, "cross-tenant admin access denied");
                }
                match store.list_tokens(Some(tenant_id)) {
                    Ok(rows) => write_json(stream, 200, &json!({"tokens": rows})),
                    Err(e) => json_error(stream, 500, &e.to_string()),
                }
            }
            ("POST", "/api/admin/tokens") => self.admin_issue_token(stream, req, principal),
            ("POST", "/api/admin/tokens/rotate") => self.admin_rotate_token(stream, req, principal),
            ("POST", "/api/admin/tokens/revoke") => self.admin_revoke_token(stream, req, principal),
            ("GET", "/api/admin/usage") => {
                let tenant_id = req.query("tenant_id").unwrap_or(&principal.tenant_id);
                if tenant_id != principal.tenant_id {
                    return json_error(stream, 403, "cross-tenant admin access denied");
                }
                match usage_summary_json_for_tenant(store, tenant_id) {
                    Ok(value) => write_json(stream, 200, &value),
                    Err(e) => json_error(stream, 500, &e),
                }
            }
            ("GET", "/api/admin/billing") => self.admin_billing(stream, req, principal),
            ("GET", "/api/admin/billing/export") => self.admin_billing_export(stream, req, principal),
            ("GET", "/api/admin/health") => self.admin_health(stream),
            ("GET", "/api/admin/requests") => self.admin_requests(stream, req, principal),
            ("GET", "/api/admin/alerts/rules") => self.admin_alert_rules(stream, principal),
            ("POST", "/api/admin/alerts/rules") => self.admin_save_alert_rule(stream, req, principal),
            ("POST", "/api/admin/alerts/rules/delete") => self.admin_delete_alert_rule(stream, req, principal),
            ("GET", "/api/admin/alerts/events") => self.admin_alert_events(stream, req, principal),
            ("GET", "/api/admin/alerts/events/export") => {
                self.admin_alert_events_export(stream, req, principal)
            }
            ("POST", "/api/admin/alerts/evaluate") => self.admin_evaluate_alerts(stream, principal),
            ("POST", "/api/admin/alerts/test") => self.admin_test_alert_webhook(stream, req, principal),
            ("GET", "/api/admin/alerts/silences") => self.admin_alert_silences(stream, principal),
            ("POST", "/api/admin/alerts/silences") => self.admin_save_alert_silence(stream, req, principal),
            ("POST", "/api/admin/alerts/silences/delete") => self.admin_delete_alert_silence(stream, req, principal),
            ("GET", "/api/admin/alerts/deliveries") => self.admin_alert_deliveries(stream, req, principal),
            ("POST", "/api/admin/alerts/retry") => self.admin_retry_alert_deliveries(stream, req, principal),
            // ---------- M3-C 订阅生命周期与转化指标 ----------
            ("GET", "/api/admin/subscriptions") => {
                match self.admin_scope_tenant(req, principal) {
                    Ok(None) => match store.list_subscriptions() {
                        Ok(rows) => write_json(stream, 200, &json!({"subscriptions": rows})),
                        Err(e) => json_error(stream, 500, &e.to_string()),
                    },
                    Ok(Some(tenant_id)) => match store.get_subscription(tenant_id) {
                        Ok(sub) => write_json(stream, 200, &json!({"subscription": sub})),
                        Err(e) => json_error(stream, 404, &e.to_string()),
                    },
                    Err(msg) => json_error(stream, 403, msg),
                }
            }
            ("POST", "/api/admin/subscriptions") => self.admin_save_subscription(stream, req, principal),
            ("POST", "/api/admin/subscriptions/renew") => self.admin_renew_subscription(stream, req, principal),
            ("POST", "/api/admin/subscriptions/cancel") => self.admin_cancel_subscription(stream, req, principal),
            ("POST", "/api/admin/subscriptions/mark-past-due") => {
                self.admin_mark_past_due(stream, req, principal)
            }
            ("GET", "/api/admin/metrics") => {
                if principal.role != ROLE_OWNER {
                    return json_error(stream, 403, "owner role required for platform metrics");
                }
                match store.metrics_snapshot() {
                    Ok(value) => write_json(
                        stream,
                        200,
                        &serde_json::to_value(value).unwrap_or_default(),
                    ),
                    Err(e) => json_error(stream, 500, &e.to_string()),
                }
            }
            ("POST", "/api/admin/subscriptions/settle") => {
                if principal.role != ROLE_OWNER {
                    return json_error(stream, 403, "owner role required for settlement");
                }
                let now = now_ms();
                match store.settle_due_subscriptions(now) {
                    Ok(report) => {
                        self.last_settle_ms.store(now, Ordering::Relaxed);
                        self.settled_total.fetch_add(report.settled, Ordering::Relaxed);
                        self.audit(
                            principal,
                            &principal.tenant_id,
                            "subscriptions.settle",
                            "subscription",
                            "",
                            json!({"settled": report.settled, "events": report.events}),
                        );
                        write_json(
                            stream,
                            200,
                            &json!({
                                "ok": true, "settled": report.settled, "events": report.events,
                            }),
                        )
                    }
                    Err(e) => json_error(stream, 500, &e.to_string()),
                }
            }
            ("GET", "/api/admin/audit") => match self.admin_scope_tenant(req, principal) {
                Ok(tenant_id) => {
                    let limit = req
                        .query("limit")
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(100)
                        .clamp(1, 500);
                    let before_seq = req.query("before_seq").and_then(|v| v.parse::<i64>().ok());
                    match store.query_admin_audit(tenant_id, req.query("action"), before_seq, limit) {
                        Ok(rows) => write_json(
                            stream,
                            200,
                            &json!({"scope_tenant": tenant_id, "count": rows.len(), "entries": rows}),
                        ),
                        Err(e) => json_error(stream, 500, &e.to_string()),
                    }
                }
                Err(msg) => json_error(stream, 403, msg),
            },
            ("GET", "/api/admin/audit/export") => self.admin_audit_export(stream, req, principal),
            ("GET", "/api/admin/events") => match self.admin_scope_tenant(req, principal) {
                Ok(tenant_id) => {
                    let limit = req
                        .query("limit")
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(100)
                        .clamp(1, 500);
                    match store.billing_events(tenant_id, limit) {
                        Ok(rows) => write_json(stream, 200, &json!({"events": rows})),
                        Err(e) => json_error(stream, 500, &e.to_string()),
                    }
                }
                Err(msg) => json_error(stream, 403, msg),
            },
            _ => json_error(stream, 404, "unknown endpoint"),
        }
    }

    fn submit_task(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let card: TaskCard = match serde_json::from_slice(&req.body) {
            Ok(card) => card,
            Err(e) => return json_error(stream, 400, &format!("invalid card json: {e}")),
        };
        if let Err(e) = validate(&card) {
            return json_error(stream, 400, &format!("invalid card: {e}"));
        }
        if self.multi_tenant {
            match self.quota_exceeded(principal) {
                Ok(None) => {}
                Ok(Some(reason)) => return json_error(stream, 402, &reason),
                Err(e) => return json_error(stream, 500, &e),
            }
            match self.store.claim_task_tenant(&card.code, &principal.tenant_id) {
                Ok(true) => {}
                Ok(false) => return json_error(stream, 403, "task code belongs to another tenant"),
                Err(e) => return json_error(stream, 500, &e.to_string()),
            }
        }
        let code = card.code.clone();
        let response_code = code.clone();
        let log_code = code.clone();
        let runtime = Arc::clone(&self.runtime);
        let store = Arc::clone(&self.store);
        let tenant_id = principal.tenant_id.clone();
        let multi_tenant = self.multi_tenant;
        let service = self.service;
        std::thread::spawn(move || {
            let outcome = runtime.run(&card);
            if multi_tenant && let Ok(outcome) = &outcome {
                let (day, _) = utc_day_month();
                if let Err(e) = store.record_task_usage(&tenant_id, &day, &code, &outcome.result.usage) {
                    eprintln!("[{service}] record usage for {code} failed: {e}");
                }
            } else if let Err(e) = &outcome {
                eprintln!("[{service}] task {log_code} run failed: {e}");
            }
        });
        write_json(stream, 202, &json!({"ok": true, "code": response_code, "status": "accepted"}))
    }

    // --- M8 自适应智能层 REST 端点 -----------------------------------------

    fn api_adaptive_run(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(goal) = body.get("goal").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing goal");
        };
        if goal.trim().is_empty() {
            return json_error(stream, 400, "empty goal");
        }
        if self.multi_tenant
            && let Some(reason) = match self.quota_exceeded(principal) {
                Ok(v) => v,
                Err(e) => return json_error(stream, 500, &e.to_string()),
            }
        {
            return json_error(stream, 402, &reason);
        }
        let privacy = match body.get("privacy").and_then(Value::as_str) {
            Some("byok") => Privacy::Byok,
            Some("cloud") => Privacy::Cloud,
            _ => Privacy::Local,
        };
        let approval_policy = match body.get("approval_policy").and_then(Value::as_str) {
            Some("always") => ApprovalPolicy::Always,
            Some("never") => ApprovalPolicy::Never,
            _ => ApprovalPolicy::OnHighRisk,
        };
        let now = now_ms();
        let code = format!(
            "adaptive-{}",
            nexus_runtime::planner::short_hash(&format!("{goal}:{now}:{}", principal.tenant_id))
        );
        if self.multi_tenant {
            let claimed = match self.store.claim_task_tenant(&code, &principal.tenant_id) {
                Ok(v) => v,
                Err(e) => return json_error(stream, 500, &e.to_string()),
            };
            if !claimed {
                return json_error(stream, 403, "task code belongs to another tenant");
            }
        }
        let mut options = AdaptiveOptions {
            base_code: Some(code.clone()),
            max_replans: body
                .get("max_replans")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .min(6) as u8,
            max_review_rounds: body
                .get("max_review_rounds")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .min(6) as u8,
            self_consistency: body
                .get("self_consistency")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .min(5) as u8,
            // 编码智能体能力面透传：编码类目标的目标驱动迭代循环与
            // RepoMap 知识注入，默认开启，可显式关闭。
            coding_loop: body_bool(&body, "coding_loop").unwrap_or(true),
            repo_context: body_bool(&body, "repo_context").unwrap_or(true),
            ..Default::default()
        };
        if self.multi_tenant {
            options.memory_scope = "tenant".to_owned();
            options.tenant_id = principal.tenant_id.clone();
        }
        let goal = goal.to_owned();
        let runtime = Arc::clone(&self.runtime);
        let store = Arc::clone(&self.store);
        let tenant_id = principal.tenant_id.clone();
        let multi_tenant = self.multi_tenant;
        let service = self.service;
        std::thread::spawn(move || {
            let outcome = runtime.run_adaptive(
                &goal,
                Constraints {
                    privacy,
                    ..Default::default()
                },
                approval_policy,
                &options,
            );
            match &outcome {
                Ok(outcome) => {
                    if multi_tenant
                        && let Some(last) = outcome.runs.last()
                        && let Err(e) =
                            store.record_task_usage(&tenant_id, &utc_day_month().0, &outcome.base_code, &last.result.usage)
                    {
                        eprintln!("[{service}] adaptive usage record failed: {e}");
                    }
                }
                Err(e) => eprintln!("[{service}] adaptive run failed: {e}"),
            }
        });
        write_json(stream, 202, &json!({"ok": true, "code": code, "status": "accepted", "mode": "adaptive"}))
    }

    fn api_memory_search(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let query = req.query("q").unwrap_or("");
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(10);
        let tenant = self.multi_tenant.then_some(principal.tenant_id.as_str());
        match self.store.search_agent_memories(query, tenant, limit) {
            Ok(memories) => write_json(
                stream,
                200,
                &json!({"count": memories.len(), "memories": memories}),
            ),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_memory_save(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let (Some(title), Some(content)) = (
            body.get("title").and_then(Value::as_str),
            body.get("content").and_then(Value::as_str),
        ) else {
            return json_error(stream, 400, "title and content are required");
        };
        // 多租户模式下强制 tenant 作用域，禁止越租户写 global 记忆。
        let (scope, tenant_id) = if self.multi_tenant {
            ("tenant".to_owned(), principal.tenant_id.clone())
        } else {
            (
                body.get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("global")
                    .to_owned(),
                String::new(),
            )
        };
        let tags = body
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let input = AgentMemoryInput {
            id: body
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("mem-{}", nexus_runtime::planner::short_hash(&format!("{title}{content}")))),
            scope,
            tenant_id,
            task_code: String::new(),
            kind: body
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("lesson")
                .to_owned(),
            title: title.to_owned(),
            content: content.to_owned(),
            tags,
            score: body.get("score").and_then(Value::as_f64).unwrap_or(1.0),
        };
        match self.store.save_agent_memory(input) {
            Ok(memory) => write_json(stream, 201, &json!({"memory": memory})),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_skills_list(&self, stream: &mut TcpStream, req: &Request) -> std::io::Result<()> {
        let enabled_only = req
            .query("enabled_only")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        match self.store.list_agent_skills(enabled_only) {
            Ok(skills) => write_json(
                stream,
                200,
                &json!({"count": skills.len(), "skills": skills}),
            ),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_skill_enable(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if self.multi_tenant && principal.role == ROLE_MEMBER {
            return json_error(stream, 403, "member cannot approve skills");
        }
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(name) = body.get("name").or_else(|| body.get("id")).and_then(Value::as_str) else {
            return json_error(stream, 400, "name is required");
        };
        let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        match self.store.set_agent_skill_enabled(name, enabled) {
            Ok(true) => write_json(stream, 200, &json!({"ok": true, "name": name, "enabled": enabled})),
            Ok(false) => json_error(stream, 404, "skill not found"),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_replans(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let Some(code) = req.query("code") else {
            return json_error(stream, 400, "code is required");
        };
        if self.multi_tenant && !self.visible_task(principal, code).unwrap_or(false) {
            return json_error(stream, 403, "task belongs to another tenant");
        }
        match self.store.list_agent_replans(code) {
            Ok(replans) => write_json(
                stream,
                200,
                &json!({"count": replans.len(), "replans": replans}),
            ),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_reflections(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let code = req.query("code");
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        if self.multi_tenant
            && let Some(code) = code
            && !self.visible_task(principal, code).unwrap_or(false)
        {
            return json_error(stream, 403, "task belongs to another tenant");
        }
        match self.store.list_agent_reflections(code, limit) {
            Ok(mut reflections) => {
                if self.multi_tenant {
                    reflections.retain(|r| self.visible_task(principal, &r.task_code).unwrap_or(false));
                }
                write_json(
                    stream,
                    200,
                    &json!({"count": reflections.len(), "reflections": reflections}),
                )
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_templates_list(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let enabled_only = req
            .query("enabled_only")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let tenant = self.multi_tenant.then_some(principal.tenant_id.as_str());
        match self.store.list_agent_plan_templates(enabled_only, tenant) {
            Ok(templates) => write_json(
                stream,
                200,
                &json!({"count": templates.len(), "templates": templates}),
            ),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_template_enable(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if self.multi_tenant && principal.role == ROLE_MEMBER {
            return json_error(stream, 403, "member cannot approve plan templates");
        }
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(id) = body.get("id").and_then(Value::as_str) else {
            return json_error(stream, 400, "id is required");
        };
        if self.multi_tenant {
            let allowed = self
                .store
                .list_agent_plan_templates(false, Some(principal.tenant_id.as_str()))
                .unwrap_or_default()
                .iter()
                .any(|t| t.id == id);
            if !allowed {
                return json_error(stream, 403, "template belongs to another tenant");
            }
        }
        let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        match self.store.set_agent_plan_template_enabled(id, enabled) {
            Ok(true) => write_json(stream, 200, &json!({"ok": true, "id": id, "enabled": enabled})),
            Ok(false) => json_error(stream, 404, "template not found"),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_feedback_list(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        let tenant = self.multi_tenant.then_some(principal.tenant_id.as_str());
        match self.store.list_agent_feedback(
            tenant,
            req.query("target_type"),
            req.query("target_id"),
            limit,
        ) {
            Ok(feedback) => write_json(
                stream,
                200,
                &json!({"count": feedback.len(), "feedback": feedback}),
            ),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_cases_list(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        let tenant = self.multi_tenant.then_some(principal.tenant_id.as_str());
        match self
            .store
            .list_agent_cases(tenant, req.query("outcome"), limit)
        {
            Ok(cases) => write_json(stream, 200, &json!({"count": cases.len(), "cases": cases})),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_candidates_list(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        let tenant = self.multi_tenant.then_some(principal.tenant_id.as_str());
        match self
            .store
            .list_plan_candidates(req.query("code"), tenant, limit)
        {
            Ok(candidates) => write_json(
                stream,
                200,
                &json!({"count": candidates.len(), "candidates": candidates}),
            ),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_repo_map(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100);
        let tenant = self.multi_tenant.then_some(principal.tenant_id.as_str());
        match self.store.list_repo_files(tenant, limit) {
            Ok(files) => write_json(stream, 200, &json!({"count": files.len(), "files": files})),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn api_changes_list(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        let tenant = self.multi_tenant.then_some(principal.tenant_id.as_str());
        match self.store.list_change_sets(req.query("code"), tenant, limit) {
            Ok(changes) => {
                write_json(stream, 200, &json!({"count": changes.len(), "changes": changes}))
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn respond_approval(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(code) = body.get("code").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing code");
        };
        if self.multi_tenant {
            let pending = self.store.list_pending_approvals().unwrap_or_default();
            let owner = pending.iter().find(|r| r.code == code);
            let Some(owner) = owner else {
                return json_error(stream, 404, "approval not found or already decided");
            };
            if !self.visible_task(principal, &owner.task_code).unwrap_or(false) {
                return json_error(stream, 404, "approval not found in tenant");
            }
        }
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

    fn import_bundle(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let bundle: TaskBundle = match serde_json::from_slice(&req.body) {
            Ok(b) => b,
            Err(e) => return json_error(stream, 400, &format!("invalid bundle json: {e}")),
        };
        if self.multi_tenant {
            match self.quota_exceeded(principal) {
                Ok(None) => {}
                Ok(Some(reason)) => return json_error(stream, 402, &reason),
                Err(e) => return json_error(stream, 500, &e),
            }
            match self
                .store
                .claim_task_tenant(&bundle.task.code, &principal.tenant_id)
            {
                Ok(true) => {}
                Ok(false) => return json_error(stream, 403, "task code belongs to another tenant"),
                Err(e) => return json_error(stream, 500, &e.to_string()),
            }
        }
        match self.store.import_bundle(&bundle) {
            Ok(()) => write_json(
                stream,
                200,
                &json!({"ok": true, "task_code": bundle.task.code, "fingerprint": bundle_fingerprint(&bundle)}),
            ),
            Err(e) => json_error(stream, 400, &e.to_string()),
        }
    }

    /// 创建租户并同时建立 owner 与一次性引导令牌。
    fn admin_create_tenant(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(name) = body.get("name").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing name");
        };
        let plan = body.get("plan").and_then(Value::as_str).unwrap_or("free");
        let store = self.store.as_ref();
        let tenant = match store.create_tenant(name, plan) {
            Ok(t) => t,
            Err(e) => return json_error(stream, 400, &e.to_string()),
        };
        // users.username 全局唯一：已有同名 admin 时按租户短码生成唯一 owner 名
        let owner_name = match store.list_users(None) {
            Ok(users) if !users.iter().any(|u| u.username == "admin") => "admin".to_owned(),
            Ok(_) => format!("admin-{}", &tenant.id[..tenant.id.len().min(8)]),
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let owner = match store.create_user(&tenant.id, &owner_name, ROLE_OWNER) {
            Ok(u) => u,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let (_, raw) = match store.issue_token_with_ttl(
            &owner.id,
            "bootstrap",
            token_ttl_ms(self.token_ttl_days),
        ) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut sub = Subscription::synthetic(&tenant.id, plan, now);
        let event = if plan == "free" {
            EVENT_TRIAL_STARTED
        } else {
            sub.status = SUB_ACTIVE.into();
            EVENT_ACTIVATED
        };
        if let Err(e) = store.save_subscription(&sub, event, "", "tenant created") {
            return json_error(stream, 500, &e.to_string());
        }
        sub.updated_ms = now;
        self.audit(
            principal,
            &tenant.id,
            "tenant.create",
            "tenant",
            &tenant.id,
            json!({"name": tenant.name, "plan": plan, "owner": owner.username}),
        );
        write_json(
            stream,
            201,
            &json!({"tenant": tenant, "owner": owner, "token": raw, "subscription": sub}),
        )
    }

    fn admin_create_user(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let tenant_id = body
            .get("tenant_id")
            .and_then(Value::as_str)
            .unwrap_or(&principal.tenant_id);
        if tenant_id != principal.tenant_id {
            return json_error(stream, 403, "cross-tenant admin access denied");
        }
        let Some(username) = body.get("username").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing username");
        };
        let role = body.get("role").and_then(Value::as_str).unwrap_or("member");
        match self.store.create_user(tenant_id, username, role) {
            Ok(user) => {
                self.audit(
                    principal,
                    tenant_id,
                    "user.create",
                    "user",
                    &user.id,
                    json!({"username": user.username, "role": user.role}),
                );
                write_json(stream, 201, &json!({"user": user}))
            }
            Err(e) => json_error(stream, 400, &e.to_string()),
        }
    }

    fn admin_issue_token(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(user_id) = body.get("user_id").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing user_id");
        };
        let label = body.get("label").and_then(Value::as_str).unwrap_or("");
        let Some(ttl_days) = Self::parse_ttl_days(&body) else {
            return json_error(stream, 400, "ttl_days must be a non-negative integer");
        };
        let users = self.store.list_users(Some(&principal.tenant_id)).unwrap_or_default();
        if !users.iter().any(|u| u.id == user_id) {
            return json_error(stream, 403, "user not in tenant");
        }
        let ttl_ms = token_ttl_ms_from_days(ttl_days, self.token_ttl_days);
        match self.store.issue_token_with_ttl(user_id, label, ttl_ms) {
            Ok((row, raw)) => {
                self.audit(
                    principal,
                    &principal.tenant_id,
                    "token.issue",
                    "token",
                    &row.id,
                    json!({"user_id": user_id, "label": label, "expires_ms": row.expires_ms}),
                );
                write_json(stream, 201, &json!({"token": row, "raw_token": raw}))
            }
            Err(e) => json_error(stream, 400, &e.to_string()),
        }
    }

    /// M4-A：原子轮换令牌——旧令牌立即失效，明文新令牌仅返回一次。
    fn admin_rotate_token(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(id) = body.get("id").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing id");
        };
        let Some(ttl_days) = Self::parse_ttl_days(&body) else {
            return json_error(stream, 400, "ttl_days must be a non-negative integer");
        };
        let tokens = self
            .store
            .list_tokens(Some(&principal.tenant_id))
            .unwrap_or_default();
        if !tokens.iter().any(|t| t.id == id) {
            return json_error(stream, 403, "token not in tenant");
        }
        let ttl_ms = ttl_days.map(|d| d.saturating_mul(DAY_MS));
        match self.store.rotate_token(id, ttl_ms) {
            Ok(Some((row, raw))) => {
                self.audit(
                    principal,
                    &principal.tenant_id,
                    "token.rotate",
                    "token",
                    &row.id,
                    json!({"old_id": id, "expires_ms": row.expires_ms}),
                );
                write_json(stream, 200, &json!({"token": row, "raw_token": raw}))
            }
            Ok(None) => json_error(stream, 404, "token not found, revoked or expired"),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn parse_ttl_days(body: &Value) -> Option<Option<i64>> {
        match body.get("ttl_days") {
            None | Some(Value::Null) => Some(None),
            Some(v) => v.as_i64().filter(|d| *d >= 0).map(Some),
        }
    }

    fn admin_revoke_token(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 400, &format!("invalid json: {e}")),
        };
        let Some(id) = body.get("id").and_then(Value::as_str) else {
            return json_error(stream, 400, "missing id");
        };
        let tokens = self
            .store
            .list_tokens(Some(&principal.tenant_id))
            .unwrap_or_default();
        if !tokens.iter().any(|t| t.id == id) {
            return json_error(stream, 403, "token not in tenant");
        }
        match self.store.revoke_token(id) {
            Ok(true) => {
                self.audit(
                    principal,
                    &principal.tenant_id,
                    "token.revoke",
                    "token",
                    id,
                    json!({}),
                );
                write_json(stream, 200, &json!({"ok": true, "id": id}))
            }
            Ok(false) => json_error(stream, 404, "token not found"),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// 写管理审计（审计失败不阻断主操作，但输出错误日志便于排查）。
    fn audit(
        &self,
        principal: &AuthPrincipal,
        tenant_id: &str,
        action: &str,
        target_type: &str,
        target_id: &str,
        mut detail: Value,
    ) {
        // 关联 HTTP 请求追踪 ID，便于从审计反查请求诊断缓冲。
        let rid = with_request_ctx(|ctx| ctx.id.clone());
        if !rid.is_empty()
            && let Some(obj) = detail.as_object_mut()
        {
            obj.insert("request_id".into(), json!(rid));
        }
        if let Err(e) = self.store.record_admin_audit(
            principal,
            tenant_id,
            action,
            target_type,
            target_id,
            &detail,
        ) {
            eprintln!("[{}] admin audit write failed: {e}", self.service);
        }
    }

    /// 解析 `?tenant_id=`：owner 可跨租户或省略（全平台），admin 仅限本租户。
    fn admin_scope_tenant<'a>(
        &self,
        req: &'a Request,
        principal: &'a AuthPrincipal,
    ) -> Result<Option<&'a str>, &'static str> {
        let Some(tenant_id) = req.query("tenant_id") else {
            return Ok(if principal.role == ROLE_OWNER {
                None
            } else {
                Some(principal.tenant_id.as_str())
            });
        };
        if principal.role != ROLE_OWNER && tenant_id != principal.tenant_id {
            return Err("cross-tenant admin access denied");
        }
        Ok(Some(tenant_id))
    }

    fn admin_body_tenant<'a>(
        &self,
        body: &'a Value,
        principal: &'a AuthPrincipal,
    ) -> Result<&'a str, &'static str> {
        let tenant_id = body
            .get("tenant_id")
            .and_then(Value::as_str)
            .unwrap_or(&principal.tenant_id);
        if principal.role != ROLE_OWNER && tenant_id != principal.tenant_id {
            return Err("cross-tenant admin access denied");
        }
        Ok(tenant_id)
    }

    fn admin_json_body(stream: &mut TcpStream, req: &Request) -> Option<Value> {
        match serde_json::from_slice(&req.body) {
            Ok(v) => Some(v),
            Err(_) => {
                let _ = json_error(stream, 400, "invalid json");
                None
            }
        }
    }

    /// M3-C：创建/调整租户订阅并写入账单事件。
    fn admin_save_subscription(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let Some(body) = Self::admin_json_body(stream, req) else {
            return Ok(());
        };
        let tenant_id = match self.admin_body_tenant(&body, principal) {
            Ok(t) => t,
            Err(msg) => return json_error(stream, 403, msg),
        };
        let store = self.store.as_ref();
        if store.get_tenant(tenant_id).map_err(|e| e.to_string()).is_err() {
            return json_error(stream, 404, "tenant not found");
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let old = match store.get_subscription(tenant_id) {
            Ok(s) => s,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let plan = body.get("plan").and_then(Value::as_str).unwrap_or(&old.plan);
        if !matches!(plan, "free" | "pro" | "enterprise") {
            return json_error(stream, 400, "invalid plan");
        }
        let status = body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or(&old.status);
        if !valid_status(status) {
            return json_error(stream, 400, "invalid subscription status");
        }
        let days = body
            .get("days")
            .and_then(Value::as_i64)
            .unwrap_or(30)
            .clamp(1, 3650);
        let price = body
            .get("price_micros_per_month")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| default_price_micros(plan))
            .max(0);
        let mut sub = Subscription {
            tenant_id: tenant_id.into(),
            plan: plan.into(),
            status: status.into(),
            price_micros_per_month: price,
            started_ms: old.started_ms,
            current_period_start_ms: now,
            current_period_end_ms: now + days * DAY_MS,
            cancel_at_period_end: body
                .get("cancel_at_period_end")
                .and_then(Value::as_bool)
                .unwrap_or(old.cancel_at_period_end),
            renewed_count: old.renewed_count,
            updated_ms: now,
        };
        if old.started_ms == 0 {
            sub.started_ms = now;
        }
        let event = body
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or(match status {
                SUB_PAST_DUE => EVENT_PAST_DUE,
                SUB_CANCELED => EVENT_CANCELED,
                SUB_ACTIVE if old.status == SUB_TRIAL => EVENT_ACTIVATED,
                SUB_TRIAL => EVENT_TRIAL_STARTED,
                _ => EVENT_PLAN_CHANGED,
            })
            .to_owned();
        let detail = body.get("detail").and_then(Value::as_str).unwrap_or("");
        match store.save_subscription(&sub, &event, &old.plan, detail) {
            Ok(()) => {
                self.audit(
                    principal,
                    tenant_id,
                    "subscription.save",
                    "subscription",
                    tenant_id,
                    json!({"plan": sub.plan, "status": sub.status, "event": event}),
                );
                write_json(stream, 200, &json!({"subscription": sub, "event": event}))
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// M3-C：续费，周期从当前期末（过期则从当前时间）顺延并递增 `renewed_count`。
    fn admin_renew_subscription(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let Some(body) = Self::admin_json_body(stream, req) else {
            return Ok(());
        };
        let tenant_id = match self.admin_body_tenant(&body, principal) {
            Ok(t) => t,
            Err(msg) => return json_error(stream, 403, msg),
        };
        let store = self.store.as_ref();
        let old = match store.get_subscription(tenant_id) {
            Ok(s) => s,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        if old.status == SUB_CANCELED && !old.cancel_at_period_end {
            return json_error(stream, 400, "subscription canceled");
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let days = body
            .get("days")
            .and_then(Value::as_i64)
            .unwrap_or(30)
            .clamp(1, 3650);
        let base = old.current_period_end_ms.max(now);
        let mut sub = old.clone();
        sub.status = SUB_ACTIVE.into();
        sub.cancel_at_period_end = false;
        sub.current_period_start_ms = now;
        sub.current_period_end_ms = base + days * DAY_MS;
        sub.renewed_count += 1;
        sub.updated_ms = now;
        let detail = body.get("detail").and_then(Value::as_str).unwrap_or("manual");
        match store.save_subscription(&sub, EVENT_RENEWED, &old.plan, detail) {
            Ok(()) => {
                self.audit(
                    principal,
                    tenant_id,
                    "subscription.renew",
                    "subscription",
                    tenant_id,
                    json!({"days": days, "renewed_count": sub.renewed_count}),
                );
                write_json(stream, 200, &json!({"subscription": sub}))
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// M3-C：取消订阅；`immediately=true` 立即降级到 free，否则期末生效。
    fn admin_cancel_subscription(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let Some(body) = Self::admin_json_body(stream, req) else {
            return Ok(());
        };
        let tenant_id = match self.admin_body_tenant(&body, principal) {
            Ok(t) => t,
            Err(msg) => return json_error(stream, 403, msg),
        };
        let store = self.store.as_ref();
        let old = match store.get_subscription(tenant_id) {
            Ok(s) => s,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let immediately = body.get("immediately").and_then(Value::as_bool).unwrap_or(false);
        let mut sub = old.clone();
        sub.updated_ms = now;
        sub.cancel_at_period_end = !immediately;
        let event = if immediately {
            sub.status = SUB_CANCELED.into();
            EVENT_CANCELED
        } else {
            "cancel_scheduled"
        };
        let detail = body.get("detail").and_then(Value::as_str).unwrap_or("");
        match store.save_subscription(&sub, event, &old.plan, detail) {
            Ok(()) => {
                self.audit(
                    principal,
                    tenant_id,
                    "subscription.cancel",
                    "subscription",
                    tenant_id,
                    json!({"immediately": immediately, "event": event}),
                );
                write_json(stream, 200, &json!({"subscription": sub, "event": event}))
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// M3-C：标记欠费，配额立即降级到 free 但保留订阅档位供补缴恢复。
    fn admin_mark_past_due(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let Some(body) = Self::admin_json_body(stream, req) else {
            return Ok(());
        };
        let tenant_id = match self.admin_body_tenant(&body, principal) {
            Ok(t) => t,
            Err(msg) => return json_error(stream, 403, msg),
        };
        let store = self.store.as_ref();
        let old = match store.get_subscription(tenant_id) {
            Ok(s) => s,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut sub = old.clone();
        sub.status = SUB_PAST_DUE.into();
        sub.updated_ms = now;
        let detail = body.get("detail").and_then(Value::as_str).unwrap_or("payment failed");
        match store.save_subscription(&sub, EVENT_PAST_DUE, &old.plan, detail) {
            Ok(()) => {
                self.audit(
                    principal,
                    tenant_id,
                    "subscription.mark_past_due",
                    "subscription",
                    tenant_id,
                    json!({"from_plan": old.plan, "detail": detail}),
                );
                write_json(stream, 200, &json!({"subscription": sub}))
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// M5-A：Prometheus 文本指标（需 owner/admin Bearer 令牌；不受租户限流影响）。
    fn metrics_text(&self, stream: &mut TcpStream) -> std::io::Result<()> {
        let now = now_ms();
        let schema_version = self.store.user_version().unwrap_or(0);
        let tenants_total = self.store.list_tenants().map(|t| t.len()).unwrap_or(0);
        let tokens = self.store.list_tokens(None).unwrap_or_default();
        let active_tokens = tokens.iter().filter(|t| t.revoked_ms.is_none()).count();
        let expired_tokens = tokens
            .iter()
            .filter(|t| t.expires_ms.is_some_and(|end| end <= now))
            .count();
        let audit_total = self.store.admin_audit_count(None).unwrap_or(0);
        let alert_rules = self.store.list_alert_rules().map(|r| r.len() as i64).unwrap_or(0);
        let alert_events = self.store.alert_events_count().unwrap_or(0);
        let alert_silences = self.store.list_alert_silences().map(|r| r.len() as i64).unwrap_or(0);
        let delivery_stats: AlertDeliveryStats = self.store.alert_deliveries_stats().unwrap_or_default();
        let (day, _) = utc_day_month();
        let usage = self.store.usage_window_all(&day).unwrap_or_default();
        let subscriptions = self.store.metrics_snapshot().ok();
        let status_counts = self.status_counts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let recent_len = self.recent_requests.lock().unwrap_or_else(|e| e.into_inner()).len();

        let mut out = String::new();
        out.push_str("# HELP nexus_server_info Server identity and schema version.\n");
        out.push_str("# TYPE nexus_server_info gauge\n");
        out.push_str(&format!(
            "nexus_server_info{{service=\"{}\",schema_version=\"{schema_version}\"}} 1\n",
            metric_label(self.service)
        ));
        for (help, name, value) in [
            ("Uptime in milliseconds.", "nexus_server_uptime_ms", (now - self.started_ms).max(0)),
            ("Authorized requests processed.", "nexus_server_requests_total", self.requests_total.load(Ordering::Relaxed)),
            ("Requests rejected by tenant rate limiter.", "nexus_server_requests_limited_total", self.requests_limited.load(Ordering::Relaxed)),
            ("Due subscriptions settled since boot.", "nexus_server_settled_subscriptions_total", self.settled_total.load(Ordering::Relaxed)),
            ("Configured per-tenant rate limit.", "nexus_server_rate_limit_per_min", self.rate_limit_per_min),
            ("Total tenants.", "nexus_server_tenants_total", tenants_total as i64),
            ("Total API tokens.", "nexus_server_tokens_total", tokens.len() as i64),
            ("Active API tokens.", "nexus_server_tokens_active", active_tokens as i64),
            ("Expired API tokens.", "nexus_server_tokens_expired", expired_tokens as i64),
            ("Admin audit entries.", "nexus_server_admin_audit_total", audit_total),
            ("Configured alert rules.", "nexus_server_alert_rules_total", alert_rules),
            ("Triggered alert events.", "nexus_server_alert_events_total", alert_events),
            ("Global alert webhook configured.", "nexus_server_alert_webhook_configured", i64::from(!self.alert_webhook.is_empty())),
            ("Configured alert silence windows.", "nexus_server_alert_silences_total", alert_silences),
            ("Pending webhook delivery retries.", "nexus_server_alert_deliveries_pending", delivery_stats.pending),
            ("Exhausted webhook deliveries.", "nexus_server_alert_deliveries_exhausted", delivery_stats.exhausted),
            ("Recent request ring buffer length.", "nexus_server_recent_requests", recent_len as i64),
            ("Tasks recorded today.", "nexus_server_usage_tasks_today", usage.tasks),
            ("Tokens in recorded today.", "nexus_server_usage_tokens_in_today", usage.tokens_in),
            ("Tokens out recorded today.", "nexus_server_usage_tokens_out_today", usage.tokens_out),
            ("Cost micros recorded today.", "nexus_server_usage_cost_micros_today", usage.cost_micros),
        ] {
            out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"));
        }
        out.push_str("# HELP nexus_server_http_requests_total Requests by HTTP status class.\n");
        out.push_str("# TYPE nexus_server_http_requests_total counter\n");
        for (class, count) in &status_counts {
            out.push_str(&format!(
                "nexus_server_http_requests_total{{status=\"{class}xx\"}} {count}\n"
            ));
        }
        if let Some(subs) = subscriptions {
            out.push_str("# HELP nexus_server_subscriptions Subscriptions by status.\n");
            out.push_str("# TYPE nexus_server_subscriptions gauge\n");
            for (status, count) in [
                ("trial", subs.trial),
                ("active", subs.active),
                ("past_due", subs.past_due),
                ("canceled", subs.canceled),
            ] {
                out.push_str(&format!("nexus_server_subscriptions{{status=\"{status}\"}} {count}\n"));
            }
        }
        write_response(stream, 200, "text/plain; version=0.0.4; charset=utf-8", out.as_bytes())
    }

    /// M5-B：最近请求环形缓冲诊断（owner 全平台，admin 本租户；限流时仍可用）。
    fn admin_requests(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let tenant_id = match self.admin_scope_tenant(req, principal) {
            Ok(t) => t,
            Err(msg) => return json_error(stream, 403, msg),
        };
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100)
            .clamp(1, MAX_RECENT_REQUESTS);
        let status = req.query("status").and_then(|v| v.parse::<u16>().ok());
        let recent = self.recent_requests.lock().unwrap_or_else(|e| e.into_inner());
        let entries: Vec<&RequestRecord> = recent
            .iter()
            .rev()
            .filter(|r| tenant_id.is_none() || r.tenant_id == tenant_id.unwrap_or(""))
            .filter(|r| status.is_none() || r.status == status.unwrap_or(0))
            .take(limit)
            .collect();
        write_json(
            stream,
            200,
            &json!({"count": entries.len(), "buffer_capacity": MAX_RECENT_REQUESTS, "entries": entries}),
        )
    }

    /// M6-B：owner 独占门禁（告警配置与历史事件属平台级运维面）。
    fn require_owner(&self, stream: &mut TcpStream, principal: &AuthPrincipal) -> bool {
        if principal.role == ROLE_OWNER {
            true
        } else {
            let _ = json_error(stream, 403, "owner role required");
            false
        }
    }

    fn alert_sample(&self) -> AlertSample {
        let now = now_ms();
        let tokens = self.store.list_tokens(None).unwrap_or_default();
        let expired_tokens = tokens
            .iter()
            .filter(|t| t.expires_ms.is_some_and(|end| end <= now))
            .count() as f64;
        let past_due = self.store.metrics_snapshot().ok().map(|s| s.past_due as f64).unwrap_or(0.0);
        let pending_approvals = self.store.list_pending_approvals().map(|v| v.len() as f64).unwrap_or(0.0);
        let status_counts = self.status_counts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let recent_usage = self.recent_requests.lock().unwrap_or_else(|e| e.into_inner()).len() as f64;
        AlertSample {
            rate_limited_total: self.requests_limited.load(Ordering::Relaxed) as f64,
            http_5xx_total: status_counts.get("5xx").copied().unwrap_or(0) as f64,
            expired_tokens,
            past_due_subscriptions: past_due,
            pending_approvals,
            recent_buffer_usage: recent_usage,
        }
    }

    /// 请求节流评估（60s），避免每次请求都扫规则与冷却窗口。
    fn maybe_evaluate_alerts(&self, throttled: bool) {
        let now = now_ms();
        let last = self.last_alert_ms.load(Ordering::Relaxed);
        if throttled && now.saturating_sub(last) < ALERT_INTERVAL_MS {
            return;
        }
        if self
            .last_alert_ms
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        if let Err(e) = self.evaluate_alerts_now() {
            eprintln!("[{}] alert evaluation failed: {e}", self.service);
        }
        if let Err(e) = self.retry_due_deliveries() {
            eprintln!("[{}] alert delivery retry failed: {e}", self.service);
        }
    }

    /// M7-B：失败 Webhook 投递重试（30s 请求节流，60s 评估时也会顺带执行）。
    fn maybe_retry_deliveries(&self) {
        let now = now_ms();
        let last = self.last_delivery_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < DELIVERY_RETRY_INTERVAL_MS {
            return;
        }
        if self
            .last_delivery_ms
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        if let Err(e) = self.retry_due_deliveries() {
            eprintln!("[{}] alert delivery retry failed: {e}", self.service);
        }
    }

    /// 返回 `(triggered, silenced)`：实际触发数与被维护静默窗口抑制的规则数。
    fn evaluate_alerts_now(&self) -> std::result::Result<(usize, usize), String> {
        let rules = self.store.list_alert_rules().map_err(|e| e.to_string())?;
        let sample = self.alert_sample();
        let now = now_ms();
        let mut triggered = 0;
        let mut silenced = 0;
        for rule in rules {
            if !rule.enabled {
                continue;
            }
            let Some(value) = sample.value_for(&rule.metric) else {
                continue;
            };
            if value < rule.threshold {
                continue;
            }
            if let Some(silence) = self
                .store
                .active_alert_silence(&rule.id, now)
                .map_err(|e| e.to_string())?
            {
                silenced += 1;
                eprintln!("[{}] alert suppressed by silence {}: {}", self.service, silence.id, rule.id);
                continue;
            }
            let severity = if value >= rule.threshold * 2.0 && rule.threshold > 0.0 {
                "critical"
            } else {
                "warning"
            };
            let message = format!("{}: {} >= {}", rule.name, value, rule.threshold);
            let detail = json!({"service": self.service, "metric": rule.metric, "value": value});
            let Some(event) = self
                .store
                .try_reserve_alert(&rule, value, severity, &message, &detail)
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let url = if rule.webhook_url.is_empty() {
                self.alert_webhook.as_str()
            } else {
                rule.webhook_url.as_str()
            };
            let status = post_webhook(url, &event);
            if let Err(e) = self.store.set_alert_webhook_status(event.seq, status) {
                eprintln!("[{}] record alert webhook status failed: {e}", self.service);
            }
            // M7-B：投递失败进入持久化重试队列，按指数退避补投，不丢告警。
            if status != 0 && !(200..300).contains(&status)
                && let Err(e) = self.store.enqueue_alert_delivery(
                    event.seq,
                    url,
                    &alert_payload(&event),
                    DELIVERY_BACKOFF_BASE_MS,
                    DEFAULT_MAX_DELIVERY_ATTEMPTS,
                )
            {
                eprintln!("[{}] enqueue alert delivery failed: {e}", self.service);
            }
            triggered += 1;
        }
        Ok((triggered, silenced))
    }

    /// 处理到期的失败投递；成功即出队并回填事件状态，失败按 2^attempts 退避。
    fn retry_due_deliveries(&self) -> std::result::Result<usize, String> {
        let now = now_ms();
        let due = self
            .store
            .list_due_alert_deliveries(now, 20)
            .map_err(|e| e.to_string())?;
        let mut processed = 0;
        for delivery in due {
            let status = post_payload(&delivery.url, &delivery.payload, "nexus.alert");
            if (200..300).contains(&status) {
                self.store
                    .set_alert_webhook_status(delivery.event_seq, status)
                    .map_err(|e| e.to_string())?;
                self.store
                    .complete_alert_delivery(delivery.seq)
                    .map_err(|e| e.to_string())?;
            } else {
                let factor = 1i64 << (delivery.attempts.clamp(0, 6) as u32);
                let delay = DELIVERY_BACKOFF_BASE_MS
                    .saturating_mul(factor)
                    .min(30 * 60 * 1000);
                let err = if status < 0 {
                    "connection failed".to_owned()
                } else {
                    format!("HTTP {status}")
                };
                self.store
                    .record_alert_delivery_attempt(delivery.seq, status, now.saturating_add(delay), &err)
                    .map_err(|e| e.to_string())?;
            }
            processed += 1;
        }
        Ok(processed)
    }

    fn admin_alert_rules(&self, stream: &mut TcpStream, principal: &AuthPrincipal) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        match self.store.list_alert_rules() {
            Ok(rules) => write_json(stream, 200, &json!({"count": rules.len(), "rules": rules})),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn admin_save_alert_rule(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => return json_error(stream, 400, "invalid JSON body"),
        };
        let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
        let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim();
        let metric = body.get("metric").and_then(Value::as_str).unwrap_or("");
        let threshold = body.get("threshold").and_then(Value::as_f64).unwrap_or(-1.0);
        let cooldown_sec = body.get("cooldown_sec").and_then(Value::as_i64).unwrap_or(300);
        let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let webhook_url = body.get("webhook_url").and_then(Value::as_str).unwrap_or("").trim();
        if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return json_error(stream, 400, "invalid rule id");
        }
        if name.is_empty() || name.len() > 120 || !valid_alert_metric(metric) {
            return json_error(stream, 400, "invalid rule name or metric");
        }
        if !threshold.is_finite() || threshold < 0.0 || !(1..=86_400).contains(&cooldown_sec) {
            return json_error(stream, 400, "invalid threshold or cooldown_sec");
        }
        if !webhook_url.is_empty() && !valid_webhook_url(webhook_url) {
            return json_error(stream, 400, "invalid webhook_url (expect http://host[:port][/path])");
        }
        match self.store.save_alert_rule(AlertRuleInput {
            id: id.to_owned(),
            name: name.to_owned(),
            metric: metric.to_owned(),
            threshold,
            cooldown_sec,
            enabled,
            webhook_url: webhook_url.to_owned(),
        }) {
            Ok(rule) => {
                self.audit(principal, &principal.tenant_id, "alert_rule.save", "alert_rule", id, json!({"metric": metric}));
                write_json(stream, 200, &json!({"rule": rule}))
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn admin_delete_alert_rule(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => return json_error(stream, 400, "invalid JSON body"),
        };
        let Some(id) = body.get("id").and_then(Value::as_str) else {
            return json_error(stream, 400, "id required");
        };
        match self.store.delete_alert_rule(id) {
            Ok(true) => {
                self.audit(principal, &principal.tenant_id, "alert_rule.delete", "alert_rule", id, json!({}));
                write_json(stream, 200, &json!({"ok": true, "id": id}))
            }
            Ok(false) => json_error(stream, 404, "alert rule not found"),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn admin_alert_events(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let limit = req.query("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100);
        match self.store.list_alert_events(req.query("rule_id"), limit) {
            Ok(events) => write_json(stream, 200, &json!({"count": events.len(), "events": events})),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn admin_evaluate_alerts(&self, stream: &mut TcpStream, principal: &AuthPrincipal) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let last = now_ms();
        self.last_alert_ms.store(last, Ordering::Relaxed);
        match self.evaluate_alerts_now() {
            Ok((triggered, silenced)) => match self.store.list_alert_events(None, 20) {
                Ok(events) => write_json(stream, 200, &json!({"ok": true, "triggered": triggered, "silenced": silenced, "events": events})),
                Err(e) => json_error(stream, 500, &e.to_string()),
            },
            Err(e) => json_error(stream, 500, &e),
        }
    }

    fn admin_test_alert_webhook(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
        let url = body.get("webhook_url").and_then(Value::as_str).unwrap_or("");
        let url = if url.is_empty() { self.alert_webhook.as_str() } else { url };
        if url.is_empty() {
            return json_error(stream, 400, "no webhook configured (--alert-webhook or webhook_url)");
        }
        if !valid_webhook_url(url) {
            return json_error(stream, 400, "invalid webhook_url");
        }
        let status = post_test_webhook(url);
        let ok = (200..300).contains(&status);
        write_json(stream, if ok { 200 } else { 502 }, &json!({"ok": ok, "status": status}))
    }

    /// M7-B：owner 查询维护静默窗口。
    fn admin_alert_silences(&self, stream: &mut TcpStream, principal: &AuthPrincipal) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        match self.store.list_alert_silences() {
            Ok(silences) => write_json(stream, 200, &json!({"count": silences.len(), "silences": silences})),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// M7-B：owner 保存静默窗口（`rule_id` 为空表示全平台）。
    fn admin_save_alert_silence(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => return json_error(stream, 400, "invalid JSON body"),
        };
        let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
        let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim();
        let rule_id = body.get("rule_id").and_then(Value::as_str).unwrap_or("").trim();
        let starts_ms = body.get("starts_ms").and_then(Value::as_i64).unwrap_or(-1);
        let ends_ms = body.get("ends_ms").and_then(Value::as_i64).unwrap_or(-1);
        let reason = body.get("reason").and_then(Value::as_str).unwrap_or("").trim();
        let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return json_error(stream, 400, "invalid silence id");
        }
        if name.is_empty() || name.len() > 120 || reason.len() > 500 || rule_id.len() > 64 {
            return json_error(stream, 400, "invalid silence name, reason or rule_id");
        }
        if starts_ms < 0 || ends_ms <= starts_ms || ends_ms.saturating_sub(starts_ms) > 30 * DAY_MS {
            return json_error(stream, 400, "invalid silence window (max 30 days)");
        }
        match self.store.save_alert_silence(AlertSilenceInput {
            id: id.to_owned(),
            name: name.to_owned(),
            rule_id: rule_id.to_owned(),
            starts_ms,
            ends_ms,
            reason: reason.to_owned(),
            enabled,
        }) {
            Ok(silence) => {
                self.audit(principal, &principal.tenant_id, "alert_silence.save", "alert_silence", id, json!({"rule_id": rule_id}));
                write_json(stream, 200, &json!({"silence": silence}))
            }
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    fn admin_delete_alert_silence(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => return json_error(stream, 400, "invalid JSON body"),
        };
        let Some(id) = body.get("id").and_then(Value::as_str) else {
            return json_error(stream, 400, "id required");
        };
        match self.store.delete_alert_silence(id) {
            Ok(true) => {
                self.audit(principal, &principal.tenant_id, "alert_silence.delete", "alert_silence", id, json!({}));
                write_json(stream, 200, &json!({"ok": true, "id": id}))
            }
            Ok(false) => json_error(stream, 404, "alert silence not found"),
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// M7-B：owner 查看失败 Webhook 重试队列。
    fn admin_alert_deliveries(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let limit = req.query("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100);
        match self.store.list_alert_deliveries(req.query("status"), limit) {
            Ok(deliveries) => match self.store.alert_deliveries_stats() {
                Ok(stats) => write_json(stream, 200, &json!({"count": deliveries.len(), "stats": stats, "deliveries": deliveries})),
                Err(e) => json_error(stream, 500, &e.to_string()),
            },
            Err(e) => json_error(stream, 500, &e.to_string()),
        }
    }

    /// M7-B：owner 手动触发重试；可指定 `seq` 重置单条退避并立即补投。
    fn admin_retry_alert_deliveries(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
        let mut reset = 0;
        if let Some(seq) = body.get("seq").and_then(Value::as_i64) {
            if let Err(e) = self.store.reset_alert_delivery_for_retry(seq) {
                return json_error(stream, 500, &e.to_string());
            }
            reset = 1;
        } else if body.get("all").and_then(Value::as_bool).unwrap_or(false)
            && let Ok(due) = self.store.list_due_alert_deliveries(now_ms(), 100)
        {
            for delivery in due {
                if self.store.reset_alert_delivery_for_retry(delivery.seq).unwrap_or(false) {
                    reset += 1;
                }
            }
        }
        match self.retry_due_deliveries() {
            Ok(processed) => {
                self.audit(principal, &principal.tenant_id, "alert_delivery.retry", "alert_delivery", "", json!({"reset": reset, "processed": processed}));
                write_json(stream, 200, &json!({"ok": true, "reset": reset, "processed": processed}))
            }
            Err(e) => json_error(stream, 500, &e),
        }
    }

    /// M3-D3：运行态诊断（鉴权后可用；限流时不拦截，便于排查）。
    fn admin_health(&self, stream: &mut TcpStream) -> std::io::Result<()> {
        let now = now_ms();
        let tenants_total = self.store.list_tenants().map(|t| t.len() as i64).unwrap_or(0);
        let subscriptions = self.store.metrics_snapshot().ok();
        let status_counts = self.status_counts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let recent_requests = self
            .recent_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        write_json(
            stream,
            200,
            &json!({
                "ok": true,
                "kernel_alive": true,
                "service": self.service,
                "schema_version": self.store.user_version().unwrap_or(0),
                "uptime_ms": (now - self.started_ms).max(0),
                "multi_tenant": self.multi_tenant,
                "rate_limit_per_min": self.rate_limit_per_min,
                "token_ttl_days": self.token_ttl_days,
                "requests_total": self.requests_total.load(Ordering::Relaxed),
                "requests_limited": self.requests_limited.load(Ordering::Relaxed),
                "status_counts": status_counts,
                "recent_requests": recent_requests,
                "alert_rules": self.store.list_alert_rules().map(|r| r.len() as i64).unwrap_or(0),
                "alert_events": self.store.alert_events_count().unwrap_or(0),
                "alert_webhook_configured": !self.alert_webhook.is_empty(),
                "alert_silences": self.store.list_alert_silences().map(|r| r.len() as i64).unwrap_or(0),
                "alert_deliveries_pending": self.store.alert_deliveries_stats().map(|s| s.pending).unwrap_or(0),
                "alert_deliveries_exhausted": self.store.alert_deliveries_stats().map(|s| s.exhausted).unwrap_or(0),
                "settled_total": self.settled_total.load(Ordering::Relaxed),
                "last_settle_ms": self.last_settle_ms.load(Ordering::Relaxed),
                "tenants_total": tenants_total,
                "subscriptions": subscriptions,
            }),
        )
    }

    /// M3-D2：账单明细 CSV 导出（UTF-8 BOM，Excel 直接打开不乱码）。
    /// owner 可跨租户，普通 admin 仅限本租户；复用 `usage_entries`。
    fn admin_billing_export(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let (_, month) = utc_day_month();
        let period = req.query("period").unwrap_or(&month);
        let is_period = |p: &str| {
            p.len() == 7
                && p.as_bytes()[4] == b'-'
                && p.bytes()
                    .enumerate()
                    .all(|(i, b)| b.is_ascii_digit() || i == 4)
                && matches!(&p[5..7], "01" | "02" | "03" | "04" | "05" | "06" | "07" | "08" | "09" | "10" | "11" | "12")
        };
        if !is_period(period) {
            return json_error(stream, 400, "period must be YYYY-MM");
        }
        let tenant_id = match self.admin_scope_tenant(req, principal) {
            Ok(Some(t)) => t,
            Ok(None) => &principal.tenant_id,
            Err(msg) => return json_error(stream, 403, msg),
        };
        let entries = match self.store.usage_entries(tenant_id, period, 100_000) {
            Ok(rows) => rows,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let mut csv = String::from("\u{feff}");
        csv.push_str("day,task_code,tokens_in,tokens_out,cost_micros,recorded_ms\r\n");
        for entry in entries {
            csv.push_str(&format!(
                "{},{},{},{},{},{}\r\n",
                csv_text(&entry.day),
                csv_text(&entry.task_code),
                entry.tokens_in,
                entry.tokens_out,
                entry.cost_micros,
                entry.recorded_ms,
            ));
        }
        let extra = format!(
            "Content-Disposition: attachment; filename=\"billing-{period}-{}.csv\"\r\n",
            csv_text(tenant_id)
        );
        write_response_with(
            stream,
            200,
            "text/csv; charset=utf-8",
            csv.as_bytes(),
            &extra,
        )
    }

    /// M7-C：管理审计合规 CSV 导出（UTF-8 BOM、公式注入转义）。
    /// owner 可导出全平台或指定租户，普通 admin 仅限本租户。
    fn admin_audit_export(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let scope = match self.admin_scope_tenant(req, principal) {
            Ok(scope) => scope,
            Err(msg) => return json_error(stream, 403, msg),
        };
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(1000)
            .clamp(1, 50_000);
        let before_seq = req.query("before_seq").and_then(|v| v.parse::<i64>().ok());
        let entries = match self
            .store
            .export_admin_audit(scope, req.query("action"), before_seq, limit)
        {
            Ok(rows) => rows,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let mut csv = String::from("\u{feff}");
        csv.push_str(
            "seq,ts_ms,actor_user_id,actor_username,actor_role,tenant_id,action,target_type,target_id,detail_json\r\n",
        );
        for e in &entries {
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{}\r\n",
                e.seq,
                e.ts_ms,
                csv_text(&e.actor_user_id),
                csv_text(&e.actor_username),
                csv_text(&e.actor_role),
                csv_text(&e.tenant_id),
                csv_text(&e.action),
                csv_text(&e.target_type),
                csv_text(&e.target_id),
                csv_text(&e.detail.to_string()),
            ));
        }
        let (day, _) = utc_day_month();
        let scope_name = scope.unwrap_or("all");
        self.audit(
            principal,
            &principal.tenant_id,
            "audit.export",
            "audit",
            scope_name,
            json!({"scope_tenant": scope_name, "count": entries.len()}),
        );
        let extra = format!(
            "Content-Disposition: attachment; filename=\"admin-audit-{}-{}.csv\"\r\n",
            csv_text(scope_name),
            csv_text(&day)
        );
        write_response_with(
            stream,
            200,
            "text/csv; charset=utf-8",
            csv.as_bytes(),
            &extra,
        )
    }

    /// M7-C：告警事件合规 CSV 导出（owner 独占，UTF-8 BOM + 公式注入转义）。
    fn admin_alert_events_export(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        if !self.require_owner(stream, principal) {
            return Ok(());
        }
        let limit = req
            .query("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1000)
            .clamp(1, 50_000);
        let events = match self.store.export_alert_events(req.query("rule_id"), limit) {
            Ok(rows) => rows,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let mut csv = String::from("\u{feff}");
        csv.push_str(
            "seq,ts_ms,rule_id,rule_name,metric,value,threshold,severity,message,webhook_status,detail_json\r\n",
        );
        for e in &events {
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{}\r\n",
                e.seq,
                e.ts_ms,
                csv_text(&e.rule_id),
                csv_text(&e.rule_name),
                csv_text(&e.metric),
                e.value,
                e.threshold,
                csv_text(&e.severity),
                csv_text(&e.message),
                e.webhook_status,
                csv_text(&e.detail.to_string()),
            ));
        }
        self.audit(
            principal,
            &principal.tenant_id,
            "alerts.events.export",
            "alert_events",
            "",
            json!({"count": events.len(), "rule_id": req.query("rule_id")}),
        );
        let (day, _) = utc_day_month();
        let extra = format!(
            "Content-Disposition: attachment; filename=\"alert-events-{day}.csv\"\r\n"
        );
        write_response_with(
            stream,
            200,
            "text/csv; charset=utf-8",
            csv.as_bytes(),
            &extra,
        )
    }

    /// M3-B 账单与配额使用率：`?period=YYYY-MM`（默认当月）。
    fn admin_billing(
        &self,
        stream: &mut TcpStream,
        req: &Request,
        principal: &AuthPrincipal,
    ) -> std::io::Result<()> {
        let (day, month) = utc_day_month();
        let period = req.query("period").unwrap_or(&month);
        if period.len() != 7
            || period.as_bytes()[4] != b'-'
            || !period.bytes().enumerate().all(|(i, b)| b.is_ascii_digit() || i == 4)
            || !matches!(
                &period[5..7],
                "01" | "02" | "03" | "04" | "05" | "06" | "07" | "08" | "09" | "10" | "11" | "12"
            )
        {
            return json_error(stream, 400, "period must be YYYY-MM");
        }
        let tenant_id = match self.admin_scope_tenant(req, principal) {
            Ok(Some(t)) => t.to_owned(),
            Ok(None) => principal.tenant_id.clone(),
            Err(msg) => return json_error(stream, 403, msg),
        };
        let store = self.store.as_ref();
        let effective_plan = if self.multi_tenant {
            match store.effective_plan(&tenant_id) {
                Ok(p) => p,
                Err(e) => return json_error(stream, 500, &e.to_string()),
            }
        } else {
            principal.plan.clone()
        };
        let quota = match store.get_quota(&effective_plan) {
            Ok(q) => q,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let today = match store.usage_window(&tenant_id, &day) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let selected = match store.usage_window(&tenant_id, period) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        let entries = match store.usage_entries(&tenant_id, period, 1000) {
            Ok(v) => v,
            Err(e) => return json_error(stream, 500, &e.to_string()),
        };
        write_json(
            stream,
            200,
            &json!({
                "scope": "tenant",
                "tenant_id": tenant_id,
                "plan": principal.plan,
                "effective_plan": effective_plan,
                "period": period,
                "quota": quota,
                "today": today,
                "month": selected,
                "entries": entries,
            }),
        )
    }

    /// SSE 事件流：把 `audit_log` 增量包装为 EVENT/v1 帧推送。客户端断开即退出。
    fn stream_events(&self, stream: &mut TcpStream, code: &str, mut after: i64) -> std::io::Result<()> {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let rid = with_request_ctx(|ctx| ctx.id.clone());
        let rid_header = if rid.is_empty() {
            String::new()
        } else {
            format!("X-Request-Id: {}\r\n", sanitize_header_value(&rid))
        };
        stream.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n{rid_header}\r\n").as_bytes(),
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
