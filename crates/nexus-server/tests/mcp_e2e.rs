//! MCP 进程级端到端测试（T7-D，策划案 L175 验收）：spawn 真实 `nexus-server`，
//! 经 stdio 走完整链路——握手 → tools/list → tools/call task_run → RESULT-BLOCK
//! → 审批通知往返 → shutdown；T8 追加重启结清遗留待决审批。
//!
//! 模型端点由测试内 MockServer 提供；db / 配置 / 工作区经 `NEXUS_*` 环境变量
//! 指向临时目录，测试之间互不干扰。

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, ExitStatus, Stdio};

use common::{
    MockResponse, MockServer, TempWorkspace, card_json, chat_body, kernel, scripted, write_config,
};
use nexus_protocol::ApprovalPolicy;
use nexus_server::engine::{RECOVERY_ACTOR, RECOVERY_REASON};
use nexus_store::{APPROVAL_PENDING, APPROVAL_REJECTED, Store};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// stdio 客户端
// ---------------------------------------------------------------------------

/// 被测内核进程的 stdio 句柄集。
struct Kernel {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
}

impl Kernel {
    /// 拉起内核（`mcp` 或兼容形态 `--mcp`），环境指向临时 db / 配置 / 工作区。
    fn spawn(subcommand: &str, config: &Path, db: &Path, workspace: &Path) -> Self {
        let mut child = kernel()
            .arg(subcommand)
            .env("NEXUS_CONFIG", config)
            .env("NEXUS_DB", db)
            .env("NEXUS_WORKSPACE", workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nexus-server");
        let stdin = child.stdin.take().expect("stdin pipe");
        let stdout = child.stdout.take().expect("stdout pipe");
        Self {
            child,
            stdin,
            reader: BufReader::new(stdout),
        }
    }

    fn send(&mut self, value: &Value) {
        writeln!(self.stdin, "{value}").expect("write request");
        self.stdin.flush().expect("flush request");
    }

    /// 读一行（通知与响应同通道，按到达顺序）。
    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line).expect("read response");
        assert!(read > 0, "kernel closed stdout before responding");
        serde_json::from_str(line.trim()).unwrap_or_else(|err| {
            panic!("response is not json: {err}\nline={line}");
        })
    }

    /// 关闭 stdin 并等待进程退出。
    fn finish(mut self) -> ExitStatus {
        drop(self.reader);
        drop(self.stdin);
        self.child.wait().expect("wait kernel")
    }

    /// 硬杀进程（重启恢复场景：待决审批来不及结清就随进程消失）。
    fn kill(mut self) {
        drop(self.reader);
        drop(self.stdin);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// 解析 `tools/call` 结果中的文本载荷。
fn payload_of(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    serde_json::from_str(text).unwrap_or_else(|err| panic!("payload is not json: {err}"))
}

// ---------------------------------------------------------------------------
// 端到端
// ---------------------------------------------------------------------------

#[test]
fn mcp_stdio_end_to_end() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("E2E OK", 9, 6),
    )]));
    let ws = TempWorkspace::new("mcp-e2e");
    let config = write_config(&ws.root, &server.url);
    let db = ws.root.join("nexus.db");

    let mut kernel = Kernel::spawn("mcp", &config, &db, &ws.root);

    // 握手
    kernel.send(&request(1, "initialize", json!({})));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(resp["result"]["serverInfo"]["name"], "nexus-server");
    assert!(resp["result"]["capabilities"]["tools"].is_object());

    // 通知不应答：紧随其后的响应仍须是 tools/list 的 id=2。
    kernel.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    kernel.send(&request(2, "tools/list", json!({})));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 2);
    assert_eq!(resp["result"]["tools"].as_array().expect("tools").len(), 22);

    // 任务执行：异步派发 → 完成后按 id 回 RESULT-BLOCK 载荷。
    kernel.send(&request(
        3,
        "tools/call",
        json!({
            "name": "task_run",
            "arguments": { "card": card_json("T-E2E-1", ApprovalPolicy::Never) }
        }),
    ));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 3);
    assert_eq!(resp["result"]["isError"], false);
    let payload = payload_of(&resp);
    assert_eq!(payload["result"]["status"], "done");
    assert_eq!(payload["result"]["code"], "T-E2E-1");
    assert_eq!(payload["result"]["usage"]["tokens_in"], 9);
    assert_eq!(payload["report"]["done"], 1);
    assert_eq!(payload["plan_approval"]["actor"], "policy");

    // 关闭：应答后进程退出（运行中 worker 由进程终止强断）。
    kernel.send(&request(4, "shutdown", json!({})));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 4);
    assert_eq!(resp["result"]["ok"], true);
    let status = kernel.finish();
    assert!(status.success(), "exit={status:?}");
    assert!(db.is_file(), "database should live at NEXUS_DB path");
    assert_eq!(server.request_count(), 1);
}

#[test]
fn mcp_approval_notice_roundtrip_over_stdio() {
    let server = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("APPROVED", 6, 3),
    )]));
    let ws = TempWorkspace::new("mcp-e2e-approve");
    let config = write_config(&ws.root, &server.url);
    let db = ws.root.join("nexus.db");

    // `--mcp` 兼容形态（Tauri 壳 spike 现成命令行）。
    let mut kernel = Kernel::spawn("--mcp", &config, &db, &ws.root);
    kernel.send(&request(1, "initialize", json!({})));
    assert_eq!(kernel.recv()["result"]["protocolVersion"], "2024-11-05");

    // Always 策略 → 计划审批上门禁 → 服务端主动上行通知（无 id）。
    kernel.send(&request(
        2,
        "tools/call",
        json!({
            "name": "task_run",
            "arguments": { "card": card_json("T-E2E-APPROVE", ApprovalPolicy::Always) }
        }),
    ));
    let notice = kernel.recv();
    assert_eq!(notice["method"], "notifications/approval_request");
    assert_eq!(notice["params"]["kind"], "plan");
    assert_eq!(notice["params"]["task_code"], "T-E2E-APPROVE");
    assert!(notice.get("id").is_none(), "notification must not carry id");
    // 句柄：宿主据此回指要答复哪一条（并行子任务可能同时有多条待决）。
    let code = notice["params"]["code"]
        .as_str()
        .expect("approval code")
        .to_owned();
    assert!(code.starts_with("APR-"), "句柄格式应可识别：{code}");

    // 宿主批准 → 任务续跑至完成。
    kernel.send(&request(
        9,
        "approval/respond",
        json!({ "code": code, "approved": true }),
    ));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 9);
    assert_eq!(resp["result"]["ok"], true);

    let resp = kernel.recv();
    assert_eq!(resp["id"], 2);
    assert_eq!(resp["result"]["isError"], false);
    let payload = payload_of(&resp);
    assert_eq!(payload["result"]["status"], "done");
    assert_eq!(payload["plan_approval"]["approved"], true);
    assert_eq!(payload["plan_approval"]["actor"], "mcp");

    kernel.send(&request(3, "shutdown", json!({})));
    assert_eq!(kernel.recv()["result"]["ok"], true);
    assert!(kernel.finish().success());
}

#[test]
fn mcp_degrades_when_engine_cannot_start() {
    // 配置缺失 → 引擎装配失败：会话不猝死，任务类工具明确回绝。
    let ws = TempWorkspace::new("mcp-e2e-degraded");
    let missing = ws.root.join("absent.toml");
    let db = ws.root.join("nexus.db");

    let mut kernel = Kernel::spawn("mcp", &missing, &db, &ws.root);
    kernel.send(&request(1, "initialize", json!({})));
    let resp = kernel.recv();
    assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");

    kernel.send(&request(
        2,
        "tools/call",
        json!({
            "name": "task_run",
            "arguments": { "card": card_json("T-E2E-DEG", ApprovalPolicy::Never) }
        }),
    ));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 2);
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("engine unavailable"),
        "{}",
        resp["result"]["content"][0]["text"]
    );

    kernel.send(&request(3, "shutdown", json!({})));
    assert_eq!(kernel.recv()["result"]["ok"], true);
    assert!(kernel.finish().success());
}

/// 重启结清（T8）：待决审批未答复即杀进程 → 重启后按 fail-safe 结清为拒绝，
/// 并补写带 `recovered` 标记的 `approval_decision` 审计（账本完整）。
#[test]
fn mcp_restart_recovers_pending_approvals() {
    let server = MockServer::start(scripted(vec![]));
    let ws = TempWorkspace::new("mcp-e2e-recover");
    let config = write_config(&ws.root, &server.url);
    let db = ws.root.join("nexus.db");

    // 第一段：触发需审批的任务 → 收到通知 → 不答复 → 硬杀进程。
    let mut kernel = Kernel::spawn("mcp", &config, &db, &ws.root);
    kernel.send(&request(1, "initialize", json!({})));
    assert_eq!(kernel.recv()["result"]["protocolVersion"], "2024-11-05");
    kernel.send(&request(
        2,
        "tools/call",
        json!({
            "name": "task_run",
            "arguments": { "card": card_json("T-E2E-RECOVER", ApprovalPolicy::Always) }
        }),
    ));
    let notice = kernel.recv();
    assert_eq!(notice["method"], "notifications/approval_request");
    let code = notice["params"]["code"]
        .as_str()
        .expect("approval code")
        .to_owned();
    kernel.kill();

    // 遗留待决项：已落库、未结清（接收方已随进程消失）。
    let store = Store::open(&db).expect("open store");
    let pending = store.list_pending_approvals().expect("list pending");
    assert_eq!(pending.len(), 1, "应恰有一条待决审批");
    assert_eq!(pending[0].code, code);
    assert_eq!(pending[0].status, APPROVAL_PENDING);
    drop(store);

    // 重启：恢复逻辑把遗留项按 fail-safe 结清为拒绝。
    let mut kernel = Kernel::spawn("mcp", &config, &db, &ws.root);
    kernel.send(&request(1, "initialize", json!({})));
    assert_eq!(kernel.recv()["result"]["protocolVersion"], "2024-11-05");
    kernel.send(&request(2, "shutdown", json!({})));
    assert_eq!(kernel.recv()["result"]["ok"], true);
    assert!(kernel.finish().success());

    let store = Store::open(&db).expect("reopen store");
    assert!(
        store
            .list_pending_approvals()
            .expect("list pending")
            .is_empty(),
        "重启后不得遗留待决项"
    );
    let row = store
        .get_approval(&code)
        .expect("query approval")
        .expect("结清后记录保留，不删除");
    assert_eq!(row.status, APPROVAL_REJECTED);
    assert_eq!(row.actor.as_deref(), Some(RECOVERY_ACTOR));
    assert_eq!(row.reason.as_deref(), Some(RECOVERY_REASON));

    // 账本完整：恢复决定审计携带句柄与 recovered 标记。
    let decisions = store
        .query_audit(Some("T-E2E-RECOVER"), Some("approval_decision"), 100)
        .expect("query audit");
    let recovered: Vec<_> = decisions
        .iter()
        .filter(|e| e.payload["recovered"].as_bool() == Some(true))
        .collect();
    assert_eq!(recovered.len(), 1, "应恰有一条恢复决定审计");
    assert_eq!(recovered[0].payload["code"], json!(code));
    assert_eq!(recovered[0].actor.as_deref(), Some(RECOVERY_ACTOR));
    assert_eq!(server.request_count(), 0, "恢复不得调用模型");
}

/// M8：MCP 自适应执行与记忆/技能工具面全链路。
#[test]
fn m8_mcp_adaptive_and_memory_tools() {
    let model = MockServer::start(scripted(vec![MockResponse::json(
        200,
        chat_body("REVIEW:PASS 验收通过", 5, 3),
    )]));
    let ws = TempWorkspace::new("m8-mcp");
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();

    let mut kernel = Kernel::spawn("mcp", &config, &db, &ws.root);
    kernel.send(&request(1, "initialize", json!({})));
    assert_eq!(kernel.recv()["id"], 1);
    kernel.send(&request(2, "tools/call", json!({
        "name": "memory_save",
        "arguments": {
            "title": "MCP 记忆",
            "content": "核对配置后再部署",
            "tags": ["deploy", "config"]
        }
    })));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 2);
    assert_eq!(resp["result"]["isError"], false);
    assert!(resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("MCP 记忆"));

    kernel.send(&request(3, "tools/call", json!({
        "name": "memory_search",
        "arguments": {"query": "部署", "limit": 5}
    })));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 3);
    assert!(resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("核对配置后再部署"));

    kernel.send(&request(4, "tools/call", json!({
        "name": "adaptive_run",
        "arguments": {"goal": "检查部署配置", "approval_policy": "never"}
    })));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 4);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"status\":\"done\""), "adaptive response: {text}");
    assert!(text.contains("adaptive-"), "adaptive response: {text}");

    kernel.send(&request(5, "tools/call", json!({
        "name": "skills_list",
        "arguments": {}
    })));
    let resp = kernel.recv();
    assert_eq!(resp["id"], 5);
    assert!(resp["result"]["content"][0]["text"].as_str().is_some());

    kernel.send(&request(6, "shutdown", json!({})));
    assert_eq!(kernel.recv()["result"]["ok"], true);
    assert!(kernel.finish().success());
}
