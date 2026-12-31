#!/usr/bin/env python3
"""每轮开发结束后同步当前 HEAD 到 GitHub / Gitee / CNB 的 main 分支。

GitHub 通道在本机 git-over-HTTPS 常被 reset，故走 api.github.com Git Data API
（按 git blob SHA 差量上传，未变文件不重传）；Gitee / CNB 走 git push。
凭据来自环境变量 GH_TOKEN（缺省取 `gh auth token`）、GITEE_TOKEN、CNB_TOKEN，
绝不写入仓库或 .git/config。
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
GH_OWNER = "AKAAKUNLEE"
GH_REPO = "nexus-agent"
GH_API = f"https://api.github.com/repos/{GH_OWNER}/{GH_REPO}"
GITEE_URL = "https://gitee.com/AKAAKUNLEE/nexus-agent.git"
CNB_URL = "https://cnb.cool/MOYC-EC/nexus-agent.git"


def gh_token() -> str:
    token = os.environ.get("GH_TOKEN", "").strip()
    if not token:
        token = subprocess.check_output(["gh", "auth", "token"], text=True).strip()
    if not token:
        raise RuntimeError("GH_TOKEN / gh auth token unavailable")
    return token


def gh_request(method: str, path: str, token: str, body: dict | None = None) -> dict:
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        GH_API + path,
        data=data,
        method=method,
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "User-Agent": "nexus-agent-push-all",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(req, timeout=60) as resp:
        return json.loads(resp.read().decode())


def git_blob_sha(data: bytes) -> str:
    header = f"blob {len(data)}\0".encode()
    return hashlib.sha1(header + data).hexdigest()


def local_files() -> dict[str, tuple[str, str, bytes]]:
    """返回 path -> (mode, blob_sha, bytes)，仅含 git 跟踪文件。"""
    listing = subprocess.check_output(
        ["git", "ls-files", "-s", "-z"], cwd=REPO, text=False
    )
    out: dict[str, tuple[str, str, bytes]] = {}
    for record in listing.split(b"\0"):
        if not record:
            continue
        meta, path_bytes = record.split(b"\t", 1)
        mode, sha, _stage = meta.decode().split()
        path = path_bytes.decode("utf-8")
        data = (REPO / path).read_bytes()
        out[path] = (mode, git_blob_sha(data), data)
    return out


def push_github(token: str, message: str, local: dict[str, tuple[str, str, bytes]]) -> str:
    ref = gh_request("GET", "/git/ref/heads/main", token)
    parent_sha = ref["object"]["sha"]
    tree = gh_request("GET", f"/git/trees/{parent_sha}?recursive=1", token)
    remote = {
        item["path"]: item["sha"]
        for item in tree["tree"]
        if item["type"] == "blob"
    }
    entries: list[dict] = []
    uploaded = 0
    for path, (mode, sha, data) in local.items():
        if remote.get(path) == sha:
            continue
        if sha not in remote.values():
            gh_request(
                "POST",
                "/git/blobs",
                token,
                {"content": base64.b64encode(data).decode(), "encoding": "base64"},
            )
            uploaded += 1
        entries.append({"path": path, "mode": mode, "type": "blob", "sha": sha})
    for path in remote:
        if path not in local:
            entries.append({"path": path, "mode": "100644", "type": "blob", "sha": None})
    print(f"[github] changed={len(entries)} blobs_uploaded={uploaded}", flush=True)
    if not entries:
        return parent_sha
    new_tree = gh_request("POST", "/git/trees", token, {"base_tree": parent_sha, "tree": entries})
    commit = gh_request(
        "POST",
        "/git/commits",
        token,
        {"message": message, "tree": new_tree["sha"], "parents": [parent_sha]},
    )
    gh_request(
        "PATCH",
        "/git/refs/heads/main",
        token,
        {"sha": commit["sha"], "force": False},
    )
    print(f"[github] main -> {commit['sha'][:12]}", flush=True)
    return commit["sha"]


def push_git(label: str, url: str, token: str, user: str) -> None:
    auth_url = url.replace("https://", f"https://{user}:{token}@", 1)
    # Gitee/CNB 同时保留 main 与历史 master，两个分支一并同步避免残留旧提交。
    proc = subprocess.run(
        ["git", "push", auth_url, "HEAD:main", "HEAD:master", "--quiet"],
        cwd=REPO,
        capture_output=True,
        text=True,
    )
    head = subprocess.check_output(["git", "rev-parse", "--short", "HEAD"], cwd=REPO, text=True).strip()
    if proc.returncode != 0:
        raise RuntimeError(f"[{label}] push failed: {proc.stderr.strip()}")
    print(f"[{label}] main -> {head}", flush=True)


def main() -> int:
    message = sys.argv[1] if len(sys.argv) > 1 else "chore: sync main"
    token_gh = gh_token()
    token_gitee = os.environ.get("GITEE_TOKEN", "").strip()
    token_cnb = os.environ.get("CNB_TOKEN", "").strip()
    local = local_files()
    push_github(token_gh, message, local)
    if token_gitee:
        push_git("gitee", GITEE_URL, token_gitee, "AKAAKUNLEE")
    else:
        print("[gitee] GITEE_TOKEN missing; skipped", flush=True)
    if token_cnb:
        push_git("cnb", CNB_URL, token_cnb, "cnb")
    else:
        print("[cnb] CNB_TOKEN missing; skipped", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
