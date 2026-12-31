//! Engine 接线层（T7）：装配 CLI 与 MCP 壳共享的完整能力集。
//!
//! 同源约束（策划案 L69）：壳层不得各自实现编排逻辑——本模块把
//! Store / Router / ToolHost / Runtime 一次装配，两种壳复用同一 Engine。
//! 数据主权（L148）：Router 携带 store，模型调用/降级审计直写账本。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nexus_model::{ModelConfig, PriceTable, Router};
use nexus_runtime::{
    AUDIT_APPROVAL_DECISION, ApprovalGate, ApprovalResponder, ChannelGate, RoleTable, Runtime,
    RuntimeConfig,
};
use nexus_store::Store;
use nexus_tools::{HostConfig, ToolHost};
use serde_json::json;

/// 重启恢复时结清遗留审批的执行者标识（写入 `approvals.actor` 与审计）。
pub const RECOVERY_ACTOR: &str = "system:recovered";
/// 重启恢复的拒绝理由（fail-safe：接收方已随进程消失）。
pub const RECOVERY_REASON: &str = "kernel restarted; fail-safe deny";

/// 引擎装配选项（CLI 参数可逐项覆盖；默认遵循便携原则：程序与数据同目录）。
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// SQLite 数据库路径。默认 `exe_dir/Data/nexus.db`。
    pub db_path: PathBuf,
    /// 模型配置路径。`None` = `ModelConfig::load_default()`
    /// （`NEXUS_CONFIG` 环境变量优先，否则 cwd `Config/model.toml`）。
    pub config_path: Option<PathBuf>,
    /// 工作区根（工具沙箱挂载根）。默认 cwd。
    pub workspace_root: PathBuf,
    /// 审批等待超时（fail-safe：超时拒绝）。
    pub approval_timeout: Duration,
}

impl EngineOptions {
    /// 便携默认：db/config 相对可执行文件目录，workspace 为 cwd。
    ///
    /// 环境变量优先（壳层/测试/多实例部署的覆盖入口）：
    /// `NEXUS_DB`、`NEXUS_CONFIG`、`NEXUS_WORKSPACE`。
    pub fn portable_defaults() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let bundled = exe_dir.join("Config").join("model.toml");
        Self {
            db_path: env_path("NEXUS_DB").unwrap_or_else(|| exe_dir.join("Data").join("nexus.db")),
            config_path: env_path("NEXUS_CONFIG").or_else(|| bundled.is_file().then_some(bundled)),
            workspace_root: env_path("NEXUS_WORKSPACE")
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
            approval_timeout: Duration::from_secs(300),
        }
    }
}

/// 读取路径型环境变量（空值视为未设置）。
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 装配错误。
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("model config: {0}")]
    Model(#[from] nexus_model::ModelError),
    #[error("store: {0}")]
    Store(#[from] nexus_store::StoreError),
}

pub type Result<T> = std::result::Result<T, EngineError>;

/// 引擎：壳层共享的完整能力集（store / router / runtime / tools + 审批响应端）。
pub struct Engine {
    store: Arc<Store>,
    router: Arc<Router>,
    runtime: Arc<Runtime>,
    tools: Arc<ToolHost>,
    /// 审批响应端（仅 ChannelGate 装配时持有；壳层经其收请求、回决定）。
    responder: Option<ApprovalResponder>,
    /// 模型配置路径（`None` = 加载时走默认路径解析；T8 设置视图经此定位文件）。
    config_path: Option<PathBuf>,
}

impl Engine {
    /// 生产装配：开库 → 加载模型配置 → Router（带 store 审计）→ ToolHost → Runtime。
    ///
    /// 门禁由调用方注入（CLI 交互 ChannelGate / `--yes` PolicyGate / MCP 通道）；
    /// `responder` 仅在 ChannelGate 装配时传入，供壳层线程对接审批请求。
    pub fn open(
        options: &EngineOptions,
        gate: Arc<dyn ApprovalGate>,
        responder: Option<ApprovalResponder>,
    ) -> Result<Engine> {
        Self::assemble(options, Self::open_store(options)?, gate, responder)
    }

    /// 开库（便携原则：`Data/` 等数据目录随包分发时可能缺失，先建父目录）。
    fn open_store(options: &EngineOptions) -> Result<Arc<Store>> {
        if let Some(parent) = options.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        Ok(Arc::new(Store::open(&options.db_path)?))
    }

    /// 用已就位的库装配其余组件。
    ///
    /// 开库与装配分开，是因为通道门禁要在**发出请求之前**就能把待决审批
    /// 写进同一个库（[`open_with_channel_gate`]）。
    fn assemble(
        options: &EngineOptions,
        store: Arc<Store>,
        gate: Arc<dyn ApprovalGate>,
        responder: Option<ApprovalResponder>,
    ) -> Result<Engine> {
        let model_cfg = match &options.config_path {
            Some(path) => ModelConfig::load(path)?,
            None => ModelConfig::load_default()?,
        };
        // 价目表：内置参考价 + 配置覆盖（`[prices.<model>]`）。
        let mut price = PriceTable::with_defaults();
        for (model, p) in &model_cfg.prices {
            price.insert(model.clone(), *p);
        }
        let router = Arc::new(Router::new(&model_cfg, Some(store.clone()), price)?);
        let tools = Arc::new(ToolHost::new(HostConfig::default()));
        let runtime = Arc::new(Runtime::new(
            store.clone(),
            router.clone(),
            tools.clone(),
            gate,
            RoleTable::new(),
            RuntimeConfig {
                workspace_root: options.workspace_root.clone(),
                approval_timeout: options.approval_timeout,
                ..Default::default()
            },
        ));
        Ok(Engine {
            store,
            router,
            runtime,
            tools,
            responder,
            config_path: options.config_path.clone(),
        })
    }

    /// 测试/注入装配：直接给定各组件（内存库 + mock 模型端点等）。
    pub fn with_parts(
        store: Arc<Store>,
        router: Arc<Router>,
        tools: Arc<ToolHost>,
        gate: Arc<dyn ApprovalGate>,
        responder: Option<ApprovalResponder>,
        config: RuntimeConfig,
    ) -> Engine {
        let runtime = Arc::new(Runtime::new(
            store.clone(),
            router.clone(),
            tools.clone(),
            gate,
            RoleTable::new(),
            config,
        ));
        Engine {
            store,
            router,
            runtime,
            tools,
            responder,
            config_path: None,
        }
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// 模型配置路径（装配时给定的覆盖路径；`None` = 默认路径解析）。
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub fn router(&self) -> &Arc<Router> {
        &self.router
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }

    pub fn tools(&self) -> &Arc<ToolHost> {
        &self.tools
    }

    pub fn responder(&self) -> Option<&ApprovalResponder> {
        self.responder.as_ref()
    }

    /// 取走审批响应端（MCP 壳交中继线程持有；CLI 壳自行对接交互 stdin）。
    pub fn take_responder(&mut self) -> Option<ApprovalResponder> {
        self.responder.take()
    }

    /// 重启恢复（T8）：把上一进程遗留的待决审批按 fail-safe 结清为拒绝。
    ///
    /// 那些请求的接收方已随进程消失，继续挂着会让控制台出现
    /// 「能看见但答不了」的审批。每条结清都补写 `approval_decision` 审计
    /// （带 `recovered: true`），保持账本完整。返回处理条数。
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
            let payload = json!({
                "code": row.code,
                "kind": row.kind,
                "risk": row.risk,
                "tool": row.tool,
                "approved": false,
                "reason": RECOVERY_REASON,
                "recovered": true,
            });
            let _ = self.store.append_audit(
                AUDIT_APPROVAL_DECISION,
                Some(&row.task_code),
                row.subtask_id.as_deref(),
                Some(RECOVERY_ACTOR),
                &payload,
            );
        }
        handled
    }
}

/// MCP 壳装配：[`ChannelGate`] + 审批响应端一并交给 Engine，
/// 由 [`crate::mcp`] 的中继线程对接宿主审批通知。
///
/// 待决审批落进引擎同一个库（T8）：桌面控制台据此列出「还有哪些在等我决定」，
/// 进程重启后也能按 fail-safe 结清遗留项（[`Engine::recover_pending_approvals`]）。
pub fn open_with_channel_gate(options: &EngineOptions) -> Result<Engine> {
    let store = Engine::open_store(options)?;
    let (gate, responder) =
        ChannelGate::pair_with_store(options.approval_timeout, Some(Arc::clone(&store)));
    Engine::assemble(options, store, gate, Some(responder))
}
