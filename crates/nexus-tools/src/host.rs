//! 工具宿主：统一执行入口 + 权限门禁 + 审计账本（append-only，尽力而为）。
//!
//! `execute` 流程：查工具（未找到也留痕）→ 权限门禁（工具声明 ⊆ 授权集，
//! 缺口拒绝并留痕）→ 执行 → 审计（成功/失败/拒绝均一条 `tool_call`）。
//! 审计沿用 T4 Router 的尽力而为模式：`store=None` 跳过、写失败不阻断执行。

use std::time::{Duration, Instant};

use nexus_protocol::{Permission, PermissionSet, ToolCall};
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::error::{Result, ToolError, ToolErrorKind};
use crate::registry::ToolRegistry;
use crate::tools::register_builtins;

/// 审计账本中工具调用事件的 kind。
pub const AUDIT_TOOL_CALL: &str = "tool_call";

/// 宿主配置：受控终端白名单/超时/输出上限（T6/配置层注入放行集）。
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// 可执行文件白名单（argv[0] 精确匹配）；默认空 = shell 全拒（最小权限）。
    pub shell_whitelist: Vec<String>,
    pub default_timeout: Duration,
    pub max_output_bytes: usize,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            shell_whitelist: Vec::new(),
            default_timeout: Duration::from_secs(30),
            max_output_bytes: 1 << 20,
        }
    }
}

/// 工具宿主：注册表 + 配置；[`ToolHost::execute`] 统一做查工具 → 门禁 → 执行 → 审计。
pub struct ToolHost {
    registry: ToolRegistry,
    config: HostConfig,
}

impl ToolHost {
    /// 构造并注册全部内置工具（五件）。内置注册不会失败，失败即编程错误。
    pub fn new(config: HostConfig) -> Self {
        let mut registry = ToolRegistry::new();
        register_builtins(&mut registry, &config).expect("builtin tool registration is infallible");
        Self { registry, config }
    }

    /// 以既有注册表构造（测试 / 插件工具注册用）。
    pub fn with_registry(registry: ToolRegistry, config: HostConfig) -> Self {
        Self { registry, config }
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    /// 执行一次工具调用。无论成功/失败/拒绝都写一条 `tool_call` 审计
    /// （`store=None` 时跳过）。返回工具输出；错误以 [`ToolError`] 携带分类。
    pub fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<Value> {
        let started = Instant::now();

        let Some(tool) = self.registry.get(&call.tool) else {
            let err = ToolError::new(
                ToolErrorKind::NotFound,
                format!("tool '{}' is not registered", call.tool),
            );
            self.audit(ctx, &call.tool, &Err(err.clone()), started, &Value::Null);
            return Err(err);
        };

        // 权限门禁：工具声明权限 ⊆ 运行时授权集；缺口 → Denied + 留痕。
        let declared = tool.spec().permissions;
        let missing = missing_permissions(&declared, &ctx.authorized);
        if !missing.is_empty() {
            let err = ToolError::new(
                ToolErrorKind::Denied,
                format!(
                    "tool '{}' requires permissions {missing:?} but not authorized",
                    call.tool
                ),
            );
            self.audit(ctx, &call.tool, &Err(err.clone()), started, &Value::Null);
            return Err(err);
        }

        let result = tool.execute(&call.args, ctx);
        let extra = tool.audit_extra(&call.args, &result);
        self.audit(ctx, &call.tool, &result, started, &extra);
        result
    }

    /// 写审计（尽力而为）。payload 通用字段 `{tool, ok, latency_ms, error?}`，
    /// 并把 `audit_extra` 返回对象的键合并进来（如 `http_fetch` 的 `domain`）。
    fn audit(
        &self,
        ctx: &ToolContext,
        tool: &str,
        outcome: &Result<Value>,
        started: Instant,
        extra: &Value,
    ) {
        let Some(store) = ctx.store.as_ref() else {
            return;
        };
        let mut payload = serde_json::Map::new();
        payload.insert("tool".into(), json!(tool));
        payload.insert("ok".into(), json!(outcome.is_ok()));
        payload.insert(
            "latency_ms".into(),
            json!(started.elapsed().as_millis() as i64),
        );
        if let Err(e) = outcome {
            payload.insert(
                "error".into(),
                json!({ "kind": e.kind.as_str(), "message": e.message }),
            );
        }
        if let Value::Object(extra_obj) = extra {
            for (k, v) in extra_obj {
                payload.insert(k.clone(), v.clone());
            }
        }
        let _ = store.append_audit(
            AUDIT_TOOL_CALL,
            Some(&ctx.task_code),
            ctx.subtask_id.as_deref(),
            Some("tools"),
            &Value::Object(payload),
        );
    }
}

/// 返回 `declared` 中未被 `authorized` 覆盖的权限位名（门禁缺口，用于报错文案）。
fn missing_permissions(declared: &PermissionSet, authorized: &PermissionSet) -> Vec<&'static str> {
    let mut missing = Vec::new();
    for (perm, name) in [
        (Permission::Read, "read"),
        (Permission::Write, "write"),
        (Permission::Exec, "exec"),
        (Permission::Network, "network"),
    ] {
        if declared.contains(perm) && !authorized.contains(perm) {
            missing.push(name);
        }
    }
    missing
}
