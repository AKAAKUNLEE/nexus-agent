//! `shell_exec`：受控终端（[Exec]）。argv 直 spawn，白名单/超时/截断/进程树终止
//! 由 [`CommandRunner`](crate::CommandRunner) 统一实施。

use std::sync::Arc;
use std::time::Duration;

use nexus_protocol::{Permission, PermissionSet, ToolSpec};
use serde_json::{Value, json};

use crate::Tool;
use crate::command::CommandRunner;
use crate::context::ToolContext;
use crate::error::{Result, ToolError, ToolErrorKind};
use crate::host::HostConfig;
use crate::sandbox::resolve_within;

pub struct ShellExec {
    runner: Arc<CommandRunner>,
}

impl ShellExec {
    /// 从宿主配置构造（白名单/默认超时/输出上限）。
    pub fn from_config(config: &HostConfig) -> Self {
        Self {
            runner: Arc::new(CommandRunner::new(
                config.shell_whitelist.clone(),
                config.default_timeout,
                config.max_output_bytes,
            )),
        }
    }
}

impl Tool for ShellExec {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_exec".into(),
            description: "受控终端：argv 直 spawn（不经 shell；白名单/超时/输出截断/进程树终止）"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "argv": {"type": "array", "items": {"type": "string"}},
                    "timeout_ms": {"type": "integer", "description": "缺省用宿主默认超时"},
                    "cwd": {"type": "string", "description": "工作目录（须在沙箱内）"}
                },
                "required": ["argv"]
            }),
            permissions: PermissionSet::from_permissions(&[Permission::Exec]),
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<Value> {
        let argv_val = args.get("argv").and_then(Value::as_array).ok_or_else(|| {
            ToolError::new(
                ToolErrorKind::InvalidArgs,
                "missing 'argv' (array of strings)",
            )
        })?;
        let mut argv = Vec::with_capacity(argv_val.len());
        for v in argv_val {
            let s = v.as_str().ok_or_else(|| {
                ToolError::new(ToolErrorKind::InvalidArgs, "argv entries must be strings")
            })?;
            argv.push(s.to_owned());
        }
        if argv.is_empty() {
            return Err(ToolError::new(ToolErrorKind::InvalidArgs, "argv is empty"));
        }

        let timeout = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .map(Duration::from_millis);
        let cwd = match args.get("cwd").and_then(Value::as_str) {
            Some(c) => Some(resolve_within(&ctx.workspace_root, c)?),
            None => None,
        };

        let out = self.runner.run(&argv, cwd.as_deref(), timeout)?;
        // 非零退出码不是错误：作为 exit_code 数据返回，由 Agent 判断。
        Ok(json!({
            "exit_code": out.exit_code,
            "stdout": out.stdout,
            "stderr": out.stderr,
            "truncated": out.truncated,
        }))
    }
}
