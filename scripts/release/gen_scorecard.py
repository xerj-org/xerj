#!/usr/bin/env python3
"""Generate the release-pinned accuracy, speed, and cost scorecard (#1802).

Aggregates measured numbers strictly from repository-visible benchmark artifacts
under `benchmarks/`, `scripts/bench/harness-eval/`, and `demo/playbooks/SCORECARD.md`
into `benchmarks/RELEASE_SCORECARD.md` and `benchmarks/RELEASE_SCORECARD.json`.

Strict honesty rules:
  1. Every measured cell cites the exact repository-relative source file it was
     read from.
  2. Zero fabricated or hardcoded numbers: if an expected artifact or field is
     absent, the cell explicitly renders as `unmeasured` (`status = "unmeasured"`,
     `value = None`).
  3. Losses are preserved verbatim alongside wins and ties.

Stdlib only (Python 3.9+), so CI and release workflows need no extra packages.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import statistics
import subprocess
import sys
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "release-scorecard-v1"

# Relative paths to each source artifact.
SRC_AGENTQUERY_LOCAL = "benchmarks/agentquery-bench/harness/xerj-rc108-run/results.json"
SRC_CITRUS_RUNS = "benchmarks/agentquery-bench/citrus-code-2026-11-24/runs.jsonl"
SRC_QUERY1_LATENCY = "benchmarks/query-1-2026-11/results/2026-11-06/latency.json"
SRC_BEIR_SCIFACT = "benchmarks/beir-hybrid/results/2026-09-20-rerank-full/scifact-full-run.json"
SRC_BEIR_NFCORPUS = "benchmarks/beir-hybrid/results/2026-09-20-rerank-full/nfcorpus-full-run.json"
SRC_BEIR_FIQA = "benchmarks/beir-hybrid/results/2026-09-20-rerank-full-fiqa/fiqa-full-run.json"
SRC_CALIBRATION_GATE = "benchmarks/decisions-calibration/results/2026-09-30-pairlevel-fiqa/gate.json"
SRC_HARNESS_MATRIX = "scripts/bench/harness-eval/results/release-16harness-10uc-matrix.json"
SRC_ES_SCORECARD = "demo/playbooks/SCORECARD.md"


def cell(value: Any, source: str | None, unit: str = "", note: str = "") -> dict[str, Any]:
    """Construct a provenance-pinned metric cell."""
    if value is None or source is None:
        return {
            "status": "unmeasured",
            "value": None,
            "unit": unit,
            "source": source,
            "note": note,
        }
    return {
        "status": "measured",
        "value": value,
        "unit": unit,
        "source": source,
        "note": note,
    }


def unmeasured(source: str | None = None, unit: str = "", note: str = "") -> dict[str, Any]:
    return cell(None, source, unit=unit, note=note)


def fmt_cell(c: dict[str, Any], fmt: str = "{}") -> str:
    if c.get("status") != "measured" or c.get("value") is None:
        return "unmeasured"
    return fmt.format(c["value"])


def read_json(repo_root: Path, rel: str) -> dict[str, Any] | None:
    p = repo_root / rel
    if not p.is_file():
        return None
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else None
    except (OSError, json.JSONDecodeError):
        return None


def detect_version(repo_root: Path, override: str | None) -> str:
    if override:
        return override.strip()
    cargo = repo_root / "engine" / "Cargo.toml"
    if cargo.is_file():
        m = re.search(r'^version\s*=\s*"([^"]+)"', cargo.read_text(encoding="utf-8"), re.M)
        if m:
            return f"v{m.group(1)}"
    return "unmeasured"


def detect_git_commit(repo_root: Path) -> str:
    try:
        out = subprocess.check_output(
            ["git", "rev-parse", "--short", "HEAD"],
            cwd=str(repo_root),
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        return out or "unmeasured"
    except (OSError, subprocess.SubprocessError):
        return "unmeasured"


def parse_agentquery_local(repo_root: Path) -> dict[str, Any]:
    src = SRC_AGENTQUERY_LOCAL
    data = read_json(repo_root, src)
    if not data:
        return {
            "status": "unmeasured",
            "source": src,
            "tasks_total": unmeasured(src),
            "grep_tool": unmeasured(src),
            "xerj_accuracy_pct": unmeasured(src, "%"),
            "grep_accuracy_pct": unmeasured(src, "%"),
            "xerj_tasks_accurate": unmeasured(src),
            "grep_tasks_accurate": unmeasured(src),
            "xerj_total_tokens": unmeasured(src, "est_tokens"),
            "grep_total_tokens": unmeasured(src, "est_tokens"),
            "token_savings_pct": unmeasured(src, "%"),
            "xerj_wall_ms_p50": unmeasured(src, "ms"),
            "xerj_wall_ms_p95": unmeasured(src, "ms"),
            "grep_wall_ms_p50": unmeasured(src, "ms"),
            "grep_wall_ms_p95": unmeasured(src, "ms"),
            "xerj_total_calls": unmeasured(src, "calls"),
            "grep_total_calls": unmeasured(src, "calls"),
            "token_head_to_head": unmeasured(src),
            "accuracy_head_to_head": unmeasured(src),
            "latency_head_to_head": unmeasured(src),
            "xerj_losses": [],
        }

    x = data.get("xerj", {})
    g = data.get("grep", {})
    losses = []
    for t in data.get("tasks", []):
        tid = t.get("task", {}).get("id")
        kind = t.get("task", {}).get("kind")
        if t.get("accuracy_winner") == "grep" or t.get("token_winner") == "grep":
            losses.append(
                {
                    "id": tid,
                    "kind": kind,
                    "accuracy_winner": t.get("accuracy_winner"),
                    "token_winner": t.get("token_winner"),
                    "latency_winner": t.get("latency_winner"),
                    "xerj_accurate": t.get("xerj", {}).get("hit_accurate"),
                    "grep_accurate": t.get("grep", {}).get("hit_accurate"),
                    "xerj_tokens": t.get("xerj", {}).get("est_tokens"),
                    "grep_tokens": t.get("grep", {}).get("est_tokens"),
                }
            )

    return {
        "status": "measured",
        "source": src,
        "tasks_total": cell(x.get("tasks_total"), src, "tasks"),
        "grep_tool": cell(data.get("grep_tool"), src),
        "xerj_accuracy_pct": cell(x.get("accuracy_pct"), src, "%"),
        "grep_accuracy_pct": cell(g.get("accuracy_pct"), src, "%"),
        "xerj_tasks_accurate": cell(x.get("tasks_accurate"), src, "tasks"),
        "grep_tasks_accurate": cell(g.get("tasks_accurate"), src, "tasks"),
        "xerj_total_tokens": cell(x.get("total_est_tokens"), src, "est_tokens"),
        "grep_total_tokens": cell(g.get("total_est_tokens"), src, "est_tokens"),
        "token_savings_pct": cell(data.get("token_savings_pct"), src, "%"),
        "xerj_wall_ms_p50": cell(x.get("wall_ms_p50"), src, "ms"),
        "xerj_wall_ms_p95": cell(x.get("wall_ms_p95"), src, "ms"),
        "grep_wall_ms_p50": cell(g.get("wall_ms_p50"), src, "ms"),
        "grep_wall_ms_p95": cell(g.get("wall_ms_p95"), src, "ms"),
        "xerj_total_calls": cell(x.get("total_calls"), src, "calls"),
        "grep_total_calls": cell(g.get("total_calls"), src, "calls"),
        "token_head_to_head": cell(data.get("token_head_to_head"), src),
        "accuracy_head_to_head": cell(data.get("accuracy_head_to_head"), src),
        "latency_head_to_head": cell(data.get("latency_head_to_head"), src),
        "xerj_losses": losses,
    }


def parse_citrus_agent_study(repo_root: Path) -> dict[str, Any]:
    src = SRC_CITRUS_RUNS
    p = repo_root / src
    if not p.is_file():
        return {
            "status": "unmeasured",
            "source": src,
            "arms": {},
            "guided_vs_baseline_token_change_pct": unmeasured(src, "%"),
            "free_vs_baseline_token_change_pct": unmeasured(src, "%"),
        }

    rows: list[dict[str, Any]] = []
    for line in p.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            continue

    if not rows:
        return {
            "status": "unmeasured",
            "source": src,
            "arms": {},
            "guided_vs_baseline_token_change_pct": unmeasured(src, "%"),
            "free_vs_baseline_token_change_pct": unmeasured(src, "%"),
        }

    by_arm: dict[str, list[dict[str, Any]]] = {}
    for r in rows:
        arm = r.get("arm")
        if arm:
            by_arm.setdefault(str(arm), []).append(r)

    def total_tokens(r: dict[str, Any]) -> int:
        return int(r.get("input_tokens") or 0) + int(r.get("output_tokens") or 0)

    arms_out: dict[str, Any] = {}
    for arm, items in sorted(by_arm.items()):
        n = len(items)
        correct = sum(1 for r in items if r.get("content_correct"))
        complete = [r for r in items if r.get("complete_usage")]
        toks = [total_tokens(r) for r in complete]
        secs = [float(r["seconds"]) for r in items if r.get("seconds") is not None]
        turns = sum(int(r.get("turns") or 0) for r in items)
        arms_out[arm] = {
            "runs": cell(n, src, "runs"),
            "content_correct": cell(correct, src, "runs"),
            "accuracy_pct": cell(round(correct / n * 100.0, 2) if n else None, src, "%"),
            "complete_usage_runs": cell(len(complete), src, "runs"),
            "median_total_tokens": cell(round(statistics.median(toks)) if toks else None, src, "tokens"),
            "total_turns": cell(turns, src, "turns"),
            "median_wall_s": cell(round(statistics.median(secs), 2) if secs else None, src, "s"),
        }

    # Matched-pair token comparison on complete correct answers.
    def paired_delta_pct(treat_arm: str, ref_arm: str) -> dict[str, Any]:
        ref_map = {
            (r["case"], r["repeat"]): total_tokens(r)
            for r in by_arm.get(ref_arm, [])
            if r.get("content_correct") and r.get("complete_usage")
        }
        treat_map = {
            (r["case"], r["repeat"]): total_tokens(r)
            for r in by_arm.get(treat_arm, [])
            if r.get("content_correct") and r.get("complete_usage")
        }
        shared = sorted(set(ref_map) & set(treat_map))
        if not shared:
            return unmeasured(src, "%")
        ref_sum = sum(ref_map[k] for k in shared)
        treat_sum = sum(treat_map[k] for k in shared)
        if ref_sum == 0:
            return unmeasured(src, "%")
        pct = round((treat_sum - ref_sum) / ref_sum * 100.0, 2)
        return cell(pct, src, "%", note=f"{len(shared)} matched correct pairs")

    return {
        "status": "measured",
        "source": src,
        "arms": arms_out,
        "guided_vs_baseline_token_change_pct": paired_delta_pct("guided", "baseline"),
        "free_vs_baseline_token_change_pct": paired_delta_pct("free_choice", "baseline"),
    }


def parse_full_file_llm_baseline(repo_root: Path) -> dict[str, Any]:
    src = SRC_QUERY1_LATENCY
    data = read_json(repo_root, src)
    if not data:
        return {
            "status": "unmeasured",
            "source": src,
            "full_store_llm_input_tokens_p50": unmeasured(src, "tokens"),
            "full_store_llm_api_ms_p50": unmeasured(src, "ms"),
            "full_store_llm_wall_ms_p50": unmeasured(src, "ms"),
            "rag_bm25_k10_input_tokens_p50": unmeasured(src, "tokens"),
            "rag_bm25_k10_api_ms_p50": unmeasured(src, "ms"),
            "rag_bm25_k10_wall_ms_p50": unmeasured(src, "ms"),
            "xerj_bm25_p50_ms": unmeasured(src, "ms"),
            "xerj_bm25_p95_ms": unmeasured(src, "ms"),
            "input_token_reduction_vs_full_store_x": unmeasured(src, "x"),
        }

    llm = data.get("llm_arms", {})
    full_arm = llm.get("opus_longctx_1q", {})
    rag_arm = llm.get("rag_bm25_k10", {})
    xbm25 = (
        data.get("retrieval_only", {})
        .get("xerj_bm25_5000_records", {})
        .get("queries", {})
        .get("match_cid_prefixed/pass1", {})
        .get("client_wall_ms", {})
    )

    full_in = full_arm.get("input_tokens", {}).get("p50")
    rag_in = rag_arm.get("input_tokens", {}).get("p50")
    ratio = round(full_in / rag_in, 2) if (full_in and rag_in) else None

    return {
        "status": "measured",
        "source": src,
        "full_store_llm_input_tokens_p50": cell(full_in, src, "tokens"),
        "full_store_llm_api_ms_p50": cell(full_arm.get("llm_api_ms", {}).get("p50"), src, "ms"),
        "full_store_llm_wall_ms_p50": cell(
            full_arm.get("claude_p_wall_ms", {}).get("p50"), src, "ms"
        ),
        "rag_bm25_k10_input_tokens_p50": cell(rag_in, src, "tokens"),
        "rag_bm25_k10_api_ms_p50": cell(rag_arm.get("llm_api_ms", {}).get("p50"), src, "ms"),
        "rag_bm25_k10_wall_ms_p50": cell(rag_arm.get("claude_p_wall_ms", {}).get("p50"), src, "ms"),
        "xerj_bm25_p50_ms": cell(xbm25.get("p50"), src, "ms"),
        "xerj_bm25_p95_ms": cell(xbm25.get("p95"), src, "ms"),
        "input_token_reduction_vs_full_store_x": cell(ratio, src, "x"),
    }


def parse_beir_rerank(repo_root: Path) -> list[dict[str, Any]]:
    datasets = [
        ("scifact", SRC_BEIR_SCIFACT),
        ("nfcorpus", SRC_BEIR_NFCORPUS),
        ("fiqa", SRC_BEIR_FIQA),
    ]
    out = []
    for name, src in datasets:
        d = read_json(repo_root, src)
        if not d:
            out.append(
                {
                    "dataset": name,
                    "status": "unmeasured",
                    "source": src,
                    "queries": unmeasured(src),
                    "bm25_ndcg10": unmeasured(src),
                    "rerank_ndcg10": unmeasured(src),
                    "wins": unmeasured(src),
                    "ties": unmeasured(src),
                    "losses": unmeasured(src),
                    "cost_usd": unmeasured(src, "USD"),
                    "wall_s_p50": unmeasured(src, "s"),
                    "wall_s_p95": unmeasured(src, "s"),
                    "raw_ece": unmeasured(src),
                }
            )
            continue
        out.append(
            {
                "dataset": d.get("dataset", name),
                "status": "measured",
                "source": src,
                "queries": cell(d.get("queries"), src, "queries"),
                "bm25_ndcg10": cell(d.get("bm25_ndcg10"), src, "nDCG@10"),
                "rerank_ndcg10": cell(d.get("jev_fixed_median_ndcg10"), src, "nDCG@10"),
                "wins": cell(d.get("wins"), src),
                "ties": cell(d.get("ties"), src),
                "losses": cell(d.get("losses"), src),
                "cost_usd": cell(d.get("cost_usd"), src, "USD"),
                "wall_s_p50": cell(d.get("wall_s_p50"), src, "s"),
                "wall_s_p95": cell(d.get("wall_s_p95"), src, "s"),
                "raw_ece": cell(d.get("calibration", {}).get("ece"), src, "ECE"),
            }
        )
    return out


def parse_calibration_gate(repo_root: Path) -> dict[str, Any]:
    src = SRC_CALIBRATION_GATE
    d = read_json(repo_root, src)
    if not d:
        return {
            "status": "unmeasured",
            "source": src,
            "pairs_total": unmeasured(src),
            "raw_held_out_ece": unmeasured(src, "ECE"),
            "isotonic_held_out_ece": unmeasured(src, "ECE"),
            "gate_threshold": unmeasured(src, "ECE"),
            "meets_gate": unmeasured(src),
        }
    return {
        "status": "measured",
        "source": src,
        "pairs_total": cell(d.get("pairs", {}).get("total"), src, "pairs"),
        "raw_held_out_ece": cell(d.get("raw", {}).get("held_out_ece_query_split"), src, "ECE"),
        "isotonic_held_out_ece": cell(
            d.get("isotonic_query_split", {}).get("held_out_ece"), src, "ECE"
        ),
        "gate_threshold": cell(d.get("gate_threshold"), src, "ECE"),
        "meets_gate": cell(d.get("isotonic_query_split", {}).get("meets_gate"), src),
    }


def parse_harness_matrix(repo_root: Path) -> dict[str, Any]:
    src = SRC_HARNESS_MATRIX
    d = read_json(repo_root, src)
    if not d:
        return {
            "status": "unmeasured",
            "source": src,
            "harnesses_tested": unmeasured(src),
            "all_passed": unmeasured(src),
            "raw_json_tokens": unmeasured(src, "o200k_base"),
            "cli_prose_tokens": unmeasured(src, "o200k_base"),
            "leant_default_tokens": unmeasured(src, "o200k_base"),
            "leant_vs_json_saved_pct": unmeasured(src, "%"),
            "leant_vs_prose_saved_pct": unmeasured(src, "%"),
        }
    uc = d.get("use_cases", {})
    totals = uc.get("totals", {})
    # Accept both LeanT (`leant_*`) and legacy LEANE (`leane_*`) keys for backward compatibility.
    leant_totals = totals.get("leant_default") or totals.get("leane_default") or {}
    vs_json = uc.get("leant_default_vs_raw_json_tok_saved_pct")
    if vs_json is None:
        vs_json = uc.get("leane_default_vs_raw_json_tok_saved_pct")
    vs_prose = uc.get("leant_default_vs_cli_prose_tok_saved_pct")
    if vs_prose is None:
        vs_prose = uc.get("leane_default_vs_cli_prose_tok_saved_pct")
    return {
        "status": "measured",
        "source": src,
        "harnesses_tested": cell(d.get("harnesses_tested"), src, "harnesses"),
        "all_passed": cell(d.get("all_passed"), src),
        "raw_json_tokens": cell(totals.get("json", {}).get("o200k_base"), src, "o200k_base"),
        "cli_prose_tokens": cell(totals.get("text", {}).get("o200k_base"), src, "o200k_base"),
        "leant_default_tokens": cell(
            leant_totals.get("o200k_base"), src, "o200k_base"
        ),
        "leant_vs_json_saved_pct": cell(vs_json, src, "%"),
        "leant_vs_prose_saved_pct": cell(vs_prose, src, "%"),
    }


def parse_es_scorecard(repo_root: Path) -> dict[str, Any]:
    src = SRC_ES_SCORECARD
    p = repo_root / src
    if not p.is_file():
        return {
            "status": "unmeasured",
            "source": src,
            "wins": unmeasured(src),
            "ties": unmeasured(src),
            "losses": unmeasured(src),
            "na": unmeasured(src),
            "ingest_docs_per_sec_xerj": unmeasured(src, "docs/s"),
            "ingest_docs_per_sec_es": unmeasured(src, "docs/s"),
            "knn_p50_ms_xerj": unmeasured(src, "ms"),
            "knn_p50_ms_es": unmeasured(src, "ms"),
            "knn_recall_at_10_xerj": unmeasured(src),
            "knn_recall_at_10_es": unmeasured(src),
            "index_size_xerj": unmeasured(src),
            "index_size_es": unmeasured(src),
            "loss_rows": [],
        }

    text = p.read_text(encoding="utf-8")
    wins = ties = losses = na = 0
    ingest_x = ingest_e = knn_x = knn_e = recall_x = recall_e = size_x = size_e = None
    loss_rows: list[dict[str, str]] = []

    for line in text.splitlines():
        if not line.startswith("|"):
            continue
        cols = [c.strip() for c in line.strip().strip("|").split("|")]
        if len(cols) != 5 or cols[0] in ("dimension", "---"):
            continue
        dim, xv, ev, ratio, verdict = cols
        if verdict == "WIN":
            wins += 1
        elif verdict == "TIE":
            ties += 1
        elif verdict == "LOSE":
            losses += 1
            loss_rows.append(
                {"dimension": dim, "xerj": xv, "es": ev, "ratio": ratio, "verdict": verdict}
            )
        elif verdict == "N/A":
            na += 1

        if dim.startswith("ingest 100k"):
            ingest_x, ingest_e = xv, ev
        elif dim == "kNN k=10 (p50 ms)":
            knn_x, knn_e = xv, ev
        elif dim == "kNN recall@10":
            recall_x, recall_e = xv or None, ev or None
        elif dim == "index on-disk size":
            size_x, size_e = xv, ev

    total = wins + ties + losses + na
    if total == 0:
        return {
            "status": "unmeasured",
            "source": src,
            "wins": unmeasured(src),
            "ties": unmeasured(src),
            "losses": unmeasured(src),
            "na": unmeasured(src),
            "ingest_docs_per_sec_xerj": unmeasured(src, "docs/s"),
            "ingest_docs_per_sec_es": unmeasured(src, "docs/s"),
            "knn_p50_ms_xerj": unmeasured(src, "ms"),
            "knn_p50_ms_es": unmeasured(src, "ms"),
            "knn_recall_at_10_xerj": unmeasured(src),
            "knn_recall_at_10_es": unmeasured(src),
            "index_size_xerj": unmeasured(src),
            "index_size_es": unmeasured(src),
            "loss_rows": [],
        }

    return {
        "status": "measured",
        "source": src,
        "wins": cell(wins, src),
        "ties": cell(ties, src),
        "losses": cell(losses, src),
        "na": cell(na, src),
        "ingest_docs_per_sec_xerj": cell(ingest_x, src, "docs/s"),
        "ingest_docs_per_sec_es": cell(ingest_e, src, "docs/s"),
        "knn_p50_ms_xerj": cell(knn_x, src, "ms"),
        "knn_p50_ms_es": cell(knn_e, src, "ms"),
        "knn_recall_at_10_xerj": cell(recall_x, src),
        "knn_recall_at_10_es": cell(recall_e, src),
        "index_size_xerj": cell(size_x, src),
        "index_size_es": cell(size_e, src),
        "loss_rows": loss_rows,
    }


def build_scorecard(repo_root: Path, version: str | None = None) -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "version": detect_version(repo_root, version),
        "git_commit": detect_git_commit(repo_root),
        "generated_at_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "honesty_policy": (
            "Every measured value traces to a repository-visible artifact; "
            "any missing artifact or field is explicitly reported as unmeasured; "
            "losses are preserved verbatim."
        ),
        "agentquery_bench_local": parse_agentquery_local(repo_root),
        "agentquery_bench_citrus": parse_citrus_agent_study(repo_root),
        "full_file_llm_baseline": parse_full_file_llm_baseline(repo_root),
        "beir_rerank": parse_beir_rerank(repo_root),
        "decisions_calibration": parse_calibration_gate(repo_root),
        "harness_matrix": parse_harness_matrix(repo_root),
        "engine_vs_elasticsearch": parse_es_scorecard(repo_root),
    }


def render_markdown(card: dict[str, Any]) -> str:
    lines: list[str] = []
    lines.append(f"# XERJ Release Scorecard — {card['version']}")
    lines.append("")
    lines.append(
        f"- **Release:** `{card['version']}` (commit `{card['git_commit']}`)"
    )
    lines.append(f"- **Generated (UTC):** `{card['generated_at_utc']}`")
    lines.append(f"- **Generator:** `scripts/release/gen_scorecard.py` (`{card['schema_version']}`)")
    lines.append(f"- **Honesty contract:** {card['honesty_policy']}")
    lines.append("")

    # 1. AgentQuery-Bench local A/B (#1787)
    aq = card["agentquery_bench_local"]
    lines.append("## 1. Agent Retrieval: XERJ vs `grep`/`rg` (AgentQuery-Bench `#1787`)")
    lines.append("")
    lines.append(f"Source: [`{aq['source']}`](../{aq['source']})")
    lines.append("")
    lines.append("| Metric | XERJ (Arm A) | grep/rg (Arm B) | Notes / Source |")
    lines.append("|---|---:|---:|---|")
    if aq["status"] == "measured":
        x_acc = f"{fmt_cell(aq['xerj_tasks_accurate'])}/{fmt_cell(aq['tasks_total'])} ({fmt_cell(aq['xerj_accuracy_pct'])}%)"
        g_acc = f"{fmt_cell(aq['grep_tasks_accurate'])}/{fmt_cell(aq['tasks_total'])} ({fmt_cell(aq['grep_accuracy_pct'])}%)"
        ah = aq["accuracy_head_to_head"]["value"] or {}
        th = aq["token_head_to_head"]["value"] or {}
        lh = aq["latency_head_to_head"]["value"] or {}
        lines.append(
            f"| Hit accuracy | {x_acc} | {g_acc} | "
            f"XERJ {ah.get('xerj_wins', 0)}W / {ah.get('ties', 0)}T / {ah.get('grep_wins', 0)}L |"
        )
        lines.append(
            f"| Total estimated tokens (`bytes / 4`) | {fmt_cell(aq['xerj_total_tokens'])} | "
            f"{fmt_cell(aq['grep_total_tokens'])} | "
            f"{fmt_cell(aq['token_savings_pct'], '{:+.2f}%')} saved "
            f"({th.get('xerj_wins', 0)}W / {th.get('ties', 0)}T / {th.get('grep_wins', 0)}L) |"
        )
        lines.append(
            f"| Command calls / turns | {fmt_cell(aq['xerj_total_calls'])} | "
            f"{fmt_cell(aq['grep_total_calls'])} | baseline tool: `{fmt_cell(aq['grep_tool'])}` |"
        )
        lines.append(
            f"| Wall latency p50 / p95 (ms) | "
            f"{fmt_cell(aq['xerj_wall_ms_p50'])} / {fmt_cell(aq['xerj_wall_ms_p95'])} | "
            f"{fmt_cell(aq['grep_wall_ms_p50'])} / {fmt_cell(aq['grep_wall_ms_p95'])} | "
            f"XERJ {lh.get('xerj_wins', 0)}W / {lh.get('ties', 0)}T / {lh.get('grep_wins', 0)}L |"
        )
    else:
        lines.append("| Hit accuracy | unmeasured | unmeasured | source file missing |")
        lines.append("| Total estimated tokens (`bytes / 4`) | unmeasured | unmeasured | source file missing |")
        lines.append("| Command calls / turns | unmeasured | unmeasured | source file missing |")
        lines.append("| Wall latency p50 / p95 (ms) | unmeasured | unmeasured | source file missing |")
    lines.append("")

    if aq.get("xerj_losses"):
        lines.append(
            f"Preserved XERJ task-level losses on accuracy or tokens ({len(aq['xerj_losses'])} task(s)):"
        )
        for loss in aq["xerj_losses"]:
            lines.append(
                f"- `{loss['id']}` (`{loss['kind']}`): acc_winner=`{loss['accuracy_winner']}`, "
                f"tok_winner=`{loss['token_winner']}` "
                f"(XERJ {loss['xerj_tokens']} tok vs grep {loss['grep_tokens']} tok)"
            )
        lines.append("")

    # 2. Citrus Code real coding-agent study
    citrus = card["agentquery_bench_citrus"]
    lines.append("## 2. End-to-End Coding Agent Study: XERJ vs Ripgrep (Citrus Code)")
    lines.append("")
    lines.append(f"Source: [`{citrus['source']}`](../{citrus['source']})")
    lines.append("")
    lines.append("| Arm | Content accuracy | Median total tokens | Total turns | Median wall (s) |")
    lines.append("|---|---:|---:|---:|---:|")
    if citrus["status"] == "measured":
        for arm_name in ("baseline", "free_choice", "guided"):
            a = citrus["arms"].get(arm_name)
            if not a:
                lines.append(f"| `{arm_name}` | unmeasured | unmeasured | unmeasured | unmeasured |")
            else:
                acc = f"{fmt_cell(a['content_correct'])}/{fmt_cell(a['runs'])} ({fmt_cell(a['accuracy_pct'])}%)"
                lines.append(
                    f"| `{arm_name}` | {acc} | {fmt_cell(a['median_total_tokens'])} | "
                    f"{fmt_cell(a['total_turns'])} | {fmt_cell(a['median_wall_s'])} |"
                )
        lines.append("")
        lines.append(
            f"- Matched-pair token change vs ripgrep baseline: "
            f"**guided {fmt_cell(citrus['guided_vs_baseline_token_change_pct'], '{:+.2f}%')}**, "
            f"**free choice {fmt_cell(citrus['free_vs_baseline_token_change_pct'], '{:+.2f}%')}**."
        )
    else:
        lines.append("| `baseline` | unmeasured | unmeasured | unmeasured | unmeasured |")
        lines.append("| `free_choice` | unmeasured | unmeasured | unmeasured | unmeasured |")
        lines.append("| `guided` | unmeasured | unmeasured | unmeasured | unmeasured |")
    lines.append("")

    # 3. Full-store LLM baseline vs Retrieval
    llm = card["full_file_llm_baseline"]
    lines.append("## 3. Full-Store LLM Baseline vs Retrieval")
    lines.append("")
    lines.append(f"Source: [`{llm['source']}`](../{llm['source']})")
    lines.append("")
    lines.append("| Arm | Input tokens (p50) | Latency p50 (ms) | Notes |")
    lines.append("|---|---:|---:|---|")
    lines.append(
        f"| Full-store LLM baseline (Opus 5.5, 1 q/call) | "
        f"{fmt_cell(llm['full_store_llm_input_tokens_p50'])} | "
        f"{fmt_cell(llm['full_store_llm_wall_ms_p50'])} (API {fmt_cell(llm['full_store_llm_api_ms_p50'])}) | "
        f"whole store pasted per question |"
    )
    lines.append(
        f"| BM25 top-10 + Opus 5.5 RAG | "
        f"{fmt_cell(llm['rag_bm25_k10_input_tokens_p50'])} | "
        f"{fmt_cell(llm['rag_bm25_k10_wall_ms_p50'])} (API {fmt_cell(llm['rag_bm25_k10_api_ms_p50'])}) | "
        f"{fmt_cell(llm['input_token_reduction_vs_full_store_x'], '{}×')} fewer input tokens vs full-store |"
    )
    lines.append(
        f"| XERJ BM25 `_search` retrieval only (5,000 records) | — | "
        f"{fmt_cell(llm['xerj_bm25_p50_ms'])} (p95 {fmt_cell(llm['xerj_bm25_p95_ms'])}) | "
        f"returns records, no LLM generation |"
    )
    lines.append("")

    # 4. BEIR Retrieval & Rerank Cost
    lines.append("## 4. Retrieval Quality & Rerank Cost (BEIR)")
    lines.append("")
    lines.append("| Dataset | Queries | BM25 nDCG@10 | Rerank nDCG@10 | W / T / L | Rerank cost (USD) | Wall p50 / p95 (s) | Raw ECE | Source |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---|")
    for row in card["beir_rerank"]:
        if row["status"] == "measured":
            wtl = f"{fmt_cell(row['wins'])}/{fmt_cell(row['ties'])}/{fmt_cell(row['losses'])}"
            wall = f"{fmt_cell(row['wall_s_p50'])} / {fmt_cell(row['wall_s_p95'])}"
            lines.append(
                f"| `{row['dataset']}` | {fmt_cell(row['queries'])} | "
                f"{fmt_cell(row['bm25_ndcg10'])} | {fmt_cell(row['rerank_ndcg10'])} | "
                f"{wtl} | ${fmt_cell(row['cost_usd'])} | {wall} | "
                f"{fmt_cell(row['raw_ece'])} | [`{row['source']}`](../{row['source']}) |"
            )
        else:
            lines.append(
                f"| `{row['dataset']}` | unmeasured | unmeasured | unmeasured | unmeasured | "
                f"unmeasured | unmeasured | unmeasured | `{row['source']}` |"
            )
    lines.append("")

    # 5. Calibration gate
    cal = card["decisions_calibration"]
    lines.append("## 5. Decision Calibration Gate (FiQA Pair-Level)")
    lines.append("")
    lines.append(f"Source: [`{cal['source']}`](../{cal['source']})")
    lines.append("")
    lines.append("| Metric | Value |")
    lines.append("|---|---:|")
    lines.append(f"| Total pairs | {fmt_cell(cal['pairs_total'])} |")
    lines.append(f"| Raw held-out ECE (query split) | {fmt_cell(cal['raw_held_out_ece'])} |")
    lines.append(f"| Isotonic held-out ECE (query split) | {fmt_cell(cal['isotonic_held_out_ece'])} |")
    lines.append(f"| Gate threshold | <= {fmt_cell(cal['gate_threshold'])} |")
    lines.append(f"| Meets gate | {fmt_cell(cal['meets_gate'])} |")
    lines.append("")

    # 6. Multi-harness & wire efficiency
    hm = card["harness_matrix"]
    lines.append("## 6. Multi-Harness Compatibility & Wire Token Efficiency")
    lines.append("")
    lines.append(f"Source: [`{hm['source']}`](../{hm['source']})")
    lines.append("")
    lines.append("| Metric | Value |")
    lines.append("|---|---:|")
    lines.append(f"| Harnesses tested | {fmt_cell(hm['harnesses_tested'])} |")
    lines.append(f"| All passed | {fmt_cell(hm['all_passed'])} |")
    lines.append(f"| Raw JSON tokens (`o200k_base`) | {fmt_cell(hm['raw_json_tokens'])} |")
    lines.append(f"| CLI prose tokens (`o200k_base`) | {fmt_cell(hm['cli_prose_tokens'])} |")
    leant_tok = hm.get("leant_default_tokens") or hm.get("leane_default_tokens")
    leant_vs_json = hm.get("leant_vs_json_saved_pct") or hm.get("leane_vs_json_saved_pct")
    leant_vs_prose = hm.get("leant_vs_prose_saved_pct") or hm.get("leane_vs_prose_saved_pct")
    lines.append(f"| LeanT default tokens (`o200k_base`) | {fmt_cell(leant_tok)} |")
    lines.append(f"| LeanT savings vs raw JSON | {fmt_cell(leant_vs_json, '{}%')} |")
    lines.append(f"| LeanT savings vs CLI prose | {fmt_cell(leant_vs_prose, '{}%')} |")
    lines.append("")

    # 7. Engine vs Elasticsearch 8.13.4
    es = card["engine_vs_elasticsearch"]
    lines.append("## 7. Engine Speed & Footprint vs Elasticsearch 8.13.4")
    lines.append("")
    lines.append(f"Source: [`{es['source']}`](../{es['source']})")
    lines.append("")
    lines.append("| Metric | XERJ | Elasticsearch 8.13.4 |")
    lines.append("|---|---:|---:|")
    if es["status"] == "measured":
        lines.append(
            f"| Scorecard summary (W / T / L / N/A) | "
            f"{fmt_cell(es['wins'])}W / {fmt_cell(es['ties'])}T / {fmt_cell(es['losses'])}L / {fmt_cell(es['na'])} N/A | — |"
        )
        lines.append(
            f"| Ingest 100k × c1 (docs/s) | {fmt_cell(es['ingest_docs_per_sec_xerj'])} | "
            f"{fmt_cell(es['ingest_docs_per_sec_es'])} |"
        )
        lines.append(
            f"| kNN k=10 (p50 ms) | {fmt_cell(es['knn_p50_ms_xerj'])} | "
            f"{fmt_cell(es['knn_p50_ms_es'])} |"
        )
        lines.append(
            f"| kNN recall@10 | {fmt_cell(es['knn_recall_at_10_xerj'])} | "
            f"{fmt_cell(es.get('knn_recall_at_10_es', {}))} |"
        )
        lines.append(
            f"| Index on-disk size | {fmt_cell(es['index_size_xerj'])} | "
            f"{fmt_cell(es['index_size_es'])} |"
        )
    else:
        lines.append("| Scorecard summary | unmeasured | unmeasured |")
        lines.append("| Ingest 100k × c1 (docs/s) | unmeasured | unmeasured |")
        lines.append("| kNN k=10 (p50 ms) | unmeasured | unmeasured |")
        lines.append("| kNN recall@10 | unmeasured | unmeasured |")
        lines.append("| Index on-disk size | unmeasured | unmeasured |")
    lines.append("")

    if es.get("loss_rows"):
        lines.append(f"Documented engine losses ({len(es['loss_rows'])} cell(s), preserved verbatim):")
        for lr in es["loss_rows"]:
            lines.append(
                f"- `{lr['dimension']}`: XERJ `{lr['xerj']}` vs ES `{lr['es']}` (`{lr['ratio']}`, `LOSE`)"
            )
        lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate release-pinned accuracy, speed, and cost scorecard (#1802)"
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parents[2],
        help="Repository root directory",
    )
    parser.add_argument(
        "--version",
        type=str,
        default=None,
        help="Release version tag (defaults to engine/Cargo.toml workspace version)",
    )
    parser.add_argument(
        "--out-md",
        type=Path,
        default=None,
        help="Output Markdown path (default: <repo-root>/benchmarks/RELEASE_SCORECARD.md)",
    )
    parser.add_argument(
        "--out-json",
        type=Path,
        default=None,
        help="Output JSON path (default: <repo-root>/benchmarks/RELEASE_SCORECARD.json)",
    )
    args = parser.parse_args(argv)

    repo_root = args.repo_root.resolve()
    out_md = args.out_md or (repo_root / "benchmarks" / "RELEASE_SCORECARD.md")
    out_json = args.out_json or (repo_root / "benchmarks" / "RELEASE_SCORECARD.json")

    card = build_scorecard(repo_root, version=args.version)
    md = render_markdown(card)

    out_md.parent.mkdir(parents=True, exist_ok=True)
    out_json.parent.mkdir(parents=True, exist_ok=True)
    out_md.write_text(md, encoding="utf-8")
    out_json.write_text(json.dumps(card, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {out_md} and {out_json} (version={card['version']})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
