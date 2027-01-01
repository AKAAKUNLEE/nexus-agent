# NexusAgent

多智能体协作平台（M1 MVP、M2 四形态同源、M3 商业化已完成）。一套 Rust 内核，独立协议与存储，不复用任何既有 Agent/MCP 代码或数据格式。

> 策划案：`C:\Users\AKUNLEE\.codebuddy\plans\radiant-beacon-darwin-rQaomZIS.md`

## 能力概览

- **L0 编排（M14 起降级为兼容入口）**：`TASK-CARD/v1` DAG 仅作为显式任务卡的兼容路径保留（`run --card`、MCP `task_run`），新接入请优先使用 `adaptive` 编码智能体迭代循环。
- **L1 智能体**：`planner|researcher|executor|reviewer` 四角色、上下文预算裁剪、计划与高风险操作审批门禁。
- **L2 工具与插件**：5 个内置工具（`fs_read`、`fs_write`、`shell_exec`、`http_fetch`、`submit_result`）+ JSON-RPC stdio 独立插件宿主；`read/write/exec/network` 权限位与路径沙箱。
- **L3 账本**：SQLite WAL，`EVENT/v1` 审计流、检查点、审批记录、用量与成本汇总。
- **L4 模型路由**：本地 OpenAI 兼容端点 → BYOK → 平台兜底（默认关闭），SSE + function calling 归一化，失败降级与成本计量。
- **跨形态任务包**：`TASK-BUNDLE/v1`（任务卡 + 状态 + 子任务结果 + 审计流）支持导出/导入/校验与语义指纹回放。
- **云端多租户（M3-A）**：schema v3 租户/用户/令牌表、SHA-256 令牌摘要、用户级 Bearer 鉴权、任务与账本按租户隔离、管理员 REST 面（`/api/admin/*`）。
- **套餐配额与计量计费（M3-B）**：schema v4 `plan_quotas` / `tenant_usage_daily`，日任务数、月 token、月费用配额门禁（超限 402），按任务幂等记账与 `/api/admin/billing` 账单查询。
- **订阅生命周期与管理后台（M3-C）**：schema v5 `subscriptions` / `billing_events`，`trial|active|past_due|canceled` 状态机、欠费/取消自动降级 `free` 配额、续费与转化/流失指标，以及 `/admin` 零构建单页云端管理后台。
- **生产化加固（M3-D）**：订阅到期自动结算（启动/60s 节流/显式端点）、UTF-8 BOM 账单 CSV 导出、按租户令牌桶限流（`429 + Retry-After`，`--rate-limit-per-min` 可调）、`/api/admin/health` 运行态诊断与 `/healthz` `schema_version`。
- **安全与可运维性（M4，schema v6）**：令牌有效期与原子轮换（`--token-ttl-days`、`POST /api/admin/tokens/rotate`）、管理操作审计（`GET /api/admin/audit`）、SQLite 在线备份与恢复（`nexus-server backup|restore`）。
- **可观测性与数据保留（M5）**：Prometheus `/metrics`、全请求 `X-Request-Id` 追踪、最近请求环形缓冲诊断（`GET /api/admin/requests`）、数据保留清理 CLI（`nexus-server gc`）。
- **告警、Webhook 与健康巡检（M6，schema v7）**：`alert_rules` / `alert_events` 规则与事件账本、60s 节流采样与冷却去重、owner 独占告警管理 API、轻量 HTTP Webhook 投递（仅无凭据 `http://`）、`nexus-server doctor` 只读巡检与 `deploy/` 容器/systemd/计划任务样例。
- **告警可靠投递与合规导出（M7，schema v8）**：维护静默窗口（规则专属优先于全平台）、失败 Webhook 持久化重试队列（指数退避、启动/请求/显式补投）、owner 独占静默与投递运维 API、管理审计与告警事件合规 CSV 导出（UTF-8 BOM、公式注入转义、角色范围隔离）及 `doctor` 静默/队列巡检。
- **自适应智能层（M8，schema v9）**：自然语言目标受理，编码类目标走编码智能体迭代循环、非编码目标动态规划 DAG（模型生成 + 离线启发式兜底，全程沿用隐私链）、失败诊断与评审不通过自动重规划返工（有界轮次）、跨任务记忆/经验检索注入、工具调用失败自纠错、终答自一致性多候选择优、成功轨迹沉淀待审批技能；权限位、审批门禁与租户隔离不变。
- **认知闭环与后台可视化（M9，schema v10）**：每轮结构化自我反思（结论/质量/诊断/教训）并注入下一轮修复；成功轨迹沉淀可复用计划模板（默认待审批启用，复用仍走协议校验与权限门禁）；管理后台新增「智能层」页统一查看记忆、技能审批、计划模板、反思与重规划账本。
- **经验加权与工具参数预判（M10，schema v11）**：按轮次成败反向升降记忆/技能/模板权重并落 `agent_feedback` 账本；工具调用前依据 `ToolSpec` JSON Schema 与路径/URL 语义预判参数有效性，拦截无效调用并回喂模型自纠错；连续两轮反思质量停滞时提前停止重规划（只收缩、不扩张轮次）。权限位、审批门禁、隐私链与租户隔离不变。
- **案例推理与主动澄清（M11，schema v12）**：沉淀目标级成功/失败案例（澄清问题、显式假设、DAG 结构模式与教训）并按相似度与反馈权重复用；对指代不明、形容词无量化标准或缺少交付物的目标生成澄清问题与保守假设，写入 `adaptive.clarify` 审计并注入子任务上下文。案例权重同步接入 `agent_feedback`，案例复用仍走协议校验、计划审批、角色权限位、工具门禁与隐私链。
- **Coding Agent 闭环与多候选计划博弈（M12，schema v13）**：对齐 WorkBuddy Code / Claude Code 式智能编码智能体形态，研发类目标默认走「需求→设计→编码→测试→验收」五阶段闭环（`requirements/design/implement/verify/review`），测试失败/构建失败等未决证据触发有界自批评与复核返工（`adaptive.critique`）；规划器按 coding/template/llm/baseline/lean 多策略生成候选 DAG，结合目标性质、已审批模板与历史案例结构确定性打分择优，候选、评分与理由落 `agent_plan_candidates` 并写 `adaptive.plan_select` 审计。所有候选仍完整经过协议校验、计划审批、角色权限位、工具门禁与隐私链。
- **去 DAG 重构：编码智能体迭代循环（M14，v0.15.0）**：移除 TASK-CARD DAG 作为编码路径底座，重构为对标 WorkBuddy Code / Trae 的目标驱动迭代循环（感知→决策→多文件编辑/受控命令执行→构建测试验证→自修→证据复核），编码类目标经 `run_adaptive` 自动分流直接进入 `CodingAgentLoop`，不再入库任务卡；模型故障记为循环内失败轮继续迭代并以 `Failed` 收口；验证证据以退出码定通过基准，仅在「验证命令已执行且未通过」或评审拒绝时阻塞交付。项目规则（`.nexus/rules.md`、`AGENTS.md`）与 RepoMap 代码库知识注入循环提示词；CLI `adaptive` 新增 `--coding-loop/--no-coding-loop`、`--repo-context/--no-repo-context`，MCP `adaptive_run` 与 HTTP `POST /api/adaptive` 同步透传 `coding_loop`/`repo_context`；旧 DAG 入口（`run --card`、MCP `task_run`）保留为兼容别名。非编码目标维持动态规划 + DAG 调度，安全底座（角色权限位、审批门禁、隐私链、路径沙箱、租户隔离、审计与用量账本）全部不变。
- **代码库索引、变更影响与增量验证计划（M13，schema v14）**：研发类目标开始时对本地工作区建立只读确定性 RepoMap（Rust/TS/JS/Python 符号、导入与 FNV-1a 内容指纹，跳过 `.git`/`target`/`node_modules`/`dist` 与二进制），落 `agent_repo_files` 并写 `adaptive.repo_map` 审计；按目标涉及的改动文件基于导入/符号反向依赖图计算两跳内有界影响面与定向验证命令建议（如 `cargo test -p <crate>`），落 `agent_change_sets`（`planned`→`completed`/`failed`）、写 `adaptive.coding_context` 审计并注入模型上下文。索引与建议全程只读、不出网、不自动执行命令，权限位/审批门禁/路径沙箱/隐私链与租户隔离不变。

## 形态与状态

| 形态 | 状态 | 入口 |
|---|---|---|
| 便携桌面应用 | 已完成 | `NexusAgent Desktop.exe`（Tauri 壳 + React 控制台 + 常驻内核 + 环回 HTTP 网关） |
| CLI + MCP Server | 已完成 | `nexus-server run|status|audit|tools|bundle`、`nexus-server --mcp` |
| 本地 Web 服务 | 已完成 | `nexus-server --serve [--web-dir apps/web/dist]`（REST + EVENT/v1 SSE + SPA） |
| 云端服务 | 同壳 beta / M3-A 多租户 | `nexus-server --cloud [--multi-tenant]`（复用 `--serve` HTTP 壳，默认 `0.0.0.0` + 强制 Bearer token） |

桌面壳、CLI/MCP、本地 Web 与云端共用同一个 `nexus-server` 内核；壳只管进程生命周期与传输，不实现编排。

## 构建与测试

```powershell
# 工作区内核（目标目录须在容量充足的盘）
$env:CARGO_TARGET_DIR = "D:\cargo-target\nexus-agent"
cargo build --release
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# 前端与桌面壳（desktop crate 不在 workspace 内，需清空继承的 CARGO_TARGET_DIR）
npm.cmd run --prefix apps/web build
Remove-Item Env:CARGO_TARGET_DIR
cd apps/desktop/src-tauri; cargo clippy --all-targets -- -D warnings
```

一键发行构建（release 内核 → sidecar → Tauri NSIS → 便携 zip）：

```powershell
& ".\apps\desktop\scripts\build-release.cmd"
```

产物：

- `apps/desktop/src-tauri/target/release/bundle/nsis/NexusAgent Desktop_0.15.0_x64-setup.exe`
- `apps/desktop/dist-portable/NexusAgent-Portable.zip`（解压后双击 `NexusAgent Desktop.exe`；`nexus-server.exe` 与 `Config/model.toml` 同目录，`Data/nexus.db` 自动落在程序目录）

## 快速使用

### CLI

```powershell
.\nexus-server.exe --version
.\nexus-server.exe tools
.\nexus-server.exe run --card task.json [--workspace DIR] [--db PATH] [--config PATH] [--yes]
.\nexus-server.exe adaptive --goal "修复登录超时" [--workspace DIR] [--db PATH] [--config PATH] [--yes]
.\nexus-server.exe adaptive --goal "修复登录超时" --no-coding-loop --no-repo-context
.\nexus-server.exe status <TASK_CODE>
.\nexus-server.exe audit <TASK_CODE> [--kind KIND] [--limit N]
.\nexus-server.exe bundle export <TASK_CODE> [--out FILE] [--db PATH]
.\nexus-server.exe bundle import <FILE> [--db PATH]
.\nexus-server.exe bundle verify <FILE>
.\nexus-server.exe backup --out snapshot.db [--db Data\nexus.db]
.\nexus-server.exe restore --from snapshot.db [--db Data\nexus.db]
.\nexus-server.exe gc --older-than-days 30 --dry-run [--include-audit] [--include-billing] [--db Data\nexus.db]
.\nexus-server.exe doctor [--db Data\nexus.db] [--config Config\model.toml] [--json]
.\nexus-server.exe codemap [--workspace DIR] [--tenant T] [--limit N] [--db PATH]
.\nexus-server.exe changes [--code TASK] [--tenant T] [--limit N] [--db PATH]
```

`run` 的 RESULT-BLOCK JSON 走 stdout，执行摘要与审批提示走 stderr；退出码 `0` 成功、`1` 任务未完成、`2` 用法/任务卡非法。`--yes` 自动放行审批（actor=`policy`），默认从 stdin 读一行确认，EOF/空行一律拒绝（fail-safe）。`doctor` 输出单行 JSON 巡检报告，退出码 `0`=正常、`1`=警告、`2`=错误。

### MCP Server（stdio JSON-RPC 2.0）

`nexus-server --mcp` 或 `nexus-server mcp`。提供 25 个工具：核心 `task_run`（旧 DAG 入口，兼容别名）、`task_resume`、`task_status`、`audit_query`、`tools_list`；自适应与认知 `adaptive_run`（编码类目标走编码智能体迭代循环，支持 `coding_loop`/`repo_context` 透传）、`memory_search`、`memory_save`、`skills_list`、`skill_enable`、`replans_list`、`reflections_list`、`templates_list`、`template_enable`、`feedback_list`、`case_list`、`candidate_list`、`repo_map`、`change_list`；控制台 `tasks`、`task_cancel`、`approvals_pending`、`usage_summary`、`config_get`、`config_set`；另有 `approval/respond {code, approved, reason?}` 与上行通知 `notifications/approval_request`。`tools/call` 结果为 `{content:[{type:"text",text:"<JSON>"}], isError}`，需对 `text` 二次解析。

### 本地 Web 服务 / 云端服务

```powershell
.\nexus-server.exe --serve --port 17625 --web-dir ..\apps\web\dist --db Data\nexus.db
.\nexus-server.exe --cloud --port 17626 --token <TOKEN> --db Data\nexus.db
.\nexus-server.exe --cloud --multi-tenant --port 17626 --db Data\nexus.db
.\nexus-server.exe --cloud --multi-tenant --rate-limit-per-min 300 --token-ttl-days 30 --alert-webhook http://127.0.0.1:9000/nexus-alert --port 17626 --db Data\nexus.db
```

默认 `--serve` 绑 `127.0.0.1:17625`（免 token）；`--cloud` 绑 `0.0.0.0:17626`，非环回绑定强制 Bearer token，未显式指定则自动生成并打印到 stderr。`/healthz`（含 `schema_version`，当前 13）与 `OPTIONS` 免鉴权；其余端点需 `Authorization: Bearer <token>`。加 `--multi-tenant` 后改用用户级 `nt_...` 令牌并启用租户隔离：首次启动打印一次性 owner 引导令牌，管理面见 [协议与网关契约](docs/protocol.md) 与 [M3-A 验收](docs/M3-acceptance.md)。加 `--web-dir ..\apps\web\dist` 后浏览器访问 `/admin` 即进入云端管理后台（指标、订阅、账单 CSV 导出、事件、租户令牌与轮换、操作审计与合规 CSV 导出、请求诊断与 Prometheus 指标拉取、告警中心、静默与投递、智能层、运行态诊断），输入 owner/admin 令牌即可操作。

HTTP 面：`POST /api/adaptive`（自然语言目标自适应执行，202；编码类目标走编码智能体迭代循环，请求体可带 `coding_loop`/`repo_context` 布尔字段，默认开启）、`GET/POST /api/memories`（记忆检索/写入，多租户强制租户作用域）、`GET /api/skills`、`POST /api/skills/enable`（member 不可审批）、`GET /api/replans?code=`、`GET /api/reflections?code=&limit=`、`GET /api/templates?enabled_only=`、`POST /api/templates/enable`（member 不可审批）、`GET /api/feedback?target_type=&target_id=&limit=`、`GET /api/cases?outcome=&limit=`、`GET /api/candidates?code=&limit=`；`GET /api/tasks`、`POST /api/tasks`（提交任务卡，202）、`GET /api/tasks/{code}`、`GET /api/subtasks/{code}`、`GET /api/audit/{code}?after_seq=&kind=&limit=`、`GET /api/usage?code=`、`GET/POST /api/approvals/pending|respond`、`GET/POST /api/bundles`、`GET /api/events/{code}?after_seq=`（EVENT/v1 SSE）；管理面含 `POST /api/admin/subscriptions/settle`（到期结算）、`GET /api/admin/billing/export?period=YYYY-MM&tenant_id=`（UTF-8 BOM CSV）、`GET /api/admin/health`（运行态诊断）、`POST /api/admin/tokens/rotate`（令牌轮换）、`GET /api/admin/audit`（管理操作审计）、`GET /api/admin/audit/export`（审计合规 CSV）、`GET /api/admin/requests`（最近请求诊断）、`GET /api/admin/alerts/rules|events|events/export|silences|deliveries`、`POST /api/admin/alerts/rules|rules/delete|evaluate|test|silences|silences/delete|retry`（owner 独占告警与运维管理）与 `GET /api/admin/metrics`；监控面含 `GET /metrics`（Prometheus 文本，owner/admin 不限流）。所有响应携带 `X-Request-Id`。超限回 `402`（配额）或 `429 + Retry-After`（租户限流）；过期/撤销令牌回 `401`。`--web-dir` 开启 SPA 静态托管（含路径回退与目录穿越防护）。部署样例见 [`deploy/`](deploy/README.md)。详见 [协议与网关契约](docs/protocol.md)。

### 桌面壳

注入 `window.__NEXUS_GATEWAY__ = {"port": N, "token": "..."}`；前端只访问环回 HTTP：`GET /healthz`（免 token）、`GET /state`（Bearer，通知 drain 语义）、`POST /rpc`（Bearer，JSON-RPC 2.0）。dev 固定端口 `17624`（Vite 代理），release 随机端口，`NEXUS_GATEWAY_PORT` 可覆盖。控制台四视图：任务图 / 审批 / 账本 / 设置。

## 配置

默认读取 cwd 下 `Config/model.toml`，`NEXUS_CONFIG` 可覆盖；内核二进制可由 `NEXUS_KERNEL_BIN` 覆盖。仓库根模板指向局域网 Strata 端点（`api_key_env = "STRATA_API_KEY"`）；发行包模板指向本机 Ollama（`http://127.0.0.1:11434/v1`）。`api_key` 在日志与 `config_get` 中一律掩码；修改后需重启内核生效。

## 文档与验收

- [协议与网关契约](docs/protocol.md)
- [权限、沙箱与审批模型](docs/security.md)
- [M1 端到端验收清单](docs/M1-acceptance.md)
- [M2 四形态同源与云端 beta 验收](docs/M2-acceptance.md)
- [M3 商业化：多租户与用户级鉴权验收](docs/M3-acceptance.md)（含 M4–M12 验收项）
- [部署样例（Docker / systemd / 计划任务）](deploy/README.md)
- 三平台同步与发版：`python scripts/push_all.py "<message>"`（同步 GitHub / Gitee / CNB 的 main/master）、`python scripts/release_all.py <tag> --stage <dir> [--body-file <notes>]`（创建 tag / Release 并上传 4 个资产；凭据读环境变量，不入库）
