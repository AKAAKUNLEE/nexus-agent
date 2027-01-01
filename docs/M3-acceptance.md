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

M3 出口判据「付费转化与续费数据可观测」已通过 `GET /api/admin/metrics` 与 `/api/admin/events` 达成；尚未实现在线支付、TLS 反向代理。

## M3-D 生产化加固（v0.4.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 15 | `Store::settle_due_subscriptions` 扫描试用/活跃到期与期末取消到期订阅，写 `trial_expired`/`renewal_due`/`canceled` 并幂等生效降级 | 通过 | `subscription_repo.rs::settle_due_subscriptions_covers_trial_renewal_and_period_end_cancel` |
| 16 | 服务启动、请求节流（60s）与显式 `POST /api/admin/subscriptions/settle`（owner）三种触发 | 通过 | `tests/production_hardening.rs::subscription_due_settlement_startup_endpoint_and_request_throttle` |
| 17 | 账单 CSV 导出（UTF-8 BOM、公式注入转义、owner 跨租户/admin 本租户） | 通过 | `tests/production_hardening.rs::billing_csv_export_bom_scope_and_formula_escaping`、`apps/web/public/admin.html` 导出按钮 |
| 18 | 租户令牌桶限流（429 + `Retry-After`，`--rate-limit-per-min` 可调、按租户隔离）与运行态诊断 `/api/admin/health`、`/healthz` `schema_version` | 通过 | `tests/production_hardening.rs::tenant_rate_limit_and_admin_health_diagnostics` |

运维提示：`--rate-limit-per-min 0` 可关闭限流；管理后台 `/admin` 概览页展示 `schema_version`、限流与 429 计数、已结算订阅数，订阅页提供「立即结算到期」，账单页提供「导出 CSV」。

## M4 安全与可运维性（v0.5.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 19 | Schema v6：`api_tokens.expires_ms` 与 `admin_audit` 表，旧库平滑升级 | 通过 | `migrate.rs`、`tests/store.rs`（SCHEMA_VERSION=6） |
| 20 | 令牌 TTL 签发、过期 401、`--token-ttl-days`、原子轮换（旧令牌即刻失效/继承剩余有效期） | 通过 | `tenant_repo.rs::token_ttl_expiry_and_atomic_rotation`、`tests/m4_security.rs::token_ttl_expiry_and_rotation_endpoints` |
| 21 | 管理面写操作全量审计，按角色/租户/动作/游标查询，审计不泄露明文令牌 | 通过 | `admin_audit_repo.rs::admin_audit_scope_action_and_cursor`、`tests/m4_security.rs::admin_audit_trail_scope_action_and_cursor` |
| 22 | SQLite 在线备份/恢复（WAL 安全、完整性校验、CLI JSON 报告） | 通过 | `backup_repo.rs::online_backup_and_restore_roundtrip`、`tests/m4_security.rs::online_backup_and_restore_cli_while_server_running` |

运维提示：`--token-ttl-days 0` 关闭令牌自动过期；`nexus-server backup --out snapshot.db` 可在服务运行中生成一致性单文件快照，`restore --from snapshot.db` 可在线恢复。管理后台 `/admin` 新增「操作审计」页与令牌「轮换」按钮。

## M5 可观测性与数据保留（v0.6.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 23 | `GET /metrics` Prometheus 文本端点（owner/admin、不限流、含进程/请求/限流/订阅/用量/schema 指标）与 `X-Request-Id` 请求追踪（含恶意头净化、审计详情关联） | 通过 | `serve.rs::metrics_text`、`tests/m5_observability.rs::metrics_endpoint_auth_and_request_tracing` |
| 24 | 最近请求环形缓冲（容量 500）与 `GET /api/admin/requests`（按角色/租户/状态码查询，429 限流诊断，不受限流影响） | 通过 | `serve.rs::admin_requests`、`tests/m5_observability.rs::recent_requests_scope_status_filter_and_rate_limit_diagnostics` |
| 25 | `Store::gc_expired` 与 `nexus-server gc`：dry-run、默认仅运行态数据、审计/计费显式 opt-in、租户与待决审批永不删除 | 通过 | `gc_repo.rs::gc_respects_dry_run_and_opt_in_tables`、`tests/m5_observability.rs::gc_cli_dry_run_and_opt_in_tables` |

运维提示：`GET /metrics` 可直接接入 Prometheus 抓取；`/api/admin/requests` 与操作审计通过 `X-Request-Id` 关联定位限流与鉴权问题。定期执行 `nexus-server gc --older-than-days 30 --dry-run` 评估回收量，确认后再执行实际清理；合规/财务账本需显式带 `--include-audit` / `--include-billing`。管理后台 `/admin` 新增「请求诊断」页与 Prometheus 指标拉取按钮。

## M6 告警与运维部署（v0.7.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 26 | Schema v7：`alert_rules` / `alert_events` 迁移幂等、默认规则播种、CRUD、冷却去重与审计持久化 | 通过 | `migrate.rs`、`alert_repo.rs::alert_rules_crud_cooldown_and_events` |
| 27 | owner 独占告警管理 API、输入校验、指标采样与 Webhook mock 投递、测试端点与限流豁免 | 通过 | `serve.rs::admin_alert_*`、`tests/m6_alerts.rs::alert_rules_owner_rbac_validation_metrics_and_audit`、`alert_evaluation_cooldown_and_webhook_delivery` |
| 28 | `/metrics` 与 `/api/admin/health` 告警指标、`nexus-server doctor` 只读巡检 JSON 与 `0/1/2` 退出码、`deploy/` 部署样例 | 通过 | `tests/m6_alerts.rs::doctor_cli_json_report_and_exit_codes`、`deploy/README.md` |

运维提示：`--alert-webhook http://127.0.0.1:9000/nexus-alert` 或管理后台「告警中心」按规则设置 Webhook（仅无凭据 `http://`）；`nexus-server doctor --db Data\nexus.db --json` 可接入 cron / systemd / Docker HEALTHCHECK；`deploy/` 提供容器、systemd 与 Windows 维护任务样例。

## M7 告警可靠投递与合规导出（v0.8.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 29 | Schema v8：`alert_silences` / `alert_deliveries` 迁移幂等、静默窗口 CRUD、规则专属优先于全平台、失败投递队列幂等与指数退避 | 通过 | `migrate.rs`、`alert_ops_repo.rs::alert_silences_and_delivery_retry_queue` |
| 30 | owner 独占静默/投递运维 API、失败 Webhook 入队与启动/显式补投、事件状态回填、`/metrics` 与 `/api/admin/health` 队列指标 | 通过 | `serve.rs::admin_alert_*`、`tests/m7_reliability.rs::m7_silence_windows_owner_rbac_metrics_and_audit`、`m7_failed_webhook_retry_queue_explicit_and_startup_recovery` |
| 31 | 合规 CSV 导出（`audit/export` 与 `alerts/events/export`，UTF-8 BOM、公式注入转义、角色范围隔离）与 `doctor` 静默/队列巡检、管理后台「静默与投递」页 | 通过 | `tests/m7_reliability.rs::m7_compliance_csv_export_bom_scope_and_formula_escaping`、`m7_doctor_silences_and_delivery_queue_checks`、`apps/web/public/admin.html` |

运维提示：通过 `POST /api/admin/alerts/silences` 设置维护窗口（规则专属优先），`GET /api/admin/alerts/deliveries` 查看待重试/已耗尽队列，必要时 `POST /api/admin/alerts/retry`（可选 `{"seq": N}`）重置退避并立即补投；合规导出使用 `GET /api/admin/audit/export` 与 `GET /api/admin/alerts/events/export`（UTF-8 BOM CSV，单次上限 50_000 条）。`doctor` 新增 `alert_silences` 与 `alert_deliveries` 检查，存在已耗尽投递时返回 warn。


## M8 自适应智能层（v0.9.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 32 | Schema v9：`agent_memories` / `agent_experiences` / `agent_skills` / `agent_replans` 迁移幂等、CRUD、中文 2-gram 与标签打分检索、租户隔离、技能默认待审批 | 通过 | `migrate.rs`、`agent_memory_repo.rs::memory_crud_search_and_hits`、`chinese_bigram_search_and_experience`、`skills_require_approval_and_replans_persist` |
| 33 | 动态规划与自修复：模型生成 DAG + 离线启发式兜底、失败诊断重规划、评审不通过返工、记忆注入、工具自纠错、自一致性投票、待审批技能沉淀 | 通过 | `planner.rs`、`runtime.rs::run_adaptive`、`executor.rs`、`router.rs::chat_consistent`、`crates/nexus-runtime/tests/m8_adaptive.rs`（6 项） |
| 34 | CLI/MCP/HTTP 三接口面、doctor 智能层检查、schema v9 回归与全量测试/clippy | 通过 | `cli.rs`、`mcp.rs`、`serve.rs`、`doctor.rs`、`tests/m8_http.rs`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` |

运维提示：`nexus-server adaptive --goal "..."` 可直接从自然语言执行；沉淀技能默认待审批，`nexus-server skills` 查看、`nexus-server skill enable <NAME>` 或 `POST /api/skills/enable` 显式启用。多租户模式下记忆写入与自适应执行强制租户作用域，`doctor` 对待审批技能返回 warn。

## M9 认知闭环与管理后台智能层（v0.10.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 35 | Schema v10：`agent_reflections` / `agent_plan_templates` 迁移幂等、反思 append-only、计划模板默认 `enabled=0` 须审批启用、租户作用域隔离 | 通过 | `migrate.rs`、`agent_cognition_repo.rs::reflections_and_templates_require_approval_and_tenant_scope` |
| 36 | 每轮结构化自我反思并注入下一轮修复；已审批计划模板复用（协议校验回退、命中/成功计数）；权限位与审批门禁不变 | 通过 | `planner.rs::write_reflection`、`distill_plan_template`、`template_dag`、`runtime.rs::run_adaptive`、`crates/nexus-runtime/tests/m9_cognition.rs`（4 项） |
| 37 | CLI/MCP/HTTP 三接口面、管理后台「智能层」页、`doctor` 认知检查、schema v10 回归与全量测试/clippy | 通过 | `cli.rs`、`mcp.rs`、`serve.rs`、`doctor.rs`、`apps/web/public/admin.html`、`tests/m8_http.rs::m9_http_reflections_templates_and_rbac`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` |

运维提示：`nexus-server reflections [CODE]` 查看每轮结论/质量/教训，`nexus-server templates` 列出候选计划模板，`nexus-server template enable <ID>` 或 `POST /api/templates/enable` 显式审批（member 403）。模板复用不绕过计划审批与工具门禁；`/admin` 新增「智能层」页统一呈现记忆、技能审批、模板审批、反思与重规划账本。

## M10 经验加权与工具参数预判（v0.11.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 38 | Schema v11：`agent_feedback` 迁移幂等与租户隔离、`agent_skills`/`agent_plan_templates` 追加 `score`、成功提权/失败降权与上下界钳位、权重参与检索排序 | 通过 | `migrate.rs`、`agent_feedback_repo.rs::feedback_adjusts_scores_and_clamps`、`crates/nexus-runtime/tests/m10_self_tuning.rs::m10_feedback_is_tenant_scoped` |
| 39 | 工具参数预判（JSON Schema + 路径/URL 语义）在审批与 ToolHost 前拦截无效调用并写 `tool.preflight` / `tool.self_correct`；经验反馈按成败升降权重；连续两轮反思停滞早停 | 通过 | `preflight.rs`、`executor.rs::dispatch_tool`、`planner.rs::apply_round_feedback`、`runtime.rs::run_adaptive`、`crates/nexus-runtime/tests/m10_self_tuning.rs`（4 项） |
| 40 | CLI/MCP/HTTP 三接口面、管理后台权重与反馈展示、`doctor` 反馈检查、schema v11 回归与全量测试/clippy | 通过 | `cli.rs`、`mcp.rs`、`serve.rs`、`doctor.rs`、`apps/web/public/admin.html`、`tests/m8_http.rs::m10_http_feedback_ledger_tenant_isolation`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` |

运维提示：`nexus-server feedback [--type T] [--target ID]` 或 `GET /api/feedback` 查看权重调整轨迹；`tool.preflight` 审计用于定位被预判拦截的模型调用，权限位与审批门禁不受影响。

## M11 案例推理与主动澄清（v0.12.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 41 | Schema v12：`agent_cases` 迁移幂等、按租户/结果过滤、相似度与权重排序、命中统计与 `case` 反馈权重调整 | 通过 | `migrate.rs`、`agent_case_repo.rs::cases_match_by_similarity_and_tenant_scope`、`agent_feedback_repo.rs` |
| 42 | 模糊目标澄清与显式假设注入 `adaptive.clarify`/`adaptive.plan`/模型上下文；成功/失败轨迹沉淀案例并按相似度复用，反馈升降权；租户隔离 | 通过 | `clarify.rs`、`planner.rs::distill_agent_case`、`runtime.rs::run_adaptive`、`crates/nexus-runtime/tests/m11_case_clarify.rs`（3 项） |
| 43 | CLI/MCP/HTTP 三接口面、管理后台案例表、`doctor` 案例检查、schema v12 回归与全量测试/clippy | 通过 | `cli.rs`、`mcp.rs`、`serve.rs`、`doctor.rs`、`apps/web/public/admin.html`、`tests/m8_http.rs::m11_http_case_ledger_tenant_isolation`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` |

运维提示：`nexus-server cases [--outcome S]` 或 `GET /api/cases` 查看案例账本（澄清问题、显式假设、DAG 模式与失败教训）；`adaptive.clarify` 审计记录模糊目标的追问与默认假设，评审时可按假设核对交付。

## M12 Coding Agent 闭环与多候选计划博弈（v0.13.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 44 | Schema v13：`agent_plan_candidates` 迁移幂等、候选批量落账、按任务/租户查询、最佳候选排序与租户隔离 | 通过 | `migrate.rs`、`agent_candidate_repo.rs::candidates_roundtrip_and_tenant_isolation`、`crates/nexus-store/tests/store.rs` |
| 45 | 研发类目标选择五阶段闭环（`requirements/design/implement/verify/review`）；多策略候选按目标性质、案例结构与模板权重打分择优并落 `adaptive.plan_select`/`adaptive.coding_loop`；未决证据触发有界 `adaptive.critique` 修复 | 通过 | `coding.rs`、`critique.rs`、`planner.rs::select_plan`、`runtime.rs::run_adaptive`、`crates/nexus-runtime/tests/m12_coding_tournament.rs`（4 项） |
| 46 | CLI/MCP/HTTP 三接口面、管理后台候选计划表、`doctor` 候选检查、schema v13 回归与全量测试/clippy | 通过 | `cli.rs`、`mcp.rs`、`serve.rs`、`doctor.rs`、`apps/web/public/admin.html`、`tests/m8_http.rs::m12_http_candidate_ledger_tenant_isolation`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` |

运维提示：`nexus-server candidates [--code TASK]` 或 `GET /api/candidates` 查看每轮多策略候选 DAG、评分与选择理由；`adaptive.critique` 审计记录未决证据与自批评诊断。注：本节的五阶段闭环与 `adaptive.coding_loop` 审计在 M14 重构中被编码智能体迭代循环取代（见文末 M14 章节），候选择优与 `adaptive.plan_select` 保留。

## M14 去 DAG 重构：编码智能体迭代循环（v0.15.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 50 | 编码类目标经 `run_adaptive` 分流进入 `CodingAgentLoop` 目标驱动迭代循环（感知→决策→多文件编辑/受控命令执行→构建测试验证→自修→证据复核），不入库任务卡、不落 `adaptive.plan_select`，写 `adaptive.agent_loop` 审计（轮次、状态、变更文件、验证证据） | 通过 | `agent_loop.rs`、`runtime.rs::run_agent_loop`、`crates/nexus-runtime/tests/m12_coding_tournament.rs` |
| 51 | 循环语义：模型故障记为循环内失败轮继续迭代并以 `Failed` 收口；验证证据以退出码定通过基准（首条定基准、后续须全部为零）；仅在「验证命令已执行且未通过」或评审拒绝时阻塞交付，未执行验证时以评审结论为准 | 通过 | `agent_loop.rs::VerificationEvidence::record`、`crates/nexus-runtime/tests/m10_self_tuning.rs`、`crates/nexus-runtime/tests/m12_coding_tournament.rs` |
| 52 | 感知层注入：项目规则（`.nexus/rules.md`、`AGENTS.md`）、RepoMap 代码库摘要、记忆/经验、变更影响与定向验证计划、编码目标验证要求均注入循环提示词 | 通过 | `agent_loop.rs::load_project_rules`、`build_messages`、`runtime.rs` LoopContext 构建 |
| 53 | 能力面对齐：CLI `adaptive` 新增 `--coding-loop/--no-coding-loop`、`--repo-context/--no-repo-context`；MCP `adaptive_run` 与 HTTP `POST /api/adaptive` 同步透传 `coding_loop`/`repo_context`（默认开启）；工具描述更新为编码智能体表述；旧 DAG 入口（`run --card`、MCP `task_run`）标注为兼容别名 | 通过 | `cli.rs::cmd_adaptive`、`mcp.rs::tool_adaptive_run`、`serve.rs::api_adaptive_run`、`planner.rs::parse_bool_flag` |
| 54 | 非编码目标维持动态规划 + DAG 调度路径不变；安全底座（角色权限位、审批门禁、隐私链、路径沙箱、租户隔离、审计与用量账本）全量保留；版本升至 0.15.0，全量回归与 clippy 通过 | 通过 | `runtime.rs::run_adaptive`、`crates/nexus-server/tests/m8_http.rs`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` |

运维提示：编码类目标直接 `nexus-server adaptive --goal "..."` 即可进入迭代循环；项目规则放在工作区 `.nexus/rules.md` 或 `AGENTS.md`，编码循环自动读取注入；`--no-coding-loop` 可强制退回 DAG 规划路径，`--no-repo-context` 关闭 RepoMap 注入。

## M13 代码库索引、变更影响分析与增量验证计划（v0.14.0）

| # | 验收项 | 结论 | 证据 |
|---|---|---|---|
| 47 | Schema v14：`agent_repo_files` 与 `agent_change_sets` 迁移幂等、批量 upsert、按任务/租户查询与租户隔离 | 通过 | `migrate.rs`、`repo_context_repo.rs::repo_files_and_change_sets_roundtrip_and_tenant_isolation`、`crates/nexus-store/tests/store.rs` |
| 48 | 本地只读 RepoMap 索引 Rust/TS/JS/Python 符号与导入并跳过构建目录；按反向依赖图计算两跳影响面与定向验证命令；`adaptive.repo_map`/`adaptive.coding_context` 审计、变更集 `planned`→`completed` 与上下文注入 | 通过 | `codemap.rs`、`impact.rs`、`planner.rs`、`runtime.rs::run_adaptive`、`crates/nexus-runtime/tests/m13_repo_context.rs`（3 项） |
| 49 | CLI/MCP/HTTP 三接口面、管理后台 RepoMap/变更集两表、`doctor` 新检查、schema v14 回归与全量测试/clippy | 通过 | `cli.rs`、`mcp.rs`、`serve.rs`、`doctor.rs`、`apps/web/public/admin.html`、`tests/cli_e2e.rs`、`tests/mcp_tools.rs`、`tests/m8_http.rs::m13_http_repo_map_and_changes_tenant_isolation`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` |

运维提示：`nexus-server codemap [--workspace DIR]` 或 `GET /api/repo-map` 查看本地文件索引，`nexus-server changes [--code TASK]` 或 `GET /api/changes` 查看影响面与定向验证建议；`adaptive.coding_context` 审计记录每轮改动、影响文件、验证命令与传播理由。索引与建议全程只读，实际文件写入与命令执行仍须经角色权限位与审批门禁。
