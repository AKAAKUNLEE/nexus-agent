# M2 四形态同源与云端 beta 验收清单

对应策划案 L162「M2 四形态」与 L187「同一任务在四形态回放结果一致」。

## 清单逐项

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 1 | 任务包 `TASK-BUNDLE/v1` 导出/导入/校验，跨库可移植 | 通过 | `nexus-protocol/src/bundle.rs`、`nexus-store/src/bundle.rs`、`cli.rs bundle export\|import\|verify`、`cli_e2e.rs::bundle_export_import_verify_roundtrip` |
| 2 | 本地 Web 服务 `--serve`：REST + EVENT/v1 SSE + SPA 静态托管 | 通过 | `nexus-server/src/serve.rs`、`tests/serve_e2e.rs`（5 项：任务生命周期、SSE、Bearer、审批 HTTP 答复、进程入口） |
| 3 | 云端服务 `--cloud`：同一 HTTP 壳、服务端数据库、非环回强制 Bearer token | 通过（beta） | `serve::dispatch(..., "cloud")`、`serve_e2e.rs::serve_non_loopback_generates_token`；详见下方 beta 边界 |
| 4 | 四形态同源回放：CLI / MCP（桌面壳内核）/ 本地 Web / 云端 执行同一任务包，结果一致 | 通过 | `tests/four_form_replay.rs::four_forms_replay_same_bundle_fingerprint_and_event_sequence`：四独立库指纹相同、EVENT/v1 事件序列相同、任务包导入全新库后指纹一致 |
| 5 | 桌面壳 GUI 与云端共用同一 SPA 构建产物 | 通过 | M1 T8-F/T9 GUI 实测 + `--web-dir apps/web/dist` 静态托管（含 SPA 路由回退 / 目录穿越防护） |

## 回放语义指纹口径

`bundle_fingerprint()`（FNV-1a 64 位，16 位十六进制）只覆盖语义内容：任务卡 + 任务状态 + 按 `subtask_id` 排序的子任务结果 + 有序审计事件。归一化规则（M2-C 校准）：

- 忽略数据库自增 `seq` 与 `ts_ms`；
- `approval_requested` / `approval_decision` 的随机 `code` 归一为 `<approval>`（防猜测码不属业务语义）；
- 递归归一 `elapsed_ms` / `latency_ms` / `duration_ms` 为 `<timing>`（实测耗时每次不同）。

因此不同形态、不同数据库起点、不同历史时刻的同源执行可比对；结果、事件类型或审批决定变化都会改变指纹。

## 云端 beta 部署与边界

启动：

```powershell
.\nexus-server.exe --cloud --host 0.0.0.0 --port 17626 --token <TOKEN> --db Data\nexus.db --web-dir ..\apps\web\dist
```

- 与桌面/CLI/MCP/本地 Web 完全共用同一 `nexus-server` 二进制与 `Engine`，编排、审批、账本、模型路由零分叉。
- 非环回绑定强制 Bearer token；未指定 `--token` 时自动生成并打印到 stderr。
- 审批走 `ChannelGate` 落库 + `/api/approvals/*` 答复；进程重启时 `recover_pending_approvals()` 按 fail-safe 拒绝遗留项并补审计。
- **beta 边界**：当前是单租户/单令牌常驻服务形态，尚未实现多租户隔离、席位计费、反向代理 TLS 与用户级鉴权；这些属于云端正式版范围。

## 仍待专项验证

- 3 并发长任务 30 分钟无泄漏与 SQLite WAL 锁压测（需实机本地大模型，见 `docs/M1-acceptance.md` 第 7 项）。
- 真实公网部署（域名/TLS/防火墙/备份恢复）与多租户认证。
