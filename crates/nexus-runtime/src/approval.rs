//! 审批门禁（T6）：[`ApprovalGate`] 抽象 + 留痕辅助 + 策略映射。
//!
//! 安全语义（策划案 L149「审批记录不可篡改」、L77「人工审批或策略放行」）：
//! - 每次上门禁的审批写两条审计：`approval_requested`（请求）+
//!   `approval_decision`（决定，含批准/拒绝双路径）——append-only 账本；
//! - 策略自动放行同样写 `approval_decision`（actor=`policy`），全程可追溯；
//! - 默认实现 [`PolicyGate::deny_all`] 一律拒绝（fail-safe）；T7/T8 壳层
//!   注入 [`ChannelGate`] 接真实审批 UI。

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nexus_protocol::ApprovalPolicy;
use nexus_store::{APPROVAL_APPROVED, APPROVAL_REJECTED, ApprovalInput, Store};
use serde_json::{Value, json};

use crate::roles::RiskLevel;

/// 审计 kind：审批请求发出。
pub const AUDIT_APPROVAL_REQUESTED: &str = "approval_requested";
/// 审计 kind：审批决定（含策略自动放行）。
pub const AUDIT_APPROVAL_DECISION: &str = "approval_decision";

/// 审批对象类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalKind {
    /// 计划级审批（TASK-CARD 执行计划）。
    Plan,
    /// 单次工具调用。
    ToolCall,
    /// 预算超额。
    Budget,
}

impl ApprovalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::ToolCall => "tool_call",
            Self::Budget => "budget",
        }
    }
}

/// 审批请求。
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// 审批句柄（全局唯一）：宿主用它定位要答复哪一条，
    /// 也是 `approvals` 表与审计账本之间的对账键。用 [`new_approval_code`] 生成。
    pub code: String,
    pub kind: ApprovalKind,
    pub task_code: String,
    pub subtask_id: Option<String>,
    pub risk: RiskLevel,
    /// 工具名（仅 [`ApprovalKind::ToolCall`]）。
    pub tool: Option<String>,
    /// 审批者决策所需明细（计划摘要 / 工具入参 / 预算快照）。
    pub detail: Value,
}

/// 生成审批句柄：毫秒时间戳 + 进程内自增序号，冲突面可忽略。
pub fn new_approval_code() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("APR-{ms}-{seq}")
}

/// 审批决定。
#[derive(Debug, Clone)]
pub struct ApprovalDecision {
    pub approved: bool,
    pub actor: String,
    pub reason: Option<String>,
}

impl ApprovalDecision {
    pub fn approved(actor: impl Into<String>) -> Self {
        Self {
            approved: true,
            actor: actor.into(),
            reason: None,
        }
    }

    pub fn rejected(actor: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            approved: false,
            actor: actor.into(),
            reason: Some(reason.into()),
        }
    }
}

/// 审批门禁：同步决定（可阻塞等待外部响应；实现须 `Send + Sync`）。
pub trait ApprovalGate: Send + Sync {
    fn decide(&self, req: &ApprovalRequest) -> ApprovalDecision;
}

/// 策略门禁：固定批准/拒绝（测试与策略放行场景）。
pub struct PolicyGate {
    pub approve: bool,
    pub actor: String,
}

impl PolicyGate {
    /// 自动放行（actor=`policy`）。
    pub fn auto_approve() -> Self {
        Self {
            approve: true,
            actor: "policy".to_owned(),
        }
    }

    /// 一律拒绝（fail-safe 默认）。
    pub fn deny_all() -> Self {
        Self {
            approve: false,
            actor: "policy".to_owned(),
        }
    }
}

impl Default for PolicyGate {
    fn default() -> Self {
        Self::deny_all()
    }
}

impl ApprovalGate for PolicyGate {
    fn decide(&self, _req: &ApprovalRequest) -> ApprovalDecision {
        if self.approve {
            ApprovalDecision::approved(self.actor.clone())
        } else {
            ApprovalDecision::rejected(self.actor.clone(), "policy default deny")
        }
    }
}

/// 脚本化门禁：预置决定队列，耗尽后默认拒绝（fail-safe，测试用）。
#[derive(Default)]
pub struct ScriptedGate {
    queue: Mutex<VecDeque<ApprovalDecision>>,
}

impl ScriptedGate {
    pub fn new(decisions: Vec<ApprovalDecision>) -> Self {
        Self {
            queue: Mutex::new(decisions.into()),
        }
    }

    pub fn push(&self, decision: ApprovalDecision) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(decision);
    }

    pub fn len(&self) -> usize {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ApprovalGate for ScriptedGate {
    fn decide(&self, _req: &ApprovalRequest) -> ApprovalDecision {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| ApprovalDecision::rejected("scripted", "gate queue exhausted"))
    }
}

/// 通道门禁：阻塞等待外部响应者决定（T7 CLI / T8 桌面壳的集成点）。
///
/// 超时或响应者掉线一律拒绝（fail-safe：宁可错停不可错放）。
///
/// 待决审批可落库（[`ChannelGate::pair_with_store`]）：请求发出前写入 `approvals`
/// 表、拿到决定后结清，使桌面控制台能列出「还有哪些在等我决定」，进程重启后
/// 也能按 fail-safe 结清遗留项。落库尽力而为——失败不阻断审批本身。
pub struct ChannelGate {
    req_tx: mpsc::Sender<ApprovalRequest>,
    /// 审批句柄 → 该请求专属的决定回通道。
    ///
    /// 调度器并行执行子任务，可能同时有多条审批在等人；按句柄路由才能保证
    /// 「谁收到通知谁才能答复」，不会把 A 的决定喂给正在等待的 B。
    /// （`Sender` 可克隆且 `Sync`，无需像 `Receiver` 那样再包一层 `Mutex`。）
    waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<ApprovalDecision>>>>,
    timeout: Duration,
    store: Option<std::sync::Arc<Store>>,
}

/// 通道门禁的响应端（壳层持有；逐条收请求、按句柄回决定）。
pub struct ApprovalResponder {
    req_rx: mpsc::Receiver<ApprovalRequest>,
    waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<ApprovalDecision>>>>,
}

impl ChannelGate {
    /// 构造一对（gate, responder）；待决审批不落库。
    pub fn pair(timeout: Duration) -> (std::sync::Arc<Self>, ApprovalResponder) {
        Self::pair_with_store(timeout, None)
    }

    /// 构造一对，并把待决审批落进 `store`（T8 桌面控制台需要）。
    pub fn pair_with_store(
        timeout: Duration,
        store: Option<std::sync::Arc<Store>>,
    ) -> (std::sync::Arc<Self>, ApprovalResponder) {
        let (req_tx, req_rx) = mpsc::channel();
        let waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<ApprovalDecision>>>> =
            std::sync::Arc::new(Mutex::new(HashMap::new()));
        (
            std::sync::Arc::new(Self {
                req_tx,
                waiters: std::sync::Arc::clone(&waiters),
                timeout,
                store,
            }),
            ApprovalResponder { req_rx, waiters },
        )
    }

    fn forget(&self, code: &str) {
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(code);
    }

    fn persist_pending(&self, req: &ApprovalRequest) {
        let Some(store) = &self.store else { return };
        let input = ApprovalInput {
            code: &req.code,
            task_code: &req.task_code,
            subtask_id: req.subtask_id.as_deref(),
            kind: req.kind.as_str(),
            risk: req.risk.as_str(),
            tool: req.tool.as_deref(),
            detail: &req.detail,
        };
        let _ = store.insert_pending_approval(&input);
    }

    fn resolve_pending(&self, code: &str, decision: &ApprovalDecision) {
        let Some(store) = &self.store else {
            return;
        };
        let status = if decision.approved {
            APPROVAL_APPROVED
        } else {
            APPROVAL_REJECTED
        };
        let _ = store.resolve_approval(code, status, &decision.actor, decision.reason.as_deref());
    }
}

impl ApprovalGate for ChannelGate {
    fn decide(&self, req: &ApprovalRequest) -> ApprovalDecision {
        let (tx, rx) = mpsc::channel();
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req.code.clone(), tx);
        self.persist_pending(req);

        if self.req_tx.send(req.clone()).is_err() {
            self.forget(&req.code);
            return ApprovalDecision::rejected("channel", "approval responder unavailable");
        }
        let decision = match rx.recv_timeout(self.timeout) {
            Ok(decision) => decision,
            Err(mpsc::RecvTimeoutError::Timeout) => ApprovalDecision::rejected(
                "timeout",
                format!("approval timed out after {}s", self.timeout.as_secs()),
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                ApprovalDecision::rejected("channel", "approval responder dropped")
            }
        };
        self.forget(&req.code);
        // 超时/掉线同样结清：表里不能留下永远等不到答复的待决项。
        self.resolve_pending(&req.code, &decision);
        decision
    }
}

/// 审批决定端：按句柄把决定送回等待中的门禁。
///
/// 可克隆且 `Send + Sync`，供壳层用独立线程消费宿主决定——上行通知因此
/// 不必阻塞等待答复（并行子任务可能同时产生多条待决审批）。
#[derive(Clone)]
pub struct ApprovalDecisionSink {
    waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<ApprovalDecision>>>>,
}

impl ApprovalDecisionSink {
    /// 按句柄回送决定。
    ///
    /// `false` = 句柄未知、答复已过期（门禁超时后壳层才回）或门禁已释放。
    pub fn respond(&self, code: &str, decision: ApprovalDecision) -> bool {
        let sender = self
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(code)
            .cloned();
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }
}

impl ApprovalResponder {
    /// 取出可克隆的决定端；请求流仍由本体持有。
    ///
    /// 壳层可据此把「上行通知」与「下行决定」拆到两个线程，避免
    /// 等一条答复时把后续审批请求堵在通道里。
    pub fn decision_sink(&self) -> ApprovalDecisionSink {
        ApprovalDecisionSink {
            waiters: std::sync::Arc::clone(&self.waiters),
        }
    }

    /// 阻塞等待下一个审批请求；`None` = gate 已释放。
    pub fn recv_request(&self) -> Option<ApprovalRequest> {
        self.req_rx.recv().ok()
    }

    /// 限时等待下一个审批请求。
    pub fn recv_request_timeout(&self, timeout: Duration) -> Option<ApprovalRequest> {
        self.req_rx.recv_timeout(timeout).ok()
    }

    /// 按句柄回送决定（单线程壳层的便捷入口）。
    pub fn respond(&self, code: &str, decision: ApprovalDecision) -> bool {
        self.decision_sink().respond(code, decision)
    }
}

/// 是否按审批策略上门禁（D3 策略映射）。
///
/// - `Never` → 否（自动放行，仍写决定审计）；
/// - `Always` → 是（全部上门禁）；
/// - `OnHighRisk`（默认）→ 仅 High 风险上门禁。
pub fn requires_approval(policy: ApprovalPolicy, risk: RiskLevel) -> bool {
    match policy {
        ApprovalPolicy::Never => false,
        ApprovalPolicy::Always => true,
        ApprovalPolicy::OnHighRisk => risk == RiskLevel::High,
    }
}

/// 发起审批并留痕：请求与决定各写一条审计（批准/拒绝双路径均留痕，
/// 策划案 L174 验收锚点）。审计尽力而为，写失败不阻断门禁本身。
pub fn decide_with_audit(
    gate: &dyn ApprovalGate,
    store: Option<&Store>,
    req: &ApprovalRequest,
) -> ApprovalDecision {
    audit_request(store, req);
    let decision = gate.decide(req);
    audit_decision(store, req, &decision);
    decision
}

/// 策略自动放行：不发起请求，仅写决定审计（actor=`policy`）。
pub fn policy_auto_approve(store: Option<&Store>, req: &ApprovalRequest) -> ApprovalDecision {
    let decision = ApprovalDecision {
        approved: true,
        actor: "policy".to_owned(),
        reason: Some("approval policy allows without human gate".to_owned()),
    };
    audit_decision(store, req, &decision);
    decision
}

fn audit_request(store: Option<&Store>, req: &ApprovalRequest) {
    let Some(store) = store else { return };
    let payload = json!({
        "code": req.code,
        "kind": req.kind.as_str(),
        "risk": req.risk.as_str(),
        "tool": req.tool,
        "detail": req.detail,
    });
    let _ = store.append_audit(
        AUDIT_APPROVAL_REQUESTED,
        Some(&req.task_code),
        req.subtask_id.as_deref(),
        Some("runtime"),
        &payload,
    );
}

fn audit_decision(store: Option<&Store>, req: &ApprovalRequest, decision: &ApprovalDecision) {
    let Some(store) = store else { return };
    let payload = json!({
        "code": req.code,
        "kind": req.kind.as_str(),
        "risk": req.risk.as_str(),
        "tool": req.tool,
        "approved": decision.approved,
        "reason": decision.reason,
    });
    let _ = store.append_audit(
        AUDIT_APPROVAL_DECISION,
        Some(&req.task_code),
        req.subtask_id.as_deref(),
        Some(&decision.actor),
        &payload,
    );
}
