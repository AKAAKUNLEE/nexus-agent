# NexusAgent v0.15.0

一套 Rust 内核交付四形态同源（便携桌面 / CLI+MCP / 本地 Web / 云端服务）的多智能体协作平台。

## 本版本变更：M14 去 DAG 重构，对标 WorkBuddy Code / Trae

### 重构内核：编码智能体迭代循环（M14-A）

- 移除 TASK-CARD DAG 作为编码路径底座，重构为**目标驱动的编码智能体迭代循环**：
  感知 → 决策 → 多文件编辑/受控命令执行 → 构建测试验证 → 自修 → 证据复核。
- 编码类目标经 `run_adaptive` 自动分流直接进入 `CodingAgentLoop`，不再入库任务卡；
  非编码目标维持动态规划 + DAG 调度路径不变。
- **循环语义收紧**：
  - 模型故障记为循环内一轮失败并继续迭代，最终以 `Failed` 状态收口，不再直接抛出；
  - 验证证据以退出码定通过基准（首条命令定基准，后续须全部为零）；
  - 仅在「验证命令已执行且未通过」或评审拒绝时阻塞交付；未执行验证命令时以评审结论为准。
- 项目规则（`.nexus/rules.md`、`AGENTS.md`）、RepoMap 代码库摘要、记忆/经验、
  变更影响与定向验证计划、编码目标验证要求全部注入循环提示词。
- 安全底座全量保留：角色权限位、审批门禁（双审计留痕）、隐私链、路径沙箱、
  租户隔离、append-only 审计、用量账本。

### 能力面对齐（M14-B / M14-C）

- CLI `adaptive` 新增 `--coding-loop T|F`、`--no-coding-loop`、`--repo-context T|F`、
  `--no-repo-context` 选项透传；usage 更新为编码智能体表述。
- MCP `adaptive_run` 工具描述更新为「编码智能体目标驱动迭代循环（编码类目标）/
  动态规划 DAG（非编码目标）」，新增 `coding_loop`、`repo_context` 参数透传。
- HTTP `POST /api/adaptive` 支持请求体 `coding_loop`、`repo_context` 字段（默认开启）。
- 旧 DAG 入口（`run --card`、MCP `task_run`）保留为兼容别名并明确标注引导新用法。
- 版本号升至 **0.15.0**；README、docs/protocol.md、docs/M3-acceptance.md、
  deploy/README.md 同步更新，新增 M14 验收章节。

### 资产

- `NexusAgent-0.15.0-Portable.zip`：便携版（解压双击即用，数据落程序目录）
- `NexusAgent-0.15.0-x64-setup.exe`：Tauri NSIS 安装器
- `nexus-server-0.15.0-x86_64-pc-windows-msvc.exe`：内核二进制
- `SHA256SUMS.txt`：全部资产 SHA256 校验清单
