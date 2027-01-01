# NexusAgent（阶段一重建：Claude Code 式终端自主循环内核）

> 从最初版本重新开发：**彻底移除所有 DAG / 任务卡 / 子任务 / 调度器设计**，按三阶段依次交付，
> 前一阶段稳定可用并通过验收后，才进入下一阶段。

协议版本 `v2`，存储 schema `v1`。唯一执行路径是单智能体、单循环的终端自主内核：
感知（项目规则 + 工作区地图 + 会话历史）→ 决策（function calling）→ 编辑/执行（预检 + 审批 + 权限门禁 + 路径沙箱 + 审计）→ 验证（构建/测试命令退出码 + 模型复核结论）→ 自修（诊断回喂）→ 证据复核收口。

## 三阶段路线图、交付范围与验收标准

| 阶段 | 交付范围 | 验收标准 | 依赖 |
|---|---|---|---|
| **阶段一（当前）** | 去 DAG 最小内核：协议 v2、最小 SQLite schema v1、四件内置工具（`fs_read`、`fs_write`、`shell_exec`、`http_fetch`）、三层模型路由、审批/预算/预检/沙箱/只追加审计、Claude Code 式交互式终端与单次运行 CLI | 全仓无 DAG 符号残留；`cargo test --workspace` 全绿；`cargo clippy --workspace --all-targets -- -D warnings` 全绿；进程级 e2e 实测「观察→改代码→验证失败→诊断回喂自修→验证通过→REVIEW:PASS」闭环；三平台代码同步与 Release 资产校验通过 | 无 |
| **阶段二（未开始）** | WorkBuddy 式多形态外壳：MCP Server、本地 Web 控制台、桌面壳共用阶段一内核；任务工作台提供任务列表/状态/取消/审计视图与跨形态审批通道 | 阶段一验收通过；各形态与终端内核同源回放一致；外部审批 UI 通过 `ChannelGate` 闭环；工作台可取消与查看会话审计 | 阶段一稳定 |
| **阶段三（未开始）** | TRAE 式 IDE 原生集成、移动与云端执行入口、企业级治理（多租户、鉴权、配额、合规审计、备份恢复） | 阶段二验收通过；IDE 协议/插件可执行终端循环；云端多租户隔离与配额/审计合规实测通过 | 阶段二稳定 |

## 阶段一能力

- **自主循环**：`TerminalLoop` 按会话累计用量与事件流；每次模型调用前复裁上下文（只截断内容、不破坏 tool_calls/tool_result 配对），验证失败或 `REVIEW:REJECT` 自动把 stderr/stdout 尾部诊断回喂模型，最多 3 轮自修。
- **项目感知**：按序读取 `.nexus/rules.md`、`CLAUDE.md`、`AGENTS.md` 注入系统提示，并生成只读工作区顶层地图。
- **安全底座**：工具声明权限 ⊆ 会话授权集；参数 Schema/路径/URL 预检；`OnHighRisk` 默认对 Exec 类工具上门禁，终端 `y/N`（默认拒绝、非交互 EOF 一律拒绝）；预算超限需审批豁免；所有事件只追加写 `audit_log`，会话消息写 `transcripts`。
- **最小存储**：仅 `kv`、`audit_log`、`approvals`、`transcripts` 四张表，按 `session_id` 归档，无任务/子任务/检查点/租户表。
- **模型层**：本地（OpenAI 兼容）→ BYOK → 平台兜底三层路由，按隐私级别降级并写目标域名审计；标准 function calling。

## 构建与测试

```powershell
$env:CARGO_TARGET_DIR = "I:\cargo-target\nexus-agent"   # 选择余量充足的盘
cargo test --workspace --quiet -- --test-threads=1
cargo clippy --workspace --all-targets -- -D warnings

python scripts/build-release.py   # 产物在 dist/v1.0.0/
```

发行资产（4 件）：`NexusAgent-1.0.0-Portable.zip`、`NexusAgent-1.0.0-x64-setup.exe`、`nexus-server-1.0.0-x86_64-pc-windows-msvc.exe`、`SHA256SUMS.txt`。
其中 setup 是零外部依赖的自解压安装器，内嵌便携 ZIP_STORED 载荷，默认安装到 `%LOCALAPPDATA%\NexusAgent`。

## 快速使用

```powershell
.\nexus-server.exe doctor
.\nexus-server.exe                                       # 交互式终端（/exit /clear /compact /help）
.\nexus-server.exe run --goal "修复 test_calc.py 直到通过" `
  --workspace DIR --verify "python -m unittest -q" `
  --approval on-high-risk --gate tty
.\nexus-server.exe run --goal "..." --yes --json         # NDJSON 事件流 + 末行 LoopOutcome JSON
.\nexus-server.exe audit --session ID [--kind KIND]
.\nexus-server.exe transcript --session ID
.\nexus-server.exe approvals
.\nexus-server.exe tools
```

常用选项：`--workspace DIR`、`--db PATH`、`--config PATH`、`--privacy local|byok|cloud`、`--approval on-high-risk|always|never`、`--gate tty|auto|deny`、`--yes`、`--verify "CMD ARGS"`、`--verify-timeout SECS`、`--shell-allow "cargo,python,git"`、`--max-tool-rounds N`、`--budget-tokens N`、`--budget-cost-micros N`、`--session ID`、`--resume`、`--json`。

退出码：`0` Done；`1` Failed / Cancelled；`2` 用法或装配错误。
审批默认 `y/N` 交互，默认拒绝；自动化场景可显式传 `--yes` 或 `--gate auto`（actor=`policy`）。

## 配置

默认读取 cwd 下 `Config/model.toml`，`NEXUS_CONFIG` 可覆盖；数据默认落在可执行文件同级 `Data/nexus.db`，`NEXUS_DB` 可覆盖；`NEXUS_WORKSPACE` 覆盖沙箱挂载根。仓库根模板指向本地 OpenAI 兼容推理端点，`api_key_env` 引用环境变量，日志与审计一律不输出明文 key。

## 三平台同步与发布

```powershell
python scripts/push_all.py "<commit message>"
python scripts/release_all.py v1.0.0 --stage dist/v1.0.0
python scripts/verify_release.py v1.0.0 dist/v1.0.0
```

凭据来自 `GH_TOKEN`（缺省 `gh auth token`）、`GITEE_TOKEN`、`CNB_TOKEN`，绝不写入仓库。
