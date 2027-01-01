#!/usr/bin/env python3
"""为指定版本在 GitHub / Gitee / CNB 创建 tag、Release 并上传发行资产。

与 scripts/push_all.py 配套：push_all.py 同步代码，release_all.py 完成发布。
GitHub 走 REST API（含 Git Data API 建 tag，规避本机 git-over-HTTPS reset）；
Gitee 走 API v5；CNB 走 api.cnb.cool 三步附件上传（取 URL → PUT → 确认）。

凭据来自环境变量 GH_TOKEN（缺省取 `gh auth token`）、GITEE_TOKEN、CNB_TOKEN，
绝不写入仓库或 .git/config。重复执行时按 tag 复用已有 Release 并跳过同名同大小资产。
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
GH_API = "https://api.github.com/repos/AKAAKUNLEE/nexus-agent"
GITEE_API = "https://gitee.com/api/v5/repos/AKAAKUNLEE/nexus-agent"
CNB_API = "https://api.cnb.cool/MOYC-EC/nexus-agent"
GITEE_PUSH = "https://gitee.com/AKAAKUNLEE/nexus-agent.git"
CNB_PUSH = "https://cnb.cool/MOYC-EC/nexus-agent.git"
GENERIC_HEADERS = {"Accept": "application/json", "User-Agent": "nexus-agent-release"}


def call(
    url: str,
    method: str = "GET",
    data: bytes | None = None,
    headers: dict | None = None,
    timeout: int = 180,
) -> tuple[int, str]:
    req = urllib.request.Request(url, data=data, method=method, headers=headers or GENERIC_HEADERS)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", "replace")


def gh_token() -> str:
    token = os.environ.get("GH_TOKEN", "").strip()
    if not token:
        token = subprocess.check_output(["gh", "auth", "token"], text=True).strip()
    if not token:
        raise RuntimeError("GH_TOKEN / gh auth token unavailable")
    return token


def gh_headers(token: str, content_type: str = "application/json") -> dict:
    return {
        "Accept": "application/vnd.github+json",
        "Authorization": f"Bearer {token}",
        "User-Agent": "nexus-agent-release",
        "Content-Type": content_type,
    }


def assets_for(version: str, stage: Path) -> list[Path]:
    ver = version.lstrip("v")
    names = [
        f"NexusAgent-{ver}-Portable.zip",
        f"NexusAgent-{ver}-x64-setup.exe",
        f"nexus-server-{ver}-x86_64-pc-windows-msvc.exe",
        "SHA256SUMS.txt",
    ]
    missing = [name for name in names if not (stage / name).is_file()]
    if missing:
        raise FileNotFoundError(f"missing release assets in {stage}: {missing}")
    return [stage / name for name in names]


def default_body(tag: str, assets: list[Path]) -> str:
    ver = tag.lstrip("v")
    tags = subprocess.check_output(["git", "tag", "--sort=-v:refname"], cwd=REPO, text=True).splitlines()
    previous = next((t for t in tags if t != tag), None)
    rev = f"{previous}..HEAD" if previous else "HEAD"
    commits = subprocess.check_output(
        ["git", "log", "--oneline", "--no-decorate", rev], cwd=REPO, text=True
    ).strip()
    lines = [
        f"NexusAgent {tag} — Claude Code 式终端自主循环内核 + 多形态工作台 + TRAE IDE 原生桥与企业级治理（三阶段重建·阶段三）。",
        "",
        "## 本版本变更",
        commits or "（无提交记录）",
        "",
        "## 发行资产",
    ]
    lines += [f"- `{p.name}`" for p in assets]
    lines += [
        "",
        "## 安装与校验",
        "便携版解压即用（NexusAgent.cmd）；安装版双击运行，默认安装到 %LOCALAPPDATA%\\NexusAgent；"
        "独立内核提供交互式终端、单次自主循环（run --goal ...）、stdio MCP Server（mcp）、"
        "TRAE/VS Code 原生桥（ide）、本地/云端 Web 工作台（serve --multi-tenant）与桌面壳（desktop），"
        "全部形态共用同一终端循环内核；附带企业租户/令牌/配额/在线备份与合规审计能力。",
        "下载后请用 `SHA256SUMS.txt` 校验文件完整性。",
        "",
        "阶段交付范围、验收标准与依赖关系见 [README.md](README.md)。",
    ]
    return "\n".join(lines) + "\n"


def push_tags(tag: str, gitee: str, cnb: str) -> None:
    for label, url, token, user in [
        ("gitee", GITEE_PUSH, gitee, "AKAAKUNLEE"),
        ("cnb", CNB_PUSH, cnb, "cnb"),
    ]:
        if not token:
            print(f"[{label}] token missing; tag push skipped", flush=True)
            continue
        auth_url = url.replace("https://", f"https://{user}:{token}@", 1)
        proc = subprocess.run(
            ["git", "push", auth_url, f"refs/tags/{tag}", "--quiet"],
            cwd=REPO,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"[{label}] tag push failed: {proc.stderr.strip()}")
        print(f"[{label}] tag {tag} pushed", flush=True)


def ensure_github_tag(tag: str, gh: str) -> None:
    s, b = call(f"{GH_API}/git/ref/tags/{tag}", headers=gh_headers(gh))
    if s == 200:
        return
    s, b = call(f"{GH_API}/git/ref/heads/main", headers=gh_headers(gh))
    if s != 200:
        raise RuntimeError(f"[github] cannot resolve main: {s} {b[:200]}")
    sha = json.loads(b)["object"]["sha"]
    s, b = call(
        f"{GH_API}/git/refs",
        "POST",
        json.dumps({"ref": f"refs/tags/{tag}", "sha": sha}).encode(),
        gh_headers(gh),
    )
    if s not in (200, 201):
        raise RuntimeError(f"[github] tag create failed: {s} {b[:200]}")
    print(f"[github] tag {tag} -> {sha[:12]}", flush=True)


def ensure_github_release(tag: str, name: str, body: str, gh: str) -> int:
    s, b = call(f"{GH_API}/releases/tags/{tag}", headers=gh_headers(gh))
    if s == 200:
        return json.loads(b)["id"]
    s, b = call(
        f"{GH_API}/releases",
        "POST",
        json.dumps(
            {"tag_name": tag, "name": name, "body": body, "draft": False, "prerelease": False}
        ).encode(),
        gh_headers(gh),
    )
    if s not in (200, 201):
        raise RuntimeError(f"[github] release create failed: {s} {b[:300]}")
    return json.loads(b)["id"]


def ensure_gitee_release(tag: str, name: str, body: str, gitee: str) -> int:
    s, b = call(f"{GITEE_API}/releases/tags/{tag}")
    if s == 200 and b.strip() not in ("", "null"):
        data = json.loads(b)
        if isinstance(data, dict) and data.get("id"):
            return data["id"]
    form = urllib.parse.urlencode(
        {
            "access_token": gitee,
            "tag_name": tag,
            "name": name,
            "body": body,
            "target_commitish": "main",
            "prerelease": "false",
        }
    ).encode()
    s, b = call(
        f"{GITEE_API}/releases",
        "POST",
        form,
        {"Content-Type": "application/x-www-form-urlencoded"},
    )
    if s not in (200, 201):
        raise RuntimeError(f"[gitee] release create failed: {s} {b[:300]}")
    return json.loads(b)["id"]


def ensure_cnb_release(tag: str, name: str, body: str, cnb: str) -> str:
    hdrs = {**GENERIC_HEADERS, "Authorization": f"token {cnb}"}
    s, b = call(f"{CNB_API}/-/releases", headers=hdrs)
    if s == 200:
        for item in json.loads(b):
            if item.get("tag_name") == tag:
                return str(item["id"])
    s, b = call(
        f"{CNB_API}/-/releases",
        "POST",
        json.dumps(
            {
                "tag_name": tag,
                "name": name,
                "body": body,
                "draft": False,
                "prerelease": False,
                "make_latest": "true",
                "target_commitish": "main",
            }
        ).encode(),
        {**hdrs, "Content-Type": "application/json"},
    )
    if s not in (200, 201):
        raise RuntimeError(f"[cnb] release create failed: {s} {b[:300]}")
    return str(json.loads(b)["id"])


def upload_github(release_id: int, file: Path, gh: str) -> None:
    s, b = call(f"{GH_API}/releases/{release_id}/assets", headers=gh_headers(gh))
    if s == 200:
        for asset in json.loads(b):
            if asset.get("name") == file.name and asset.get("size") == file.stat().st_size:
                print(f"[github] {file.name} already present", flush=True)
                return
    url = f"https://uploads.github.com/repos/AKAAKUNLEE/nexus-agent/releases/{release_id}/assets?name={urllib.parse.quote(file.name)}"
    s, b = call(url, "POST", file.read_bytes(), gh_headers(gh, "application/octet-stream"))
    if s not in (200, 201):
        raise RuntimeError(f"[github] upload {file.name} failed: {s} {b[:200]}")
    print(f"[github] {file.name} -> {json.loads(b).get('state')}", flush=True)


def upload_gitee(release_id: int, file: Path, gitee: str) -> None:
    boundary = "----NexusUploadBoundary"
    raw = file.read_bytes()
    body = (
        f'--{boundary}\r\nContent-Disposition: form-data; name="access_token"\r\n\r\n{gitee}\r\n'
        f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="{file.name}"\r\n'
        f"Content-Type: application/octet-stream\r\n\r\n"
    ).encode() + raw + f"\r\n--{boundary}--\r\n".encode()
    url = f"{GITEE_API}/releases/{release_id}/attach_files"
    s, b = call(url, "POST", body, {"Content-Type": f"multipart/form-data; boundary={boundary}"})
    if s not in (200, 201):
        raise RuntimeError(f"[gitee] upload {file.name} failed: {s} {b[:200]}")
    print(f"[gitee] {file.name} -> ok", flush=True)


def upload_cnb(release_id: str, file: Path, cnb: str) -> None:
    hdrs = {**GENERIC_HEADERS, "Authorization": f"token {cnb}", "Content-Type": "application/json"}
    s, b = call(
        f"{CNB_API}/-/releases/{release_id}/asset-upload-url",
        "POST",
        json.dumps({"asset_name": file.name, "size": file.stat().st_size, "ttl": 0, "overwrite": True}).encode(),
        hdrs,
    )
    if s not in (200, 201):
        raise RuntimeError(f"[cnb] upload url {file.name} failed: {s} {b[:200]}")
    info = json.loads(b)
    raw = file.read_bytes()
    s2, b2 = call(info["upload_url"], "PUT", raw, {"Content-Type": "application/octet-stream"})
    if s2 not in (200, 201):
        raise RuntimeError(f"[cnb] PUT {file.name} failed: {s2} {b2[:200]}")
    s3, b3 = call(info["verify_url"], "POST", b"", hdrs)
    if s3 not in (200, 201):
        raise RuntimeError(f"[cnb] verify {file.name} failed: {s3} {b3[:200]}")
    print(f"[cnb] {file.name} -> ok", flush=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="Publish NexusAgent release to GitHub / Gitee / CNB")
    parser.add_argument("tag", help="release tag, e.g. v0.2.0")
    parser.add_argument("--stage", type=Path, default=None, help="asset staging directory")
    parser.add_argument("--body-file", type=Path, default=None, help="release notes markdown file")
    parser.add_argument("--skip-tag-push", action="store_true", help="do not push git tag to Gitee/CNB")
    args = parser.parse_args()

    tag = args.tag
    name = f"NexusAgent {tag}"
    stage = args.stage or Path(os.environ.get("TEMP", "/tmp")) / f"nexus-agent-release-{tag}"
    files = assets_for(tag, stage)
    body = args.body_file.read_text(encoding="utf-8") if args.body_file else default_body(tag, files)

    gh = gh_token()
    gitee = os.environ.get("GITEE_TOKEN", "").strip()
    cnb = os.environ.get("CNB_TOKEN", "").strip()

    if not args.skip_tag_push:
        push_tags(tag, gitee, cnb)
    ensure_github_tag(tag, gh)

    gh_id = ensure_github_release(tag, name, body, gh)
    print(f"[github] release {tag} id={gh_id}", flush=True)
    if gitee:
        gt_id = ensure_gitee_release(tag, name, body, gitee)
        print(f"[gitee] release {tag} id={gt_id}", flush=True)
    else:
        gt_id = None
    if cnb:
        cnb_id = ensure_cnb_release(tag, name, body, cnb)
        print(f"[cnb] release {tag} id={cnb_id}", flush=True)
    else:
        cnb_id = None

    for file in files:
        upload_github(gh_id, file, gh)
        if gitee and gt_id is not None:
            upload_gitee(gt_id, file, gitee)
        if cnb and cnb_id is not None:
            upload_cnb(cnb_id, file, cnb)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
