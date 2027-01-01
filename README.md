# NexusAgent（阶段二重建：WorkBuddy 式多形态与任务工作台外壳）

> 从最初版本重新开发：**彻底移除所有 DAG / 任务卡 / 子任务 / 调度器设计**，按三阶段依次交付，
> 前一阶段稳定可用并通过验收后，才进入下一阶段。

协议版本 `v2`，存储 schema `v2`（在阶段一四张表基础上仅追加 `sessions` 工作台会话表）。
唯一执行路径仍是单智能体、单循环的终端自主内核：
感知（项目规则 + 工作区地图 + 会话历史）→ 决策（function calling）→ 编辑/执行（预检 + 审批 + 权限门禁 + 路径沙箱 + 审计）→ 验证（构建/测试命令退出码 + 模型复核结论）→ 自修（诊断回喂）→ 证据复核收口。

## 三阶段路线图、交付范围与验收标准

| 阶段 | 交付范围 | 验收标准 | 依赖 |
|---|---|---|---|
| **阶段一（v1.0.0，已发布）** | 去 DAG 最小内核：协议 v2、最小 SQLite schema v1、四件内置工具（`fs_read`、`fs_write`、`shell_exec`、`http_fetch`）、三层模型路由、审批/预算/预检/沙箱/只追加审计、Claude Code 式交互式终端与单次运行 CLI | 全仓无 DAG 符号残留；`cargo test --workspace` 全绿；`cargo clippy --workspace --all-targets -- -D warnings` 全绿；进程级 e2e 实测「观察→改代码→验证失败→诊断回喂自修→验证通过→REVIEW:PASS」闭环；三平台代码同步与 Release 资产校验通过 | 无 |
| **阶段二（当前，v1.1.0）** | WorkBuddy 式多形态外壳：stdio MCP Server、本地 Web 控制台、桌面壳（浏览器 App 模式）共用阶段一内核；任务工作台提供会话列表/状态/取消/事件与审计视图、跨形态 `ChannelGate` 审批通道 | 阶段一验收通过；CLI / MCP / Web 对同一模型脚本的事件流逐项一致；外部审批 UI 通过 `ChannelGate` 闭环（Web 与 MCP 双通道）；工作台可取消运行中会话并查看审计；桌面壳返回同一工作台 UI | 阶段一稳定 |
| **阶段三（未开始）** | TRAE 式 IDE 原生集成、移动与云端执行入口、企业级治理（多租户、鉴权、配额、合规审计、备份恢复） | 阶段二验收通过；IDE 协议/插件可执行终端循环；云端多租户隔离与配额/审计合规实测通过 | 阶段二稳定 |

## 阶段二能力

- **同源内核**：`Workbench` 只管理一次自主循环的生命周期（启动、状态、取消、事件/审计、审批），CLI / MCP / Web / 桌面壳全部调用同一个 `TerminalLoop`；无任务卡、子任务或依赖图。
- **stdio MCP Server**：JSON-RPC 2.0（协议握手 `2024-11-05`），工具面 `session_start`、`session_status`、`session_list`、`session_cancel`、`session_events`、`session_audit`、`approval_list`、`approval_decide`、`doctor`；`ChannelGate` 审批请求经 `notifications/approval_request` 上行，支持 `approvals/respond` 通知或 `approval_decide` 工具答复。
- **本地 Web 任务工作台**：零外部 HTTP 依赖，默认绑定 `127.0.0.1:8765`；提供会话列表/新建/取消、事件流与增量审计（SSE `GET /api/events/stream`）、待决审批批准/拒绝、doctor 诊断及离线单页工作台 UI。
- **桌面壳**：`desktop` 启动同一工作台并以 Edge App 模式（或默认浏览器）打开独立窗口，数据与审计同源。
- **审批与恢复**：`--gate channel` 启用外部审批通道；超时或通道掉线一律 fail-safe 拒绝；启动恢复拒绝遗留 pending 审批并把遗留 `running` 会话标记为 `failed`。
- **阶段一安全底座**：工具声明权限 ⊆ 会话授权集，参数预检、路径沙箱、会话预算账本、只追加审计与会话记录（`/resume`、`/clear`、`/compact`）全部保留。

## 构建与测试

```powershell
$env:CARGO_TARGET_DIR = "I:\cargo-target\nexus-agent"   # 选择余量充足的盘
cargo test --workspace --quiet -- --test-threads=1
cargo clippy --workspace --all-targets -- -D warnings

python scripts/build-release.py   # 产物在 dist/v1.1.0/
```

发行资产（4 件）：`NexusAgent-1.1.0-Portable.zip`、`NexusAgent-1.1.0-x64-setup.exe`、`nexus-server-1.1.0-x86_64-pc-windows-msvc.exe`、`SHA256SUMS.txt`。
其中 setup 是零外部依赖的自解压安装器，内嵌便携 ZIP_STORED 载荷，默认安装到 `%LOCALAPPDATA%\NexusAgent`。

## 快速使用

```powershell
.\nexus-server.exe doctor
.\nexus-server.exe                                       # 交互式终端（/exit /clear /compact /help）
.\nexus-server.exe run --goal "修复 test_calc.py 直到通过" `
  --workspace DIR --verify "python -B -m unittest -q" `
  --approval on-high-risk --gate tty
.\nexus-server.exe run --goal "..." --yes --json         # NDJSON 事件流 + 末行 LoopOutcome JSON

.\nexus-server.exe mcp --gate channel --approval always  # stdio MCP Server
.\nexus-server.exe serve --port 8765 --gate channel      # 本地 Web 任务工作台
.\nexus-server.exe desktop --port 8765 --gate channel    # 桌面壳（--no-open 仅启动服务）
.\nexus-server.exe sessions                              # 工作台会话列表
.\nexus-server.exe cancel --session ID                   # 请求取消
.\nexus-server.exe approve --code APR-... / deny --code APR-...
.\nexus-server.exe audit --session ID [--kind KIND]
.\nexus-server.exe transcript --session ID
.\nexus-server.exe approvals
.\nexus-server.exe tools
```

常用选项：`--workspace DIR`、`--db PATH`、`--config PATH`、`--privacy local|byok|cloud`、`--approval on-high-risk|always|never`、`--gate tty|auto|deny|channel`、`--approval-timeout SECS`、`--yes`、`--verify "CMD ARGS"`、`--verify-timeout SECS`、`--shell-allow "cargo,python,git"`、`--max-tool-rounds N`、`--budget-tokens N`、`--budget-cost-micros N`、`--session ID`、`--resume`、`--json`、`--host H`、`--port N`、`--no-open`。

HTTP API：`GET /api/doctor`、`GET/POST /api/sessions`、`GET /api/sessions/{id}`、`POST /api/sessions/{id}/cancel`、`GET /api/sessions/{id}/events|audit|transcript`、`GET /api/approvals`、`POST /api/approvals/{code}/decide`、`GET /api/events/stream?session_id=ID&after_seq=N`。

退出码：`0` Done；`1` Failed / Cancelled；`2` 用法或装配错误。
审批默认 `y/N` 交互，默认拒绝；自动化场景可显式传 `--yes` 或 `--gate auto`（actor=`policy`）。

## 配置

默认读取 cwd 下 `Config/model.toml`，`NEXUS_CONFIG` 可覆盖；数据默认落在可执行文件同级 `Data/nexus.db`，`NEXUS_DB` 可覆盖；`NEXUS_WORKSPACE` 覆盖沙箱挂载根。仓库根模板指向本地 OpenAI 兼容推理端点，`api_key_env` 引用环境变量，日志与审计一律不输出明文 key。

## 三平台同步与发布

```powershell
python scripts/push_all.py "<commit message>"
python scripts/release_all.py v1.1.0 --stage dist/v1.1.0
python scripts/verify_release.py v1.1.0 dist/v1.1.0
```

凭据来自 `GH_TOKEN`（缺省 `gh auth token`）、`GITEE_TOKEN`、`CNB_TOKEN`，绝不写入仓库。
