#!/usr/bin/env python3
"""Fetch permissively-licensed LLM benchmark data feeds into a local snapshot.

No credentials required. Every source is recorded in manifest.json with its
URL, licence, byte count, sha256 and fetch status so a snapshot is auditable.
"""

import argparse
import hashlib
import json
import sys
import urllib.request
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

DEFAULT_OUT = Path("/tmp/maki/benchmarks")
TIMEOUT_SECONDS = 30
MAX_BYTES = 64 * 1024 * 1024
USER_AGENT = "maki-benchmark-fetch/1"
ZIP_MAGIC = b"PK"

CATALOGUE_URL = "https://benchdata.branolabs.com/api/leaderboards.json"
HF_FIRST_ROWS = "https://datasets-server.huggingface.co/first-rows"
LMARENA_CONFIGS = ("text", "text_style_control", "webdev", "agent")


@dataclass(frozen=True)
class Source:
    name: str
    url: str
    file: str
    licence: str
    kind: str
    note: str = ""


SOURCES = (
    Source(
        "catalogue",
        CATALOGUE_URL,
        "catalogue.json",
        "CC BY 4.0",
        "json",
        "40 boards with raw-data URLs, licences, submission rules and freshness",
    ),
    Source(
        "epoch_ai",
        "https://epoch.ai/data/benchmark_data.zip",
        "epoch_benchmark_data.zip",
        "CC BY 4.0",
        "binary",
        "Full Epoch AI benchmark CSVs; credit Epoch AI and original sources",
    ),
    *(
        Source(
            f"lmarena_{config}",
            f"{HF_FIRST_ROWS}?dataset=lmarena-ai/leaderboard-dataset&config={config}&split=latest",
            f"lmarena_{config}.json",
            "CC BY 4.0",
            "json",
            f"Top 100 of Arena {config} snapshot; first-rows is truncated",
        )
        for config in LMARENA_CONFIGS
    ),
    Source(
        "aider_polyglot",
        "https://raw.githubusercontent.com/Aider-AI/aider/main/aider/website/_data/polyglot_leaderboard.yml",
        "aider_polyglot.yml",
        "Apache-2.0",
        "text",
        "Code-edit benchmark YAML; last updated 2025-11-20, treat as stale",
    ),
    Source(
        "helm_bucket",
        "https://storage.googleapis.com/storage/v1/b/crfm-helm-public/o?maxResults=100",
        "helm_bucket.json",
        "Apache-2.0 (code)",
        "json",
        "Object listing of HELM raw results; HELM entered maintenance mode 2026-06-01",
    ),
    Source(
        "tau2_bench_tree",
        "https://api.github.com/repos/sierra-research/tau2-bench/git/trees/main?recursive=1",
        "tau2_bench_tree.json",
        "MIT",
        "json",
        "Repo file index locating tau-bench leaderboard results; GitHub API is rate-limited",
    ),
)

EPILOG = (
    "Attribution: Epoch AI, LMArena and the BenchData catalogue are CC BY 4.0; "
    "Aider is Apache-2.0; tau2-bench is MIT. Each leaderboard's own licence "
    "still applies to its data; see catalogue.json for per-board terms."
)


def fetch(source, timeout):
    request = urllib.request.Request(source.url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request, timeout=timeout) as response:
        status = response.status
        data = response.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES:
        raise ValueError(f"response exceeds {MAX_BYTES} bytes")
    return status, data


def record_count(payload):
    if isinstance(payload, list):
        return len(payload)
    if isinstance(payload, dict):
        for key in ("leaderboards", "rows", "items", "tree", "splits"):
            value = payload.get(key)
            if isinstance(value, list):
                return len(value)
    return None


def validate(data, kind):
    if kind == "json":
        return record_count(json.loads(data))
    if kind == "binary":
        if not data.startswith(ZIP_MAGIC):
            raise ValueError("not a ZIP archive")
        return None
    if not data.strip():
        raise ValueError("empty response")
    return None


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog=EPILOG,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help=f"output directory (default: {DEFAULT_OUT})")
    parser.add_argument("--only", nargs="+", choices=[s.name for s in SOURCES], help="fetch only these sources")
    parser.add_argument("--timeout", type=float, default=TIMEOUT_SECONDS, help=f"per-request timeout in seconds (default: {TIMEOUT_SECONDS})")
    parser.add_argument("--list", action="store_true", help="print sources and exit without fetching")
    args = parser.parse_args()

    if args.list:
        for source in SOURCES:
            print(f"{source.name:24} {source.licence:20} {source.url}")
        return 0

    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    selected = [s for s in SOURCES if not args.only or s.name in args.only]
    manifest = {"generated_at": datetime.now(timezone.utc).isoformat(), "sources": []}
    failed = 0

    for source in selected:
        entry = {
            "name": source.name,
            "url": source.url,
            "file": source.file,
            "licence": source.licence,
            "note": source.note,
            "fetched_at": datetime.now(timezone.utc).isoformat(),
        }
        try:
            status, data = fetch(source, args.timeout)
            records = validate(data, source.kind)
            (out / source.file).write_bytes(data)
            entry.update(
                status="ok",
                http_status=status,
                bytes=len(data),
                sha256=hashlib.sha256(data).hexdigest(),
                records=records,
            )
            print(f"ok   {source.name:24} {len(data):>9} B  records={records}")
        except (OSError, ValueError) as error:
            entry.update(status="error", error=str(error))
            failed += 1
            print(f"FAIL {source.name:24} {error}", file=sys.stderr)
        manifest["sources"].append(entry)

    (out / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"{len(selected) - failed}/{len(selected)} sources fetched -> {out}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
