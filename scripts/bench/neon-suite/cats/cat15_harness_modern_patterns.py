"""Category 15: Modern 2026 Harness Patterns (UC-24..UC-28, UC-37, UC-39, UC-40).

Validates modern coding-agent harness primitives cold:
  1. Parallel Git worktree prefix isolation, collision refusal on shared prefix,
     and safe `xerj autoindex remove --prefix <name> --yes`.
  2. Multi-agent swarm shared memory handoff (`/_memory/{swarm_ns}`).
  3. On-demand `SKILL.md` & `AGENTS.md` modular skill retrieval.
  4. Ordered `xerj batch-search` with independent abstentions & citations.
  5. Deterministic NL-to-DSL planner (`POST /_ask`) grounding + `422` refusal.
  6. Incident postmortem memory correlation alongside live error retrieval.
"""

from __future__ import annotations

import json
import shutil
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, http_json, run_cli


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-harness-"))
    try:
        wt_a = tmp / "wt-auth"
        wt_b = tmp / "wt-billing"
        (wt_a / "src").mkdir(parents=True, exist_ok=True)
        (wt_b / "src").mkdir(parents=True, exist_ok=True)
        (wt_a / "src" / "auth.rs").write_text("pub fn wt_a_auth_guard() -> bool { true }\n", encoding="utf-8")
        (wt_b / "src" / "billing.rs").write_text("pub fn wt_b_invoice_charge() -> u64 { 42 }\n", encoding="utf-8")

        # Modular skills & AGENTS.md repo
        skills_repo = tmp / "skills-repo"
        (skills_repo / "skills" / "db-migration").mkdir(parents=True, exist_ok=True)
        (skills_repo / "skills" / "k8s-deploy").mkdir(parents=True, exist_ok=True)
        (skills_repo / "skills" / "rust-perf").mkdir(parents=True, exist_ok=True)
        (skills_repo / "AGENTS.md").write_text("# Project Agent Rules\nAlways run cargo test before merge.\n", encoding="utf-8")
        (skills_repo / "skills" / "db-migration" / "SKILL.md").write_text(
            "# Zero-Downtime Postgres Column Migration\n"
            "Use expand-and-contract: add nullable column, backfill in batches, validate NOT NULL, then drop old column.\n",
            encoding="utf-8",
        )
        (skills_repo / "skills" / "k8s-deploy" / "SKILL.md").write_text(
            "# Kubernetes Canary Rollout\n"
            "Roll out 5% traffic via Argo Rollouts and check error budget before promoting.\n",
            encoding="utf-8",
        )
        (skills_repo / "skills" / "rust-perf" / "SKILL.md").write_text(
            "# Rust Flamegraph Profiling\n"
            "Use perf record with frame pointers and inspect hot allocations.\n",
            encoding="utf-8",
        )
        # Structured JSONL dataset for /_ask planner check
        (skills_repo / "incidents.jsonl").write_text(
            json.dumps({"service": "checkout", "severity": "critical", "region": "us-east", "msg": "pool exhausted"}) + "\n"
            + json.dumps({"service": "search", "severity": "info", "region": "eu-west", "msg": "healthy"}) + "\n",
            encoding="utf-8",
        )

        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            # --- Check 1: Parallel Git worktree isolation + collision refusal + safe remove ---
            r_a = run_cli(xerj_bin, ["autoindex", str(wt_a), "--url", node.url, "--prefix", "wta", "--no-graph", "--yes"], timeout=30.0)
            r_collide = run_cli(xerj_bin, ["autoindex", str(wt_b), "--url", node.url, "--prefix", "wta", "--no-graph", "--yes"], timeout=30.0)
            r_b = run_cli(xerj_bin, ["autoindex", str(wt_b), "--url", node.url, "--prefix", "wtb", "--no-graph", "--yes"], timeout=30.0)
            r_rm = run_cli(xerj_bin, ["autoindex", "remove", "--prefix", "wtb", "--url", node.url, "--yes"], timeout=30.0)
            r_a_still = run_cli(xerj_bin, ["search", "--url", node.url, "--prefix", "wta", "wt_a_auth_guard"])
            collide_refused = r_collide["rc"] != 0 and "--prefix" in (r_collide["stdout"] + r_collide["stderr"])
            checks.append({
                "name": "harness_worktree_prefix_isolation_and_collision_refusal",
                "passed": r_a["rc"] in (0, 3) and collide_refused and r_b["rc"] in (0, 3) and r_rm["rc"] == 0 and "wt_a_auth_guard" in r_a_still["stdout"],
                "observed": f"a_rc={r_a['rc']}, collide_refused={collide_refused}, b_rc={r_b['rc']}, rm_rc={r_rm['rc']}, a_intact={'wt_a_auth_guard' in r_a_still['stdout']}",
                "target": "shared prefix collision refused, separate --prefix isolated, remove drops only wtb while wta stays intact",
            })

            # --- Check 2: Multi-agent swarm shared memory handoff ---
            st_c, _, _, _ = http_json(
                f"{node.url}/_memory/swarm-42",
                method="POST",
                body={"id": "coord-contract", "text": "Swarm contract: Worker-1 owns parser, Worker-2 owns serializer; wire format is v3.", "metadata": {"agent": "coordinator"}},
            )
            st_w1, _, _, _ = http_json(
                f"{node.url}/_memory/swarm-42",
                method="POST",
                body={"id": "w1-finding", "text": "Worker-1 finding: parser rejects trailing commas at src/parser.rs:142.", "metadata": {"agent": "worker-1"}},
            )
            st_rec, rec_body, _, _ = http_json(
                f"{node.url}/_memory/swarm-42/_recall",
                method="POST",
                body={"query": "wire format parser trailing commas", "k": 5},
            )
            rec_txt = json.dumps(rec_body)
            checks.append({
                "name": "harness_swarm_shared_memory_handoff",
                "passed": st_c in (200, 201) and st_w1 in (200, 201) and st_rec == 200 and "wire format is v3" in rec_txt and "src/parser.rs:142" in rec_txt,
                "observed": f"st={[st_c, st_w1, st_rec]}, both_recalled={'wire format is v3' in rec_txt and 'src/parser.rs:142' in rec_txt}",
                "target": "Worker-2 recalls both coordinator contract and Worker-1 finding from shared swarm namespace",
            })

            # --- Check 3: On-demand SKILL.md & AGENTS.md retrieval ---
            ai_sk = run_cli(xerj_bin, ["autoindex", str(skills_repo), "--url", node.url, "--prefix", "sk", "--no-graph", "--yes"], timeout=30.0)
            assert ai_sk["rc"] in (0, 3), f"skills autoindex failed: {ai_sk['stderr']}"
            r_sk = run_cli(xerj_bin, ["search", "--url", node.url, "--prefix", "sk", "zero downtime postgres column migration"])
            hit_lines = [
                l.strip()
                for l in r_sk["stdout"].splitlines()
                if l.strip()
                and not l.startswith("  ")
                and not l.startswith("also:")
                and "file(s) from " not in l
                and "result(s) from " not in l
                and not l.lower().startswith("hits ")
                and not l.lower().startswith("search ")
            ]
            cli_headers = [l for l in hit_lines if l.startswith("─── ")]
            top_skill = cli_headers[0] if cli_headers else (hit_lines[0] if hit_lines else "")
            checks.append({
                "name": "harness_on_demand_skills_and_agents_md_retrieval",
                "passed": "db-migration/SKILL.md" in top_skill,
                "observed": f"top_skill={top_skill!r}, ms={r_sk['ms']}",
                "target": "skills/db-migration/SKILL.md ranked #1 for postgres column migration query",
            })

            # --- Check 4: Ordered batch-search with independent abstention ---
            r_bs = run_cli(
                xerj_bin,
                ["batch-search", "--json", "--url", node.url, "--input", "-"],
                stdin_text=json.dumps({
                    "prefix": "sk",
                    "queries": [
                        {"key": "q1", "query": "Argo Rollouts canary"},
                        {"key": "q2", "query": "nonexistent_quantum_skill_xyz99"},
                        {"key": "q3", "query": "flamegraph perf record"},
                    ],
                }),
            )
            bs_ok = False
            try:
                bo = json.loads(r_bs["stdout"])
                items = bo.get("results", [])
                bs_ok = (
                    len(items) == 3
                    and [it.get("key") for it in items] == ["q1", "q2", "q3"]
                    and "k8s-deploy/SKILL.md" in json.dumps(items[0])
                    and items[1].get("status") == "abstain"
                    and "rust-perf/SKILL.md" in json.dumps(items[2])
                )
            except Exception:
                pass
            checks.append({
                "name": "harness_batch_search_ordered_with_abstention",
                "passed": r_bs["rc"] == 0 and bs_ok,
                "observed": f"rc={r_bs['rc']}, ok={bs_ok}, ms={r_bs['ms']}",
                "target": "ordered 3-item batch returns k8s-deploy, empty abstention, rust-perf",
            })

            # --- Check 5: Deterministic /_ask planner grounding + 422 refusal ---
            _, cat_idx, _, _ = http_json(f"{node.url}/_cat/indices?format=json")
            inc_idx = next((r["index"] for r in (cat_idx if isinstance(cat_idx, list) else []) if r.get("index", "").startswith("sk-") and "docs" not in r.get("index", "")), "sk-incidents")
            st_ask_ok, ask_ok_body, _, _ = http_json(
                f"{node.url}/_ask",
                method="POST",
                body={"index": inc_idx, "prompt": "service checkout"},
            )
            st_ask_bad, _, _, _ = http_json(
                f"{node.url}/_ask",
                method="POST",
                body={"index": inc_idx, "prompt": "nonexistent_field_xyz foo_bar_baz"},
            )
            checks.append({
                "name": "harness_deterministic_planner_ask_and_422_refusal",
                "passed": st_ask_ok == 200 and "query" in ask_ok_body and st_ask_bad == 422,
                "observed": f"ok_status={st_ask_ok}, has_query={'query' in ask_ok_body}, bad_status={st_ask_bad}",
                "target": "/_ask returns 200 with validated query DSL on grounded prompt and 422 on ungroundable prompt",
            })

            # --- Check 6: Incident postmortem memory correlation ---
            http_json(
                f"{node.url}/_memory/ops-pm",
                method="POST",
                body={
                    "id": "pm-2026-08",
                    "text": "Postmortem 2026-08: checkout pool exhausted in us-east fixed by raising max_connections to 200 and restarting pgbouncer.",
                    "metadata": {"service": "checkout"},
                },
            )
            r_pm = run_cli(xerj_bin, ["memory", "recall", "ops-pm", "checkout pool exhausted fix", "--url", node.url])
            checks.append({
                "name": "harness_incident_postmortem_memory_correlation",
                "passed": r_pm["rc"] == 0 and "pgbouncer" in r_pm["stdout"],
                "observed": f"rc={r_pm['rc']}, has_pgbouncer={'pgbouncer' in r_pm['stdout']}, ms={r_pm['ms']}",
                "target": "past checkout pool-exhausted postmortem (pgbouncer fix) recalled cleanly",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
    metrics["checks_total"] = len(checks)
    return {"category": "harness_modern_patterns", "metrics": metrics, "checks": checks}
