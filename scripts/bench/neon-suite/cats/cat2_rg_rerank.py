"""Category 2: Smart Default `xerj rg` Reranker & Exhaustive Correctness.

Validates `xerj rg` (zero-index mode, --no-index) directly against raw `grep -rn`:
1. Top-1 accuracy (real definition ranked ahead of comments, logs, word lists).
2. Byte reduction vs raw `grep -rn` on multi-match patterns.
3. No silent 4-20/file match truncation when `--budget 50000` is passed (C1/C2/C4 H2H pain point!).
4. Glob exclusion `-g '!sub/**'` actually excludes `<path>/sub/**` (B3 H2H pain point!).
5. Markdown vault adaptability: on a Markdown-dominant folder, docs are not buried under code class biases.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any

from common import median, run_cli
from fixtures import build_coding_repo, build_corp_second_brain


def _first_file(output: str) -> str:
    for line in output.splitlines():
        s = line.strip()
        if not s or s.startswith("[") or s.startswith("more ") or s.startswith("("):
            continue
        # xerj rg prints file path header line, or path:line
        if "/" in s or s.endswith((".rs", ".py", ".md", ".toml", ".json", ".txt", ".log")):
            cand = s.split(":", 1)[0].split()[0]
            if "/" in cand or "." in cand:
                return cand
    return ""


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-rg-"))
    try:
        repo = build_coding_repo(tmp / "repo")
        vault = build_corp_second_brain(tmp / "vault")

        # 1. Definition-first vs comments-only + logs + dissections.json
        r_def = run_cli(xerj_bin, ["rg", "--no-index", "enforce_cache_watermark", "."], cwd=repo)
        raw_grep = subprocess.run(
            ["grep", "-rn", "enforce_cache_watermark", "."],
            cwd=str(repo),
            capture_output=True,
            text=True,
        )
        raw_bytes = len(raw_grep.stdout.encode("utf-8"))
        first_f = _first_file(r_def["stdout"])
        top1_def = first_f.endswith("src/cache.rs")
        byte_savings_pct = round(100.0 * (1.0 - r_def["bytes"] / max(1, raw_bytes)), 1)

        metrics["rg_def_ms"] = r_def["ms"]
        metrics["rg_def_bytes"] = r_def["bytes"]
        metrics["raw_grep_bytes"] = raw_bytes
        metrics["rg_byte_savings_pct"] = byte_savings_pct
        checks.append({
            "name": "rg_ranks_definition_above_comments_and_logs",
            "passed": top1_def,
            "observed": f"first_file={first_f!r}, ms={r_def['ms']}, bytes={r_def['bytes']} vs raw grep {raw_bytes} ({byte_savings_pct:+.1f}% saved)",
            "target": "first_file == 'src/cache.rs' (definition above 24-line comments_only.rs & 30-line .log)",
        })

        # 2. Silent per-file truncation trap with large --budget (callers.rs has 45 matches!)
        r_exh = run_cli(xerj_bin, ["rg", "--no-index", "--budget", "50000", "caller_site_", "src/callers.rs"], cwd=repo)
        shown_callers = len(re.findall(r"caller_site_\d+", r_exh["stdout"]))
        metrics["rg_large_budget_shown_of_45"] = shown_callers
        checks.append({
            "name": "rg_large_budget_does_not_silently_cap_at_20",
            "passed": shown_callers >= 45,
            "observed": f"shown {shown_callers}/45 matches with --budget 50000 ({r_exh['bytes']} B)",
            "target": "45/45 matches shown when --budget 50000 easily fits them (~4 KB)",
        })

        # 3. Glob exclusion `-g '!sub/**'` when searching `<repo>/src` (B3 H2H pain point!)
        r_glob = run_cli(xerj_bin, ["rg", "--no-index", "-g", "!sub/**", "GLOB_TRAP_TOKEN", str(repo / "src")])
        leaked_sub = "ignored_target.rs" in r_glob["stdout"] or "GLOB_TRAP_VALUE_IN_SUB" in r_glob["stdout"]
        kept_root = "kept_target.rs" in r_glob["stdout"]
        checks.append({
            "name": "rg_relative_negated_glob_excludes_subdir",
            "passed": (not leaked_sub) and kept_root,
            "observed": f"leaked_sub={leaked_sub}, kept_root={kept_root}",
            "target": "leaked_sub=False, kept_root=True for `-g '!sub/**' <path>/src`",
        })

        # 4. Log & word-list demotion on multi-term pattern
        r_bench = run_cli(xerj_bin, ["rg", "--no-index", "-i", "-e", "hnsw", "-e", "benchmark", "."], cwd=repo)
        first_b = _first_file(r_bench["stdout"])
        checks.append({
            "name": "rg_demotes_wordlists_and_json_sponges",
            "passed": first_b.endswith("benches/all.rs"),
            "observed": f"first_file={first_b!r}",
            "target": "first_file == 'benches/all.rs' (above dissections.json & english_words.txt)",
        })

        # 5. Markdown vault ranking (no .jsonl noise beating canonical Markdown docs)
        r_vault = run_cli(xerj_bin, ["rg", "--no-index", "-i", "scorecard", "."], cwd=vault)
        first_v = _first_file(r_vault["stdout"])
        checks.append({
            "name": "rg_vault_ranks_markdown_above_raw_jsonl",
            "passed": first_v.endswith(("playbooks/SCORECARD.md", "README.md")),
            "observed": f"first_file={first_v!r}",
            "target": "SCORECARD.md or README.md above feedback/reddit_raw.jsonl",
        })

        # Latency aggregate across all 5 rg calls
        rg_ms = [r_def["ms"], r_exh["ms"], r_glob["ms"], r_bench["ms"], r_vault["ms"]]
        metrics["rg_median_ms"] = median(rg_ms)
        metrics["rg_max_ms"] = max(rg_ms)

        # Pass rate
        metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
        metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "rg_rerank", "metrics": metrics, "checks": checks}
