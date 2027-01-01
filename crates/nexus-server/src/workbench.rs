//! 阶段二任务工作台：CLI / MCP / Web / 桌面壳共用的会话管理与外部审批通道。
//!
//! 工作台只管理「一次终端自主循环」的生命周期（启动、状态、取消、事件/审计、审批），
//! 不引入任务卡、子任务或依赖图；所有形态都调用同一个 [`TerminalLoop`]。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use nexus_protocol::PermissionSet;
use nexus_runtime::{
    AUDIT_APPROVAL_DECISION, ApprovalDecision, LoopOptions,
};
use nexus_store::{
    APPROVAL_APPROVED, APPROVAL_PENDING, APPROVAL_REJECTED, AuditEntry, SESSION_CANCELLED,
    SESSION_FAILED, SessionRow, TranscriptEntry,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::Engine;

/// 启动一次工作台会话的请求体。
#[derive(Debug, Clone, Deserialize)]
pub struct StartRequest {
    pub goal: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub verify_command: Vec<String>,
    /// 来源形态：cli / mcp / web / desktop / ide / cloud，仅用于工作台展示与审计。
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub resume: bool,
}

fn default_source() -> String {
    "cli".to_owned()
}

impl StartRequest {
    pub fn new(goal: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            session_id: None,
            verify_command: Vec::new(),
            source: source.into(),
            tenant_id: None,
            model: None,
            resume: false,
        }
    }
}

/// 审批决定请求体。
#[derive(Debug, Clone, Deserialize)]
pub struct ApprovalDecisionRequest {
    pub code: String,
    pub approved: bool,
    #[serde(default = "default_actor")]
    pub actor: String,
    #[serde(default)]
    pub reason: Option<String>,
}

fn default_actor() -> String {
    "workbench".to_owned()
}

pub struct Workbench {
    engine: Arc<Engine>,
    active: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Workbench {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            active: Mutex::new(HashMap::new()),
        }
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// 启动后台自主循环，返回初始会话行；重复 session_id 覆盖旧记录。
    pub fn start(&self, req: StartRequest) -> Result<SessionRow, String> {
        let goal = req.goal.trim().to_owned();
        if goal.is_empty() {
            return Err("goal must not be empty".to_owned());
        }
        let session_id = normalize_session_id(req.session_id.as_deref())?;
        let options = &self.engine.options;
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            active.insert(session_id.clone(), Arc::clone(&cancel));
        }
        let tenant = req.tenant_id.as_deref().unwrap_or("local");
        self.engine
            .store
            .upsert_session_for_tenant(&session_id, &goal, &req.source, tenant, None)
            .map_err(|e| format!("create session: {e}"))?;

        let loop_options = LoopOptions {
            session_id: session_id.clone(),
            goal,
            privacy: options.privacy,
            approval_policy: options.approval_policy,
            authorized: PermissionSet::ALL,
            budget: options.budget,
            model: req.model.or_else(|| options.model.clone()),
            verify_command: req.verify_command,
            resume: req.resume,
        };
        let kernel = Arc::clone(&self.engine);
        let store = Arc::clone(&self.engine.store);
        let cancel_thread = Arc::clone(&cancel);
        let sid = session_id.clone();

        let spawned = thread::Builder::new()
            .name(format!("nexus-session-{sid}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    kernel
                        .loop_kernel
                        .run_with_cancel(&loop_options, Some(&cancel_thread))
                }));
                let (status, summary, usage) = match result {
                    Ok(Ok(outcome)) => (
                        outcome.status.as_str().to_owned(),
                        outcome.summary.clone(),
                        Some(outcome.evidence.usage),
                    ),
                    Ok(Err(e)) => (SESSION_FAILED.to_owned(), format!("kernel error: {e}"), None),
                    Err(_) => (SESSION_FAILED.to_owned(), "kernel panicked".to_owned(), None),
                };
                let _ = store.finish_session(&sid, &status, &summary);
                if let (Some(usage), Ok(Some(row))) = (usage, store.get_session(&sid))
                    && row.tenant_id != "local"
                {
                    let _ = store.charge_usage(
                        &row.tenant_id,
                        usage.tokens_in as i64,
                        usage.tokens_out as i64,
                        usage.cost_micros as i64,
                    );
                }
            });
        if let Err(e) = spawned {
            let mut active = self.active.lock().unwrap_or_else(|x| x.into_inner());
            active.remove(&session_id);
            let _ = self
                .engine
                .store
                .finish_session(&session_id, SESSION_FAILED, &format!("spawn failed: {e}"));
            return Err(format!("spawn session worker: {e}"));
        }
        self.get(&session_id)
            .map_err(|e| format!("read created session: {e}"))
    }

    pub fn get(&self, session_id: &str) -> Result<SessionRow, String> {
        self.get_for_tenant(session_id, None)
    }

    pub fn get_for_tenant(
        &self,
        session_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<SessionRow, String> {
        self.engine
            .store
            .get_session_for_tenant(session_id, tenant_id)
            .map_err(|e| format!("get session: {e}"))?
            .ok_or_else(|| format!("session not found: {session_id}"))
    }

    pub fn list(&self, limit: i64) -> Result<Vec<SessionRow>, String> {
        self.list_for_tenant(None, limit)
    }

    pub fn list_for_tenant(
        &self,
        tenant_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<SessionRow>, String> {
        self.engine
            .store
            .list_sessions_for_tenant(tenant_id, limit)
            .map_err(|e| format!("list sessions: {e}"))
    }

    /// 请求取消：同步置位内存原子标志并落盘，等待工作线程收口为 `cancelled`。
    pub fn cancel(&self, session_id: &str) -> Result<SessionRow, String> {
        self.cancel_for_tenant(session_id, None)
    }

    pub fn cancel_for_tenant(
        &self,
        session_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<SessionRow, String> {
        self.get_for_tenant(session_id, tenant_id)?;
        let exists = self
            .engine
            .store
            .request_cancel(session_id)
            .map_err(|e| format!("request cancel: {e}"))?;
        if !exists {
            return Err(format!("session not found: {session_id}"));
        }
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = active.get(session_id) {
            flag.store(true, Ordering::Relaxed);
        } else {
            // 非活跃会话直接结清，避免残留 running 状态。
            let row = self.get_for_tenant(session_id, tenant_id)?;
            if row.status == "running" {
                self.engine
                    .store
                    .finish_session(session_id, SESSION_CANCELLED, "cancelled by request")
                    .map_err(|e| format!("finish cancelled session: {e}"))?;
            }
        }
        self.get_for_tenant(session_id, tenant_id)
    }

    /// 会话事件流（从只追加审计的 `loop_event` 还原，与 CLI `--json` 同源）。
    pub fn events(&self, session_id: &str, limit: i64) -> Result<Vec<Value>, String> {
        self.events_for_tenant(session_id, None, limit)
    }

    pub fn events_for_tenant(
        &self,
        session_id: &str,
        tenant_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Value>, String> {
        let entries = self.audit_for_tenant(session_id, tenant_id, limit)?;
        Ok(entries
            .into_iter()
            .filter(|e| e.kind == "loop_event")
            .map(|e| e.payload)
            .collect())
    }

    /// 会话完整审计视图。
    pub fn audit(&self, session_id: &str, limit: i64) -> Result<Vec<AuditEntry>, String> {
        self.audit_for_tenant(session_id, None, limit)
    }

    pub fn audit_for_tenant(
        &self,
        session_id: &str,
        tenant_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, String> {
        self.get_for_tenant(session_id, tenant_id)?;
        self.engine
            .store
            .query_audit(Some(session_id), None, limit)
            .map_err(|e| format!("query audit: {e}"))
    }

    pub fn transcript(&self, session_id: &str) -> Result<Vec<TranscriptEntry>, String> {
        self.transcript_for_tenant(session_id, None)
    }

    pub fn transcript_for_tenant(
        &self,
        session_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<Vec<TranscriptEntry>, String> {
        self.get_for_tenant(session_id, tenant_id)?;
        self.engine
            .store
            .query_transcripts(session_id, 0)
            .map_err(|e| format!("query transcript: {e}"))
    }

    pub fn pending_approvals(&self) -> Result<Vec<nexus_store::ApprovalRow>, String> {
        self.pending_approvals_for_tenant(None)
    }

    /// 租户隔离的待决审批：仅返回属于该租户会话的审批。
    pub fn pending_approvals_for_tenant(
        &self,
        tenant_id: Option<&str>,
    ) -> Result<Vec<nexus_store::ApprovalRow>, String> {
        let rows = self
            .engine
            .store
            .list_pending_approvals()
            .map_err(|e| format!("list pending approvals: {e}"))?;
        let Some(tenant) = tenant_id else { return Ok(rows) };
        let sessions = self
            .engine
            .store
            .list_sessions_for_tenant(Some(tenant), 1000)
            .map_err(|e| format!("list tenant sessions: {e}"))?;
        let allowed: std::collections::HashSet<String> =
            sessions.into_iter().map(|s| s.id).collect();
        Ok(rows
            .into_iter()
            .filter(|r| allowed.contains(&r.session_id))
            .collect())
    }

    /// 跨形态审批决定：优先唤醒 `ChannelGate` 等待线程，超时或掉线时回退落库结清。
    pub fn decide_approval(&self, req: &ApprovalDecisionRequest) -> Result<Value, String> {
        self.decide_approval_for_tenant(req, None)
    }

    pub fn decide_approval_for_tenant(
        &self,
        req: &ApprovalDecisionRequest,
        tenant_id: Option<&str>,
    ) -> Result<Value, String> {
        if let Some(tenant) = tenant_id {
            let pending = self.pending_approvals_for_tenant(Some(tenant))?;
            if !pending.iter().any(|r| r.code == req.code) {
                return Err(format!("approval not pending: {}", req.code));
            }
        }
        let decision = ApprovalDecision {
            approved: req.approved,
            actor: req.actor.clone(),
            reason: req.reason.clone(),
        };
        if let Some(responder) = &self.engine.approval_responder
            && responder.respond(&req.code, decision.clone())
        {
            return Ok(json!({"code": req.code, "decided": true, "via": "channel"}));
        }
        let pending = self.pending_approvals()?;
        let row = pending
            .iter()
            .find(|r| r.code == req.code)
            .ok_or_else(|| format!("approval not pending: {}", req.code))?;
        let status = if req.approved {
            APPROVAL_APPROVED
        } else {
            APPROVAL_REJECTED
        };
        self.engine
            .store
            .resolve_approval(&req.code, status, &req.actor, req.reason.as_deref())
            .map_err(|e| format!("resolve approval: {e}"))?;
        let _ = self.engine.store.append_audit(
            AUDIT_APPROVAL_DECISION,
            Some(&row.session_id),
            Some(&req.actor),
            &json!({
                "code": req.code,
                "kind": row.kind,
                "risk": row.risk,
                "tool": row.tool,
                "approved": req.approved,
                "reason": req.reason,
            }),
        );
        Ok(json!({"code": req.code, "decided": true, "via": "store"}))
    }

    pub fn doctor(&self) -> Value {
        self.engine.doctor()
    }
}

fn normalize_session_id(raw: Option<&str>) -> Result<String, String> {
    match raw {
        None | Some("") => Ok(LoopOptions::new("").session_id),
        Some(id) => {
            let valid = id.len() <= 128
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
            if !valid {
                return Err("session_id allows ASCII letters/digits/-/_/. up to 128 chars".to_owned());
            }
            Ok(id.to_owned())
        }
    }
}

/// 把审批行转为工作台 JSON。
pub fn approval_json(row: &nexus_store::ApprovalRow) -> Value {
    json!({
        "code": row.code,
        "session_id": row.session_id,
        "kind": row.kind,
        "risk": row.risk,
        "tool": row.tool,
        "status": row.status,
        "actor": row.actor,
        "reason": row.reason,
        "requested_ms": row.requested_ms,
        "decided_ms": row.decided_ms,
        "pending": row.status == APPROVAL_PENDING,
    })
}
