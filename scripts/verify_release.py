#!/usr/bin/env python3
"""三平台 Release 资产校验：本地暂存目录 vs GitHub / Gitee / CNB 远端。

校验口径：
- 每个平台 Release 的资产清单须为本地 4 资产的超集（Gitee 自动附带源码包）；
- 逐资产比对大小；对名称匹配的资产下载后比对 SHA256。
凭据与 release_all.py 一致：GH_TOKEN（缺省 gh auth token）、GITEE_TOKEN、CNB_TOKEN。
"""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
GH_API = "https://api.github.com/repos/AKAAKUNLEE/nexus-agent"
GITEE_API = "https://gitee.com/api/v5/repos/AKAAKUNLEE/nexus-agent"
CNB_API = "https://api.cnb.cool/MOYC-EC/nexus-agent"
GENERIC = {"Accept": "application/json", "User-Agent": "nexus-agent-verify"}


def gh_token() -> str:
    token = os.environ.get("GH_TOKEN", "").strip()
    if not token:
        token = subprocess.check_output(["gh", "auth", "token"], text=True).strip()
    if not token:
        raise RuntimeError("GH_TOKEN / gh auth token unavailable")
    return token


def call(url: str, method: str = "GET", data: bytes | None = None, headers: dict | None = None):
    req = urllib.request.Request(url, data=data, method=method, headers=headers or GENERIC)
    with urllib.request.urlopen(req, timeout=120) as resp:
        return resp.status, resp.read()


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def download_sha256(url: str, retries: int = 3, asset_headers: dict | None = None) -> str | None:
    """下载并计算 SHA256；失败返回 None（带重试，兼容被重置的连接）。"""
    hdrs = {**GENERIC, **(asset_headers or {})}
    for attempt in range(1, retries + 1):
        try:
            req = urllib.request.Request(url, headers=hdrs)
            with urllib.request.urlopen(req, timeout=300) as resp:
                h = hashlib.sha256()
                for chunk in iter(lambda: resp.read(1 << 20), b""):
                    h.update(chunk)
            return h.hexdigest()
        except Exception as e:  # noqa: BLE001 — 校验脚本需逐资产容错
            if attempt == retries:
                print(f"    download failed after {retries} tries: {e}")
                return None
            print(f"    download retry {attempt}/{retries}: {e}")
    return None


def verify_github(tag: str, expected: dict[str, str], gh: str) -> bool:
    hdrs = {**GENERIC, "Authorization": f"Bearer {gh}"}
    s, b = call(f"{GH_API}/releases/tags/{tag}", headers=hdrs)
    rel = json.loads(b)
    rid = rel["id"]
    assets = json.loads(call(f"{GH_API}/releases/{rid}/assets", headers=hdrs)[1])
    remote = {a["name"]: a["size"] for a in assets}
    ok = True
    for name, local_sha in expected.items():
        if name not in remote:
            print(f"[github] MISSING {name}")
            ok = False
            continue
        # github.com 的 browser_download_url 重定向链常被网络重置，
        # 改用 API 资产端点直链下载；Accept 必须为 octet-stream 才返回二进制。
        asset = next(a for a in assets if a["name"] == name)
        url = f"{GH_API}/releases/assets/{asset['id']}"
        dl_hdrs = {**hdrs, "Accept": "application/octet-stream"}
        remote_sha = download_sha256(url, asset_headers=dl_hdrs)
        if remote_sha is None:
            print(f"[github] {name} sha256 UNVERIFIABLE")
            ok = False
        elif remote_sha == local_sha:
            print(f"[github] {name} sha256 ok ({remote[name]} bytes)")
        else:
            print(f"[github] {name} sha256 MISMATCH")
            ok = False
    return ok


def verify_gitee(tag: str, expected: dict[str, str], gitee: str) -> bool:
    # Gitee 资产列表接口不稳定（404），直接逐资产下载校验：
    # 下载成功即存在，SHA256 匹配即完整；404/失败即缺失。
    ok = True
    for name, local_sha in expected.items():
        dl = f"https://gitee.com/AKAAKUNLEE/nexus-agent/releases/download/{tag}/{name}"
        remote_sha = download_sha256(dl)
        if remote_sha is None:
            print(f"[gitee] {name} sha256 UNVERIFIABLE (missing or unreachable)")
            ok = False
        elif remote_sha == local_sha:
            print(f"[gitee] {name} sha256 ok")
        else:
            print(f"[gitee] {name} sha256 MISMATCH")
            ok = False
    return ok


def verify_cnb(tag: str, expected: dict[str, str], cnb: str) -> bool:
    hdrs = {**GENERIC, "Authorization": f"token {cnb}"}
    s, b = call(f"{CNB_API}/-/releases", headers=hdrs)
    rel = next((r for r in json.loads(b) if r.get("tag_name") == tag), None)
    if rel is None:
        print(f"[cnb] release {tag} not found")
        return False
    assets = json.loads(call(f"{CNB_API}/-/releases/{rel['id']}", headers=hdrs)[1])["assets"]
    remote = {a["path"].rsplit("/", 1)[-1]: a for a in assets}
    if not set(expected).issubset(set(remote)):
        print(f"[cnb] missing assets: {sorted(set(expected) - set(remote))}")
        return False
    ok = True
    for name, local_sha in expected.items():
        info = remote[name]
        # CNB 资产自带 sha256 哈希，直接比对；缺失时回退下载
        remote_sha = info.get("hash_value")
        if not remote_sha or remote_sha.lower() != local_sha:
            dl = info.get("browser_download_url") or info.get("url")
            remote_sha = download_sha256(dl)
        if remote_sha is None:
            print(f"[cnb] {name} sha256 UNVERIFIABLE")
            ok = False
        elif remote_sha.lower() == local_sha:
            print(f"[cnb] {name} sha256 ok")
        else:
            print(f"[cnb] {name} sha256 MISMATCH")
            ok = False
    return ok


def main() -> int:
    tag = sys.argv[1] if len(sys.argv) > 1 else "v0.15.0"
    stage = Path(sys.argv[2]) if len(sys.argv) > 2 else REPO / "dist" / tag
    expected = {p.name: sha256_of(p) for p in sorted(stage.iterdir()) if p.is_file()}
    print(f"local assets: {list(expected)}")
    gh = gh_token()
    gitee = os.environ.get("GITEE_TOKEN", "").strip()
    cnb = os.environ.get("CNB_TOKEN", "").strip()
    ok = True
    ok &= verify_github(tag, expected, gh)
    if gitee:
        ok &= verify_gitee(tag, expected, gitee)
    if cnb:
        ok &= verify_cnb(tag, expected, cnb)
    print("VERIFY", "PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
