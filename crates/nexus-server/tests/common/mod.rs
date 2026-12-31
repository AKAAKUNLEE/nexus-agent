//! 测试公共设施（nexus-server）：mock HTTP 服务器 + 临时工作区 + 任务卡/审计辅助
//! + [`Session`] 装配器。复制自 nexus-runtime/tests/common（零新依赖约定）。

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nexus_model::{LocalCfg, ModelConfig, PriceTable, Router};
use nexus_protocol::{
    ApprovalPolicy, Budget, Constraints, PROTOCOL_VERSION, Privacy, Role, SubTask, TaskCard,
};
use nexus_runtime::{ApprovalGate, RoleTable, Runtime, RuntimeConfig};
use nexus_server::mcp::{ApprovalReply, InFrame, Session};
use nexus_store::Store;
use nexus_tools::{HostConfig, ToolHost};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Mock HTTP 服务器
// ---------------------------------------------------------------------------

/// 记录到的请求。
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    /// header 名一律小写。
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// 预置响应。
#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub content_type: String,
    pub body: String,
    /// 响应前延迟（模拟慢端点/超时场景）。
    pub delay: Duration,
}

impl MockResponse {
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json".to_owned(),
            body: body.into(),
            delay: Duration::ZERO,
        }
    }
}

/// 临时端口上的单线程 mock 服务器；Drop 时停线程并回收。
pub struct MockServer {
    pub url: String,
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    /// 启动服务器（bind 127.0.0.1:0 临时端口）。
    pub fn start(
        handler: impl Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("mock local addr").port();
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let reqs = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                // 先查停止标志：Drop 的唤醒连接不产生记录、不被处理。
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match stream {
                    Ok(stream) => {
                        // 单请求失败（如客户端超时断开）不影响后续请求。
                        let _ = handle_connection(stream, &handler, &reqs);
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://127.0.0.1:{port}"),
            port,
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    /// 已记录请求的快照（按到达顺序）。
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        // 唤醒阻塞中的 accept：连一次即返回，循环体看到停止标志后 break。
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    handler: &impl Fn(&RecordedRequest) -> MockResponse,
    requests: &Arc<Mutex<Vec<RecordedRequest>>>,
) -> std::io::Result<()> {
    // BufReader 可能把 body 前几个字节缓冲进来，body 必须从同一 reader 读。
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break; // header 结束
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let request = RecordedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    requests.lock().unwrap().push(request.clone());

    let response = handler(&request);
    if !response.delay.is_zero() {
        thread::sleep(response.delay);
    }
    write_response(&mut stream, &response)?;
    stream.flush()?;
    Ok(())
}

fn write_response(stream: &mut TcpStream, resp: &MockResponse) -> std::io::Result<()> {
    let reason = match resp.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        reason,
        resp.content_type,
        resp.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(resp.body.as_bytes())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 临时工作区守卫
// ---------------------------------------------------------------------------

static WS_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// 临时工作区：`temp_dir/nexus-t7-{tag}-{pid}-{n}`，Drop 时整体删除。
/// `root` 已 canonicalize（Windows 大小写/短路径归一），可直接作工作区根。
pub struct TempWorkspace {
    pub root: PathBuf,
}

impl TempWorkspace {
    pub fn new(tag: &str) -> Self {
        let n = WS_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let mut path = std::env::temp_dir();
        path.push(format!("nexus-t7-{tag}-{pid}-{n}"));
        std::fs::create_dir_all(&path).expect("create temp workspace");
        let root = path.canonicalize().expect("canonicalize temp workspace");
        Self { root }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---------------------------------------------------------------------------
// 模型配置 / Router 辅助
// ---------------------------------------------------------------------------

/// OpenAI 兼容单消息 completion 响应体。
pub fn chat_body(content: &str, tokens_in: u64, tokens_out: u64) -> String {
    json!({
        "model": "mock-model",
        "choices": [{
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": tokens_in, "completion_tokens": tokens_out}
    })
    .to_string()
}

/// 脚本化响应序列 handler：按请求序返回；耗尽后重复最后一个。
pub fn scripted(
    responses: Vec<MockResponse>,
) -> impl Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static {
    let idx = AtomicUsize::new(0);
    let responses = Arc::new(responses);
    move |_req: &RecordedRequest| match responses.len() {
        // 空脚本 = 不应发生请求的场景；命中即 500 暴露问题。
        0 => MockResponse::json(500, "unexpected model call: empty script"),
        n => responses[usize::min(idx.fetch_add(1, Ordering::Relaxed), n - 1)].clone(),
    }
}

/// 仅 local 层的模型配置，指向 mock 端点（OpenAI 兼容）。
pub fn local_config(base_url: &str) -> ModelConfig {
    ModelConfig {
        local: Some(LocalCfg {
            base_url: format!("{base_url}/v1"),
            api_key: None,
            model: Some("mock-model".to_owned()),
        }),
        byok: Vec::new(),
        platform: None,
        skipped: Vec::new(),
        prices: Vec::new(),
    }
}

/// 直连 mock 的 Router（无 store 审计、默认价目表 → 未收录模型 cost=0）。
pub fn router(config: &ModelConfig) -> Arc<Router> {
    Arc::new(Router::new(config, None, PriceTable::default()).expect("router with local tier"))
}

// ---------------------------------------------------------------------------
// Session 装配
// ---------------------------------------------------------------------------

/// 装配 MCP [`Session`]：内存库 + mock 模型 + 内置工具 + 指定门禁。
///
/// 返回 `(session, worker/通知帧接收端, 审批决定接收端)`——测试即宿主：
/// 从帧接收端读 worker 结果与审批通知，从决定接收端回送审批。
pub fn session(
    store: Arc<Store>,
    router: Arc<Router>,
    gate: Arc<dyn ApprovalGate>,
    workspace: &Path,
) -> (Session, Receiver<InFrame>, Receiver<ApprovalReply>) {
    session_with_config(store, router, gate, workspace, None)
}

/// [`session`] 的 config 路径注入版：设置视图类工具（config_get/config_set）
/// 的测试需要 Session 指向指定 `model.toml`；其余装配与 [`session`] 一致。
#[allow(clippy::too_many_arguments)]
pub fn session_with_config(
    store: Arc<Store>,
    router: Arc<Router>,
    gate: Arc<dyn ApprovalGate>,
    workspace: &Path,
    config_path: Option<PathBuf>,
) -> (Session, Receiver<InFrame>, Receiver<ApprovalReply>) {
    let (frame_tx, frame_rx) = channel();
    let (decision_tx, decision_rx) = channel();
    let tools = Arc::new(ToolHost::new(HostConfig::default()));
    let runtime = Arc::new(Runtime::new(
        store.clone(),
        router,
        tools.clone(),
        gate,
        RoleTable::new(),
        RuntimeConfig {
            workspace_root: workspace.to_path_buf(),
            ..Default::default()
        },
    ));
    let session = Session::new(store, runtime, tools, config_path, frame_tx, decision_tx);
    (session, frame_rx, decision_rx)
}

/// 一键装配：mock 端点 + 内存库 + 门禁 + 临时工作区。
pub fn harness(
    base_url: &str,
    gate: Arc<dyn ApprovalGate>,
    workspace: &TempWorkspace,
) -> (
    Session,
    Receiver<InFrame>,
    Receiver<ApprovalReply>,
    Arc<Store>,
) {
    let store = Arc::new(Store::open_in_memory().expect("in-memory store"));
    let router = router(&local_config(base_url));
    let (session, frame_rx, decision_rx) = session(store.clone(), router, gate, &workspace.root);
    (session, frame_rx, decision_rx, store)
}

// ---------------------------------------------------------------------------
// 任务卡构造辅助
// ---------------------------------------------------------------------------

pub fn subtask(id: &str, role: Role, depends_on: &[&str], input: &str, budget: Budget) -> SubTask {
    SubTask {
        id: id.to_owned(),
        role,
        depends_on: depends_on.iter().map(|s| (*s).to_owned()).collect(),
        input: input.to_owned(),
        budget,
    }
}

/// 最小任务卡：privacy=Local、默认约束。
pub fn card(code: &str, goal: &str, policy: ApprovalPolicy, dag: Vec<SubTask>) -> TaskCard {
    TaskCard {
        protocol_version: PROTOCOL_VERSION.to_owned(),
        code: code.to_owned(),
        goal: goal.to_owned(),
        dag,
        constraints: Constraints {
            privacy: Privacy::Local,
            ..Default::default()
        },
        approval_policy: policy,
        context_refs: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// 审计查询辅助
// ---------------------------------------------------------------------------

/// 指定任务的审计行（seq 升序）。
pub fn audit_entries(store: &Store, code: &str) -> Vec<nexus_store::AuditEntry> {
    store
        .query_audit(Some(code), None, 1000)
        .expect("query audit")
}

/// 指定任务的审计 kind 序列（含重复）。
pub fn audit_kinds(store: &Store, code: &str) -> Vec<String> {
    audit_entries(store, code)
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

/// 任务当前状态（`list_tasks` 摘要）。
pub fn task_status(store: &Store, code: &str) -> String {
    store
        .list_tasks(None)
        .expect("list tasks")
        .into_iter()
        .find(|t| t.code == code)
        .unwrap_or_else(|| panic!("task {code} not found"))
        .status
}

// ---------------------------------------------------------------------------
// 进程级测试辅助（spawn 真实 nexus-server 二进制）
// ---------------------------------------------------------------------------

/// 定位被测二进制（cargo 为集成测试注入 `CARGO_BIN_EXE_*`）。
pub fn kernel() -> std::process::Command {
    let bin = ["CARGO_BIN_EXE_nexus-server", "CARGO_BIN_EXE_nexus_server"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .next()
        .expect("cargo must set CARGO_BIN_EXE_* when running integration tests");
    let mut cmd = std::process::Command::new(bin);
    // 宿主环境若设了 NEXUS_* 也不应干扰测试（一律显式传参/环境变量）。
    cmd.env_remove("NEXUS_CONFIG")
        .env_remove("NEXUS_DB")
        .env_remove("NEXUS_WORKSPACE");
    cmd
}

/// 指向 mock 端点的临时模型配置。
pub fn write_config(dir: &Path, base_url: &str) -> PathBuf {
    let path = dir.join("model.toml");
    std::fs::write(
        &path,
        format!("[local]\nenabled = true\nbase_url = \"{base_url}/v1\"\nmodel = \"mock-model\"\n"),
    )
    .expect("write model config");
    path
}

/// 临时任务卡文件（单子任务、planner 角色、默认预算）。
pub fn write_card(dir: &Path, code: &str, policy: ApprovalPolicy) -> PathBuf {
    let card = card(
        code,
        "进程级冒烟",
        policy,
        vec![subtask(
            "s1",
            Role::Planner,
            &[],
            "写一份结论",
            Budget::default(),
        )],
    );
    let path = dir.join(format!("{code}.json"));
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&card).expect("card json"),
    )
    .expect("write card");
    path
}

/// 任务卡的 JSON 形态（进程内构造，免落盘）。
pub fn card_json(code: &str, policy: ApprovalPolicy) -> Value {
    serde_json::to_value(card(
        code,
        "进程级冒烟",
        policy,
        vec![subtask(
            "s1",
            Role::Planner,
            &[],
            "写一份结论",
            Budget::default(),
        )],
    ))
    .expect("card to json")
}
