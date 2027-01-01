# 部署样例（M6-C / M7-C / M8-D / M9-C / M10-C / M11-C）

`deploy/` 提供三种常见部署形态，均围绕同一个 `nexus-server` 内核展开：

| 文件 | 用途 |
|---|---|
| `Dockerfile` | 多阶段构建内核，运行 `cloud` 模式，并内置 `doctor` HEALTHCHECK |
| `docker-compose.yml` | 一键起容器与持久化卷；需提供 `NEXUS_TOKEN` |
| `nexus-agent.service` | Linux systemd 单元样例，含隔离与只读系统目录 |
| `nexus-agent-maintenance.cmd` | Windows 计划任务样例：每日 doctor + 在线备份 + gc dry-run |

## 快速开始

```bash
# Docker Compose
echo "NEXUS_TOKEN=your-bootstrap-token" > .env
docker compose -f deploy/docker-compose.yml up -d --build
docker compose -f deploy/docker-compose.yml ps
```

```bash
# systemd
cp nexus-server /usr/local/bin/
cp Config/model.toml /etc/nexus-agent/model.toml
cp deploy/nexus-agent.service /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now nexus-agent
```

```cmd
:: Windows 每日 03:00 维护任务
schtasks /Create /TN "NexusAgent Daily Maintenance" /TR "\"C:\Program Files\NexusAgent\deploy\nexus-agent-maintenance.cmd\"" /SC DAILY /ST 03:00 /RU SYSTEM
```

## 运维命令

```bash
nexus-server doctor --db /var/lib/nexus-agent/nexus.db --json   # 0=ok 1=warn 2=error
nexus-server backup --out backup.db --db /var/lib/nexus-agent/nexus.db
nexus-server gc --older-than-days 90 --dry-run --db /var/lib/nexus-agent/nexus.db
```

告警 Webhook 仅允许无凭据 `http://` 地址；推荐通过 owner 管理面
`POST /api/admin/alerts/rules` 的 `webhook_url` 字段配置，或在启动参数中传
`--alert-webhook http://127.0.0.1:9000/nexus-alert`。

M7 起 `doctor` 额外检查 `alert_silences`（配置/当前生效窗口数）与
`alert_deliveries`（pending/exhausted 失败投递队列；存在 exhausted 时返回 warn）。
失败 Webhook 最多自动重试 5 次；在维护窗口可通过
`POST /api/admin/alerts/silences` 静默告警，通过 `POST /api/admin/alerts/retry`
立即补投，合规导出使用 `GET /api/admin/audit/export` 与
`GET /api/admin/alerts/events/export`（UTF-8 BOM CSV）。

M8 起 `doctor` 额外检查 `agent_memory`（记忆/经验/重规划账本规模）与
`agent_skills`（沉淀技能及待审批数；存在待审批技能时返回 warn）。
自适应执行经 `POST /api/adaptive` 受理（异步 202，返回基础任务码），
记忆/技能经 `/api/memories`、`/api/skills`、`/api/skills/enable` 管理；
多租户模式下记忆强制租户作用域，技能启用要求 owner/admin 权限。

M9 起 `doctor` 额外检查 `agent_cognition`（反思数与计划模板数/待审批数）。
`/api/reflections`、`/api/templates`、`/api/templates/enable` 管理反思与计划模板审批；
管理后台 `/admin` 的「智能层」页汇总展示记忆、技能审批、模板审批、反思与重规划账本。
计划模板默认 `enabled=false`，须经 owner/admin 显式审批后才可被规划器复用。

M10 起 `doctor` 额外检查 `agent_feedback`（反馈账本条数与降权次数），期望 schema v11。
`GET /api/feedback` 与 `nexus-server feedback` 查询按成败调整记忆/技能/模板权重的轨迹；
工具参数预判写 `tool.preflight` 审计，停滞早停写 `adaptive.exhausted`（`reason="stall"`）。

M11 起 `doctor` 额外检查 `agent_cases`（案例总数与失败教训数），期望 schema v12。
`GET /api/cases` 与 `nexus-server cases` 查询目标级案例（澄清问题、显式假设、DAG 模式与教训）；
模糊目标生成 `adaptive.clarify` 审计并注入显式假设，案例权重调整同样记录在 `agent_feedback`（`target_type="case"`）。

M12 起 `doctor` 额外检查 `agent_plan_candidates`（候选总数与选中 coding 闭环数），期望 schema v13。
`GET /api/candidates` 与 `nexus-server candidates` 查询多策略候选 DAG、评分与选择理由；
研发类目标在 M14 重构后走编码智能体迭代循环并写 `adaptive.agent_loop`（多文件编辑、构建测试验证、自修、证据复核），未决证据写 `adaptive.critique` 并触发有界复核返工；候选 DAG 评分与选择理由仍落 `agent_plan_candidates` 与 `adaptive.plan_select`。

M13 起 `doctor` 额外检查 `agent_repo_files` 与 `agent_change_sets`，期望 schema v14。
`GET /api/repo-map` 与 `nexus-server codemap [--workspace DIR]` 查询本地只读 RepoMap 索引；
`GET /api/changes` 与 `nexus-server changes` 查询变更影响面与定向验证命令建议，索引与建议均不自动执行写文件或命令。

