#!/usr/bin/env python3
"""Fail CI if secrets or private fixture data enter the repo.

Scans every tracked text file for credential-shaped content, and every
fixture file additionally for emails, account ids and configured/private
addon URLs (plan requirement: contract-test fixtures are public).
Fixtures must be synthetic/redacted; raw captures are never committed.
"""
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

SECRET_PATTERNS = [
    ("JWT", re.compile(r"eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}")),
    ("private key", re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----")),
    ("GitHub token", re.compile(r"gh[pousr]_[A-Za-z0-9]{30,}")),
    ("generic api key assignment", re.compile(
        r"(?i)(api[_-]?key|access[_-]?token|client[_-]?secret|password)\s*[:=]\s*['\"][^'\"]{8,}['\"]")),
    # Supabase secret/service-role keys must never ship. The publishable
    # anon key (sb_publishable_...) is public client config protected by
    # RLS and is explicitly allowed; anything secret-shaped still fails.
    ("supabase secret key", re.compile(r"sb_secret_[A-Za-z0-9_-]+")),
    ("service role key assignment", re.compile(
        r"(?i)service[_-]?role[^\n]{0,40}[:=]\s*['\"][^'\"]{8,}['\"]")),
    ("bearer token", re.compile(r"(?i)authorization\s*[:=]\s*['\"]?bearer\s+[A-Za-z0-9._-]{16,}")),
]

FIXTURE_PATTERNS = [
    ("email address", re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")),
    ("uuid (possible account id)", re.compile(
        r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", re.I)),
    ("configured addon manifest url", re.compile(
        r"https?://[^\s\"']+/manifest\.json", re.I)),
    ("url with query credentials", re.compile(
        r"https?://[^\s\"']+[?&](token|key|api_key|auth|password)=", re.I)),
]

SKIP_SUFFIXES = {".png", ".jpg", ".jpeg", ".webp", ".ttf", ".otf", ".so", ".a", ".jar", ".keystore"}
SKIP_DIRS = {".git", "target", "build", ".gradle"}


def files():
    try:
        out = subprocess.run(
            ["git", "ls-files"], cwd=ROOT, capture_output=True, text=True, check=True
        ).stdout.splitlines()
        if out:
            return [ROOT / p for p in out]
    except Exception:
        pass
    return [
        p for p in ROOT.rglob("*")
        if p.is_file() and not (set(p.parts) & SKIP_DIRS)
    ]


def main() -> int:
    failures = []
    for path in files():
        if path.suffix.lower() in SKIP_SUFFIXES or not path.exists():
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError):
            continue
        rel = path.relative_to(ROOT)
        if rel.as_posix() == "scripts/scan_secrets.py":
            continue
        for name, pattern in SECRET_PATTERNS:
            if pattern.search(text):
                failures.append(f"{rel}: possible {name}")
        if "fixture" in rel.as_posix().lower():
            for name, pattern in FIXTURE_PATTERNS:
                if pattern.search(text):
                    failures.append(f"{rel}: fixture contains {name}")
    if failures:
        print("Secret/fixture scan FAILED:")
        for failure in failures:
            print(" -", failure)
        return 1
    print("Secret/fixture scan passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
