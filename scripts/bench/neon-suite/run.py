#!/usr/bin/env python3
"""Run the XERJ Neon All-Use-Cases cold validation & benchmark suite.

Usage:
    python3 scripts/bench/neon-suite/run.py \\
        --bin /path/to/xerj \\
        --label iter0-baseline \\
        [--live-url http://127.0.0.1:<port>] \\
        [--ports 29810-29899] [--embed-mode lexical] \\
        [--cats cold_latency,rg_rerank,...] \\
        [--out-dir /path/to/results]
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import platform
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

SUITE_DIR = Path(__file__).resolve().parent
REPO_ROOT = SUITE_DIR.parents[2]
sys.path.insert(0, str(SUITE_DIR))

from cats import (  # noqa: E402
    cat1_cold_latency,
    cat2_rg_rerank,
    cat3_coding_ast,
    cat4_multiturn_abstention,
    cat5_corp_brain,
    cat6_second_brain,
    cat7_memory_mcp,
    cat8_progressive_autoindex,
    cat9_ts_monorepo_why_not_ru,
    cat10_incremental_pr_drift,
    cat11_jsonl_logs_and_rag,
    cat12_reference_coding,
    cat13_greenfield_multisession,
    cat14_security_audit_taint,
    cat15_harness_modern_patterns,
)
from common import run_cli  # noqa: E402

CATEGORIES = [
    ("cold_latency", cat1_cold_latency),
    ("rg_rerank", cat2_rg_rerank),
    ("coding_ast", cat3_coding_ast),
    ("multiturn_abstention", cat4_multiturn_abstention),
    ("corp_brain", cat5_corp_brain),
    ("second_brain", cat6_second_brain),
    ("memory_mcp", cat7_memory_mcp),
    ("progressive_autoindex", cat8_progressive_autoindex),
    ("ts_monorepo_why_not_ru", cat9_ts_monorepo_why_not_ru),
    ("incremental_pr_drift", cat10_incremental_pr_drift),
    ("jsonl_logs_and_rag", cat11_jsonl_logs_and_rag),
    ("reference_coding", cat12_reference_coding),
    ("greenfield_multisession", cat13_greenfield_multisession),
    ("security_audit_taint", cat14_security_audit_taint),
    ("harness_modern_patterns", cat15_harness_modern_patterns),
]


def git_rev(repo: Path) -> str:
    p = subprocess.run(["git", "-C", str(repo), "rev-parse", "--short", "HEAD"], capture_output=True, text=True)
    return p.stdout.strip() if p.returncode == 0 else "unknown"


def render_markdown(report: dict[str, Any]) -> str:
    meta = report["meta"]
    lines = [
        f"# XERJ Neon Validation Report — `{meta['label']}`",
        "",
        f"- **Timestamp (UTC):** {meta['timestamp_utc']}",
        f"- **Binary:** `{meta['xerj_bin']}` (`{meta['xerj_version']}`)",
        f"- **Repo SHA:** `{meta['repo_sha']}` | **Host:** `{meta['host']}` | **Elapsed:** `{meta['elapsed_s']} s`",
        f"- **Live RO Node:** `{meta['live_url'] or 'none (throwaway nodes only)'}`",
        f"- **Overall Checks Passed:** **{report['summary']['passed']} / {report['summary']['total']}**",
        "",
        "## Category Summary",
        "",
        "| Category | Passed / Total | Key Metrics |",
        "|---|---:|---|",
    ]
    for cat in report["categories"]:
        checks = cat["checks"]
        p_cnt = sum(1 for c in checks if c["passed"])
        t_cnt = len(checks)
        m = cat["metrics"]
        highlights = []
        for k, v in m.items():
            if k in ("checks_passed", "checks_total", "live_probes", "per_query"):
                continue
            highlights.append(f"`{k}={v}`")
        lines.append(f"| `{cat['category']}` | {p_cnt}/{t_cnt} | {', '.join(highlights[:6])} |")

    lines.append("")
    lines.append("## Detailed Check Results")
    for cat in report["categories"]:
        lines.append("")
        lines.append(f"### `{cat['category']}` ({cat.get('elapsed_s', 0)} s)")
        lines.append("")
        lines.append("| Status | Check | Observed | Target |")
        lines.append("|---|---|---|---|")
        for c in cat["checks"]:
            badge = "PASS" if c["passed"] else "FAIL"
            obs = str(c["observed"]).replace("|", "\\|").replace("\n", " ")
            tgt = str(c["target"]).replace("|", "\\|").replace("\n", " ")
            lines.append(f"| **{badge}** | `{c['name']}` | {obs} | {tgt} |")
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser(description="Run XERJ Neon All-Use-Cases cold validation suite.")
    ap.add_argument("--bin", required=True, help="Path to xerj binary to benchmark.")
    ap.add_argument("--label", required=True, help="Iteration label (e.g. iter0-baseline, iter1-speed).")
    ap.add_argument("--live-url", default=None, help="Optional read-only live neural node URL (never a node other work depends on).")
    ap.add_argument("--ports", default=None, help="Loopback port range LO-HI for throwaway nodes (default 29710-31900).")
    ap.add_argument("--embed-mode", default=None, help="Override every throwaway node's --embed-mode (e.g. lexical where no model may load).")
    ap.add_argument("--cats", default=None, help="Comma-separated subset of categories to run.")
    ap.add_argument("--out-dir", default=str(SUITE_DIR / "results"), help="Directory to save JSON & Markdown reports.")
    ap.add_argument("--keep", action="store_true", help="Keep throwaway node dirs for debugging.")
    args = ap.parse_args()
    if args.ports:
        os.environ["NEON_SUITE_PORTS"] = args.ports
    if args.embed_mode:
        os.environ["NEON_SUITE_EMBED_MODE"] = args.embed_mode

    wanted = None
    if args.cats:
        wanted = {c.strip() for c in args.cats.split(",") if c.strip()}
        known = {name for name, _ in CATEGORIES}
        bad = wanted - known
        if bad:
            print(f"error: unknown categories {sorted(bad)}; valid: {sorted(known)}", file=sys.stderr)
            return 2

    ver = run_cli(args.bin, ["--version"])["stdout"].strip() or "unknown"
    t0 = time.monotonic()
    cat_results = []
    for name, mod in CATEGORIES:
        if wanted is not None and name not in wanted:
            continue
        ct0 = time.monotonic()
        print(f"==> Running category: {name} ...", flush=True)
        try:
            res = mod.run(args.bin, str(REPO_ROOT), live_url=args.live_url, keep=args.keep)
        except Exception as exc:
            res = {
                "category": name,
                "metrics": {"error": str(exc)},
                "checks": [{"name": f"{name}_execution", "passed": False, "observed": repr(exc), "target": "no crash"}],
            }
        res["elapsed_s"] = round(time.monotonic() - ct0, 2)
        p_cnt = sum(1 for c in res["checks"] if c["passed"])
        t_cnt = len(res["checks"])
        print(f"    {name}: {p_cnt}/{t_cnt} checks passed ({res['elapsed_s']} s)", flush=True)
        cat_results.append(res)

    total_passed = sum(sum(1 for c in r["checks"] if c["passed"]) for r in cat_results)
    total_checks = sum(len(r["checks"]) for r in cat_results)
    report = {
        "meta": {
            "label": args.label,
            "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "xerj_bin": str(Path(args.bin).resolve()),
            "xerj_version": ver,
            "repo_sha": git_rev(REPO_ROOT),
            "host": f"{platform.system()}-{platform.machine()}",
            "live_url": args.live_url,
            "elapsed_s": round(time.monotonic() - t0, 2),
        },
        "summary": {"passed": total_passed, "total": total_checks},
        "categories": cat_results,
    }

    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    json_path = out_dir / f"{args.label}.json"
    md_path = out_dir / f"{args.label}.md"
    json_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    md_path.write_text(render_markdown(report), encoding="utf-8")
    print(f"\nDONE [{args.label}]: {total_passed}/{total_checks} checks passed in {report['meta']['elapsed_s']} s")
    print(f"  JSON: {json_path}")
    print(f"  MD:   {md_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
