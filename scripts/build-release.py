#!/usr/bin/env python3
"""阶段三发行资产构建：终端内核 + 便携 zip + 自解压安装器 + SHA256SUMS。

产物落在 `dist/v<version>/`，与 scripts/release_all.py::assets_for 的 4 资产口径一致：
  NexusAgent-<ver>-Portable.zip
  NexusAgent-<ver>-x64-setup.exe
  nexus-server-<ver>-x86_64-pc-windows-msvc.exe
  SHA256SUMS.txt
"""

from __future__ import annotations

import hashlib
import os
import re
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
DEFAULT_MODEL_TOML = """\
# NexusAgent 阶段三默认模型配置（本地 OpenAI 兼容端点，如 Ollama）
[local]
enabled = true
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder:7b"
"""
LAUNCHER_CMD = """\
@echo off
setlocal
set "NEXUS_HOME=%~dp0"
if not exist "%NEXUS_HOME%Config\\model.toml" (
  mkdir "%NEXUS_HOME%Config" >nul 2>&1
)
"%~dp0nexus-server.exe" %*
endlocal
"""
README_TXT = """\
NexusAgent — 无黑窗可执行应用 + 内嵌多终端 + 代码编辑器 + 自主循环内核 + IDE 桥与企业级治理

快速开始：
  双击 NexusAgent.exe              直接打开桌面工作台（无控制台小黑窗，默认低内存紧凑模式）
  双击 NexusAgent-<ver>-x64-setup.exe   安装到 %LOCALAPPDATA%\\NexusAgent 后运行 NexusAgent.exe

命令行入口（需要查看输出或接入 IDE/MCP 时使用）：
  NexusAgent.cmd                       交互式终端（保留控制台）
  nexus-server.exe run --goal "任务"    单次自主循环
  nexus-server.exe serve --port 8765   本地 Web 任务工作台（移动端自适应）
  nexus-server.exe desktop --compact   桌面壳（浏览器 App 模式 + 低内存）
  nexus-server.exe mcp                 stdio MCP Server
  nexus-server.exe ide                 TRAE/VS Code 原生 stdio 桥（nexus-ide/1）
  nexus-server.exe serve --multi-tenant --host 0.0.0.0  云端多租户模式（Bearer 鉴权）
  nexus-server.exe tenant token quota backup restore compliance  企业级治理 CLI
  nexus-server.exe doctor              检查模型配置、多终端与 provider

内嵌终端：工作台内可直接切换 PowerShell / CMD / Bash / Python / Nexus 五种终端；
工作目录钉在工作区内，外部命令受白名单、60s 超时与输出上限约束，执行写只追加审计。
低内存模式：--compact 或 NEXUS_COMPACT=1，限制终端数量、输出缓冲、历史与上下文窗口，
并降低轮询频率；工作台内也可点击「低内存」即时切换。

IDE 插件位于 ide\\trae-extension；将 nexusAgent.executablePath 指向本包 nexus-server.exe。
首次使用请编辑 Config/model.toml 指向你的本地模型（或设置 NEXUS_CONFIG）。
交互门禁对高风险工具默认询问 y/N，非交互 stdin 一律拒绝；
多形态外壳可用 --gate channel 把审批请求投递到 Web/MCP/IDE 工作台。
数据与审计默认落在可执行文件同级 Data/nexus.db（NEXUS_DB 可覆盖）。
"""


def pe_subsystem(path: Path) -> int:
    """读取 PE OptionalHeader Subsystem：2=GUI（无控制台），3=CUI。"""
    data = path.read_bytes()
    if data[:2] != b"MZ":
        raise RuntimeError(f"not a PE executable: {path}")
    pe_off = int.from_bytes(data[0x3C:0x40], "little")
    if data[pe_off:pe_off + 4] != b"PE\0\0":
        raise RuntimeError(f"invalid PE signature: {path}")
    opt_off = pe_off + 24
    magic = int.from_bytes(data[opt_off:opt_off + 2], "little")
    if magic not in (0x10B, 0x20B):
        raise RuntimeError(f"unknown PE magic {magic:#x}: {path}")
    # PE32 与 PE32+ 的 OptionalHeader.Subsystem 均在偏移 68。
    subsystem_off = opt_off + 68
    return int.from_bytes(data[subsystem_off:subsystem_off + 2], "little")


def version() -> str:
    text = (REPO / "crates" / "nexus-server" / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.M)
    if not m:
        raise RuntimeError("cannot read nexus-server version")
    return m.group(1)


def target_dir(name: str) -> str:
    env = os.environ.get("CARGO_TARGET_DIR", "").strip()
    if env:
        return env
    for candidate in ["I:/cargo-target/" + name, "D:/cargo-target/" + name]:
        drive = Path(candidate[:2])
        if drive.exists():
            return candidate
    return str(REPO / "target" / name)


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def cargo(args: list[str], target: str) -> None:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = target
    cmd = ["cargo", *args]
    print("+", " ".join(cmd), f"(CARGO_TARGET_DIR={target})", flush=True)
    subprocess.run(cmd, cwd=REPO, env=env, check=True)


def main() -> int:
    ver = version()
    kernel_target = target_dir("nexus-agent")
    setup_target = target_dir("nexus-setup")
    stage = REPO / "dist" / f"v{ver}"
    portable = stage / "NexusAgent-Portable"
    if stage.exists():
        shutil.rmtree(stage)
    stage.mkdir(parents=True)

    cargo(["build", "--release", "-p", "nexus-server"], kernel_target)
    kernel_exe = Path(kernel_target) / "release" / "nexus-server.exe"
    gui_exe = Path(kernel_target) / "release" / "NexusAgent.exe"
    if not kernel_exe.is_file() or not gui_exe.is_file():
        raise FileNotFoundError(f"nexus-server.exe / NexusAgent.exe missing in {kernel_target}/release")
    if pe_subsystem(gui_exe) != 2:
        raise RuntimeError("NexusAgent.exe is not a GUI subsystem binary (would show a console window)")

    (portable / "Config").mkdir(parents=True)
    shutil.copy2(kernel_exe, portable / "nexus-server.exe")
    shutil.copy2(gui_exe, portable / "NexusAgent.exe")
    (portable / "NexusAgent.cmd").write_text(LAUNCHER_CMD, encoding="utf-8", newline="\r\n")
    (portable / "Config" / "model.toml").write_text(DEFAULT_MODEL_TOML, encoding="utf-8")
    (portable / "README.txt").write_text(README_TXT, encoding="utf-8")
    shutil.copytree(
        REPO / "ide" / "trae-extension",
        portable / "ide" / "trae-extension",
    )

    portable_zip = stage / f"NexusAgent-{ver}-Portable.zip"
    with zipfile.ZipFile(portable_zip, "w", compression=zipfile.ZIP_STORED) as zf:
        for path in sorted(portable.rglob("*")):
            if path.is_file():
                zf.write(path, path.relative_to(stage).as_posix())

    # 注入便携载荷并重编译自解压安装器；载荷不入 git。
    assets_dir = REPO / "crates" / "nexus-setup" / "assets"
    assets_dir.mkdir(parents=True, exist_ok=True)
    (assets_dir / ".gitignore").write_text("payload.zip\n", encoding="utf-8")
    shutil.copy2(portable_zip, assets_dir / "payload.zip")
    cargo(["build", "--release", "--manifest-path", "crates/nexus-setup/Cargo.toml"], setup_target)
    setup_exe = Path(setup_target) / "release" / "nexus-setup.exe"
    if not setup_exe.is_file():
        raise FileNotFoundError(setup_exe)

    shutil.copy2(setup_exe, stage / f"NexusAgent-{ver}-x64-setup.exe")
    shutil.copy2(kernel_exe, stage / f"nexus-server-{ver}-x86_64-pc-windows-msvc.exe")

    sums = stage / "SHA256SUMS.txt"
    lines = [f"{sha256(p)}  {p.name}" for p in sorted(stage.iterdir()) if p.is_file() and p != sums]
    sums.write_text("\n".join(lines) + "\n", encoding="utf-8")

    print("STAGE", stage)
    for p in sorted(stage.iterdir()):
        if p.is_file():
            print(f"  {p.name} ({p.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
