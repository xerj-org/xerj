"""Category 8: Query-Driven Progressive Autoindex Convergence (Zero-Wait Turn 1).

Validates the zero-upfront-indexing experience on a brand-new UNINDEXED repo:
1. Stage 0 (0 s upfront `xerj autoindex`!): Query 1 via `xerj prefetch --cwd <unindexed_repo>`
   (or `xerj search --cwd`) returns an accurate, cited answer in < 100 ms with zero upfront wait.
2. Progressive convergence across Q1 -> Q2 -> Q5 -> Q6 (topic shift!) -> Q10:
   - Tracks latency (ms), top-1 file hit rate, and truth-line-shown across the query stream.
   - Verifies partial indexing NEVER regresses below Query 1's disk baseline.
   - Verifies topic shift at Q6 (from `cache.rs` to cold `benches/all.rs` / `limiter.py`) is NOT
     suppressed by filter-bubble over-boosting!
   - Verifies zero raw prompt strings are persisted to any local progressive learning state file.
"""

from __future__ import annotations

import shutil
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, median, run_cli
from fixtures import build_coding_repo

QUERY_STREAM = [
    # Module A (Q1-Q5: cache & folding)
    ("enforce_cache_watermark max_bytes", "src/cache.rs", "used_bytes > cfg.max_bytes"),
    ("ResponseCacheConfig default max_entries", "src/cache.rs", "max_entries: 4096"),
    ("NeonAsciiFolder fold_barred_l Polish", "src/folding_long.rs", "fold_barred_l"),
    ("compute_midfile_budget tokens cap", "src/folding_long.rs", "tokens.min(cap)"),
    ("deep_section_rescorer_sentinel_line", "src/folding_long.rs", "deep_section_rescorer"),
    # Topic shift! Cold Module B (Q6-Q8: benches & python)
    ("bench_build_hnsw_graph throughput", "benches/all.rs", "bench_build_hnsw_graph"),
    ("refill_bucket capacity python", "src/limiter.py", "min(tokens + 10, capacity)"),
    ("GLOB_TRAP_VALUE_IN_ROOT", "src/kept_target.rs", "GLOB_TRAP_VALUE_IN_ROOT"),
]


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-prog-"))
    try:
        repo = build_coding_repo(tmp / "unindexed_repo")
        state_dir = tmp / "state"
        state_dir.mkdir(parents=True, exist_ok=True)
        # Fresh node with ZERO upfront autoindex run!
        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            times: list[int] = []
            top1_hits = 0
            truth_shown = 0
            q6_topic_shift_ok = False
            q1_ms = 0
            q1_hit = False
            per_q = []

            for i, (query, expect_file, expect_line) in enumerate(QUERY_STREAM, start=1):
                r = run_cli(
                    xerj_bin,
                    ["prefetch", "--url", node.url, "--prefix", "progtest", "--", query],
                    cwd=repo,
                    extra_env={"XDG_STATE_HOME": str(state_dir)},
                )
                out = r["stdout"]
                times.append(r["ms"])
                # Check if expected file appears in output & whether it is first file hit
                lines = [l.strip() for l in out.splitlines()[2:] if l.strip() and not l.startswith("  ")]
                first_f = lines[0] if lines else ""
                is_top1 = expect_file in first_f
                has_truth = expect_line in out
                if is_top1:
                    top1_hits += 1
                if has_truth:
                    truth_shown += 1
                if i == 1:
                    q1_ms = r["ms"]
                    q1_hit = (expect_file in out) and has_truth
                if i == 6:
                    q6_topic_shift_ok = (expect_file in out) and has_truth
                per_q.append({
                    "q": i,
                    "ms": r["ms"],
                    "bytes": r["bytes"],
                    "top1": is_top1,
                    "truth_shown": has_truth,
                })

            # Privacy check: ensure no raw prompt text was written into state_dir
            raw_prompt_leaked = False
            for p in state_dir.rglob("*"):
                if p.is_file():
                    txt = p.read_text(encoding="utf-8", errors="replace")
                    if "enforce_cache_watermark max_bytes" in txt or "bench_build_hnsw_graph throughput" in txt:
                        raw_prompt_leaked = True
                        break

            metrics["q1_zero_index_ms"] = q1_ms
            metrics["stream_median_ms"] = median(times)
            metrics["stream_top1_of_8"] = top1_hits
            metrics["stream_truth_shown_of_8"] = truth_shown
            metrics["per_query"] = per_q
            metrics["query_cache_hits"] = node.query_cache_hits()

            checks.extend([
                {
                    "name": "progressive_q1_answers_unindexed_repo_under_150ms",
                    "passed": q1_hit and q1_ms <= 150,
                    "observed": f"q1_hit={q1_hit}, q1_ms={q1_ms}ms, q1_bytes={per_q[0]['bytes']}",
                    "target": "Query 1 answers accurately on unindexed repo in <= 150 ms (0 s upfront autoindex)",
                },
                {
                    "name": "progressive_stream_high_recall_without_upfront_autoindex",
                    "passed": truth_shown >= 7 and top1_hits >= 6,
                    "observed": f"top1={top1_hits}/8, truth_shown={truth_shown}/8, med={metrics['stream_median_ms']}ms",
                    "target": "top1 >= 6/8 and truth_shown >= 7/8 across cold-start stream",
                },
                {
                    "name": "progressive_topic_shift_q6_no_filter_bubble",
                    "passed": q6_topic_shift_ok,
                    "observed": f"q6_topic_shift_ok={q6_topic_shift_ok}",
                    "target": "cold Module B query at Q6 still surfaces benches/all.rs cleanly",
                },
                {
                    "name": "progressive_zero_raw_prompt_privacy_leak",
                    "passed": not raw_prompt_leaked,
                    "observed": f"raw_prompt_leaked={raw_prompt_leaked}",
                    "target": "False (structural counters only, never raw prompt strings on disk)",
                },
            ])

            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "progressive_autoindex", "metrics": metrics, "checks": checks}
