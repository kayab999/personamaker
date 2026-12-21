#!/usr/bin/env python3
"""OSV/GHSA advisory gate for Cargo.lock (audit W1).

`cargo audit` only knows the RustSec advisory database. That missed
GHSA-w28w-mhc8-qvjv / CVE-2026-155318 (tauri <= 2.11.5) during the Dec 2026
audit. This script queries the OSV.dev batch API for every crates.io package
pinned in Cargo.lock and fails on any non-ignored advisory (matching either the
OSV id or any alias against the ignore list in `.cargo/audit.toml`).

Usage: python3 scripts/osv_check.py
Exit 0 if clean, 1 if any non-ignored vulnerability is reported.
"""
import json
import re
import sys
import urllib.request
import urllib.error
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOCK = ROOT / "Cargo.lock"
AUDIT_CFG = ROOT / ".cargo" / "audit.toml"
API_BATCH = "https://api.osv.dev/v1/querybatch"
API_VULN = "https://api.osv.dev/v1/vulns/"
HEADERS = {"Content-Type": "application/json", "User-Agent": "localpersona-osv-check/1.0"}
# Non-vulnerability advisories (unmaintained / unsound / yanked) are owned by
# `cargo audit` as visible warnings and must not fail this vulnerability gate.
# Known GHSA mirrors of those standing warnings are listed by id; cargo audit
# still reports them on every run.
STANDING_WARNINGS = {
    "RUSTSEC-2026-0543",  # chrono unmaintained
    "RUSTSEC-2024-0436",  # paste unmaintained
    "RUSTSEC-2024-0370",  # proc-macro-error unmaintained
    "RUSTSEC-2024-0429",  # glib unsound (GTK pinned)
    "RUSTSEC-2026-0486",  # rustix unsound (unused xattr path)
    "GHSA-wrw7-89jp-8q8g",  # GHSA mirror of RUSTSEC-2024-0429
}


def read_ignores():
    try:
        text = AUDIT_CFG.read_text()
    except OSError:
        return set()
    block = re.search(r"ignore\s*=\s*\[(.*?)\]", text, re.S)
    if not block:
        return set()
    return set(re.findall(r'"(RUSTSEC-\d{4}-\d+)"', block.group(1)))


def parse_lock():
    pkgs = []
    name = version = source = None
    in_package = False

    def unquote(val):
        val = val.strip()
        if len(val) >= 2 and val[0] == '"' and val[-1] == '"':
            return val[1:-1]
        return None

    def flush():
        nonlocal name, version, source
        if name and version and source and "crates.io" in source:
            pkgs.append((name, version))
        name = version = source = None

    for line in LOCK.read_text().splitlines():
        line = line.strip()
        if line == "[[package]]":
            flush()
            in_package = True
        elif line.startswith("["):
            flush()
            in_package = False
        elif in_package and " = " in line:
            key, val = line.split(" = ", 1)
            parsed = unquote(val)
            if key == "name":
                name = parsed
            elif key == "version":
                version = parsed
            elif key == "source":
                source = parsed
    flush()
    return pkgs


def fetch_json(url, payload=None):
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(url, data=data, headers=HEADERS)
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode())


def main():
    ignores = read_ignores()
    pkgs = parse_lock()
    if not pkgs:
        print("OSV: no crates.io packages found in Cargo.lock", file=sys.stderr)
        return 1

    queries = [
        {"package": {"ecosystem": "crates.io", "name": n}, "version": v}
        for n, v in pkgs
    ]
    findings = []
    for start in range(0, len(queries), 500):
        chunk = queries[start : start + 500]
        try:
            result = fetch_json(API_BATCH, {"queries": chunk})
        except (urllib.error.URLError, TimeoutError, OSError) as e:
            print(f"OSV check could not reach api.osv.dev: {e}", file=sys.stderr)
            return 2
        results = result.get("results", [])
        for (name, version), res in zip(chunk_pkgs(chunk), results):
            for v in res.get("vulns", []):
                vid = v.get("id", "")
                detail = {}
                try:
                    detail = fetch_json(API_VULN + vid)
                except Exception:
                    pass
                ids = {vid} | set(detail.get("aliases", []))
                if ids & ignores or ids & STANDING_WARNINGS:
                    continue
                # RustSec-only ids are already enforced by `cargo audit`; this
                # gate exists for GHSA/OSV coverage cargo audit cannot see.
                if vid.startswith("RUSTSEC-"):
                    continue
                findings.append(
                    (name, version, vid, detail.get("summary", v.get("summary", "")) or "")
                )

    if findings:
        print(f"OSV: {len(findings)} non-ignored advisories found:", file=sys.stderr)
        for name, version, vid, summary in findings:
            print(f"  {name} {version}: {vid} — {summary}", file=sys.stderr)
        return 1
    print(f"OSV: clean ({len(pkgs)} crates.io packages checked; {len(ignores)} ignored)")
    return 0


def chunk_pkgs(chunk):
    return [(q["package"]["name"], q["version"]) for q in chunk]


if __name__ == "__main__":
    sys.exit(main())
