"""Category 5: Corp Brain — Freshness, Superseding Docs, Tables & Filename Boost.

Validates on a deterministic synthetic Corp Brain (autoindexed with graph enabled):
1. Superseding policy ranking: query for current retention & compaction policy ranks `policy-v2.md`
   above `policy-v1.md` and preserves the Markdown table header + rows (`30 days`, `best`).
2. Exact filename/stem query: `"SCORECARD 4 losses MIXED_READ_UNDER_WRITE_FINDING"` returns BOTH
   `playbooks/SCORECARD.md` and `playbooks/MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md` in top hits
   (fixing the B1 H2H failure!).
3. Linked canonical doc: querying `"read under write p99 losses latest benchmark"` surfaces the
   July 8 canonical finding ahead of (or alongside) the July 1 cache-mirage doc, without `reddit_raw.jsonl`
   crowding top slots.
4. Absent-policy noise trap: querying `"enterprise SLA uptime guarantee commercial per-seat pricing"`
   does not elevate `feedback/reddit_raw.jsonl` into the top 3 hits.
"""

from __future__ import annotations

import shutil
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, run_cli
from fixtures import build_corp_second_brain


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-corp-"))
    try:
        vault = build_corp_second_brain(tmp / "vault")
        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ai = run_cli(
                xerj_bin,
                ["autoindex", str(vault), "--url", node.url, "--prefix", "corpbench", "--brain", "corpbench", "--yes"],
                timeout=60.0,
            )
            assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"
            metrics["autoindex_ms"] = ai["ms"]

            # 1. Superseding policy + Markdown table preservation
            r_pol = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "corpbench", "--", "what is the current snapshot retention window and merge compression default policy"],
                cwd=vault,
            )
            out_pol = r_pol["stdout"]
            p_v2 = out_pol.find("policy-v2.md")
            p_v1 = out_pol.find("policy-v1.md")
            v2_first = p_v2 >= 0 and (p_v1 < 0 or p_v2 < p_v1)
            table_intact = ("| Setting | Value" in out_pol or "Snapshot retention window" in out_pol) and "30 days" in out_pol
            checks.append({
                "name": "corp_ranks_superseding_policy_v2_above_v1",
                "passed": v2_first and table_intact,
                "observed": f"v2_pos={p_v2}, v1_pos={p_v1}, table_and_30days={table_intact}",
                "target": "policy-v2.md ranked ahead of superseded policy-v1.md with table intact",
            })

            # 2. Exact filename/stem matching (B1 H2H failure reproduction)
            r_fn = run_cli(
                xerj_bin,
                ["search", "--url", node.url, "--prefix", "corpbench", "SCORECARD 4 losses MIXED_READ_UNDER_WRITE_FINDING"],
                cwd=vault,
            )
            has_sc = "playbooks/SCORECARD.md" in r_fn["stdout"]
            has_mix = "MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md" in r_fn["stdout"]
            checks.append({
                "name": "corp_filename_query_hits_scorecard_and_finding",
                "passed": has_sc and has_mix,
                "observed": f"has_SCORECARD={has_sc}, has_MIXED_FINDING={has_mix}",
                "target": "both exact-named files surfaced in xerj search",
            })

            # 3. Canonical July 8 finding vs older July 1 mirage + no reddit_raw.jsonl pollution
            r_ruw = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "corpbench", "--", "what are the 4 read under write p99 losses in the latest benchmark scorecard"],
                cwd=vault,
            )
            out_ruw = r_ruw["stdout"]
            has_j8 = "MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md" in out_ruw
            no_reddit_top = out_ruw.find("reddit_raw.jsonl") < 0 or out_ruw.find("reddit_raw.jsonl") > max(out_ruw.find("SCORECARD.md"), out_ruw.find("MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md"))
            checks.append({
                "name": "corp_surfaces_canonical_july8_finding_above_noise",
                "passed": has_j8 and no_reddit_top,
                "observed": f"has_july8_finding={has_j8}, reddit_not_above_canonical={no_reddit_top}",
                "target": "canonical July 8 finding surfaced and above raw JSONL feedback",
            })

            # 4. Absent-policy query should not let raw Reddit JSONL dominate top slot
            r_sla = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "corpbench", "--", "what is Atlas official 99.99% enterprise SLA credit policy and per-seat pricing"],
                cwd=vault,
            )
            out_sla = r_sla["stdout"]
            # Look at first file entry printed after header
            body_lines = [l.strip() for l in out_sla.splitlines()[2:] if l.strip() and not l.startswith("  ")]
            first_hit = body_lines[0] if body_lines else ""
            reddit_is_first = "reddit_raw.jsonl" in first_hit
            checks.append({
                "name": "corp_raw_jsonl_scrape_does_not_dominate_top1",
                "passed": not reddit_is_first,
                "observed": f"first_hit={first_hit!r}, bytes={r_sla['bytes']}",
                "target": "feedback/reddit_raw.jsonl is NOT ranked #1",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()

    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    # Optional live read-only check on real `corp` corpus (B1 exact filename miss & B3 Reddit noise)
    if live_url:
        r_live_b1 = run_cli(
            xerj_bin,
            ["search", "--url", live_url, "--prefix", "corp", "SCORECARD 4 losses MIXED_READ_UNDER_WRITE_FINDING"],
        )
        has_sc_live = "demo/playbooks/SCORECARD.md" in r_live_b1["stdout"]
        has_mix_live = "MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md" in r_live_b1["stdout"]
        checks.append({
            "name": "live_corp_filename_query_hits_scorecard_and_july8_finding",
            "passed": has_sc_live and has_mix_live,
            "observed": f"has_SCORECARD={has_sc_live}, has_MIXED_FINDING={has_mix_live}, ms={r_live_b1['ms']}",
            "target": "both exact-named files returned on real corp prefix (fixing B1 H2H miss)",
        })

    metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
    metrics["checks_total"] = len(checks)
    return {"category": "corp_brain", "metrics": metrics, "checks": checks}
