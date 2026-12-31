# 部署样例（M6-C / M7-C）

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
