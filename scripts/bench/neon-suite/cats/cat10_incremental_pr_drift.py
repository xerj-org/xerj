"""Category 10: Incremental Re-Index, Deleted-File Purge & Dirty PR Working-Tree Drift.

Covers operational field reports on stale indexes, incremental refreshes, and
uncommitted PR branch edits:
1. Adding a new file and re-running `xerj autoindex --fresh` surfaces the new symbol.
2. Deleting a file and re-running `xerj autoindex --fresh` purges ghost hits.
3. Unchanged re-run keeps document count invariant (zero duplicates).
4. Uncommitted dirty working-tree edits (not yet reindexed) are still visible via
   `xerj prefetch` disk floor instead of blinding the agent.
"""

from __future__ import annotations

import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, http_json, run_cli


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-inc-"))
    try:
        repo = tmp / "repo"
        (repo / "src").mkdir(parents=True)
        (repo / "src" / "billing.rs").write_text(
            "pub fn charge_invoice(cents: u64) -> u64 { cents }\n", encoding="utf-8"
        )
        (repo / "src" / "legacy_removed.rs").write_text(
            "pub fn ghost_legacy_symbol_xyz() -> bool { true }\n", encoding="utf-8"
        )
        for cmd in [
            ["git", "init", "-q"],
            ["git", "config", "user.email", "bench@example.com"],
            ["git", "config", "user.name", "Bench"],
            ["git", "add", "."],
            ["git", "commit", "-q", "-m", "c0"],
        ]:
            subprocess.run(cmd, cwd=str(repo), check=True)

        state_dir = tmp / "state"
        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ai0 = run_cli(
                xerj_bin,
                ["autoindex", str(repo), "--url", node.url, "--prefix", "incbench", "--state-dir", str(state_dir), "--no-graph", "--yes"],
                timeout=60.0,
            )
            assert ai0["rc"] in (0, 3), f"initial autoindex failed: {ai0['stderr']}"

            # C1: add a new file and re-index
            (repo / "src" / "pr_delivery.rs").write_text(
                "pub fn import_pr_delivery_version(v: u32) -> u32 { v + 1 }\n", encoding="utf-8"
            )
            ai1 = run_cli(
                xerj_bin,
                ["autoindex", str(repo), "--url", node.url, "--prefix", "incbench", "--state-dir", str(state_dir), "--no-graph", "--yes"],
                timeout=60.0,
            )
            metrics["inc_reindex_ms"] = ai1["ms"]
            r_add = run_cli(xerj_bin, ["def", "--url", node.url, "--prefix", "incbench", "import_pr_delivery_version"])
            checks.append({
                "name": "inc_added_file_surfaces_after_reindex",
                "passed": "pr_delivery.rs" in r_add["stdout"],
                "observed": f"found={'pr_delivery.rs' in r_add['stdout']}, rc={ai1['rc']}, reindex_ms={ai1['ms']}",
                "target": "added file symbol resolves immediately after reindex",
            })

            # C2: delete legacy file and re-index -> 0 ghost hits
            (repo / "src" / "legacy_removed.rs").unlink()
            ai2 = run_cli(
                xerj_bin,
                ["autoindex", str(repo), "--url", node.url, "--prefix", "incbench", "--state-dir", str(state_dir), "--no-graph", "--yes"],
                timeout=60.0,
            )
            r_ghost = run_cli(
                xerj_bin,
                ["search", "--url", node.url, "--prefix", "incbench", "ghost_legacy_symbol_xyz"],
                cwd=repo,
            )
            no_ghost = "legacy_removed.rs" not in r_ghost["stdout"]
            checks.append({
                "name": "inc_deleted_file_purged_no_ghost_hits",
                "passed": ai2["rc"] in (0, 3) and no_ghost,
                "observed": f"ai2_rc={ai2['rc']}, no_ghost={no_ghost}, search_rc={r_ghost['rc']}",
                "target": "deleted file produces zero ghost hits after reindex",
            })

            # Unchanged rerun keeps doc count invariant
            _, c_before, _, _ = http_json(f"{node.url}/incbench-*/_count")
            ai3 = run_cli(
                xerj_bin,
                ["autoindex", str(repo), "--url", node.url, "--prefix", "incbench", "--state-dir", str(state_dir), "--no-graph", "--yes"],
                timeout=60.0,
            )
            _, c_after, _, _ = http_json(f"{node.url}/incbench-*/_count")
            cnt_before = c_before.get("count", -1)
            cnt_after = c_after.get("count", -2)
            metrics["inc_unchanged_rerun_ms"] = ai3["ms"]
            checks.append({
                "name": "inc_unchanged_rerun_no_duplicate_docs",
                "passed": cnt_before > 0 and cnt_before == cnt_after,
                "observed": f"before={cnt_before}, after={cnt_after}, ms={ai3['ms']}",
                "target": "unchanged rerun keeps doc count invariant (0 duplicates)",
            })

            # Dirty uncommitted working-tree edit (not reindexed!) visible via prefetch disk floor
            (repo / "src" / "billing.rs").write_text(
                "pub fn charge_invoice(cents: u64) -> u64 { cents }\n"
                "pub fn dirty_uncommitted_pr_probe() -> u32 { 42 }\n",
                encoding="utf-8",
            )
            r_dirty = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "incbench", "--", "dirty_uncommitted_pr_probe"],
                cwd=repo,
            )
            checks.append({
                "name": "inc_dirty_pr_uncommitted_edit_visible_via_prefetch",
                "passed": "dirty_uncommitted_pr_probe" in r_dirty["stdout"],
                "observed": f"visible={'dirty_uncommitted_pr_probe' in r_dirty['stdout']}, ms={r_dirty['ms']}",
                "target": "uncommitted working-tree symbol surfaced via prefetch disk floor",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "incremental_pr_drift", "metrics": metrics, "checks": checks}
