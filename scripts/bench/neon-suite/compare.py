#!/usr/bin/env python3
"""Compare two iteration JSON reports produced by neon-suite/run.py.

Highlights improvements, newly passing checks, AND loudly flags any regressions.

Usage:
    python3 scripts/bench/neon-suite/compare.py \\
        --baseline scripts/bench/neon-suite/results/iter0-baseline.json \\
        --candidate scripts/bench/neon-suite/results/iter1-speed.json
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any


def _idx_by_cat(report: dict[str, Any]) -> dict[str, dict[str, Any]]:
    return {c["category"]: c for c in report.get("categories", [])}


def main() -> int:
    ap = argparse.ArgumentParser(description="Compare two Neon suite iteration reports.")
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--candidate", required=True)
    ap.add_argument("--out", default=None, help="Optional Markdown output file.")
    args = ap.parse_args()

    base = json.loads(Path(args.baseline).read_text(encoding="utf-8"))
    cand = json.loads(Path(args.candidate).read_text(encoding="utf-8"))

    b_lbl = base["meta"]["label"]
    c_lbl = cand["meta"]["label"]
    b_cats = _idx_by_cat(base)
    c_cats = _idx_by_cat(cand)

    lines = [
        f"# Iteration Comparison: `{b_lbl}` → `{c_lbl}`",
        "",
        f"- **Baseline:** `{b_lbl}` ({base['meta']['repo_sha']}, {base['summary']['passed']}/{base['summary']['total']} checks)",
        f"- **Candidate:** `{c_lbl}` ({cand['meta']['repo_sha']}, {cand['summary']['passed']}/{cand['summary']['total']} checks)",
        "",
        "## Check Transitions",
        "",
        "| Category | Baseline | Candidate | Newly Passing | Regressions |",
        "|---|---:|---:|---|---|",
    ]

    all_regressions: list[str] = []
    metric_rows: list[str] = []

    for cat_name in dict.fromkeys([*b_cats.keys(), *c_cats.keys()]):
        bc = b_cats.get(cat_name, {"checks": [], "metrics": {}})
        cc = c_cats.get(cat_name, {"checks": [], "metrics": {}})
        b_map = {x["name"]: x["passed"] for x in bc["checks"]}
        c_map = {x["name"]: x["passed"] for x in cc["checks"]}

        b_pass = sum(1 for v in b_map.values() if v)
        c_pass = sum(1 for v in c_map.values() if v)
        fixed = [k for k in c_map if c_map[k] and not b_map.get(k, False)]
        regressed = [k for k in b_map if b_map[k] and not c_map.get(k, True)]
        all_regressions.extend(f"{cat_name}.{k}" for k in regressed)

        lines.append(
            f"| `{cat_name}` | {b_pass}/{len(b_map)} | {c_pass}/{len(c_map)} | "
            f"{', '.join(f'`{x}`' for x in fixed) or '-'} | "
            f"{', '.join(f'**REGRESSION `{x}`**' for x in regressed) or '-'} |"
        )

        # Numeric metric deltas
        bm = bc.get("metrics", {})
        cm = cc.get("metrics", {})
        for k in sorted(set(bm.keys()) & set(cm.keys())):
            if k in ("checks_passed", "checks_total"):
                continue
            bv, cv = bm[k], cm[k]
            if isinstance(bv, (int, float)) and isinstance(cv, (int, float)) and not isinstance(bv, bool):
                if bv != 0:
                    dp = round(100.0 * (cv - bv) / abs(bv), 1)
                    d_str = f"{dp:+.1f}%"
                else:
                    d_str = f"{cv - bv:+g}"
                metric_rows.append(f"| `{cat_name}` | `{k}` | {bv} | {cv} | {d_str} |")

    lines.extend([
        "",
        "## Numeric Metric Deltas",
        "",
        f"| Category | Metric | `{b_lbl}` | `{c_lbl}` | Delta |",
        "|---|---|---:|---:|---:|",
        *metric_rows,
        "",
    ])

    if all_regressions:
        lines.append(f"## REGRESSIONS DETECTED ({len(all_regressions)}): " + ", ".join(all_regressions))
    else:
        lines.append("## Regressions: **0**")

    md = "\n".join(lines) + "\n"
    if args.out:
        Path(args.out).write_text(md, encoding="utf-8")
    print(md)
    return 1 if all_regressions else 0


if __name__ == "__main__":
    raise SystemExit(main())
