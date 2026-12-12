"""Category 13: From-Scratch / Greenfield Multi-Session Coding (UC-06..UC-10).

Simulates a realistic 3-session greenfield build where each new agent session
wakes up with ZERO conversation history and relies on XERJ as:
  - multi-session architecture memory & progress tracker (`/_memory/{ns}`)
  - Stage-0 zero-wait code search on freshly written files
  - live dirty-working-tree overlay before reindex
  - decision supersession (`v1 -> v2`) & pre/post context-compaction checkpointing
"""

from __future__ import annotations

import json
import shutil
import tempfile
import time
from pathlib import Path
from typing import Any

from common import ThrowawayNode, http_json, run_cli


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-greenfield-"))
    proj = tmp / "greenfield-app"
    proj.mkdir(parents=True, exist_ok=True)
    try:
        # --- Session 1 (Initializer): 0 files -> scaffold + architecture memory + checkpoint ---
        (proj / "src").mkdir(parents=True, exist_ok=True)
        (proj / "src" / "auth.rs").write_text(
            "//! Session 1 auth bootstrap.\n"
            "pub fn init_session_token_issuer(secret: &str) -> usize {\n"
            "    secret.len()\n"
            "}\n",
            encoding="utf-8",
        )
        (proj / "roadmap.json").write_text(
            json.dumps({
                "active_phase": "phase-1-auth",
                "completed": ["scaffold"],
                "next": "implement JWT verification in src/auth.rs",
            }, indent=2),
            encoding="utf-8",
        )

        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ns = "gfproj"
            # Store Session-1 architecture decision, rejected approach, and active checkpoint
            st1, _, _, _ = http_json(
                f"{node.url}/_memory/{ns}",
                method="POST",
                body={
                    "id": "arch-db-v1",
                    "text": "Architecture Decision v1: Use SQLite embedded database for local prototyping.",
                    "metadata": {"type": "decision", "status": "active", "session": 1},
                },
            )
            st2, _, _, _ = http_json(
                f"{node.url}/_memory/{ns}",
                method="POST",
                body={
                    "id": "rejected-orm",
                    "text": "Rejected Approach: Do NOT use Diesel ORM due to compile-time macro friction; use raw sqlx queries.",
                    "metadata": {"type": "rejected", "session": 1},
                },
            )
            st3, _, _, _ = http_json(
                f"{node.url}/_memory/{ns}",
                method="POST",
                body={
                    "id": "checkpoint-active",
                    "text": "Progress Checkpoint: active_phase=phase-1-auth; completed=scaffold; next=implement JWT verification in src/auth.rs.",
                    "metadata": {"type": "checkpoint", "session": 1},
                },
            )
            checks.append({
                "name": "greenfield_s1_initializer_stores_decisions_and_checkpoint",
                "passed": st1 in (200, 201) and st2 in (200, 201) and st3 in (200, 201),
                "observed": f"statuses={[st1, st2, st3]}",
                "target": "all 3 Session-1 memory writes succeed (200/201)",
            })

            # --- Session 2 (Worker cold resume): recall tracker/rejected + Stage-0 unindexed search ---
            r_resume = run_cli(
                xerj_bin,
                ["prefetch", "--memory", ns, "--url", node.url, "what is the active phase and next task in progress checkpoint"],
            )
            r_rej = run_cli(
                xerj_bin,
                ["memory", "recall", ns, "why did we reject Diesel ORM", "--url", node.url],
            )
            metrics["s2_resume_ms"] = r_resume["ms"]
            checks.append({
                "name": "greenfield_s2_cold_resume_recalls_checkpoint_and_rejected_approach",
                "passed": "phase-1-auth" in r_resume["stdout"] and "Diesel" in r_rej["stdout"],
                "observed": f"has_phase1={'phase-1-auth' in r_resume['stdout']}, has_rejected={'Diesel' in r_rej['stdout']}, ms={r_resume['ms']}",
                "target": "Session 2 cold resume recalls active_phase=phase-1-auth and rejected Diesel ORM",
            })

            # Stage-0 zero-wait search BEFORE any autoindex
            r_stage0 = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "gfcode", "init_session_token_issuer"],
                cwd=proj,
            )
            metrics["s2_stage0_ms"] = r_stage0["ms"]
            checks.append({
                "name": "greenfield_s2_stage0_searches_unindexed_code_under_150ms",
                "passed": "init_session_token_issuer" in r_stage0["stdout"] and r_stage0["ms"] <= 150,
                "observed": f"hit={'init_session_token_issuer' in r_stage0['stdout']}, ms={r_stage0['ms']}, bytes={r_stage0['bytes']}",
                "target": "Stage-0 finds freshly written fn in <= 150 ms with 0 s upfront autoindex",
            })

            # Now index the growing greenfield repo, then add a dirty uncommitted Session-2 function
            ai = run_cli(
                xerj_bin,
                ["autoindex", str(proj), "--url", node.url, "--prefix", "gfcode", "--no-graph", "--yes"],
                timeout=60.0,
            )
            assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"
            with (proj / "src" / "auth.rs").open("a", encoding="utf-8") as f:
                f.write("\npub fn session2_verify_jwt_claims(tok: &str) -> bool { tok.starts_with(\"eyJ\") }\n")
            r_dirty = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "gfcode", "session2_verify_jwt_claims"],
                cwd=proj,
            )
            checks.append({
                "name": "greenfield_s2_dirty_edit_visible_without_reindex",
                "passed": "session2_verify_jwt_claims" in r_dirty["stdout"],
                "observed": f"visible={'session2_verify_jwt_claims' in r_dirty['stdout']}, ms={r_dirty['ms']}",
                "target": "new Session-2 fn visible immediately via live disk floor without reindexing",
            })

            # --- Session 3 (Pivot + Compaction Checkpoint Recovery): v2 supersedes v1 + upsert checkpoint ---
            time.sleep(1.1)
            st_v2, _, _, _ = http_json(
                f"{node.url}/_memory/{ns}",
                method="POST",
                body={
                    "id": "arch-db-v2",
                    "text": "Architecture Decision v2 (supersedes arch-db-v1): Migrate database from SQLite to PostgreSQL 16 with sqlx connection pooling.",
                    "metadata": {"type": "decision", "status": "active", "supersedes": "arch-db-v1", "session": 3},
                },
            )
            st_up, up_body, _, _ = http_json(
                f"{node.url}/_memory/{ns}",
                method="POST",
                body={
                    "id": "checkpoint-active",
                    "text": "Progress Checkpoint: active_phase=phase-2-payments; completed=scaffold,phase-1-auth; next=implement Stripe webhook signature check.",
                    "metadata": {"type": "checkpoint", "session": 3},
                },
            )
            r_db = run_cli(
                xerj_bin,
                ["prefetch", "--memory", ns, "--url", node.url, "what database architecture decision are we using?"],
            )
            r_ckpt = run_cli(
                xerj_bin,
                ["prefetch", "--memory", ns, "--url", node.url, "what is the current progress checkpoint and next task?"],
            )
            r_chat = run_cli(
                xerj_bin,
                ["prefetch", "--memory", ns, "--url", node.url, "looks good, run cargo test"],
            )
            v2_pos = r_db["stdout"].find("PostgreSQL 16")
            v1_pos = r_db["stdout"].find("SQLite embedded")
            v2_wins = v2_pos != -1 and (v1_pos == -1 or v2_pos < v1_pos)
            ckpt_ok = (
                st_up == 200
                and up_body.get("created") is False
                and "phase-2-payments" in r_ckpt["stdout"]
                and "phase-1-auth; completed=scaffold; next=" not in r_ckpt["stdout"]
            )
            checks.append({
                "name": "greenfield_s3_decision_supersession_and_compaction_checkpoint_upsert",
                "passed": st_v2 in (200, 201) and v2_wins and ckpt_ok and r_chat["bytes"] == 0,
                "observed": f"v2_wins={v2_wins}, ckpt_upsert_ok={ckpt_ok}, followup_bytes={r_chat['bytes']}",
                "target": "arch-db-v2 ranks above v1, checkpoint-active upserts cleanly to phase-2-payments, follow-up=0 B",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
    metrics["checks_total"] = len(checks)
    return {"category": "greenfield_multisession", "metrics": metrics, "checks": checks}
