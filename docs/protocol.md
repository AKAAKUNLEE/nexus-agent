# NexusAgent 协议与网关契约（v1）

独立协议，`PROTOCOL_VERSION = "v1"`，M2 前冻结；字段变更须升版本。定义见 `crates/nexus-protocol/src/lib.rs`。

## TASK-CARD/v1

```json
{
  "protocol_version": "v1",
  "code": "task-20261231-0001",
  "goal": "分析并汇总两份材料",
  "dag": [
    { "id": "s1", "role": "executor", "depends_on": [], "input": "读取材料 A", "budget": { "max_tokens": 4000, "max_cost_micros": 500000, "max_retries": 1 } },
    { "id": "s2", "role": "reviewer", "depends_on": ["s1"], "input": "复核汇总", "budget": { "max_retries": 0 } }
  ],
  "constraints": { "max_parallel": 3, "privacy": "local", "deadline_secs": null },
  "approval_policy": "on_high_risk",
  "context_refs": []
}
```

`validate` 规则：`code` 非空、`dag` 非空、子任务 `id` 非空唯一、无自依赖、依赖必须存在、无环（Kahn）、`budget` 拒绝 0 值上限；`role` 只允许 `planner|researcher|executor|reviewer`；`privacy` 为 `local|byok|cloud`；`approval_policy` 为 `on_high_risk|always|never`。

## RESULT-BLOCK/v1

```json
{
  "protocol_version": "v1",
  "code": "s1",
  "status": "done",
  "summary": "...",
  "artifacts": [],
  "usage": { "tokens_in": 6, "tokens_out": 6, "cost_micros": 0, "elapsed_ms": 12 },
  "error": null
}
```

`status` 为 `done|failed|cancelled`。

## EVENT/v1

```json
{
  "protocol_version": "v1",
  "seq": 1,
  "ts_ms": 1798676298512,
  "task_code": "task-20261231-0001",
  "subtask_id": null,
  "kind": "approval_requested",
  "payload": {}
}
```

`seq` 单调递增，写入 SQLite 审计账本；`audit_query` 支持 `after_seq` 增量拉取（`code` 为精确 `task_code` 过滤，不接受空串查全库）。桌面账本视图即按 `after_seq` 增量刷新。

## MCP 壳（stdio JSON-RPC 2.0）

启动：`nexus-server --mcp` 或 `nexus-server mcp`。stdout 只走协议帧，日志与提示走 stderr。

工具清单（11 项）：

| 工具 | 用途 |
|---|---|
| `task_run` | 提交并执行任务卡（阻塞至终态） |
| `task_resume` | 从检查点续跑 |
| `task_status` | 查询任务状态与子任务明细，返回 `{task:...}` |
| `audit_query` | 审计流查询，返回 `{audit:...}` |
| `tools_list` | 内置工具清单，返回 `{tools:...}` |
| `tasks` | 任务列表 |
| `task_cancel` | 取消任务 |
| `approvals_pending` | 待决审批全量列表（唯一事实源） |
| `usage_summary` | 全库用量/成本汇总 |
| `config_get` / `config_set` | 读取/写入 `Config/model.toml` 标量（需重启生效） |

非工具方法：`approval/respond {code, approved, reason?}` → `{ok:true}`，`code` 必填。
上行通知：`{"jsonrpc":"2.0","method":"notifications/approval_request","params":{code,kind,task_code,subtask_id,risk,tool,detail}}`。`detail` 可能是字符串或对象（计划审批为对象）。

`tools/call` 统一返回 `{content:[{type:"text",text:"<载荷JSON字符串>"}], isError}`，消费端须对 `text` 做二次 `JSON.parse`。

## 桌面环回 HTTP 网关

`apps/desktop/src-tauri/src/gateway.rs` 用 `std::net` 手写 HTTP/1.1，壳启动时生成随机 Bearer token 并通过 `WebviewWindowBuilder::initialization_script` 在页面加载前注入 `window.__NEXUS_GATEWAY__ = {"port": N, "token": "..."}`。

| 端点 | 认证 | 说明 |
|---|---|---|
| `GET /healthz` | 无 | `{ok:true, kernel_alive:bool}` |
| `GET /state` | Bearer | `{ok:true, kernel:{alive}, notifications:[...]}`；notifications 为 drain 语义（取走即清空） |
| `POST /rpc` | Bearer | JSON-RPC 2.0 转发至常驻 `KernelSession`；响应 `id` 覆写为请求 `id`；网关级错误回 error 帧（-32700/-32600/-32000） |

401（缺/错 token）、404（未知路径）、OPTIONS 204（CORS 白名单）。前端 `apps/web/src/api.ts` 与 `store.ts` 基于 `useSyncExternalStore` 轮询：`task_run` 会阻塞至终态，故 UI 采用 fire-and-forget 提交 + `task_status` 轮询推进 DAG；审批采用 `approvals_pending` 2s 全量兜底 + `/state` drain 通知即时增强，按 `code` 去重。

## 本地 Web / 云端服务 HTTP 面（M2-B）

`crates/nexus-server/src/serve.rs` 用 `std::net` 手写 HTTP/1.1（零新依赖），`nexus-server --serve`（默认 `127.0.0.1:17625`）与 `--cloud`（默认 `0.0.0.0:17626`）共用同一套 HTTP 壳与 `Engine`。非环回绑定强制 Bearer token；未指定 `--token` 时自动生成并输出到 stderr。`/healthz` 与 `OPTIONS` 免鉴权，其余端点缺/错 token 回 401。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/healthz` | GET | `{ok:true, kernel_alive:true, service:"local-web"\|"cloud"}` |
| `/api/tasks` | GET / POST | 任务列表 / 提交 `TASK-CARD/v1`（202 `{ok, code, status:"accepted"}`） |
| `/api/tasks/{code}` | GET | 任务状态与子任务明细（与 `status_json` 同形态） |
| `/api/subtasks/{code}` | GET | 子任务列表 |
| `/api/audit/{code}` | GET | `?after_seq=&kind=&limit=`，审计增量 |
| `/api/usage` | GET | `?code=`，用量/成本汇总（与 MCP `usage_summary` 同口径） |
| `/api/approvals/pending` | GET | 待决审批（ChannelGate 落库） |
| `/api/approvals/respond` | POST | `{code, approved, reason?}` 答复审批 |
| `/api/bundles` | GET / POST | `?code=` 导出 / 提交 `TASK-BUNDLE/v1` 导入 |
| `/api/events/{code}` | GET | `?after_seq=`；将 `audit_log` 增量包装为 `EVENT/v1` SSE 帧（`id:` / `event: event` / `data:`），300ms 轮询 |
| `/*` | GET | `--web-dir` 静态托管 SPA（路径回退 `index.html`，canonicalize 防目录穿越） |

审批走 `ChannelGate` + `ApprovalDecisionSink`，启动时 `recover_pending_approvals()` 将遗留待决项按 fail-safe 结清为拒绝并补审计。

## 云端多租户与用户级鉴权（M3-A）

`--cloud --multi-tenant`（或 `ServeOptions.multi_tenant = true`）在保留同一 `Engine` 的前提下启用用户级鉴权与租户隔离；不带 `--multi-tenant` 时维持 M2 单令牌 beta 行为。

### Schema v3

`PRAGMA user_version = 3` 新增四张表，不改动 v1 `tasks` 表结构，保证 `TASK-BUNDLE/v1` 与四形态语义指纹完全兼容：

| 表 | 用途 |
|---|---|
| `tenants(id, name, plan, created_ms, updated_ms)` | 租户与套餐 |
| `users(id, tenant_id, username, role, created_ms)` | 用户，`role ∈ owner\|admin\|member` |
| `api_tokens(id, user_id, tenant_id, token_hash, label, created_ms, last_used_ms, revoked_ms)` | 用户令牌；仅存纯 Rust SHA-256 摘要，明文 `nt_<64hex>` 只在签发时返回一次 |
| `task_tenants(task_code, tenant_id, bound_ms)` | 任务归属；`claim_task_tenant` 拒绝跨租户抢占同名任务码 |

首次以 `--multi-tenant` 启动且库内无租户时，自动创建 `default` 租户（`pro`）、owner `admin` 并打印一次性引导令牌到 stderr；重启不重复引导。

### 隔离规则

- 所有 `/api/*` 必须携带 `Authorization: Bearer nt_...`；无效/已撤销令牌回 401；`/healthz` 免鉴权。
- 任务提交、任务包导入先 `claim_task_tenant`，跨租户同名任务码回 403。
- `/api/tasks`、`/api/tasks/{code}`、`/api/subtasks/{code}`、`/api/audit/{code}`、`/api/events/{code}`、`/api/bundles`、`/api/approvals/*` 仅返回本租户任务；不可见任务回 404（不泄露存在性）。
- `/api/usage` 与 `/api/admin/usage` 按「归属租户的任务 → 子任务结果中的 `usage`」汇总，避免 `Router` 无 `task_code` 的 `model_call` 审计导致串户；并发任务归属精确。

### 管理面（仅 `owner` / `admin`，其余角色 403）

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/admin/tenants` | GET / POST | 列出租户 / 创建租户并同时建立 owner 与一次性引导令牌（201） |
| `/api/admin/users` | GET / POST | 本租户用户列表 / 创建用户（`tenant_id` 越界回 403） |
| `/api/admin/tokens` | GET / POST | 本租户令牌元数据（不含摘要与明文）/ 为租户内用户签发令牌（201 返回 `raw_token`） |
| `/api/admin/tokens/revoke` | POST | `{id}` 撤销本租户令牌；跨租户令牌回 403 |
| `/api/admin/usage` | GET | 本租户用量/成本汇总（`scope:"tenant"`） |

### 套餐配额与计量计费（M3-B）

Schema v4 新增 `plan_quotas(plan, max_tasks_per_day, max_tokens_per_month, max_cost_micros_per_month)`（`-1` 表示不限）与 `tenant_usage_daily(tenant_id, day, task_code, tokens_in, tokens_out, cost_micros, recorded_ms)`（主键 `(tenant_id, day, task_code)`，按任务幂等记账）。

默认套餐：`free` 20 任务/日、20 万 token/月；`pro` 200 任务/日、500 万 token/月；`enterprise` 不限。可通过 `Store::set_quota` 覆盖。

- `POST /api/tasks` 与 `POST /api/bundles` 在 `--multi-tenant` 下先做配额检查，超限回 `402 Payment Required` 与原因（日任务数 / 月 token / 月费用）；随后才 `claim_task_tenant`，避免超限占用任务码。
- 任务执行完成后，内核工作线程以 `RunOutcome.result.usage` 调用 `record_task_usage` 幂等落账；重复导入/回放不重复计费。
- `GET /api/admin/billing?period=YYYY-MM`（默认当月，仅 owner/admin）返回 `{scope, tenant_id, plan, effective_plan, period, quota, today, month, entries}`；非法 period 回 400，非管理员 403；owner 可带 `?tenant_id=` 查看跨租户账单，普通 admin 越界回 403。
- 按任务幂等记账与配额门禁均使用 `effective_plan`：`past_due` / `canceled` 时自动降级到 `free`。

### 订阅生命周期、转化指标与管理后台（M3-C）

Schema v5 新增 `subscriptions(tenant_id, plan, status, price_micros_per_month, started_ms, current_period_start_ms, current_period_end_ms, cancel_at_period_end, renewed_count, updated_ms)` 与 `billing_events(id, tenant_id, kind, from_plan, to_plan, amount_micros, ts_ms, detail)`。

订阅状态 `trial|active|past_due|canceled`；未显式落订阅行的租户按 `tenants.plan` 合成只读默认订阅（`free`→`trial`，付费→`active`）。`effective_plan` 在 `past_due` / `canceled` 时返回 `free`，配额门禁与 `/api/admin/billing` 同步生效；`save_subscription` 在单事务内更新 `subscriptions`、`tenants.plan` 并写入 `billing_events`。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/admin/subscriptions` | GET / POST | 列订阅（owner 全平台，admin 本租户）/ 创建或调整订阅，写变更事件 |
| `/api/admin/subscriptions/renew` | POST | `{tenant_id?, days?}` 周期顺延（过期从当前时间起算）、`renewed_count += 1`、写 `renewed` |
| `/api/admin/subscriptions/cancel` | POST | `{tenant_id?, immediately?}` 期末取消写 `cancel_scheduled`；立即取消写 `canceled` 并降级 |
| `/api/admin/subscriptions/mark-past-due` | POST | `{tenant_id?, detail?}` 标记欠费并立即降级到 `free` |
| `/api/admin/metrics` | GET | 仅 `owner`：租户/状态分布、付费租户、MRR、转化率、续费与流失千分比 |
| `/api/admin/events` | GET | 订阅与续费事件时间线（`?tenant_id=&limit=`） |

指标口径：付费租户 = `active` 且月价 > 0；MRR = 活跃付费订阅月价之和；转化率 = 付费租户 / 租户总数；流失率 = `canceled` 事件数 / (租户总数 + `canceled` 事件数)。

`GET /admin`（`--web-dir` 指向 `apps/web` 或含 `admin.html` 的目录）返回零构建单页管理后台壳，页面本身免鉴权且不含业务数据；所有数据请求经 `/api/admin/*` 携带 owner/admin Bearer 令牌。

### 生产化加固（M3-D）

- **订阅到期自动结算**：`Store::settle_due_subscriptions(now)` 在单事务内扫描 `current_period_end_ms <= now` 的试用/活跃订阅与已标记期末取消的欠费订阅：试用/活跃到期写 `trial_expired` / `renewal_due` 并将状态置 `past_due`（保留订阅档位、生效套餐降级 `free`），期末取消到期写 `canceled` 并清取消标记；幂等，重复调用不重复写事件。触发点：服务启动即结算、请求节流（60s，CAS 防并发）、显式 `POST /api/admin/subscriptions/settle`（仅 owner，返回 `{ok, settled, events}`）。
- **账单 CSV 导出**：`GET /api/admin/billing/export?period=YYYY-MM&tenant_id=` 返回带 UTF-8 BOM 的 `text/csv`（`Content-Disposition: attachment`，列名 `day,task_code,tokens_in,tokens_out,cost_micros,recorded_ms`），复用 `usage_entries`；单元格对 `=+-@` 前置单引号防 CSV 公式注入。owner 可跨租户，普通 admin 越界 403，非法 period 400。
- **租户级令牌桶限流**：`--rate-limit-per-min N`（默认 600，`0` 关闭）按租户桶连续补充令牌；超限回 `429 Too Many Requests` 并带 `Retry-After`（秒）与 `{"ok":false,"error":"tenant rate limit exceeded"}`；`/healthz`、`OPTIONS` 与 `/api/admin/health` 不受限流影响。
- **运行态诊断**：`GET /api/admin/health`（owner/admin，限流时仍可用）返回 `schema_version`、`uptime_ms`、`multi_tenant`、`rate_limit_per_min`、`token_ttl_days`、`requests_total`、`requests_limited`、`status_counts`、`recent_requests`、`settled_total`、`last_settle_ms`、`tenants_total` 与订阅指标快照；`GET /healthz` 返回 `schema_version`（M12 起当前 13）。

### 安全与可运维性（M4，schema v6）

- **令牌过期与轮换**：`api_tokens.expires_ms`（Unix 毫秒，`NULL` 表示永不过期）由 `issue_token_with_ttl` 写入；`authenticate_token` 以 `expires_ms > now` 拒绝过期令牌（401）。`--token-ttl-days N`（默认 90，`0` 永不过期）控制服务引导令牌与新建令牌默认有效期。`POST /api/admin/tokens` 支持可选 `ttl_days`；`POST /api/admin/tokens/rotate` 接受 `{"id": "...", "ttl_days": N?}`，单事务撤销旧令牌并签发新令牌（未指定 `ttl_days` 时继承旧令牌剩余有效期，明文仅返回一次；已撤销/过期返回 404）。
- **管理操作审计**：`admin_audit` 表记录租户/用户/令牌/订阅/结算写操作，含操作者 ID/用户名/角色、作用租户、动作、目标与脱敏详情（绝不记录明文令牌）。`GET /api/admin/audit?tenant_id=&action=&before_seq=&limit=` 按 seq 倒序返回；owner 可跨租户（省略 `tenant_id` 为全平台），普通 admin 仅限本租户。
- **在线备份与恢复**：`nexus-server backup --out FILE [--db PATH]` 与 `nexus-server restore --from FILE [--db PATH]` 基于 SQLite Backup API，WAL 库无需停服；备份产物为单文件 `DELETE` 日志模式，前后均做 `PRAGMA integrity_check` 与 `user_version` 校验；stdout 输出单行 JSON 报告，失败退出码 2。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/admin/tokens/rotate` | POST | 原子轮换令牌（`id`、可选 `ttl_days`），旧令牌立即失效，返回 `token` 与一次性 `raw_token` |
| `/api/admin/audit` | GET | 管理操作审计查询（`tenant_id`、`action`、`before_seq`、`limit`） |

### 可观测性与数据保留（M5）

- **Prometheus 指标**：`GET /metrics` 返回 Prometheus 文本（`text/plain; version=0.0.4; charset=utf-8`），需 owner/admin Bearer 令牌，且不受租户限流影响。指标含 `nexus_server_info{service,schema_version}`、`nexus_server_uptime_ms`、`nexus_server_requests_total`、`nexus_server_requests_limited_total`、`nexus_server_settled_subscriptions_total`、`nexus_server_rate_limit_per_min`、`nexus_server_tenants_total`、`nexus_server_tokens_total|active|expired`、`nexus_server_admin_audit_total`、`nexus_server_recent_requests`、`nexus_server_usage_*_today`、`nexus_server_http_requests_total{status="Nxx"}` 与 `nexus_server_subscriptions{status="..."}`。
- **请求追踪**：每个 HTTP 请求生成（或沿用安全 ASCII 的入站）`X-Request-Id`，注入响应头、`Access-Control-Allow-Headers`、管理审计 `detail.request_id` 与最近请求缓冲；非法字符截断，防止响应头注入。
- **最近请求诊断**：服务内环形缓冲容量 500，`GET /api/admin/requests?tenant_id=&status=&limit=` 按 seq 倒序返回 `request_id`、`ts_ms`、`method`、`path`、`status`、`duration_ms`、`tenant_id`、`username`、`limited`；owner 可跨租户，普通 admin 仅限本租户；诊断端点不受限流影响，便于 429 排查。
- **数据保留清理**：`nexus-server gc --older-than-days N [--dry-run] [--include-audit] [--include-billing] [--db PATH]` 输出单行 JSON 报告（含 `cutoff_ms`、`deleted`、`total_deleted`）。默认仅清理 `checkpoints` 与已决 `approvals`（`status != 'pending'` 且 `decided_ms < cutoff`）；`--include-audit` 额外清理 `audit_log` / `admin_audit`，`--include-billing` 额外清理 `tenant_usage_daily` / `billing_events`；租户、用户、令牌、订阅、任务账本与待决审批永不清理。`--dry-run` 仅统计不删除。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/metrics` | GET | Prometheus 文本指标（owner/admin，不限流） |
| `/api/admin/requests` | GET | 最近请求环形缓冲查询（`tenant_id`、`status`、`limit`） |

### 告警、Webhook 与健康巡检（M6，schema v7）

- **Schema v7**：新增 `alert_rules`（`id`、`name`、`metric`、`threshold`、`cooldown_sec`、`enabled`、`webhook_url`）与 `alert_events`（`seq`、`ts_ms`、`rule_id`、`rule_name`、`metric`、`value`、`threshold`、`severity`、`message`、`webhook_status`、`detail_json`）。服务启动幂等播种 3 条默认规则（限流 ≥5 / 5xx ≥1 / 过期令牌 ≥1），删除规则不删除历史事件。
- **指标采样与冷却去重**：支持 `rate_limited_total`、`http_5xx_total`、`expired_tokens`、`past_due_subscriptions`、`pending_approvals`、`recent_buffer_usage` 六类指标；服务启动与请求入口按 60s CAS 节流评估，`POST /api/admin/alerts/evaluate` 立即评估；`try_reserve_alert` 按 `MAX(ts_ms)` 与规则 `cooldown_sec` 去重，值 ≥2×阈值（且阈值 >0）记 `critical`，否则 `warning`。
- **Webhook 投递**：`--alert-webhook URL` 配置全局地址，规则 `webhook_url` 可覆盖。仅允许无凭据、无空白/控制字符的 ASCII `http://host[:port][/path]`（拒绝 `https://` 与 `user:pass@`）；POST JSON 含 `type: "nexus.alert"`、`X-Nexus-Event: nexus.alert` 与规则/指标/值/消息字段，HTTP 状态码记入 `alert_events.webhook_status`（未配置 `0`、失败 `-1`），投递失败不阻塞主服务。规则保存/删除写 `admin_audit`。
- **权限**：以下告警端点全部仅 `owner` 可访问，admin/member 回 403；诊断端点不受租户限流影响。
- **指标与健康扩展**：`/metrics` 新增 `nexus_server_alert_rules_total`、`nexus_server_alert_events_total`、`nexus_server_alert_webhook_configured`；`/api/admin/health` 新增 `alert_rules`、`alert_events`、`alert_webhook_configured`。
- **健康巡检 CLI**：`nexus-server doctor [--db PATH] [--config PATH] [--json]` 全程只读（只读连接，不触发自动迁移），检查数据库存在性、`PRAGMA integrity_check`、`user_version`（M8 起期望 9）、`journal_mode`、页面/文件大小与 WAL 比例、过期令牌、欠费订阅、待决审批、告警规则/事件、静默窗口与失败投递队列、自适应记忆/经验/重规划/技能账本、模型配置；stdout 单行 JSON 报告，退出码 `0`=正常、`1`=警告、`2`=错误。`deploy/` 提供 Dockerfile、docker-compose、systemd 与 Windows 计划任务样例。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/admin/alerts/rules` | GET / POST | 查询或保存告警规则（`id`、`name`、`metric`、`threshold`、`cooldown_sec`、`enabled`、`webhook_url`） |
| `/api/admin/alerts/rules/delete` | POST | 删除规则（`{"id": "..."}`） |
| `/api/admin/alerts/events` | GET | 查询事件账本（`rule_id`、`limit`） |
| `/api/admin/alerts/evaluate` | POST | 立即评估（返回 `triggered` 与最近事件） |
| `/api/admin/alerts/test` | POST | 投递测试 Webhook（`{"webhook_url": "..."}`，省略则用全局地址） |

### 告警可靠投递、维护静默与合规导出（M7，schema v8）

- **Schema v8**：新增 `alert_silences`（`id`、`name`、`rule_id`、`starts_ms`、`ends_ms`、`reason`、`enabled`、`created_ms`）与 `alert_deliveries`（`seq`、`event_seq`、`url`、`payload_json`、`attempts`、`max_attempts`、`next_try_ms`、`last_status`、`last_error`、`created_ms`、`updated_ms`，`UNIQUE(event_seq, url)` 幂等）。
- **维护静默窗口**：`starts_ms <= now < ends_ms` 且 `enabled=1` 时生效；`rule_id` 为空表示全平台，规则专属优先于全平台。命中静默的告警不写 `alert_events`，`/api/admin/alerts/evaluate` 返回 `silenced` 计数；保存/删除写 `admin_audit`。
- **失败 Webhook 重试队列**：规则/全局 Webhook 投递失败（非 2xx）时以 30s 初始退避入队 `alert_deliveries`，最多 5 次，退避上限 30 分钟；服务启动、请求入口（30s 节流）与 `POST /api/admin/alerts/retry` 自动补投。补投成功回填 `alert_events.webhook_status` 并删除队列行；`POST /api/admin/alerts/retry` 可带 `{"seq": N}` 重置单条退避并立即补投。
- **指标与健康扩展**：`/metrics` 新增 `nexus_server_alert_silences_total`、`nexus_server_alert_deliveries_pending`、`nexus_server_alert_deliveries_exhausted`；`/api/admin/health` 新增同名 JSON 字段。`doctor` 新增 `alert_silences`（配置/当前生效数）与 `alert_deliveries`（pending/exhausted，exhausted > 0 为 warn）检查。
- **合规 CSV 导出**：`GET /api/admin/audit/export?tenant_id=&action=&before_seq=&limit=` 与 `GET /api/admin/alerts/events/export?rule_id=&limit=` 返回 UTF-8 BOM 的 `text/csv`（`Content-Disposition: attachment`，单次上限 50_000 条），沿用单元格 `=+-@` 公式注入转义与 RFC 4180 转义；审计导出 owner 可跨租户、普通 admin 仅限本租户，告警事件导出 owner 独占；导出动作自身写 `admin_audit`。所有新增运维端点不受租户限流影响。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/admin/alerts/silences` | GET / POST | 查询或保存静默窗口（`id`、`name`、`rule_id?`、`starts_ms`、`ends_ms`、`reason?`、`enabled?`） |
| `/api/admin/alerts/silences/delete` | POST | 删除静默窗口（`{"id": "..."}`） |
| `/api/admin/alerts/deliveries` | GET | 查询失败投递队列（`status=pending\|exhausted`、`limit`）与 `stats` |
| `/api/admin/alerts/retry` | POST | 补投到期队列；可选 `{"seq": N}` 重置单条退避 |
| `/api/admin/alerts/events/export` | GET | 告警事件合规 CSV 导出（`rule_id`、`limit`，owner 独占） |
| `/api/admin/audit/export` | GET | 管理审计合规 CSV 导出（`tenant_id`、`action`、`before_seq`、`limit`） |


### 自适应智能层与记忆/技能账本（M8，schema v9）

- **Schema v9**：新增 `agent_memories`（`id`、`scope`、`tenant_id`、`task_code`、`kind`、`title`、`content`、`tags_json`、`score`、`hits`、`created_ms`、`updated_ms`）、`agent_experiences`（成败轨迹诊断与教训）、`agent_skills`（`trigger_tags_json`、`steps_json`、`required_perms`、`risk`、`approval_required`、`success_count`、`enabled`）与 `agent_replans`（轮次、触发原因与生成计划）。
- **目标受理与双路径分流（M14 重构）**：`Runtime::run_adaptive` 按目标性质分流——编码类目标（`options.coding_loop && is_coding_goal`）直接进入编码智能体迭代循环 `CodingAgentLoop`（感知→决策→多文件编辑/受控命令执行→构建测试验证→自修→证据复核），不再入库任务卡；非编码目标维持动态规划：先在当前隐私链内请求模型输出 DAG JSON（校验失败或离线自动退回确定性启发式分解），子任务失败时提取错误诊断、评审明确 `REVIEW:REJECT` 时提取返工要求，带诊断重规划（默认最多 2 轮失败重规划 + 2 轮评审返工）。编码循环内模型故障记为一轮失败继续迭代、最终以 `Failed` 收口；验证证据以退出码定通过基准，仅在「验证命令已执行且未通过」或评审拒绝时阻塞交付。每轮仍完整走协议校验、计划审批、角色权限位与工具审批门禁。`TASK-CARD/v1` 与 `run --card`、MCP `task_run` 降级为显式任务卡兼容入口。
- **记忆与经验复用**：本地关键词/标签打分检索（ASCII 词 + 中文 2-gram，标签权 4 / 标题权 2 / 正文权 1，乘以记忆权重并累计 `hits`），注入 system 上下文；多租户服务强制 `tenant` 作用域，绝不因记忆复用出网或跨租户泄漏。
- **推理与工具纠错**：`Router::chat_consistent` 在终答轮采样多个候选并按多数票 + 完整性择优，usage/cost 汇总计入预算；工具调用失败（权限不足/参数错误等）时把错误码与原因回喂模型自纠错，轮数上限兜底。
- **技能沉淀审批门禁**：从成功轨迹的工具调用链提炼候选技能，一律 `enabled=false`、`approval_required=true`，须经显式审批启用；启用后仍受角色权限位与工具级审批约束。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/adaptive` | POST | 自然语言目标自适应执行（`goal`、`privacy`、`approval_policy`、`max_replans`、`max_review_rounds`、`self_consistency`、`coding_loop`、`repo_context`；202 返回 `code`）。编码类目标走编码智能体迭代循环，`coding_loop`/`repo_context` 默认开启、可显式关闭 |
| `/api/memories` | GET / POST | 关键词检索（`q`、`limit`）或写入记忆（`title`、`content`、`tags`、`kind`、`scope`、`score`；多租户强制 `tenant` 作用域） |
| `/api/skills` | GET | 列出沉淀技能（`enabled_only=true` 只看已启用） |
| `/api/skills/enable` | POST | 显式审批启用/停用技能（`{"name", "enabled"}`，member 403） |
| `/api/replans` | GET | 查询基础任务码的自适应重规划账本（`code`，多租户校验任务归属） |

CLI：`nexus-server adaptive|memory|skills|skill|replans`；MCP：`adaptive_run`、`memory_search`、`memory_save`、`skills_list`、`skill_enable`、`replans_list`。`nexus-server doctor` 新增 `agent_memory`（记忆/经验/重规划数）与 `agent_skills`（沉淀数/待审批数，有待审批为 warn）检查。

### 认知闭环与计划模板复用（M9，schema v10）

- **Schema v10**：新增 `agent_reflections`（`task_code`、`round`、`goal`、`verdict`、`quality`、`findings_json`、`lesson`、`created_ms`）与 `agent_plan_templates`（`pattern_key`、`tags_json`、`dag_json`、`required_perms`、`scope`、`tenant_id`、`success_count`、`hits`、`enabled`）。
- **自我反思**：每轮自适应运行后依据子任务完成率、评审结论、重规划次数与工具自纠错次数生成结构化反思，写 `adaptive.reflection` 审计并把教训注入下一轮 `repair_diagnosis`。
- **计划模板复用**：成功轨迹提炼候选模板，一律 `enabled=false`；显式审批启用后，规划器按关键词/标签命中并复用其 DAG（仍走 `TASK-CARD/v1` 协议校验、计划审批、角色权限位与工具门禁，非法模板自动回退）。多租户模式强制 `tenant` 作用域隔离。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/reflections` | GET | 查询反思账本（`code`、`limit`；多租户校验任务归属与可见性） |
| `/api/templates` | GET | 列出计划模板（`enabled_only=true` 只看已启用，多租户按租户过滤） |
| `/api/templates/enable` | POST | 显式审批启用/停用模板（`{"id", "enabled"}`，member 403，跨租户 403） |

CLI：`nexus-server reflections [CODE] [--limit N]`、`templates [--enabled-only] [--tenant T]`、`template enable|disable|delete ID`；MCP：`reflections_list`、`templates_list`、`template_enable`（M9 工具面共 20 个）。`nexus-server doctor` 新增 `agent_cognition`（反思数与模板数/待审批数）检查。

### 经验加权与工具参数预判（M10，schema v11）

- **Schema v11**：新增 `agent_feedback`（`task_code`、`round`、`tenant_id`、`target_type`、`target_id`、`outcome`、`delta`、`reason`、`created_ms`）；为 `agent_skills`、`agent_plan_templates` 追加 `score REAL NOT NULL DEFAULT 1.0`，检索排序乘以该权重。
- **经验反馈**：每轮自适应运行结束后，按是否达成目标对本轮命中的记忆/技能/模板写反馈（成功 `+0.15`，失败 `-0.35`，夹在 `[0.1, 5.0]`）并落 `adaptive.feedback` 审计；失败降权而非删除，权重仅影响排序，不改变审批与权限门禁。
- **工具参数预判**：在角色可见性检查之后、审批门禁与 `ToolHost::execute` 之前，按 `ToolSpec.parameters` 的 `required` / `type` / `enum` 及 `path` 相对性、`url` 协议等通用语义校验参数；拦截时写 `tool.preflight` 审计，以 `ToolErrorInfo` 回喂模型走 M8-C 纠错链路，不替代权限位或审批决策。
- **停滞早停**：连续两轮反思均非 `success` 且质量差 `< 0.02` 时提前停止重规划，写 `adaptive.exhausted`（`reason="stall"`）；只收缩轮次，绝不突破 `max_replans` 上限。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/feedback` | GET | 查询经验反馈账本（`target_type`、`target_id`、`limit`；多租户按当前租户过滤） |

CLI：`nexus-server feedback [--type T] [--target ID] [--tenant T] [--limit N]`；MCP：`feedback_list`（工具面共 21 个）。`nexus-server doctor` 新增 `agent_feedback` 检查（反馈条数与降权次数）。

### 案例推理与主动澄清（M11，schema v12）

- **Schema v12**：新增 `agent_cases`（`id`、`goal`、`tags_json`、`outcome`、`clarifications_json`、`assumptions_json`、`dag_pattern_json`、`lesson`、`scope`、`tenant_id`、`hits`、`score`、`created_ms`、`updated_ms`），按 `scope`/`tenant_id` 与反馈权重检索。
- **主动澄清**：纯确定性启发式检测指代不明、模糊形容词与缺少交付物/验收口径的目标，生成澄清问题与保守假设；写 `adaptive.clarify` 审计，假设注入 `adaptive.plan` 审计与子任务模型上下文，并在评审阶段可被核对；不阻塞自动执行、不出网。
- **案例闭环**：每轮终态（成功或失败）按目标哈希 upsert 案例，记录澄清问题、显式假设、DAG 结构模式与教训；规划时按关键词/标签与 `score` 命中历史案例，注入 `PlanHints`、`context_refs` 与模型上下文；`target_type="case"` 接入 M10 反馈账本（成功 `+0.15`、失败 `-0.35`）。案例仅作参考，复用仍走协议校验、计划审批、角色权限位、工具门禁与隐私链。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/cases` | GET | 查询目标级案例账本（`outcome`、`limit`；多租户按当前租户过滤） |

CLI：`nexus-server cases [--outcome S] [--tenant T] [--limit N]`；MCP：`case_list`（工具面共 22 个）。`nexus-server doctor` 新增 `agent_cases` 检查（案例总数与失败教训数）。

### Coding Agent 闭环与多候选计划博弈（M12，schema v13）

- **Schema v13**：新增 `agent_plan_candidates`（`id`、`task_code`、`round`、`strategy`、`dag_json`、`score`、`reasons_json`、`selected`、`tenant_id`、`created_ms`），按任务/轮次/租户索引，幂等 upsert。
- **研发闭环（M14 重构）**：对编码、修复、重构、测试、构建、部署类目标，M14 起由 `CodingAgentLoop` 目标驱动迭代循环取代原五阶段 DAG（`requirements`→`design`→`implement`→`verify`→`review`），单条有界循环内完成感知→多文件编辑→构建测试验证→自修→证据复核，写 `adaptive.agent_loop` 审计（轮次、状态、变更文件、验证证据）；原五阶段结构与多候选择优（`agent_plan_candidates`）保留为规划侧能力，可控底座不变（协议校验、计划审批、角色权限位、工具门禁、隐私链、租户隔离）。
- **多候选择优**：`DynamicPlanner::select_plan` 生成 `coding`/`template`/`llm`/`baseline`/`lean`（修复时 `repair`）候选 DAG，结合目标性质、成功/失败案例结构匹配、已审批模板权重与复杂度确定性打分；落 `agent_plan_candidates` 并写 `adaptive.plan_select` 审计。
- **假设-证据自批评**：终答前扫描交付文本中的未决标记（未验证、证据不足、测试失败、构建失败、`tests failed`、`build failed`、`review:reject` 等），写 `adaptive.critique` 审计；有缺口且仍有轮次预算时触发有界 `critique` 修复 DAG（复核假设→修正交付→复审）。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/candidates` | GET | 查询候选计划评估账本（`code`、`limit`；多租户按当前租户过滤） |

CLI：`nexus-server candidates [--code TASK] [--tenant T] [--limit N]`；MCP：`candidate_list`（工具面共 23 个）。`nexus-server doctor` 新增 `agent_plan_candidates` 检查（候选总数与选中 coding 闭环数）。

### 代码库索引、变更影响与增量验证计划（M13，schema v14）

- **Schema v14**：新增 `agent_repo_files`（`path`、`language`、`symbols_json`、`imports_json`、`hash`、`lines`、`tenant_id`、`updated_ms`，主键 `path`）与 `agent_change_sets`（`id`、`task_code`、`round`、`files_json`、`impact_json`、`verification_json`、`status`、`tenant_id`、`created_ms`），均幂等 upsert。
- **确定性 RepoMap**：`codemap::index_workspace` 只读扫描工作区中 Rust/TypeScript/JavaScript/Python 源码，提取声明符号与导入路径，计算 FNV-1a 64-bit 内容指纹；跳过 `.git`/`target`/`node_modules`/`dist`/`build` 等构建目录、隐藏目录、符号链接与二进制文件，上限 400 文件。研发类目标执行前写 `adaptive.repo_map` 审计，并把紧凑项目摘要注入模型上下文。
- **变更影响与增量验证**：`impact::select_changed_files` 从目标文本提取工作区相对路径（优先）或 ASCII 关键词/符号匹配改动文件；`impact::analyze` 基于导入/符号反向依赖图做两跳内有界影响传播，`verification_commands` 按受影响 crate/前端生成定向验证命令建议（如 `cargo test -p <crate>`、`npm.cmd run --prefix apps/web build`）。每轮落 `agent_change_sets`（`planned`→`completed`/`failed`）、写 `adaptive.coding_context` 审计并注入 `[变更影响与验证计划]`。只产出分析与建议，不自动写文件或执行命令；权限位、审批门禁、路径沙箱、隐私链与租户隔离不变。

| 端点 | 方法 | 说明 |
|---|---|---|
| `/api/repo-map` | GET | 查询本地 RepoMap 文件索引（`limit`；多租户按当前租户过滤） |
| `/api/changes` | GET | 查询变更影响与定向验证计划账本（`code`、`limit`；多租户按当前租户过滤） |

CLI：`nexus-server codemap [--workspace DIR] [--tenant T] [--limit N]`、`nexus-server changes [--code TASK] [--tenant T] [--limit N]`；MCP：`repo_map`、`change_list`（工具面共 25 个）。`nexus-server doctor` 新增 `agent_repo_files`、`agent_change_sets` 检查（期望 schema v14）。
