//! 审批门禁（阶段一）：[`ApprovalGate`] 抽象 + 终端交互门禁 + 留痕辅助。
//!
//! - 每次上门禁的审批写两条审计：`approval_requested` + `approval_decision`；
//! - 策略自动放行同样写 `approval_decision`（actor=`policy`），全程可追溯；
//! - 默认 [`PolicyGate::deny_all`] 一律拒绝（fail-safe）。

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nexus_protocol::{ApprovalPolicy, Permission, PermissionSet};
use nexus_store::{APPROVAL_APPROVED, APPROVAL_REJECTED, ApprovalInput, Store};
use serde_json::{Value, json};

/// 审计 kind：审批请求发出。
pub const AUDIT_APPROVAL_REQUESTED: &str = "approval_requested";
/// 审计 kind：审批决定（含策略自动放行）。
pub const AUDIT_APPROVAL_DECISION: &str = "approval_decision";

/// 风险分级（审批门禁输入）。序：Low < Medium < High。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// 权限集风险分级：High=含 Exec、Medium=含 Write/Network、Low=其余。
pub fn risk_of(permissions: PermissionSet) -> RiskLevel {
    if permissions.contains(Permission::Exec) {
        RiskLevel::High
    } else if permissions.contains(Permission::Write) || permissions.contains(Permission::Network) {
        RiskLevel::Medium
    } else {
        RiskLevel::Low
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalKind {
    ToolCall,
    Budget,
}

impl ApprovalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::Budget => "budget",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub code: String,
    pub kind: ApprovalKind,
    pub session_id: String,
    pub risk: RiskLevel,
    pub tool: Option<String>,
    pub detail: Value,
}

pub fn new_approval_code() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("APR-{ms}-{seq}")
}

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

pub trait ApprovalGate: Send + Sync {
    fn decide(&self, req: &ApprovalRequest) -> ApprovalDecision;
}

/// 策略门禁：固定批准/拒绝（测试与策略放行场景）。
pub struct PolicyGate {
    pub approve: bool,
    pub actor: String,
}

impl PolicyGate {
    pub fn auto_approve() -> Self {
        Self {
            approve: true,
            actor: "policy".to_owned(),
        }
    }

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

/// 终端交互门禁：把请求打印到 stderr 并等待 stdin 的 `y/N`（默认拒绝）。
/// 非交互 stdin（EOF）一律拒绝（fail-safe）。
pub struct TtyGate {
    pub store: Option<std::sync::Arc<Store>>,
}

impl TtyGate {
    pub fn new(store: Option<std::sync::Arc<Store>>) -> Self {
        Self { store }
    }
}

impl ApprovalGate for TtyGate {
    fn decide(&self, req: &ApprovalRequest) -> ApprovalDecision {
        if let Some(store) = &self.store {
            let input = ApprovalInput {
                code: &req.code,
                session_id: &req.session_id,
                kind: req.kind.as_str(),
                risk: req.risk.as_str(),
                tool: req.tool.as_deref(),
                detail: &req.detail,
            };
            let _ = store.insert_pending_approval(&input);
        }
        eprintln!(
            "\n[approval {}] {} risk={} tool={:?}\n  {}",
            req.code,
            req.kind.as_str(),
            req.risk.as_str(),
            req.tool,
            req.detail
        );
        eprint!("  Allow? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let approved = match std::io::stdin().lock().read_line(&mut line) {
            Ok(0) => false,
            Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            Err(_) => false,
        };
        let decision = if approved {
            ApprovalDecision::approved("tty")
        } else {
            ApprovalDecision::rejected("tty", "user denied or non-interactive stdin")
        };
        if let Some(store) = &self.store {
            let status = if decision.approved {
                APPROVAL_APPROVED
            } else {
                APPROVAL_REJECTED
            };
            let _ = store.resolve_approval(&req.code, status, &decision.actor, decision.reason.as_deref());
        }
        decision
    }
}

/// 通道门禁（供第二阶段多形态外壳接入外部审批 UI）：阻塞等待响应者决定。
/// 超时或掉线一律拒绝（fail-safe）。
pub struct ChannelGate {
    req_tx: mpsc::Sender<ApprovalRequest>,
    waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<ApprovalDecision>>>>,
    timeout: Duration,
    store: Option<std::sync::Arc<Store>>,
}

pub struct ApprovalResponder {
    req_rx: Mutex<mpsc::Receiver<ApprovalRequest>>,
    waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<ApprovalDecision>>>>,
}

impl ChannelGate {
    pub fn pair(timeout: Duration, store: Option<std::sync::Arc<Store>>) -> (std::sync::Arc<Self>, ApprovalResponder) {
        let (req_tx, req_rx) = mpsc::channel();
        let waiters = std::sync::Arc::new(Mutex::new(HashMap::new()));
        (
            std::sync::Arc::new(Self {
                req_tx,
                waiters: std::sync::Arc::clone(&waiters),
                timeout,
                store,
            }),
            ApprovalResponder {
                req_rx: Mutex::new(req_rx),
                waiters,
            },
        )
    }
}

impl ApprovalGate for ChannelGate {
    fn decide(&self, req: &ApprovalRequest) -> ApprovalDecision {
        let (tx, rx) = mpsc::channel();
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req.code.clone(), tx);
        if let Some(store) = &self.store {
            let input = ApprovalInput {
                code: &req.code,
                session_id: &req.session_id,
                kind: req.kind.as_str(),
                risk: req.risk.as_str(),
                tool: req.tool.as_deref(),
                detail: &req.detail,
            };
            let _ = store.insert_pending_approval(&input);
        }
        if self.req_tx.send(req.clone()).is_err() {
            self.waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&req.code);
            return ApprovalDecision::rejected("channel", "approval responder unavailable");
        }
        let decision = match rx.recv_timeout(self.timeout) {
            Ok(d) => d,
            Err(mpsc::RecvTimeoutError::Timeout) => ApprovalDecision::rejected(
                "timeout",
                format!("approval timed out after {}s", self.timeout.as_secs()),
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                ApprovalDecision::rejected("channel", "approval responder dropped")
            }
        };
        self.waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&req.code);
        if let Some(store) = &self.store {
            let status = if decision.approved { APPROVAL_APPROVED } else { APPROVAL_REJECTED };
            let _ = store.resolve_approval(&req.code, status, &decision.actor, decision.reason.as_deref());
        }
        decision
    }
}

impl ApprovalResponder {
    pub fn recv_request(&self) -> Option<ApprovalRequest> {
        self.req_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv()
            .ok()
    }

    pub fn respond(&self, code: &str, decision: ApprovalDecision) -> bool {
        let sender = self.waiters.lock().unwrap_or_else(|e| e.into_inner()).get(code).cloned();
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }
}

/// 是否按审批策略上门禁。
/// `Never` → 否；`Always` → 是；`OnHighRisk`（默认）→ 仅 High 风险。
pub fn requires_approval(policy: ApprovalPolicy, risk: RiskLevel) -> bool {
    match policy {
        ApprovalPolicy::Never => false,
        ApprovalPolicy::Always => true,
        ApprovalPolicy::OnHighRisk => risk == RiskLevel::High,
    }
}

/// 发起审批并留痕：请求与决定各写一条审计。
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
        Some(&req.session_id),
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
        Some(&req.session_id),
        Some(&decision.actor),
        &payload,
    );
}
