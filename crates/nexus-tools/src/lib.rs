//! NexusAgent 工具层（阶段一）：工具契约执行面、工作区沙箱、权限门禁、受控终端与四件内置工具。
//! 对外经 [`ToolHost`] 统一执行并写只追加审计账本。

pub mod command;
pub mod context;
pub mod error;
pub mod host;
pub mod registry;
pub mod sandbox;
pub mod tools;

use nexus_protocol::ToolSpec;
use serde_json::Value;

pub use command::{CommandOutput, CommandRunner};
pub use context::ToolContext;
pub use error::{ToolError, ToolErrorKind};
pub use host::{AUDIT_TOOL_CALL, HostConfig, ToolHost};
pub use registry::ToolRegistry;
pub use sandbox::{canonical_root, resolve_within};

/// 工具统一契约：描述（[`ToolSpec`]）+ 执行 + 审计附加字段钩子。
///
/// - [`Tool::execute`] 只做参数校验与副作用；权限门禁由 [`ToolHost::execute`]
///   统一前置（工具声明权限 ⊆ 运行时授权集），工具自身不重复判权。
/// - [`Tool::audit_extra`] 供工具向审计 payload 合并领域字段（如 `http_fetch`
///   记录最终响应域名，防域名规避），默认空对象。
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn execute(&self, args: &Value, ctx: &ToolContext) -> error::Result<Value>;
    fn audit_extra(&self, _args: &Value, _result: &error::Result<Value>) -> Value {
        Value::Null
    }
}
