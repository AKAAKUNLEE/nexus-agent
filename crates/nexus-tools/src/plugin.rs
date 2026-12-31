//! 插件宿主：独立进程 + NDJSON JSON-RPC 2.0 over stdio + manifest 最小授权。
//!
//! 与 MCP **不兼容也不调用**（策划案 L79 硬约束）。安全要点（L149-150、L186）：
//! - 插件运行于独立进程，按 `plugin.manifest.json` 最小授权；
//! - 宿主强制 `manifest.tools[]` 白名单：`tools/call` 名不在清单 → 宿主层直接
//!   [`ToolErrorKind::Denied`]，**不转发**给插件（插件越权防线）；
//! - 每次 RPC 超时 → 进程树终止；stdout 仅承载协议，stderr 不当协议解析。

use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nexus_protocol::{PermissionSet, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Tool;
use crate::command::kill_tree;
use crate::context::ToolContext;
use crate::error::{Result, ToolError, ToolErrorKind};

/// 默认单次 RPC 超时。
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// `plugin.manifest.json` 的单个工具声明。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: Value,
    pub permissions: PermissionSet,
}

/// `plugin.manifest.json`：`{name, version, permissions, command(argv), tools[]}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    /// 插件被授予的权限上限（最小授权；逐工具声明须为其子集）。
    pub permissions: PermissionSet,
    /// 启动插件的 argv（直 spawn，不经 shell）。
    pub command: Vec<String>,
    pub tools: Vec<PluginToolSpec>,
}

impl PluginManifest {
    pub fn from_json_str(s: &str) -> Result<Self> {
        let manifest: PluginManifest = serde_json::from_str(s)
            .map_err(|e| ToolError::new(ToolErrorKind::Plugin, format!("parse manifest: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn from_path(path: &std::path::Path) -> Result<Self> {
        let s = std::fs::read_to_string(path).map_err(|e| {
            ToolError::new(
                ToolErrorKind::Io,
                format!("read manifest {}: {e}", path.display()),
            )
        })?;
        Self::from_json_str(&s)
    }

    /// 结构校验：name/version/command/tools 非空、工具名不重复、逐工具权限 ⊆ 插件授权。
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(ToolError::new(
                ToolErrorKind::InvalidArgs,
                "manifest name is empty",
            ));
        }
        if self.version.trim().is_empty() {
            return Err(ToolError::new(
                ToolErrorKind::InvalidArgs,
                "manifest version is empty",
            ));
        }
        if self.command.is_empty() {
            return Err(ToolError::new(
                ToolErrorKind::InvalidArgs,
                "manifest command is empty",
            ));
        }
        if self.tools.is_empty() {
            return Err(ToolError::new(
                ToolErrorKind::InvalidArgs,
                "manifest tools is empty",
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for tool in &self.tools {
            if !seen.insert(tool.name.as_str()) {
                return Err(ToolError::new(
                    ToolErrorKind::InvalidArgs,
                    format!("duplicate tool name '{}' in manifest", tool.name),
                ));
            }
            // 最小授权：逐工具权限不得超过插件被授予的上限。
            if !tool.permissions.subset_of(&self.permissions) {
                return Err(ToolError::new(
                    ToolErrorKind::InvalidArgs,
                    format!(
                        "tool '{}' permissions exceed manifest grant (least-privilege violation)",
                        tool.name
                    ),
                ));
            }
        }
        Ok(())
    }

    /// 白名单查询：工具是否在清单内声明。
    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name == name)
    }
}

/// 插件进程宿主：管理一个插件子进程的 NDJSON JSON-RPC 会话。
pub struct PluginHost {
    manifest: PluginManifest,
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    next_id: i64,
    rpc_timeout: Duration,
}

impl PluginHost {
    /// spawn 插件进程（`manifest.command` argv 直 spawn），起 stdout 读线程。
    pub fn spawn(manifest: PluginManifest, rpc_timeout: Duration) -> Result<Self> {
        Self::spawn_with_env(manifest, rpc_timeout, &[])
    }

    /// 同 [`PluginHost::spawn`]，但为插件子进程注入环境变量（配置/密钥/测试夹具）。
    pub fn spawn_with_env(
        manifest: PluginManifest,
        rpc_timeout: Duration,
        env: &[(&str, &str)],
    ) -> Result<Self> {
        manifest.validate()?;
        let mut command = Command::new(&manifest.command[0]);
        command
            .args(&manifest.command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // stderr 不当协议解析（仅日志），置空避免污染 stdout。
            .stderr(Stdio::null());
        for (key, value) in env {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.process_group(0);
            }
        }
        let mut child = command.spawn().map_err(|e| {
            ToolError::new(
                ToolErrorKind::Plugin,
                format!("spawn plugin '{}': {e}", manifest.name),
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ToolError::new(ToolErrorKind::Plugin, "plugin stdin is not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::new(ToolErrorKind::Plugin, "plugin stdout is not piped"))?;

        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                        if trimmed.trim().is_empty() {
                            continue;
                        }
                        if tx.send(trimmed).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Self {
            manifest,
            child,
            stdin,
            rx,
            next_id: 1,
            rpc_timeout,
        })
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    /// 握手。
    pub fn initialize(&mut self) -> Result<Value> {
        self.rpc("initialize", json!({"protocol": "nexus-plugin/v1"}))
    }

    /// 列举插件自报工具（仍须与 manifest 白名单对账，见 [`PluginTool`]）。
    pub fn list_tools(&mut self) -> Result<Vec<PluginToolSpec>> {
        let result = self.rpc("tools/list", json!({}))?;
        let arr = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ToolError::new(
                    ToolErrorKind::Plugin,
                    "tools/list result missing 'tools' array",
                )
            })?;
        arr.iter()
            .map(|v| {
                serde_json::from_value::<PluginToolSpec>(v.clone()).map_err(|e| {
                    ToolError::new(ToolErrorKind::Plugin, format!("parse tool spec: {e}"))
                })
            })
            .collect()
    }

    /// 调用插件工具。**白名单强制**：名不在清单 → Denied（不转发）。
    pub fn call_tool(&mut self, name: &str, args: Value) -> Result<Value> {
        if !self.manifest.has_tool(name) {
            return Err(ToolError::new(
                ToolErrorKind::Denied,
                format!(
                    "tool '{name}' is not declared in plugin manifest '{}' (least-privilege rejection)",
                    self.manifest.name
                ),
            ));
        }
        self.rpc("tools/call", json!({"name": name, "arguments": args}))
    }

    /// 优雅关停：发 shutdown（尽力而为）后进程树终止并回收。
    pub fn shutdown(&mut self) -> Result<()> {
        let _ = self.rpc("shutdown", json!({}));
        kill_tree(self.child.id() as i64);
        let _ = self.child.wait();
        Ok(())
    }

    fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut line = serde_json::to_string(&req).map_err(|e| {
            ToolError::new(ToolErrorKind::Plugin, format!("serialize request: {e}"))
        })?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .map_err(|e| ToolError::new(ToolErrorKind::Plugin, format!("write request: {e}")))?;
        self.stdin
            .flush()
            .map_err(|e| ToolError::new(ToolErrorKind::Plugin, format!("flush request: {e}")))?;

        let resp_line = match self.rx.recv_timeout(self.rpc_timeout) {
            Ok(l) => l,
            Err(RecvTimeoutError::Timeout) => {
                kill_tree(self.child.id() as i64);
                return Err(ToolError::new(
                    ToolErrorKind::Timeout,
                    format!(
                        "plugin '{}' rpc '{method}' timed out after {} ms; process tree killed",
                        self.manifest.name,
                        self.rpc_timeout.as_millis()
                    ),
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(ToolError::new(
                    ToolErrorKind::Plugin,
                    format!("plugin '{}' stdout reader died", self.manifest.name),
                ));
            }
        };

        let resp: Value = serde_json::from_str(&resp_line).map_err(|e| {
            ToolError::new(
                ToolErrorKind::Plugin,
                format!("malformed response from plugin: {e}; line={resp_line:?}"),
            )
        })?;
        if resp.get("id").and_then(Value::as_i64) != Some(id) {
            return Err(ToolError::new(
                ToolErrorKind::Plugin,
                format!("response id mismatch: expected {id}, got {resp}"),
            ));
        }
        if let Some(err) = resp.get("error").filter(|v| !v.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("plugin error");
            return Err(ToolError::new(ToolErrorKind::Plugin, msg.to_owned()));
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        // 兜底回收：未显式 shutdown 时至少终止进程树（不 wait，避免阻塞）。
        kill_tree(self.child.id() as i64);
    }
}

/// 把插件工具包装为 [`Tool`]（可注册进 [`ToolRegistry`](crate::ToolRegistry)）。
///
/// 权限声明取自 manifest 逐工具条目，供 [`ToolHost`](crate::ToolHost) 门禁；
/// 实际执行经共享 [`PluginHost`] 转发（Mutex 串行化，满足 `Send + Sync`）。
pub struct PluginTool {
    spec: ToolSpec,
    host: Arc<Mutex<PluginHost>>,
    tool_name: String,
}

impl PluginTool {
    pub fn new(tool: &PluginToolSpec, host: Arc<Mutex<PluginHost>>) -> Self {
        Self {
            spec: ToolSpec {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
                permissions: tool.permissions,
            },
            host,
            tool_name: tool.name.clone(),
        }
    }
}

impl Tool for PluginTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn execute(&self, args: &Value, _ctx: &ToolContext) -> Result<Value> {
        let mut host = self
            .host
            .lock()
            .map_err(|_| ToolError::new(ToolErrorKind::Plugin, "plugin host mutex poisoned"))?;
        host.call_tool(&self.tool_name, args.clone())
    }
}

/// 由 manifest 工具清单构造全部 [`PluginTool`]（共享同一宿主）。
pub fn plugin_tools(specs: &[PluginToolSpec], host: Arc<Mutex<PluginHost>>) -> Vec<Arc<dyn Tool>> {
    specs
        .iter()
        .map(|t| Arc::new(PluginTool::new(t, host.clone())) as Arc<dyn Tool>)
        .collect()
}
