//! 内置工具五件 + 注册入口 + 共享 IO 错误映射。

pub mod fs_read;
pub mod fs_write;
pub mod http_fetch;
pub mod shell_exec;
pub mod submit_result;

use std::path::Path;
use std::sync::Arc;

use crate::error::{Result, ToolError, ToolErrorKind};
use crate::host::HostConfig;
use crate::registry::ToolRegistry;

/// 注册全部内置工具到 `registry`。`shell_exec` 持从 `config` 构造的
/// [`CommandRunner`](crate::CommandRunner)（白名单/超时/输出上限）。
pub fn register_builtins(registry: &mut ToolRegistry, config: &HostConfig) -> Result<()> {
    registry.register(Arc::new(fs_read::FsRead))?;
    registry.register(Arc::new(fs_write::FsWrite))?;
    registry.register(Arc::new(shell_exec::ShellExec::from_config(config)))?;
    registry.register(Arc::new(http_fetch::HttpFetch))?;
    registry.register(Arc::new(submit_result::SubmitResult))?;
    Ok(())
}

/// IO 错误 → 工具错误：文件不存在 → [`ToolErrorKind::NotFound`]，其余 → [`ToolErrorKind::Io`]。
pub(crate) fn map_io(path: &Path, e: std::io::Error) -> ToolError {
    let kind = if e.kind() == std::io::ErrorKind::NotFound {
        ToolErrorKind::NotFound
    } else {
        ToolErrorKind::Io
    };
    ToolError::new(kind, format!("{}: {e}", path.display()))
}
