//! 阶段一装配：Store / Router / ToolHost / 审批门禁 → 唯一终端自主循环内核。
//!
//! CLI 与后续形态共用同一 [`TerminalLoop`] 实例；壳层只负责参数解析与呈现，
//! 不包含任何编排/调度逻辑。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nexus_model::{ModelConfig, PriceTable, Router};
use nexus_protocol::{ApprovalPolicy, Budget, Privacy};
use nexus_runtime::{
    AUDIT_APPROVAL_DECISION, ApprovalGate, PolicyGate, RuntimeConfig, TerminalLoop, TtyGate,
};
use nexus_store::Store;
use nexus_tools::{HostConfig, ToolHost};
use serde_json::json;

/// 终端默认命令白名单（argv[0] 精确匹配；可通过 `--shell-allow` 覆盖）。
pub const DEFAULT_SHELL_WHITELIST: &[&str] = &[
    "cargo", "rustc", "python", "python3", "git", "node", "npm", "npx", "cmd", "powershell",
    "pwsh", "bash", "sh",
];

/// 重启恢复时结清遗留审批的执行者标识。
pub const RECOVERY_ACTOR: &str = "system:recovered";
/// 重启恢复的拒绝理由（fail-safe：接收方已随进程消失）。
pub const RECOVERY_REASON: &str = "kernel restarted; fail-safe deny";

/// 审批门禁选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateChoice {
    /// 终端交互 `y/N`（默认拒绝，非交互 stdin 一律拒绝）。
    Tty,
    /// 策略自动放行（仅用于自动化测试或用户显式授权）。
    AutoApprove,
    /// 一律拒绝（fail-safe 演练）。
    DenyAll,
}

impl GateChoice {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tty" => Some(Self::Tty),
            "auto" | "auto-approve" => Some(Self::AutoApprove),
            "deny" | "deny-all" => Some(Self::DenyAll),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub workspace_root: PathBuf,
    pub config_path: PathBuf,
    pub db_path: PathBuf,
    pub shell_whitelist: Vec<String>,
    pub approval_policy: ApprovalPolicy,
    pub privacy: Privacy,
    pub budget: Budget,
    pub model: Option<String>,
    pub gate: GateChoice,
    pub max_tool_rounds: usize,
    pub max_context_chars: usize,
    pub verify_timeout: Duration,
}

impl EngineOptions {
    /// 便携默认：数据随包/工作区落盘；环境变量 `NEXUS_DB` / `NEXUS_CONFIG` / `NEXUS_WORKSPACE` 优先。
    pub fn portable_defaults() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let bundled = exe_dir.join("Config").join("model.toml");
        Self {
            db_path: env_path("NEXUS_DB")
                .unwrap_or_else(|| exe_dir.join("Data").join("nexus.db")),
            config_path: env_path("NEXUS_CONFIG").unwrap_or_else(|| {
                if bundled.is_file() {
                    bundled
                } else {
                    nexus_model::default_config_path()
                }
            }),
            workspace_root: env_path("NEXUS_WORKSPACE")
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
            shell_whitelist: DEFAULT_SHELL_WHITELIST.iter().map(|s| (*s).to_owned()).collect(),
            approval_policy: ApprovalPolicy::OnHighRisk,
            privacy: Privacy::Local,
            budget: Budget::default(),
            model: None,
            gate: GateChoice::Tty,
            max_tool_rounds: 12,
            max_context_chars: 32_000,
            verify_timeout: Duration::from_secs(600),
        }
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub struct Engine {
    pub store: Arc<Store>,
    pub loop_kernel: TerminalLoop,
    pub options: EngineOptions,
}

impl Engine {
    pub fn open(options: &EngineOptions) -> Result<Self, String> {
        if let Some(parent) = options.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create db directory {}: {e}", parent.display()))?;
        }
        let store = Arc::new(
            Store::open(&options.db_path)
                .map_err(|e| format!("open store {}: {e}", options.db_path.display()))?,
        );

        let config = ModelConfig::load(&options.config_path).map_err(|e| {
            format!(
                "load model config {} (set NEXUS_CONFIG or --config): {e}",
                options.config_path.display()
            )
        })?;
        let mut price = PriceTable::with_defaults();
        for (model, p) in &config.prices {
            price.insert(model.clone(), *p);
        }
        let router = Arc::new(
            Router::new(&config, Some(Arc::clone(&store)), price)
                .map_err(|e| format!("init model router: {e}"))?,
        );

        let host = ToolHost::new(HostConfig {
            shell_whitelist: options.shell_whitelist.clone(),
            ..HostConfig::default()
        });
        let gate: Arc<dyn ApprovalGate> = match options.gate {
            GateChoice::Tty => Arc::new(TtyGate::new(Some(Arc::clone(&store)))),
            GateChoice::AutoApprove => Arc::new(PolicyGate::auto_approve()),
            GateChoice::DenyAll => Arc::new(PolicyGate::deny_all()),
        };
        let runtime_config = RuntimeConfig {
            workspace_root: options.workspace_root.clone(),
            max_tool_rounds: options.max_tool_rounds,
            max_context_chars: options.max_context_chars,
            verify_timeout: options.verify_timeout,
            ..RuntimeConfig::default()
        };
        let loop_kernel = TerminalLoop::from_router(
            router,
            host,
            Some(Arc::clone(&store)),
            gate,
            runtime_config,
        );

        Ok(Self {
            store,
            loop_kernel,
            options: options.clone(),
        })
    }

    /// 重启恢复：上一进程遗留的待决审批按 fail-safe 结清为拒绝，并补写决定审计。
    pub fn recover_pending_approvals(&self) -> usize {
        let Ok(stale) = self.store.list_pending_approvals() else {
            return 0;
        };
        if stale.is_empty() {
            return 0;
        }
        let handled = self
            .store
            .reject_pending_approvals(RECOVERY_ACTOR, RECOVERY_REASON)
            .unwrap_or(0);
        for row in &stale {
            let _ = self.store.append_audit(
                AUDIT_APPROVAL_DECISION,
                Some(&row.session_id),
                Some(RECOVERY_ACTOR),
                &json!({
                    "code": row.code,
                    "kind": row.kind,
                    "risk": row.risk,
                    "tool": row.tool,
                    "approved": false,
                    "reason": RECOVERY_REASON,
                    "recovered": true,
                }),
            );
        }
        handled
    }
}
