#!/usr/bin/env python3
"""检查线上站点：可用性、安全响应头、公开事实与 site/data.json 是否一致。

为什么单独做一个脚本：`gen-site.py --check` 只能证明“仓库里的静态文件”自洽，
不能证明**生产 VPS 已经部署了这份文件**。2026-10-31 实测线上首页仍是
51,138 行 / 71 文件 / 768 测试，而仓库已是 52,544 / 77 / 793 —— 这类漂移
必须在发布流程里被自动判红，不能靠人眼。

用法：
  python scripts/site-health-check.py
  python scripts/site-health-check.py --base http://127.0.0.1:8000
  python scripts/site-health-check.py --json

默认检查 https://aether.cbnac.com；本地预览时用 --base 指向本地 HTTP 服务。
退出码：0 = 全部通过；1 = 有失败项；2 = 参数/数据文件错误。
"""

from __future__ import annotations

import argparse
import html
import json
import os
import shutil
import ssl
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / "site" / "data.json"

# 本机（Windows）实测：服务端证书链四段全部在有效期内（叶子 2026-11-20 → 2027-02-18），
# 但 Python 的 OpenSSL 会去 `Cert:\CurrentUser\CA` 里挑一张 **2025-09-16 已过期**的
# ISRG Root X2 当签发者，于是报 "certificate has expired"，15 项检查在第一次取响应时全灭。
# 处理方式：仅当失败原因是证书校验时，回退到系统 TLS 栈（curl/Schannel）重取一次 ——
# 仍然是**真实校验**，只是换一个信任库；并在结果里如实标注，不静默放过。
_CERT_ERROR_MARKERS = ("CERTIFICATE_VERIFY_FAILED", "certificate has expired",
                       "certificate verify failed")
_NOTES: list[str] = []


def _is_cert_error(exc: BaseException) -> bool:
    if isinstance(exc, ssl.SSLCertVerificationError):
        return True
    if isinstance(exc, urllib.error.URLError) and isinstance(exc.reason, ssl.SSLError):
        return True
    text = str(exc)
    return any(m in text for m in _CERT_ERROR_MARKERS)


def fetch(url: str, timeout: float) -> tuple[int, dict[str, str], str]:
    req = urllib.request.Request(url, headers={"User-Agent": "AetherOS-site-health/1.0"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = resp.read().decode("utf-8", errors="replace")
            return resp.status, {k.lower(): v for k, v in resp.headers.items()}, body
    except (urllib.error.URLError, ssl.SSLError, OSError) as exc:
        if not (url.startswith("https://") and _is_cert_error(exc)):
            raise
        status, headers, body = _fetch_with_system_tls(url, timeout)
        if not _NOTES:
            _NOTES.append(
                "urllib 证书校验失败（本机 CA 存储含过期的 ISRG Root X2），"
                f"已回退系统栈重取并成功：{type(exc).__name__}"
            )
        return status, headers, body


def _fetch_with_system_tls(url: str, timeout: float) -> tuple[int, dict[str, str], str]:
    exe = shutil.which("curl")
    if not exe:
        raise RuntimeError("证书校验失败，且本机没有 curl 可回退系统 TLS 栈")
    # Windows 的 Schannel 默认要做吊销检查；离线/受限网络下会以
    # CRYPT_E_REVOCATION_OFFLINE 直接失败，把回退路径本身也打断。
    # 这条只跳过"查不到吊销列表就判死"，证书链校验仍然照做。
    # 该开关是 Schannel 专用，别的平台传了会报未知选项。
    extra = ["--ssl-no-revoke"] if os.name == "nt" else []
    with tempfile.TemporaryDirectory() as tmp:
        hdr = os.path.join(tmp, "headers.txt")
        body_path = os.path.join(tmp, "body.txt")
        proc = subprocess.run(
            [exe, "-sS", "-L", *extra, "--max-time", str(int(timeout)), "-D", hdr,
             "-o", body_path, "-w", "%{http_code}", url],
            capture_output=True, text=True, encoding="utf-8", errors="replace",
        )
        if proc.returncode != 0:
            raise RuntimeError(f"curl 失败（exit {proc.returncode}）：{proc.stderr.strip()}")
        status = int(proc.stdout.strip().splitlines()[-1])
        body = Path(body_path).read_text(encoding="utf-8", errors="replace")
        headers: dict[str, str] = {}
        for line in Path(hdr).read_text(encoding="utf-8", errors="replace").splitlines():
            if ":" in line and not line.startswith("HTTP/"):
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        return status, headers, body


PAGES = {
    "/": ("rust_lines", "rust_files", "tests", "iso_size", "version", "iso_date"),
    "/faq.html": ("rust_lines", "rust_files", "iso_size"),
    "/download.html": ("iso_bytes", "iso_sha256", "iso_date", "iso_size"),
    "/en/": ("rust_lines", "rust_files", "tests", "iso_size", "version", "iso_date"),
    "/en/faq.html": ("rust_lines", "rust_files", "iso_size"),
    "/en/download.html": ("iso_bytes", "iso_sha256", "iso_date", "iso_size"),
}

STATUS_PATHS = ("/", "/download.html", "/changelog.html", "/faq.html", "/en/",
                "/en/download.html", "/robots.txt", "/sitemap.xml")

SECURITY_HEADERS = (
    "Content-Security-Policy",
    "Strict-Transport-Security",
    "X-Content-Type-Options",
    "Referrer-Policy",
    "Permissions-Policy",
)


def main() -> int:
    ap = argparse.ArgumentParser(description="AetherOS 线上站点事实/安全头检查")
    ap.add_argument("--base", default="https://aether.cbnac.com",
                    help="站点根 URL（默认线上；本地测试用 http://127.0.0.1:8000）")
    ap.add_argument("--timeout", type=float, default=20.0)
    ap.add_argument("--json", action="store_true", help="输出机器可读 JSON")
    ap.add_argument("--skip-security", action="store_true",
                    help="跳过安全响应头（本地静态服务器没有 nginx 安全头时用）")
    args = ap.parse_args()

    if not DATA.is_file():
        print(f"[FAIL] 找不到 {DATA}")
        return 2
    data = json.loads(DATA.read_text(encoding="utf-8"))
    base = args.base.rstrip("/")
    results: list[dict] = []

    def add(name: str, ok: bool, detail: str = "") -> None:
        results.append({"check": name, "ok": ok, "detail": detail})

    # 1) 所有公开入口必须 200
    for path in STATUS_PATHS:
        try:
            status, _, _ = fetch(base + path, args.timeout)
            add(f"HTTP {path}", status == 200, f"status={status}")
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            add(f"HTTP {path}", False, f"{type(exc).__name__}: {exc}")

    # 2) 给出事实的页面必须包含当前值
    for path, keys in PAGES.items():
        try:
            _, _, body = fetch(base + path, args.timeout)
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            add(f"事实 {path}", False, f"取页面失败: {exc}")
            continue
        text = html.unescape(body)
        for key in keys:
            want = str(data.get(key, ""))
            if not want:
                add(f"事实 {path} {key}", False, "site/data.json 缺字段")
            else:
                add(f"事实 {path} {key}", want in text, f"期望包含 {want!r}")

    # 3) 首页安全响应头
    if args.skip_security:
        add("安全头", True, "已按 --skip-security 跳过")
    else:
        try:
            _, headers, _ = fetch(base + "/", args.timeout)
            for name in SECURITY_HEADERS:
                add(f"安全头 {name}", bool(headers.get(name.lower())),
                    headers.get(name.lower(), "缺失"))
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            add("安全头", False, f"取响应失败: {exc}")

    # 回退说明：只有真的发生过才出现，且标明"仍是系统栈真实校验"
    for note in _NOTES:
        add("TLS 校验后端", True, note)

    failed = [r for r in results if not r["ok"]]
    if args.json:
        print(json.dumps({"base": base, "results": results, "failed": len(failed)},
                         ensure_ascii=False, indent=2))
    else:
        for r in results:
            mark = "PASS" if r["ok"] else "FAIL"
            print(f"[{mark}] {r['check']}" + (f"  ({r['detail']})" if r["detail"] else ""))
        print(f"\n{len(results) - len(failed)}/{len(results)} 项通过；失败 {len(failed)} 项")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
