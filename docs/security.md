# 权限、沙箱与审批模型

## 权限位与工具门禁

`nexus-protocol` 定义四个权限位：`read`、`write`、`exec`、`network`（三级归组：只读 ∅/Read、写入 Write、执行联网 Exec/Network）。`ToolHost::execute` 统一顺序为：查工具（未注册也留痕）→ 权限门禁（工具声明权限 ⊆ 运行时授权集，否则 `Denied`）→ 执行 → 写一条 `tool_call` 审计（成功/失败/拒绝均留痕；`store=None` 时跳过）。

内置工具与声明权限（见 `crates/nexus-tools/src/tools/`）：

| 工具 | 权限 | 说明 |
|---|---|---|
| `fs_read` | `read` | 工作区内只读 |
| `submit_result` | ∅（只读级） | 提交子任务结果，产出 RESULT-BLOCK/v1 |
| `fs_write` | `write` | 工作区内写入 |
| `http_fetch` | `network` | 审计记录目标 `domain` |
| `shell_exec` | `exec` | 命令白名单 + 超时 + 输出上限，`HostConfig::default()` 白名单为空即全拒 |

## 工作区沙箱

`crates/nexus-tools/src/sandbox.rs::resolve_within` 采用「最深存在祖先 canonicalize + 尾部单段逐段拼接 + 前缀校验」：

- Windows 上经 `canonicalize` 消除 `\\?\` 长路径、短路径（8.3）、symlink/junction 与大小写差异；
- 尾部仅允许 `Component::Normal`（拒绝 `..` 与绝对路径逃逸）；
- `canonical_root` 先在启动时归一挂载根，所有解析均相对归一根比较，防止词法 `..` 绕过。

## 审批门禁与持久化

- 策略：`ApprovalPolicy = on_high_risk | always | never`。`PolicyGate::deny_all` 为默认 fail-safe；CLI `--yes` / MCP 壳与桌面壳注入 `ChannelGate` 接真实审批通道。
- 每次上门禁写两条 append-only 审计：`approval_requested` + `approval_decision`（批准/拒绝/策略放行均记，actor=`policy` 表示自动放行）。
- `approvals` 表（schema v2）持久化待决请求；重启时 `recover_pending_approvals()` 将遗留待决按 fail-safe 结清为拒绝，并在 stderr 输出恢复条数。
- 超时（300s）未决审批同样 fail-safe 拒绝；因此 UI 长时间搁置后需发起新任务验证审批，不能复用过期 `code`。
- MCP：`approvals_pending` 是全量事实源；`approval/respond {code, approved, reason?}` 答复；上行 `notifications/approval_request` 仅作即时提醒。
- 桌面：`GET /state` 的 notifications 为 drain 语义，UI 按 `code` 去重并结合 2s 全量轮询，避免丢通知或重复渲染。

## 数据主权与配置安全

- 本地版数据全部落自身 `Data/nexus.db`（SQLite WAL），默认零外发；仅显式配置 BYOK 或在线模型时向所选端点发送必要上下文。
- `Config/model.toml` 中 `api_key` 推荐用 `api_key_env` 引用环境变量；`LocalCfg`/`ProviderCfg`/`PlatformCfg` 的 `Debug` 实现与桌面 `config_get` 均掩码为 `***`。
- 桌面壳与内核之间为环回 HTTP + Bearer token + 随机端口；内核 stdout 只走协议帧，不混入日志。
