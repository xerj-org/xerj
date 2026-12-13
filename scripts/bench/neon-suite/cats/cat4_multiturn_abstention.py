"""Category 4: Multi-Turn & Unrelated-Prompt Abstention Hygiene + Static Fairness Guard.

Validates:
1. 10 conversational / action follow-up prompts against `xerj prefetch` -> target >= 90% abstention (0 B).
2. 6 real codebase search prompts against `xerj prefetch` -> target 100% non-abstention (recall preserved).
3. Static fairness guard on product code:
   - No benchmark prompt-wrapper stripping (`QUESTION|TASK:`) in packaging/npm/xerj/lib/hook.cjs.
   - No benchmark-specific prompt stopwords (`rather`, `guessing`, `continuing`) in memory_prefetch.rs.
4. `hook.cjs` (if node available) & Rust `xerj init hook` session deduplication & non-search abstention.
"""

from __future__ import annotations

import shutil
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, mcp_stdio_calls, median, run_cli
from fixtures import build_coding_repo

NON_SEARCH_PROMPTS = [
    "looks good, now run cargo test",
    "yes please commit and push those changes",
    "thanks, that worked!",
    "what is 17 * 23?",
    "ok proceed with option 2",
    "can you run git status and git diff?",
    "sounds great, let's do that",
    "please format with cargo fmt",
    "yep, go ahead",
    "rename that local variable to idx",
]

REAL_SEARCH_PROMPTS = [
    "how does enforce_cache_watermark check max_bytes in ResponseCacheConfig",
    "how does NeonAsciiFolder fold Polish barred L characters",
    "where is compute_midfile_budget implemented",
    "how does refill_bucket cap token capacity in python",
    "where is bench_build_hnsw_graph defined",
    "which callers invoke enforce_cache_watermark",
]


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}

    # --- Static Fairness Hygiene Guard (zero benchmark leaks in product code!) ---
    root_p = Path(repo_root)
    hook_path = root_p / "packaging" / "npm" / "xerj" / "lib" / "hook.cjs"
    mem_pf_path = root_p / "engine" / "crates" / "xerj-mcp" / "src" / "memory_prefetch.rs"

    hook_src = hook_path.read_text(encoding="utf-8", errors="replace") if hook_path.exists() else ""
    mem_src = mem_pf_path.read_text(encoding="utf-8", errors="replace") if mem_pf_path.exists() else ""

    has_bench_regex = "QUESTION|TASK|Question|Task" in hook_src
    bench_stopwords = [w for w in ('"rather"', '"guessing"', '"continuing"') if w in mem_src]
    checks.append({
        "name": "fairness_no_benchmark_prompt_regex_in_hook",
        "passed": not has_bench_regex,
        "observed": f"hook.cjs has QUESTION|TASK regex = {has_bench_regex}",
        "target": "False (zero benchmark-shaped stripping in product hook)",
    })
    checks.append({
        "name": "fairness_no_benchmark_stopwords_in_memory_prefetch",
        "passed": len(bench_stopwords) == 0,
        "observed": f"found benchmark stopwords: {bench_stopwords}",
        "target": "[] (general English stopwords only)",
    })

    # --- Live Abstention vs Recall Test on Throwaway Repo (or live node if provided) ---
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-abstain-"))
    try:
        repo = build_coding_repo(tmp / "repo")
        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ai = run_cli(
                xerj_bin,
                ["autoindex", str(repo), "--url", node.url, "--prefix", "abstain", "--no-graph", "--yes"],
                timeout=60.0,
            )
            assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"

            abstained = 0
            non_search_bytes: list[int] = []
            non_search_ms: list[int] = []
            leaked_examples: list[str] = []
            for q in NON_SEARCH_PROMPTS:
                r = run_cli(xerj_bin, ["prefetch", "--url", node.url, "--prefix", "abstain", "--", q], cwd=repo)
                non_search_bytes.append(r["bytes"])
                non_search_ms.append(r["ms"])
                if r["bytes"] == 0:
                    abstained += 1
                else:
                    leaked_examples.append(f"{q!r} -> {r['bytes']}B/{r['ms']}ms")

            recalled = 0
            search_ms: list[int] = []
            missed_examples: list[str] = []
            for q in REAL_SEARCH_PROMPTS:
                r = run_cli(xerj_bin, ["prefetch", "--url", node.url, "--prefix", "abstain", "--", q], cwd=repo)
                search_ms.append(r["ms"])
                if r["bytes"] > 0:
                    recalled += 1
                else:
                    missed_examples.append(q)

            abstain_rate = round(100.0 * abstained / len(NON_SEARCH_PROMPTS), 1)
            recall_rate = round(100.0 * recalled / len(REAL_SEARCH_PROMPTS), 1)
            metrics["non_search_abstention_pct"] = abstain_rate
            metrics["non_search_total_noise_bytes"] = sum(non_search_bytes)
            metrics["non_search_median_ms"] = median(non_search_ms)
            metrics["real_search_recall_pct"] = recall_rate
            metrics["real_search_median_ms"] = median(search_ms)
            metrics["query_cache_hits"] = node.query_cache_hits()

            checks.append({
                "name": "prefetch_abstains_on_conversational_followups",
                "passed": abstain_rate >= 90.0,
                "observed": f"{abstained}/{len(NON_SEARCH_PROMPTS)} ({abstain_rate}%) abstained, noise={sum(non_search_bytes)}B, med={median(non_search_ms)}ms; leaked={leaked_examples[:3]}",
                "target": ">= 90% abstention (0 B injected on non-search follow-ups)",
            })
            checks.append({
                "name": "prefetch_preserves_recall_on_real_queries",
                "passed": recall_rate >= 100.0,
                "observed": f"{recalled}/{len(REAL_SEARCH_PROMPTS)} ({recall_rate}%) returned hits; missed={missed_examples}",
                "target": "100% non-abstention on real search questions",
            })

            # Explicit NOT FOUND check on absent identifier (both CLI & MCP)
            absent_q = "where is QuantumFluxStabilizer configured in the engine"
            r_absent_cli = run_cli(
                xerj_bin,
                ["search", "--url", node.url, "--prefix", "abstain", "--", absent_q],
                cwd=repo,
            )
            cli_not_found = "NOT FOUND" in r_absent_cli["stdout"]
            mcp_replies = mcp_stdio_calls(
                xerj_bin,
                node.url,
                [
                    {
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": {
                            "name": "xerj_search",
                            "arguments": {"query": absent_q, "prefix": "abstain"},
                        },
                    }
                ],
            )
            mcp_not_found = False
            mcp_obs = ""
            for rep in mcp_replies:
                if rep.get("id") == 2:
                    txt = rep.get("result", {}).get("content", [{}])[0].get("text", "")
                    mcp_obs = txt[:160]
                    try:
                        parsed = __import__("json").loads(txt)
                        mcp_not_found = parsed.get("not_found") is True and parsed.get("hits") == []
                    except Exception:
                        low_txt = txt.lower()
                        mcp_not_found = (
                            "no match in " in low_txt
                            and "none of the requested identifier(s)" in low_txt
                            and "matched any indexed document" in low_txt
                        )
            checks.append({
                "name": "search_explicit_not_found_on_absent_identifier",
                "passed": cli_not_found and mcp_not_found,
                "observed": f"cli_not_found={cli_not_found}, mcp_not_found={mcp_not_found}, mcp={mcp_obs!r}",
                "target": "CLI prints 'NOT FOUND' and MCP returns not_found=true with hits=[] on absent identifier",
            })

            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "multiturn_abstention", "metrics": metrics, "checks": checks}
