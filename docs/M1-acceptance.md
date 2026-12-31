# M1 端到端验收清单

执行日期：2026-12-31；基线提交：`c2e2d06`（T8-F）。自动回归基线：`cargo test --workspace` **157 passed / 0 failed / 3 ignored**；`cargo clippy --workspace --all-targets -- -D warnings` 与 desktop crate `cargo clippy --all-targets -- -D warnings` 均 0 warning；`npm.cmd run build`（tsc strict + vite build）通过。

## 清单逐项

| # | 项 | 结论 | 依据 |
|---|---|---|---|
| 1 | 协议一致性：TASK-CARD / RESULT-BLOCK / EVENT 序列化与版本兼容 | 通过 | `nexus-protocol` 单测 3 + 集成 14（非法 DAG、环、0 值预算、版本拒绝、往返序列化） |
| 2 | 编排正确性：并行依赖、重试幂等、取消、死锁检测、断点恢复 | 通过 | `nexus-core` 单测 3 + `scheduler.rs` 12；`nexus-store` 1 + `store.rs` 15（检查点/重启恢复）；`nexus-runtime/tests/runtime_flow.rs` 13 |
| 3 | 模型层：三层路由各自真实调用 + 断网降级 + 成本账本对账 | 部分通过 | `nexus-model` 单测 8 + provider/function_calling/router 集成 24（OpenAI/Anthropic/SSE/tool_calls/降级/成本），均以本地 mock HTTP 服务联通；`tests/smoke.rs` 3 项 `--ignored` 真实端点冒烟需实机 Strata key/本地模型，未纳入自动回归。桌面实测价目覆盖后 `usage_summary` 成本非零对账一致 |
| 4 | 安全：路径越界、命令白名单外、未审批写操作、插件越权全部拒绝并留痕 | 通过 | `nexus-tools`：`sandbox_gate.rs` 10、`shell.rs` 5、`http_tool.rs` 4、`misc.rs` 4、`plugin_host.rs` 7；`nexus-runtime` 审批拒绝/批准留痕；`nexus-server` `mcp_tools.rs` 23、`mcp_e2e.rs` 4、`cli_e2e.rs` 7 |
| 5 | 四形态同源：同一任务包在桌面/本地 Web/CLI+MCP/云端回放结果一致 | M2 待验 | M1 仅交付桌面与 CLI+MCP 两壳，二者共用同一 `nexus-server` 内核与 `Engine`；本地 Web 服务与云端服务属 M2 范围，任务包导入导出亦属 M2 |
| 6 | 便携与离线：整目录拷贝到干净 Windows 环境，无网络完成本地模型任务 | 通过 | 将 `NexusAgent-Portable.zip` 解压到独立 `%TEMP%\nexus-clean-machine-check`，无 Vite dev 启动：注入随机网关端口+token、`healthz` `kernel_alive=true`、`Data/nexus.db` 落程序目录、`approval_policy=never` 任务卡 `done 2/2` 且 mock 本地模型结果正确；NSIS `/S /D=...` 静默安装后同样验证通过 |
| 7 | 性能与稳定性：3 并发长任务 30 分钟无泄漏，SQLite WAL 无锁错 | 未执行 | M1 已通过短时并发与 WAL 检查点测试；30 分钟长稳压测需实机本地大模型，留待 M2 性能专项 |

## 桌面 GUI 实测记录（WebView2 CDP，真实内核 + 本地 mock OpenAI 端点）

- 注入 `window.__NEXUS_GATEWAY__`（dev 固定 `17624`，release 随机端口 + 32 hex token）；顶栏「内核在线」；四视图（任务图/审批/账本/设置）切页无 React 错误。
- `approval_policy=on_high_risk` 任务：审批视图出现计划审批（对象型 `detail` 正确渲染）→ 批准 → 3/3 子任务 `done`，DAG 节点随执行转绿；拒绝路径留痕 `approval_decision` 且任务 `cancelled`。
- 账本：`after_seq` 增量刷新；`usage_summary` 显示模型调用次数/tokens/成本，价目覆盖后成本汇总为 120 微单位。
- 设置：`config_get` 掩码 `api_key=***`，`config_set` 保存标量后提示「需重启内核后生效」。
- 降级：结束内核进程后顶栏显示「内核失联」，UI 保留缓存统计不崩溃；遗留审批超时（300s）按 fail-safe 拒绝。
- 修复：子任务结果列为对象时误显示 `[object Object]`，已改为 `resultText()` JSON 序列化并重新打包验收。

## 发行产物

重建命令：`& ".\apps\desktop\scripts\build-release.cmd"`

- `apps/desktop/src-tauri/target/release/bundle/nsis/NexusAgent Desktop_0.1.0_x64-setup.exe`（3.45 MiB，安装模式 `currentUser`，默认无需管理员）
- `apps/desktop/dist-portable/NexusAgent-Portable.zip`（4.68 MiB；含 `NexusAgent Desktop.exe`、`nexus-server.exe`、`Config/model.toml`）

> 环境备注：构建时 workspace cargo 使用 `CARGO_TARGET_DIR=D:\cargo-target\nexus-agent`（C 盘空间有限）；`apps/desktop/src-tauri` 被 workspace exclude，构建前须清空继承的 `CARGO_TARGET_DIR`。NSIS 工具链下载经 `TAURI_BUNDLER_TOOLS_GITHUB_MIRROR=https://gh-proxy.com/https://github.com/` 绕过 GitHub 超时。
