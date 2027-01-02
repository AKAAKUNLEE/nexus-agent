# NexusAgent IDE 原生扩展（TRAE / VS Code）

以 `nexus-server ide` 启动 `nexus-ide/1` stdio JSON-RPC 桥，与 CLI / MCP / Web / 桌面壳共用同一个终端自主循环内核。

## 安装

1. 将本目录复制到 TRAE / VS Code 扩展目录（或 `code --install-extension nexus-agent-ide-1.2.3.vsix` 打包后安装）。
2. 设置 `nexusAgent.executablePath` 指向 `nexus-server.exe`（便携包内即 `NexusAgent-Portable\nexus-server.exe`）。
3. 可选设置 `nexusAgent.verifyCommand`（如 `python -B -m unittest -q`，仅普通模式生效）、`nexusAgent.mode`（`normal` / `plan` / `ask` 默认模式）与 `nexusAgent.extraArgs`（如 `--config`、`--db`）。

## 命令

- `NexusAgent: 启动自主循环`：附带当前文件/选区/诊断上下文启动一次终端循环，并在启动时选择普通模式 / 计划模式 / 问答模式；事件流输出到 `NexusAgent` 通道。
- `NexusAgent: 取消当前会话`：请求取消运行中的会话。
- `NexusAgent: 查看事件流`：打开输出通道。

`nexus-ide/1` 桥同时提供 `editor/list`、`editor/content`、`editor/save`、`editor/create`，与 Web/桌面工作台内置代码编辑器共用同一路径沙箱与只追加写审计；单文件上限 2 MiB，越界路径、符号链接逃逸与数据库文件均被拒绝。另提供 `terminal/list|open|exec|close`，与工作台内嵌多终端共用命令白名单、路径沙箱与 `terminal_exec` 审计。

桌面应用 `NexusAgent.exe` 为无控制台 GUI 入口，双击直接打开工作台（默认 `--compact` 低内存模式）；如需 IDE/MCP 桥接请继续将 `nexusAgent.executablePath` 指向 `nexus-server.exe`。

高风险工具审批由扩展弹窗答复，经 `approvals/respond` 回传桥并落只追加审计；超时或掉线一律 fail-safe 拒绝。
