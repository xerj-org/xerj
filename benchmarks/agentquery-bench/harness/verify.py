#!/usr/bin/env python3
"""Offline verifier for AgentQuery-Bench (`xerj bench agent`) runs (#1787).

Checks that a `results.json` file produced by `xerj bench agent` is internally
consistent, matches the task manifest when supplied, computes tokens strictly
as `payload_bytes // 4`, recomputes aggregate accuracy/token/latency statistics
(including p50/p95), and never drops losses from head-to-head counts.

Usage:
    python3 benchmarks/agentquery-bench/harness/verify.py \
        --results benchmarks/agentquery-bench/harness/xerj-rc108-run/results.json \
        --tasks benchmarks/agentquery-bench/harness/tasks.json
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from collections import Counter
from pathlib import Path
from typing import Any


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = max(0, min(len(s) - 1, math.ceil(len(s) * p) - 1))
    return round(s[idx], 2)


def approx_eq(a: float, b: float, tol: float = 0.02) -> bool:
    return abs(float(a) - float(b)) <= tol


def winner(task: dict[str, Any], metric: str) -> str | None:
    """Match compare_bool and compare_lower_better in bench_agent.rs."""
    if metric == "hit_accurate":
        x = task["xerj"].get(metric)
        g = task["grep"].get(metric)
        if not isinstance(x, bool) or not isinstance(g, bool):
            return None
        if x == g:
            return "tie"
        return "xerj" if x else "grep"
    x = float(task["xerj"][metric])
    g = float(task["grep"][metric])
    if abs(x - g) < 1e-9:
        return "tie"
    return "xerj" if x < g else "grep"


def reference_coverage(tasks: list[dict[str, Any]]) -> dict[str, Any] | None:
    """Recompute from files, before the runner rounds per-task recall."""
    refs = [
        t for t in tasks
        if t["task"]["kind"] == "reference" and t["task"].get("expected_files")
    ]
    if not refs:
        return None

    def normalize(path: str) -> str:
        path = path.replace("\\", "/").strip()
        while path.startswith("./"):
            path = path[2:]
        return path

    def percent(total: float) -> float:
        # Match Rust round2 for nonnegative percentages, including halfway values.
        return math.floor(total / len(refs) * 100 * 100 + 0.5) / 100

    result: dict[str, Any] = {"tasks": len(refs)}
    for arm in ("xerj", "grep"):
        full = 0
        recall = 0.0
        for t in refs:
            if t[arm].get("error") is not None:
                continue  # The failed task stays in the denominator.
            # The scorer normalizes each label before paths_match normalizes both sides.
            expected = [normalize(normalize(p)) for p in t["task"]["expected_files"]]
            found = [normalize(p) for p in t[arm]["matched_files"]]
            hits = sum(
                any(e == f or e.endswith("/" + f) or f.endswith("/" + e) for f in found)
                for e in expected
            )
            full += hits == len(expected)
            recall += hits / len(expected)
        result[arm] = {
            "fully_covered": full,
            "full_coverage_pct": percent(full),
            "mean_file_recall_pct": percent(recall),
        }
    return result


def verify(results_path: Path, tasks_path: Path | None = None) -> list[str]:
    errors: list[str] = []
    data: dict[str, Any] = json.loads(results_path.read_text(encoding="utf-8"))

    if data.get("schema_version") != "agentquery-bench-v1":
        errors.append(f"unexpected schema_version: {data.get('schema_version')!r}")

    tasks = data.get("tasks")
    if not isinstance(tasks, list) or not tasks:
        errors.append("results.json contains no task entries")
        return errors

    if tasks_path is not None:
        manifest = json.loads(tasks_path.read_text(encoding="utf-8"))
        expected_tasks = manifest["tasks"] if isinstance(manifest, dict) else manifest
        expected_ids = [t["id"] for t in expected_tasks]
        observed_ids = [t["task"]["id"] for t in tasks]
        if observed_ids != expected_ids:
            errors.append(
                f"task ID mismatch vs {tasks_path}: expected {expected_ids}, got {observed_ids}"
            )

    for arm in ("xerj", "grep"):
        agg = data.get(arm, {})
        items = [t[arm] for t in tasks]
        n = len(items)
        if agg.get("tasks_total") != n:
            errors.append(f"{arm}.tasks_total={agg.get('tasks_total')} != {n}")

        acc = sum(1 for r in items if r.get("hit_accurate"))
        if agg.get("tasks_accurate") != acc:
            errors.append(f"{arm}.tasks_accurate={agg.get('tasks_accurate')} != {acc}")

        exp_acc_pct = round(acc / n * 100.0, 2)
        if not approx_eq(agg.get("accuracy_pct", -1), exp_acc_pct):
            errors.append(f"{arm}.accuracy_pct={agg.get('accuracy_pct')} != {exp_acc_pct}")

        tot_bytes = sum(int(r["payload_bytes"]) for r in items)
        tot_tok = sum(int(r["est_tokens"]) for r in items)
        tot_calls = sum(int(r["calls"]) for r in items)

        for idx, r in enumerate(items):
            want_tok = int(r["payload_bytes"]) // 4
            if int(r["est_tokens"]) != want_tok:
                errors.append(
                    f"task[{idx}].{arm}.est_tokens={r['est_tokens']} != bytes//4 ({want_tok})"
                )

        if agg.get("total_payload_bytes") != tot_bytes:
            errors.append(f"{arm}.total_payload_bytes={agg.get('total_payload_bytes')} != {tot_bytes}")
        if agg.get("total_est_tokens") != tot_tok:
            errors.append(f"{arm}.total_est_tokens={agg.get('total_est_tokens')} != {tot_tok}")
        if agg.get("total_calls") != tot_calls:
            errors.append(f"{arm}.total_calls={agg.get('total_calls')} != {tot_calls}")

        walls = [float(r["wall_ms"]) for r in items]
        p50 = percentile(walls, 0.50)
        p95 = percentile(walls, 0.95)
        if not approx_eq(agg.get("wall_ms_p50", -1), p50):
            errors.append(f"{arm}.wall_ms_p50={agg.get('wall_ms_p50')} != {p50}")
        if not approx_eq(agg.get("wall_ms_p95", -1), p95):
            errors.append(f"{arm}.wall_ms_p95={agg.get('wall_ms_p95')} != {p95}")

    # Earlier agentquery-bench-v1 reports have no coverage block.
    if "reference_coverage" in data:
        actual = data["reference_coverage"]
        expected = reference_coverage(tasks)
        if not expected or not isinstance(actual, dict):
            errors.append("unexpected or invalid reference_coverage")
        else:
            if actual.get("tasks") != expected["tasks"]:
                errors.append(f"reference_coverage.tasks should be {expected['tasks']}")
            for arm in ("xerj", "grep"):
                if not isinstance(actual.get(arm), dict):
                    errors.append(f"missing or invalid reference_coverage.{arm}")
                    continue
                for field, want in expected[arm].items():
                    got = actual[arm].get(field)
                    if type(got) not in (int, float) or got != want:
                        errors.append(f"reference_coverage.{arm}.{field}={got} != {want:.2f}")

    # Check both the winner labels and the totals against the underlying measurements.
    for field, key, metric in (
        ("token_head_to_head", "token_winner", "est_tokens"),
        ("accuracy_head_to_head", "accuracy_winner", "hit_accurate"),
        ("latency_head_to_head", "latency_winner", "wall_ms"),
    ):
        h2h = data.get(field, {})
        counts = Counter()
        for idx, task in enumerate(tasks):
            expected_winner = winner(task, metric)
            if expected_winner is None:
                errors.append(f"task[{idx}]: hit_accurate must be a boolean for both arms")
                continue
            counts[expected_winner] += 1
            if task.get(key) != expected_winner:
                errors.append(f"task[{idx}].{key}={task.get(key)} != {expected_winner}")
        xw, gw, ti = counts["xerj"], counts["grep"], counts["tie"]
        if (h2h.get("xerj_wins"), h2h.get("grep_wins"), h2h.get("ties")) != (xw, gw, ti):
            errors.append(
                f"{field}={h2h} != expected (xerj={xw}, grep={gw}, ties={ti})"
            )

    grep_tok = data["grep"]["total_est_tokens"]
    xerj_tok = data["xerj"]["total_est_tokens"]
    exp_savings = round((grep_tok - xerj_tok) / grep_tok * 100.0, 2) if grep_tok > 0 else 0.0
    if not approx_eq(data.get("token_savings_pct", -999), exp_savings):
        errors.append(
            f"token_savings_pct={data.get('token_savings_pct')} != {exp_savings}"
        )

    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description="Verify AgentQuery-Bench results.json")
    parser.add_argument(
        "--results",
        type=Path,
        default=Path("benchmarks/agentquery-bench/harness/xerj-rc108-run/results.json"),
        help="Path to results.json produced by `xerj bench agent`",
    )
    parser.add_argument(
        "--tasks",
        type=Path,
        default=None,
        help="Optional tasks.json manifest to check task ordering and completeness",
    )
    args = parser.parse_args()

    errs = verify(args.results, args.tasks)
    if errs:
        for e in errs:
            print(f"FAIL: {e}", file=sys.stderr)
        return 1

    data = json.loads(args.results.read_text(encoding="utf-8"))
    x = data["xerj"]
    g = data["grep"]
    print(
        f"OK: verified {x['tasks_total']} tasks in {args.results}\n"
        f"  XERJ: acc {x['tasks_accurate']}/{x['tasks_total']} ({x['accuracy_pct']}%), "
        f"tokens {x['total_est_tokens']}, p50 {x['wall_ms_p50']} ms\n"
        f"  {data['grep_tool']}: acc {g['tasks_accurate']}/{g['tasks_total']} ({g['accuracy_pct']}%), "
        f"tokens {g['total_est_tokens']}, p50 {g['wall_ms_p50']} ms\n"
        f"  Token delta: {data['token_savings_pct']:+.2f}% "
        f"(W/T/L: {data['token_head_to_head']['xerj_wins']}/"
        f"{data['token_head_to_head']['ties']}/"
        f"{data['token_head_to_head']['grep_wins']})"
    )
    coverage = reference_coverage(data["tasks"])
    if coverage:
        for arm in ("xerj", "grep"):
            stats = coverage[arm]
            print(
                f"  {arm} references: full {stats['fully_covered']}/{coverage['tasks']} "
                f"({stats['full_coverage_pct']:.2f}%), mean file recall {stats['mean_file_recall_pct']:.2f}%"
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
