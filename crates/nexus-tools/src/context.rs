//! 工具执行上下文：挂载根、会话标识、授权集、审计账本。

use std::path::PathBuf;
use std::sync::Arc;

use nexus_protocol::PermissionSet;
use nexus_store::Store;

/// 单次调用的执行上下文（由运行时终端循环/测试注入）。
#[derive(Clone)]
pub struct ToolContext {
    /// 工作区挂载根（必须已归一化；见 [`crate::sandbox::canonical_root`]）。
    pub workspace_root: PathBuf,
    pub session_id: String,
    /// 运行时授权集（审批/策略放行的结果）。门禁：工具声明权限 ⊆ authorized。
    pub authorized: PermissionSet,
    /// 审计账本；`None` = 纯路由模式（不写审计）。
    pub store: Option<Arc<Store>>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("workspace_root", &self.workspace_root)
            .field("session_id", &self.session_id)
            .field("authorized", &self.authorized)
            .field("store", &self.store.as_ref().map(|_| "<Store>"))
            .finish()
    }
}

impl ToolContext {
    pub fn new(workspace_root: PathBuf, session_id: impl Into<String>) -> Self {
        Self {
            workspace_root,
            session_id: session_id.into(),
            authorized: PermissionSet::EMPTY,
            store: None,
        }
    }

    pub fn with_authorized(mut self, authorized: PermissionSet) -> Self {
        self.authorized = authorized;
        self
    }

    pub fn with_store(mut self, store: Arc<Store>) -> Self {
        self.store = Some(store);
        self
    }
}
