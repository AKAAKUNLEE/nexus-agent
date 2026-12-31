# M3 商业化验收清单（M3-A 多租户与用户级鉴权）

对应策划案 L85「L5 商业化：账号与组织、授权服务、用量计量与账单、管理后台」。本文件记录 M3-A（云端多租户与用户级鉴权）的出口判据与证据；计费账单、管理后台前端与席位配额属后续轮次。

## 清单逐项

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 1 | Schema v3 迁移幂等，v1/v2 旧库可平滑升级，`TASK-BUNDLE/v1` 与四形态指纹不受影响 | 通过 | `crates/nexus-store/src/migrate.rs`、`tests/store.rs::migration_v2_applies_on_top_of_v1_database`（SCHEMA_VERSION=3）、`tests/four_form_replay.rs` |
| 2 | 用户令牌只存 SHA-256 摘要，明文仅签发时返回；签发/鉴权/撤销/最后使用时间完整 | 通过 | `crates/nexus-store/src/tenant_repo.rs`、`tests/tenant_repo.rs::tenant_user_token_lifecycle_and_task_claim` |
| 3 | 首次 `--multi-tenant` 启动引导 `default` 租户与 owner 令牌，重启不重复引导 | 通过 | `tests/multi_tenant.rs::multi_tenant_bootstrap_once_and_restart_reuses_tenant` |
| 4 | 任务/审计/子任务/任务包/SSE/审批按租户隔离，跨租户同名任务码不可抢占 | 通过 | `tests/multi_tenant.rs::multi_tenant_isolation_admin_api_and_token_revocation` |
| 5 | 管理员端点按 `owner/admin` 角色授权，跨租户管理与跨租户撤销令牌均 403 | 通过 | 同上 |
| 6 | 用量按租户归属汇总，并发执行不串户 | 通过 | 同上（`scope:"tenant"`、Alpha 1 次调用 / Beta 0 次） |

## 运行方式

```powershell
.\nexus-server.exe --cloud --multi-tenant --host 0.0.0.0 --port 17626 --db Data\nexus.db --web-dir ..\apps\web\dist
```

首次启动 stderr 输出一次性引导令牌：`[cloud] multi-tenant bootstrap: tenant=... user=admin token=nt_...`。随后用该令牌调用 `POST /api/admin/tenants`、`POST /api/admin/users`、`POST /api/admin/tokens` 完成组织与成员 onboarding。

## 与 M2 beta 的边界差异

- 不带 `--multi-tenant` 时，`--cloud` 仍是 M2 单令牌 beta，行为与四形态回放测试完全一致。
- 带 `--multi-tenant` 时，服务级 `--token` 不再作为通用超级口令；所有 `/api/*` 必须走用户令牌解析主体。
- 尚未实现：TLS 反向代理、订阅套餐限额/席位计费、账单导出与 Web 管理后台。

## M3-B 套餐配额与计量计费

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 7 | Schema v4 迁移幂等、旧库平滑升级 | 通过 | `migrate.rs`、`tests/store.rs`（SCHEMA_VERSION=4） |
| 8 | 默认套餐配额与覆盖、按任务幂等记账、日/月窗口聚合 | 通过 | `crates/nexus-store/src/billing_repo.rs` 2 项单测 |
| 9 | 任务提交/任务包导入配额门禁（超限 402）、完成后自动记账 | 通过 | `tests/multi_tenant.rs::quota_gate_and_billing_ledger` |
| 10 | `/api/admin/billing` 账本明细与配额视图，角色/period 校验 | 通过 | 同上 |

运行方式与边界：配额检查在任务提交时按「已入账用量」判定；任务级 token/费用上限仍由 `Runtime` 的预算门禁在执行中强制。尚未实现：在线支付、发票导出与席位单价策略。

## M3-C 订阅生命周期、转化指标与管理后台

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 11 | Schema v5 迁移幂等、旧库平滑升级、无订阅行租户按 `tenants.plan` 合成 | 通过 | `migrate.rs`、`subscription_repo.rs`、`tests/store.rs`（SCHEMA_VERSION=5） |
| 12 | 订阅状态机、`past_due`/`canceled` 自动降级 `free` 配额、续费周期顺延与计数 | 通过 | `subscription_repo.rs::subscription_lifecycle_events_and_metrics`、`tests/subscription_admin.rs` |
| 13 | owner/admin 权限边界、跨租户账单/事件与平台指标 403、事件时间线 | 通过 | `tests/subscription_admin.rs::subscription_lifecycle_quota_downgrade_and_metrics` |
| 14 | 零构建单页管理后台（指标/订阅/账单/事件/租户令牌） | 通过 | `apps/web/public/admin.html`、`GET /admin` 静态壳与 `/api/admin/*` 集成测试 |

访问管理后台：`nexus-server --cloud --multi-tenant --web-dir ..\apps\web\dist` 启动后浏览器打开 `http://<host>:17626/admin`，粘贴 owner/admin 令牌（首次启动 stderr 的一次性 `nt_...` 引导令牌）即可查看指标与操作订阅。owner 可管理全平台，普通 admin 仅本租户；`/api/admin/metrics` 仅 owner 可见。

M3 出口判据「付费转化与续费数据可观测」已通过 `GET /api/admin/metrics` 与 `/api/admin/events` 达成；尚未实现在线支付、发票导出与 TLS 反向代理。
