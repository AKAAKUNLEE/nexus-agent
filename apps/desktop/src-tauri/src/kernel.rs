//! 常驻内核 stdio 会话（T8-D）。
//!
//! 壳与内核的唯一通道：spawn `nexus-server --mcp`，维护 NDJSON JSON-RPC 2.0
//! 多轮会话。读线程按 `id` 把应答路由回等待方，无 `id` 的通知
//! （`notifications/approval_request` 等）进通知队列——网关 `GET /state`
//! 取出（drain）供 UI 消费。壳不做任何编排，纯传输。
//!
//! 内核二进制解析顺序（便携原则：程序与数据同目录）：
//!   1. `NEXUS_KERNEL_BIN` 环境变量（显式覆盖，T7 spike 约定）
//!   2. 壳 exe 同目录的 `nexus-server{EXE_SUFFIX}`（sidecar / NSIS 安装目录）
//!   3. `cargo run -p nexus-server`（开发回退，要求 cargo 在 PATH）

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

/// 未消费通知的最大留存条数（超出丢弃最旧；UI 仍可靠工具拉取等价数据）。
const MAX_NOTIFICATIONS: usize = 200;

/// 缺省单次调用超时。`task_run` 等长任务应显式传更长的超时。
// 当前 bin 路径统一走显式超时的 `call_with_timeout`；常量与 `call`/`notify`
// 是会话公共面（测试与 T8-E 前端接入使用），不随 bin 可达性裁剪。
#[allow(dead_code)]
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// 内核会话调用失败。
#[derive(Debug)]
pub enum KernelError {
    /// 内核进程已退出或管道已断（含写侧失效）。
    Dead,
    /// 超时未应答。请求可能仍在内核内执行，调用方可稍后轮询状态。
    Timeout,
}

impl std::fmt::Display for KernelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KernelError::Dead => write!(f, "kernel process exited or pipe broken"),
            KernelError::Timeout => write!(f, "kernel call timed out"),
        }
    }
}

impl std::error::Error for KernelError {}

/// 常驻内核会话。克隆经由 `Arc<KernelSession>`；
/// 最后句柄丢弃时兜底回收子进程（[`KernelSession::reap_child`]）。
pub struct KernelSession {
    inner: Arc<Inner>,
}

struct Inner {
    /// stdin 写队列：`call`/`notify` 只入队，写线程消费——
    /// 内核不读时不会阻塞调用方（管道缓冲写满即挂起）。
    tx: Mutex<Sender<String>>,
    /// 在途请求：id → 应答等待方。读线程按 id 投递；EOF 时清空。
    pending: Mutex<HashMap<i64, Sender<Value>>>,
    next_id: AtomicI64,
    /// 未消费通知（`GET /state` drain）。
    notifications: Mutex<VecDeque<Value>>,
    dead: AtomicBool,
    /// 真实子进程句柄（`None` = 内存管道模式，供测试注入）。
    child: Mutex<Option<Child>>,
}

impl KernelSession {
    /// 按解析顺序拉起内核进程并建立会话。
    pub fn launch() -> Result<Arc<KernelSession>, String> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()));
        let mut cmd = kernel_command(exe_dir.as_deref());
        if let Some(dir) = &exe_dir {
            // 便携约定：内核的 Data/Config 相对其自身 exe 目录解析
            // （`EngineOptions::portable_defaults`），cwd 只影响工具沙箱工作区。
            cmd.current_dir(dir);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn kernel failed: {e}"))?;
        let stdout = child.stdout.take().ok_or("kernel stdout unavailable")?;
        let stdin = child.stdin.take().ok_or("kernel stdin unavailable")?;
        Ok(Self::from_io(
            Box::new(stdout),
            Box::new(stdin),
            Some(child),
        ))
    }

    /// 由任意读写半双工构造（测试用内存管道注入；生产走 [`KernelSession::launch`]）。
    pub fn from_io(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        child: Option<Child>,
    ) -> Arc<KernelSession> {
        let (tx, rx) = mpsc::channel::<String>();
        let inner = Arc::new(Inner {
            tx: Mutex::new(tx),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(0),
            notifications: Mutex::new(VecDeque::new()),
            dead: AtomicBool::new(false),
            child: Mutex::new(child),
        });

        // 写线程：逐行写内核 stdin。写失败 = 内核已死，标记并唤醒全部等待方。
        {
            let marker = inner.clone();
            std::thread::spawn(move || {
                let mut writer = writer;
                for line in rx {
                    if writeln!(writer, "{line}").is_err() || writer.flush().is_err() {
                        break;
                    }
                }
                marker.dead.store(true, Ordering::SeqCst);
                marker.pending.lock().unwrap().clear();
            });
        }

        // 读线程：逐行解析 NDJSON。有 id → 路由应答；无 id → 通知队列。
        {
            let marker = inner.clone();
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(reader);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
                                route(&marker, msg);
                            }
                        }
                        Err(_) => break,
                    }
                }
                // EOF：进程退出或管道关闭。drop 等待方使 `call` 得到 Dead。
                marker.dead.store(true, Ordering::SeqCst);
                marker.pending.lock().unwrap().clear();
            });
        }

        Arc::new(KernelSession { inner })
    }

    /// 发送请求并等待应答（缺省超时 [`DEFAULT_CALL_TIMEOUT`]）。
    /// 返回内核完整响应帧（含 `result` 或 `error`），由调用方透传。
    #[allow(dead_code)]
    pub fn call(&self, method: &str, params: Value) -> Result<Value, KernelError> {
        self.call_with_timeout(method, params, DEFAULT_CALL_TIMEOUT)
    }

    /// 发送请求并等待应答（显式超时）。
    pub fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, KernelError> {
        if self.is_dead() {
            return Err(KernelError::Dead);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::channel::<Value>();
        self.inner.pending.lock().unwrap().insert(id, tx);
        // 登记后复查：读线程可能刚标记 dead 并清空过 pending，避免登记泄漏。
        if self.is_dead() {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(KernelError::Dead);
        }
        let line = json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        });
        if self
            .inner
            .tx
            .lock()
            .unwrap()
            .send(line.to_string())
            .is_err()
        {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(KernelError::Dead);
        }
        match rx.recv_timeout(timeout) {
            Ok(frame) => Ok(frame),
            Err(RecvTimeoutError::Timeout) => {
                self.inner.pending.lock().unwrap().remove(&id);
                Err(KernelError::Timeout)
            }
            // EOF 时读线程清空 pending：sender 被 drop → 内核已死。
            Err(RecvTimeoutError::Disconnected) => Err(KernelError::Dead),
        }
    }

    /// 发送通知（无 `id`，内核不应答）。尽力而为：队列关闭即丢弃。
    #[allow(dead_code)]
    pub fn notify(&self, method: &str, params: Value) {
        let line = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let _ = self.inner.tx.lock().unwrap().send(line.to_string());
    }

    /// 取出并清空未消费通知（`GET /state` 用；UI 轮询即增量推送）。
    pub fn drain_notifications(&self) -> Vec<Value> {
        let mut queue = self.inner.notifications.lock().unwrap();
        queue.drain(..).collect()
    }

    /// 内核是否已不可用（进程退出 / 管道断裂）。
    pub fn is_dead(&self) -> bool {
        self.inner.dead.load(Ordering::SeqCst)
    }

    /// 优雅关闭：先发 `shutdown` 请求（内核应答后按 D8 退出），
    /// 等待读线程观察到 EOF，再回收子进程（兜底 kill）。
    pub fn shutdown(&self) {
        if !self.is_dead() {
            let _ = self.call_with_timeout("shutdown", json!({}), Duration::from_secs(3));
            for _ in 0..30 {
                if self.is_dead() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        self.reap_child();
    }

    /// 回收子进程：`try_wait` 快路径 + kill 兜底，绝不长期阻塞。
    fn reap_child(&self) {
        let mut guard = self.inner.child.lock().unwrap();
        if let Some(mut child) = guard.take() {
            for _ in 0..20 {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for KernelSession {
    fn drop(&mut self) {
        self.reap_child();
    }
}

/// 路由一条入站消息：有 `id` → 对应等待方；无 `id` → 通知队列。
fn route(inner: &Inner, msg: Value) {
    let Some(id) = msg
        .get("id")
        .filter(|v| !v.is_null())
        .and_then(Value::as_i64)
    else {
        let mut queue = inner.notifications.lock().unwrap();
        if queue.len() >= MAX_NOTIFICATIONS {
            queue.pop_front();
        }
        queue.push_back(msg);
        return;
    };
    if let Some(tx) = inner.pending.lock().unwrap().remove(&id) {
        let _ = tx.send(msg);
    }
}

/// 内核二进制解析（顺序见模块文档）。
fn kernel_command(exe_dir: Option<&Path>) -> Command {
    if let Ok(bin) = std::env::var("NEXUS_KERNEL_BIN")
        && !bin.is_empty()
    {
        let mut cmd = Command::new(bin);
        cmd.arg("--mcp");
        return cmd;
    }
    if let Some(dir) = exe_dir {
        let candidate = dir.join(format!("nexus-server{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file() {
            let mut cmd = Command::new(candidate);
            cmd.arg("--mcp");
            return cmd;
        }
    }
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let kernel_manifest = format!("{manifest_dir}/../../../crates/nexus-server/Cargo.toml");
    let mut cmd = Command::new("cargo");
    cmd.args([
        "run",
        "-q",
        "-p",
        "nexus-server",
        "--manifest-path",
        &kernel_manifest,
        "--",
        "--mcp",
    ]);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::net::TcpStream;

    /// 环回 TCP 连接模拟内核管道：会话写请求 → `reader` 可读；
    /// 会话读应答 ← `writer` 可写（同一连接的全双工两半）。
    struct Fake {
        session: Arc<KernelSession>,
        reader: BufReader<TcpStream>,
        writer: TcpStream,
    }

    fn fake() -> Fake {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        // 测试侧先 connect（连接进入 backlog），accept 随即返回——
        // 直接 accept 等待无人连接的端口会永久阻塞。
        let client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        let session = KernelSession::from_io(
            Box::new(server.try_clone().expect("clone")),
            Box::new(server.try_clone().expect("clone")),
            None,
        );
        Fake {
            session,
            reader: BufReader::new(client.try_clone().expect("clone")),
            writer: client,
        }
    }

    fn read_request(fake: &mut Fake) -> Value {
        let mut line = String::new();
        fake.reader.read_line(&mut line).expect("read request");
        serde_json::from_str(line.trim()).expect("parse request")
    }

    fn write_frame(fake: &mut Fake, value: Value) {
        writeln!(fake.writer, "{value}").expect("write frame");
        fake.writer.flush().expect("flush frame");
    }

    /// 等待读线程把通知入队（轮询至出现或超时）。
    fn wait_notifications(session: &KernelSession, count: usize) -> Vec<Value> {
        for _ in 0..100 {
            let got = session.drain_notifications();
            if got.len() >= count {
                return got;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        session.drain_notifications()
    }

    #[test]
    fn call_routes_response_by_id() {
        let mut f = fake();
        let session = f.session.clone();
        std::thread::spawn(move || {
            let req = read_request(&mut f);
            assert_eq!(req["method"], "tools/list");
            write_frame(
                &mut f,
                json!({ "jsonrpc": "2.0", "id": req["id"], "result": { "tools": [] } }),
            );
        });
        let frame = session.call("tools/list", json!({})).expect("call");
        assert_eq!(frame["result"]["tools"], json!([]));
    }

    #[test]
    fn concurrent_calls_route_independently() {
        let mut f = fake();
        let session = f.session.clone();
        std::thread::spawn(move || {
            // 乱序应答：三个请求倒序回，验证按 id 路由不串台。
            let mut ids = Vec::new();
            for _ in 0..3 {
                ids.push(read_request(&mut f)["id"].clone());
            }
            for id in ids.into_iter().rev() {
                write_frame(
                    &mut f,
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "echo": id } }),
                );
            }
        });
        let mut handles = Vec::new();
        for i in 0..3i64 {
            let session = session.clone();
            handles.push(std::thread::spawn(move || {
                let frame = session.call("tools/list", json!({ "n": i })).expect("call");
                assert_eq!(frame["result"]["echo"], frame["id"]);
                frame["id"].as_i64().unwrap()
            }));
        }
        let mut ids: Vec<i64> = handles.drain(..).map(|h| h.join().unwrap()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[test]
    fn notifications_collected_and_drained() {
        let mut f = fake();
        let session = f.session.clone();
        write_frame(
            &mut f,
            json!({ "jsonrpc": "2.0", "method": "notifications/approval_request",
                    "params": { "code": "APR-1" } }),
        );
        let got = wait_notifications(&session, 1);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["method"], "notifications/approval_request");
        assert_eq!(got[0]["params"]["code"], "APR-1");
        assert!(session.drain_notifications().is_empty());
    }

    #[test]
    fn notification_queue_capped() {
        let mut f = fake();
        let session = f.session.clone();
        for i in 0..(MAX_NOTIFICATIONS + 50) {
            write_frame(
                &mut f,
                json!({ "jsonrpc": "2.0", "method": "notifications/ping", "params": { "i": i } }),
            );
        }
        std::thread::sleep(Duration::from_millis(300));
        let got = session.drain_notifications();
        assert_eq!(got.len(), MAX_NOTIFICATIONS);
        assert_eq!(got[0]["params"]["i"], 50);
        assert_eq!(
            got[MAX_NOTIFICATIONS - 1]["params"]["i"],
            MAX_NOTIFICATIONS + 49
        );
    }

    #[test]
    fn eof_marks_dead_and_fails_pending() {
        let f = fake();
        let session = f.session.clone();
        drop(f); // 关闭两端管道 → 读线程 EOF
        for _ in 0..100 {
            if session.is_dead() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(session.is_dead());
        assert!(matches!(
            session.call("tools/list", json!({})),
            Err(KernelError::Dead)
        ));
    }

    #[test]
    fn timeout_leaves_pending_and_reports_timeout() {
        let f = fake();
        // 假内核不回包：call 应超时，且 pending 被清理（不泄漏）。
        let result =
            f.session
                .call_with_timeout("tools/list", json!({}), Duration::from_millis(80));
        assert!(matches!(result, Err(KernelError::Timeout)));
        std::thread::sleep(Duration::from_millis(50));
        assert!(f.session.inner.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn shutdown_sends_request_and_is_idempotent() {
        let mut f = fake();
        let session = f.session.clone();
        std::thread::spawn(move || {
            let req = read_request(&mut f);
            assert_eq!(req["method"], "shutdown");
            write_frame(
                &mut f,
                json!({ "jsonrpc": "2.0", "id": req["id"], "result": { "ok": true } }),
            );
            // 应答后模拟内核退出：关闭管道 → 读线程 EOF。
            drop(f);
        });
        session.shutdown();
        assert!(session.is_dead());
        session.shutdown(); // 二次调用不 panic（幂等）
    }

    /// 真实进程冒烟（默认不跑）：`NEXUS_TEST_KERNEL` 指向预构建 nexus-server exe。
    /// 运行：`NEXUS_TEST_KERNEL=<path> cargo test -- --ignored`
    ///
    /// 无 `NEXUS_CONFIG` 时内核走降级壳——握手与工具清单仍完整，正验证了
    /// 「配置缺失不拖垮会话」的 T8 设计。
    #[test]
    #[ignore = "requires NEXUS_TEST_KERNEL to point at a real nexus-server exe"]
    fn real_kernel_handshake_and_shutdown() {
        let bin = std::env::var("NEXUS_TEST_KERNEL").expect("set NEXUS_TEST_KERNEL");
        let db = std::env::temp_dir().join(format!("nexus-desktop-e2e-{}.db", std::process::id()));
        let mut cmd = Command::new(&bin);
        cmd.arg("--mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("NEXUS_DB", &db)
            .env_remove("NEXUS_CONFIG")
            .env_remove("NEXUS_WORKSPACE");
        let mut child = cmd.spawn().expect("spawn kernel");
        let stdout = child.stdout.take().expect("stdout");
        let stdin = child.stdin.take().expect("stdin");
        let session = KernelSession::from_io(Box::new(stdout), Box::new(stdin), Some(child));

        let frame = session
            .call_with_timeout("initialize", json!({}), Duration::from_secs(10))
            .expect("initialize");
        assert_eq!(frame["result"]["serverInfo"]["name"], "nexus-server");

        let frame = session.call("tools/list", json!({})).expect("tools/list");
        let tools = frame["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 11, "T8 console tool surface");

        session.shutdown();
        assert!(session.is_dead());
        let _ = std::fs::remove_file(&db);
    }
}
