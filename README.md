# NexusAgent（阶段三重建：IDE 原生集成、移动云端与企业级治理）

> 从最初版本重新开发：**彻底移除所有 DAG / 任务卡 / 子任务 / 调度器设计**，按三阶段依次交付，
> 前一阶段稳定可用并通过验收后，才进入下一阶段。

协议版本 `v2`，存储 schema `v3`（v1 四表 + v2 `sessions` + v3 租户/令牌/配额/日用量/备份表，并给 `sessions` 增加 `tenant_id`）。
唯一执行路径仍是单智能体、单循环的终端自主内核：
感知（项目规则 + 工作区地图 + 会话历史）→ 决策（function calling）→ 编辑/执行（预检 + 审批 + 权限门禁 + 路径沙箱 + 审计）→ 验证（构建/测试命令退出码 + 模型复核结论）→ 自修（诊断回喂）→ 证据复核收口。

## 三阶段路线图、交付范围与验收标准

| 阶段 | 交付范围 | 验收标准 | 依赖 |
|---|---|---|---|
| **阶段一（v1.0.0，已发布）** | 去 DAG 最小内核：协议 v2、最小 SQLite schema v1、四件内置工具（`fs_read`、`fs_write`、`shell_exec`、`http_fetch`）、三层模型路由、审批/预算/预检/沙箱/只追加审计、Claude Code 式交互式终端与单次运行 CLI | 全仓无 DAG 符号残留；`cargo test --workspace` 全绿；`cargo clippy --workspace --all-targets -- -D warnings` 全绿；进程级 e2e 实测「观察→改代码→验证失败→诊断回喂自修→验证通过→REVIEW:PASS」闭环；三平台代码同步与 Release 资产校验通过 | 无 |
| **阶段二（v1.1.0，已发布）** | WorkBuddy 式多形态外壳：stdio MCP Server、本地 Web 控制台、桌面壳（浏览器 App 模式）共用阶段一内核；任务工作台提供会话列表/状态/取消/事件与审计视图、跨形态 `ChannelGate` 审批通道 | 阶段一验收通过；CLI / MCP / Web 对同一模型脚本的事件流逐项一致；外部审批 UI 通过 `ChannelGate` 闭环（Web 与 MCP 双通道）；工作台可取消运行中会话并查看审计；桌面壳返回同一工作台 UI | 阶段一稳定 |
| **阶段三（当前，v1.2.3）** | TRAE 式 IDE 原生桥与扩展、移动自适应云端工作台、内置代码编辑器、无控制台 GUI 可执行应用、内嵌多终端与低内存紧凑模式、企业级治理（多租户鉴权、令牌、日配额与用量、合规 CSV 导出、在线备份恢复、管理 API/CLI） | 阶段二验收通过；`nexus-ide/1` 桥完成能力握手、编辑器上下文注入、审批上行/答复与完整事件流；Web/桌面工作台内置代码编辑器支持文件树、多标签、行号与语法高亮、保存/新建、与对话助手联动，且与内核共用路径沙箱；`NexusAgent.exe` 为 Windows GUI 子系统（PE Subsystem=2），双击直接打开工作台不弹小黑窗；工作台内嵌 PowerShell/CMD/Bash/Python/Nexus 五种终端，`--compact` 低内存模式限制终端数与输出缓冲；云端多租户 Bearer 鉴权、会话/审计隔离、配额耗尽拒绝、合规 CSV 与在线备份恢复 e2e 全通过；三平台同步与 Release 资产校验通过 | 阶段二稳定 |

## 阶段三能力

- **无黑窗可执行应用与低内存模式**：`NexusAgent.exe`（`windows_subsystem = "windows"`，PE GUI 子系统）双击直接以 Edge App 模式打开桌面工作台，不弹控制台小黑窗；出错时以消息框提示。安装器同为 GUI 子系统。默认启用 `--compact` 低内存模式（也可用 `NEXUS_COMPACT=1`），收紧终端数（8→4）、输出缓冲（64 KiB→16 KiB）、上下文窗口（32K→16K 字符）与工具轮次（12→8），并将工作台轮询从 1.2s 降到 2.4s、单页事件流从 200 降到 60；工作台内可点击「低内存」即时切换。需要查看命令行输出时仍可使用 `nexus-server.exe` / `NexusAgent.cmd`。
- **内嵌多终端（Web / 桌面工作台）**：中部终端面板支持多标签、PowerShell / CMD / Bash / Python / Nexus 五种 shell 切换、新建/关闭、命令历史与清屏；内置 `help`、`clear`、`pwd`、`cd <dir>`、`shell <...>`、`history`，`nexus` 终端的 `run <goal>` 直接启动自主循环并回显会话 ID。`cd` 经 `resolve_within` 钉在工作区内，外部命令复用 `CommandRunner` 白名单、60s 超时与输出上限；每次执行写 `terminal_exec` 只追加审计。HTTP API：`GET /api/terminals`、`POST /api/terminals/open|compact`、`POST /api/terminals/{id}/exec|shell|close`。

- **内置代码编辑器（Web / 桌面工作台）**：左侧工作区文件树（自动忽略 `.git`、`target`、`node_modules`、`Data` 等）、中部多标签代码编辑区（行号、轻量语法高亮、Tab 缩进、Ctrl+S 保存、新建文件、脏标记），可直接「发送给助手」把当前文件路径与内容插入对话输入；助手完成会话后自动刷新文件树与未修改标签的内容。后端 `GET /api/files`、`GET /api/files/content?path=...`、`PUT /api/files/content`、`POST /api/files/new` 复用 `nexus_tools::sandbox::resolve_within`，与 `fs_read`/`fs_write` 同一路径沙箱，单文件上限 2 MiB，禁止覆盖数据库文件，写操作写 `editor_write` 只追加审计。
- **TRAE / VS Code IDE 原生集成**：`nexus-server ide` 提供 `nexus-ide/1` stdio JSON-RPC 2.0 桥（`initialize`、`editor/context`、`editor/list|content|save|create`、`session/start|status|list|cancel|events|audit`、`approval/list|decide`、`doctor`、`shutdown`）；上行 `notifications/approval_request` 与 `notifications/ide_event`，`notifications/approvals/respond` 答复审批。IDE 沙箱固定在启动时 `--workspace`，不接受消息漂移。配套扩展在 `ide/trae-extension/`（命令 `NexusAgent: 启动自主循环` 等），便携包内随附。
- **移动与云端工作台**：单页控制台响应式布局（`@media (max-width:860px)`）+ Bearer 令牌输入与 `/api/me` 用量显示；`serve --multi-tenant` 对 `/api/*` 强制 Bearer 鉴权、按租户隔离会话/审批/事件流；非多租户模式拒绝绑定非回环地址，避免无鉴权暴露。
- **企业级治理（schema v3）**：租户与状态（active/suspended）、API 令牌（明文仅签发一次，库内仅存 SHA-256）、日会话/token/费用配额与用量账本、只追加管理审计、`GET /api/compliance.csv` 合规导出、SQLite 在线备份/恢复（`rusqlite::backup`，不停服），以及管理员 HTTP API 与 `tenant`/`token`/`quota`/`backup`/`restore`/`compliance` CLI。
- **同源内核不变**：CLI / MCP / Web / 桌面壳 / IDE 桥全部调用同一个 `TerminalLoop`；无任务卡、子任务或依赖图。
- **右侧固定对话助手与三模式**：Web/桌面工作台的对话助手固定停靠在页面右侧（`#assistant` `position:fixed; right:0`，窄屏自动转为纵向堆叠），支持**普通模式 / 计划模式 / 问答模式**切换并本地持久化（`nexus.assistant.mode`），同步展示模式说明、模式审计标记与会话对话记录。模式不是纯 UI 标签：`normal` 授权全部工具并允许验证命令；`plan` 仅授予 `read`，忽略验证命令并要求只读输出实施计划；`ask` 授权为空、禁止任何工具调用，仅答疑。同一 `mode` 参数贯通 `POST /api/sessions`、`session_start`（MCP）、`session/start`（IDE）与 `run --mode`，模式变更写入只追加 `assistant_mode` 审计。

## 阶段二能力（保留）

- **stdio MCP Server**：JSON-RPC 2.0（协议握手 `2024-11-05`），工具面 `session_start`、`session_status`、`session_list`、`session_cancel`、`session_events`、`session_audit`、`approval_list`、`approval_decide`、`doctor`。
- **本地 Web 任务工作台**：零外部 HTTP 依赖，默认绑定 `127.0.0.1:8765`；会话管理、SSE 增量审计、待决审批、doctor 诊断。
- **桌面壳**：`desktop` 以 Edge App 模式（或默认浏览器）打开同一工作台。
- **审批与恢复**：`--gate channel` 启用外部审批通道；超时或掉线一律 fail-safe 拒绝；启动恢复拒绝遗留 pending 审批并把遗留 `running` 会话标记为 `failed`。

## 构建与测试

```powershell
$env:CARGO_TARGET_DIR = "I:\cargo-target\nexus-agent"   # 选择余量充足的盘
cargo test --workspace --quiet -- --test-threads=1
cargo clippy --workspace --all-targets -- -D warnings

python scripts/build-release.py   # 产物在 dist/v1.2.3/
```

发行资产（4 件）：`NexusAgent-1.2.3-Portable.zip`、`NexusAgent-1.2.3-x64-setup.exe`、`nexus-server-1.2.3-x86_64-pc-windows-msvc.exe`、`SHA256SUMS.txt`。
其中 setup 是零外部依赖的 GUI 自解压安装器，内嵌便携 ZIP_STORED 载荷（含 `NexusAgent.exe`、`nexus-server.exe`、`ide/trae-extension`），默认安装到 `%LOCALAPPDATA%\NexusAgent`；构建脚本会校验 `NexusAgent.exe` 的 PE Subsystem=2。

## 快速使用

```powershell
.\NexusAgent.exe                                        # 双击式桌面应用（无小黑窗，默认低内存）
.\nexus-server.exe doctor
.\nexus-server.exe                                       # 交互式终端（/exit /clear /compact /help）
.\nexus-server.exe run --goal "修复 test_calc.py 直到通过" `
  --workspace DIR --verify "python -B -m unittest -q" `
  --approval on-high-risk --gate tty
.\nexus-server.exe run --goal "..." --yes --json         # NDJSON 事件流 + 末行 LoopOutcome JSON

.\nexus-server.exe mcp --gate channel --approval always  # stdio MCP Server
.\nexus-server.exe ide --gate channel                    # TRAE/IDE 原生 stdio 桥
.\nexus-server.exe serve --port 8765 --gate channel      # 本地 Web 任务工作台
.\nexus-server.exe desktop --port 8765 --gate channel --compact  # 桌面壳（--no-open 仅启动服务）
.\nexus-server.exe serve --host 0.0.0.0 --multi-tenant --gate channel   # 云端多租户模式
.\nexus-server.exe sessions                              # 工作台会话列表
.\nexus-server.exe cancel --session ID                   # 请求取消
.\nexus-server.exe approve --code APR-... / deny --code APR-...
.\nexus-server.exe audit --session ID [--kind KIND]
.\nexus-server.exe transcript --session ID
.\nexus-server.exe approvals
.\nexus-server.exe tools

# 企业级治理 CLI
.\nexus-server.exe tenant create --tenant acme --name Acme
.\nexus-server.exe tenant list
.\nexus-server.exe token issue --tenant acme --role admin
.\nexus-server.exe quota set --tenant acme --sessions-per-day 100
.\nexus-server.exe backup create --path D:\backup\nexus.db --tenant acme
.\nexus-server.exe restore --path D:\backup\nexus.db
.\nexus-server.exe compliance --output D:\backup\audit.csv
```

常用选项：`--workspace DIR`、`--db PATH`、`--config PATH`、`--privacy local|byok|cloud`、`--approval on-high-risk|always|never`、`--gate tty|auto|deny|channel`、`--approval-timeout SECS`、`--yes`、`--verify "CMD ARGS"`、`--verify-timeout SECS`、`--shell-allow "cargo,python,git"`、`--max-tool-rounds N`、`--budget-tokens N`、`--budget-cost-micros N`、`--session ID`、`--resume`、`--json`、`--host H`、`--port N`、`--no-open`、`--multi-tenant`、`--compact`、`--tenant ID`、`--token ID`、`--role ROLE`、`--path FILE`、`--status active|suspended`、`--output FILE`。

HTTP API（单租户）：`GET /api/health`、`GET /api/doctor`、`GET/POST /api/files`、`GET/PUT /api/files/content`、`POST /api/files/new`、`GET /api/terminals`、`POST /api/terminals/open|compact`、`POST /api/terminals/{id}/exec|shell|close`、`GET/POST /api/sessions`、`GET /api/sessions/{id}`、`POST /api/sessions/{id}/cancel`、`GET /api/sessions/{id}/events|audit|transcript`、`GET /api/approvals`、`POST /api/approvals/{code}/decide`、`GET /api/events/stream?session_id=ID&after_seq=N`。
多租户新增：`GET /api/me`、`GET /api/compliance.csv`（admin）、`GET/POST /api/admin/tenants`、`POST /api/admin/tenants/{id}/status`、`POST /api/admin/tokens`、`POST /api/admin/tokens/{id}/revoke`、`GET/POST /api/admin/quota`、`GET /api/admin/backups`、`POST /api/admin/backup|restore`。

退出码：`0` Done；`1` Failed / Cancelled；`2` 用法或装配错误。
审批默认 `y/N` 交互，默认拒绝；自动化场景可显式传 `--yes` 或 `--gate auto`（actor=`policy`）。

## 配置

默认读取 cwd 下 `Config/model.toml`，`NEXUS_CONFIG` 可覆盖；数据默认落在可执行文件同级 `Data/nexus.db`，`NEXUS_DB` 可覆盖；`NEXUS_WORKSPACE` 覆盖沙箱挂载根。仓库根模板指向本地 OpenAI 兼容推理端点，`api_key_env` 引用环境变量，日志与审计一律不输出明文 key。

## 三平台同步与发布

```powershell
python scripts/push_all.py "<commit message>"
python scripts/release_all.py v1.2.3 --stage dist/v1.2.3
python scripts/verify_release.py v1.2.3 dist/v1.2.3
```

凭据来自 `GH_TOKEN`（缺省 `gh auth token`）、`GITEE_TOKEN`、`CNB_TOKEN`，绝不写入仓库。
