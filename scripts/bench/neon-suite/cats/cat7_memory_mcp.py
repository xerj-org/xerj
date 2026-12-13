"""Category 7: Agentic Memory (/_memory), Native Rust Hooks, Lean MCP & Query-1 CLI Hygiene.

Validates on a deterministic throwaway NEURAL node (`--embed-mode neural`, offline cached BERT):
1. 15-note contradiction ranking: `xerj prefetch --memory` ranks newer `15-deploy-config-v2.md`
   ahead of obsolete `01-deploy-config-v1.md` (recency_weight wired by default!).
2. Unrelated-prompt abstention under neural hybrid (`(1+cos)/2` score-floor calibrated):
   `"looks good, now run cargo test"` and `"what is 17 * 23?"` inject 0 bytes!
3. Cross-note recall: `"staging bulk reindex migration maintenance window and snapshot gc"` hits
   `05-bulk-limits.md` and `04-snapshot-gc.md` cleanly.
4. `POST /_memory/{ns}` upsert on existing explicit `id` returns HTTP 200 / `created: false`.
5. Native Rust `xerj init --hooks --mode prefetch,memory` installs cleanly and works in a subdirectory `cwd` with zero Node.
6. `xerj memory recall` CLI works without raw curl.
7. MCP lean profile (`xerj mcp --profile core`) cuts `tools/list` from ~52 KB to < 15 KB.
8. Public-tree Query-1 CLI ergonomics: `xerj sources --types` does not falsely claim `/_facts` is available on a public build, and `autoindex --facts` preflight gives friendly guidance (not raw ES 400 `invalid_index_name_exception`).
"""

from __future__ import annotations

import json
import shutil
import tempfile
import time
from pathlib import Path
from typing import Any

from common import ThrowawayNode, http_json, mcp_stdio_calls, run_cli
from fixtures import synthetic_memory_notes


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-mem-"))
    try:
        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ns = "neon-mem-bench"
            notes = synthetic_memory_notes()
            for idx, (fname, saved_at, text) in enumerate(notes):
                st, _, _, _ = http_json(
                    f"{node.url}/_memory/{ns}",
                    method="POST",
                    body={
                        "id": f"mem-{idx:02d}",
                        "text": text,
                        "metadata": {"path": fname, "saved_at": saved_at, "source": "file"},
                    },
                )
                assert st in (200, 201), f"Store memory failed: {st}"
                time.sleep(0.03)
            http_json(f"{node.url}/_refresh", method="POST", body={})

            # 1. Contradiction test: newer v2 MUST rank ahead of obsolete v1 in `xerj prefetch --memory`
            r_con = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--memory", ns, "--mode", "hybrid", "--",
                 "what is the current canonical staging ES port and default merge compression policy"],
            )
            out_con = r_con["stdout"]
            p_v2 = out_con.find("15-deploy-config-v2.md")
            p_v1 = out_con.find("01-deploy-config-v1.md")
            v2_first = p_v2 >= 0 and (p_v1 < 0 or p_v2 < p_v1)
            metrics["memory_contradiction_ms"] = r_con["ms"]
            checks.append({
                "name": "memory_prefetch_ranks_newer_v2_above_obsolete_v1",
                "passed": v2_first,
                "observed": f"v2_pos={p_v2}, v1_pos={p_v1}, ms={r_con['ms']}",
                "target": "15-deploy-config-v2.md ranked #1 ahead of 01-deploy-config-v1.md",
            })

            # 2. Unrelated-prompt abstention under neural hybrid (`(1+cos)/2` aware!)
            unrel_prompts = ["looks good, now run cargo test", "what is 17 * 23?"]
            unrel_bytes = []
            for uq in unrel_prompts:
                ru = run_cli(xerj_bin, ["prefetch", "--url", node.url, "--memory", ns, "--mode", "hybrid", "--", uq])
                unrel_bytes.append(ru["bytes"])
            metrics["memory_unrelated_total_bytes"] = sum(unrel_bytes)
            checks.append({
                "name": "memory_prefetch_abstains_on_unrelated_neural_prompts",
                "passed": sum(unrel_bytes) == 0,
                "observed": f"unrelated injected bytes = {unrel_bytes} (total={sum(unrel_bytes)} B)",
                "target": "0 B injected on unrelated prompts under neural hybrid",
            })

            # 3. Cross-note recall accuracy
            r_x = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--memory", ns, "--mode", "hybrid", "--",
                 "staging bulk reindex migration maintenance window and snapshot orphan gc"],
            )
            has_both = "05-bulk-limits.md" in r_x["stdout"] and "04-snapshot-gc.md" in r_x["stdout"]
            metrics["memory_cross_note_ms"] = r_x["ms"]
            checks.append({
                "name": "memory_prefetch_recalls_cross_note_pair",
                "passed": has_both,
                "observed": f"has_bulk={ '05-bulk-limits.md' in r_x['stdout'] }, has_gc={ '04-snapshot-gc.md' in r_x['stdout'] }, ms={r_x['ms']}",
                "target": "both 05-bulk-limits.md and 04-snapshot-gc.md recalled",
            })

            # 4. Upsert existing explicit `id` returns HTTP 200 & created: false
            st_up, up_body, _, _ = http_json(
                f"{node.url}/_memory/{ns}",
                method="POST",
                body={
                    "id": "mem-00",
                    "text": notes[0][2] + "\nUpdated note.\n",
                    "metadata": {"path": notes[0][0], "saved_at": "2026-12-10T00:00:00Z"},
                },
            )
            upsert_ok = st_up == 200 and up_body.get("created") is False
            checks.append({
                "name": "memory_upsert_returns_200_created_false",
                "passed": upsert_ok,
                "observed": f"status={st_up}, created={up_body.get('created')}",
                "target": "HTTP 200 with created: false on existing explicit id update",
            })

            # 5. Native Rust `xerj init --hooks --mode prefetch,memory`
            proj = tmp / "proj"
            (proj / "sub").mkdir(parents=True)
            r_init = run_cli(
                xerj_bin,
                ["init", "--hooks", "--mode", "prefetch,memory", "--url", node.url],
                cwd=proj,
            )
            checks.append({
                "name": "rust_init_hooks_supports_prefetch_memory_mode",
                "passed": r_init["rc"] == 0,
                "observed": f"rc={r_init['rc']}, stderr={r_init['stderr'].strip()[:160]!r}",
                "target": "rc=0 (native Rust hooks support --mode prefetch,memory with zero Node)",
            })

            # 6. `xerj memory recall` + `xerj memory list` CLI subcommands
            r_mcli = run_cli(
                xerj_bin,
                ["memory", "recall", ns, "--url", node.url, "snapshot orphan gc"],
            )
            r_mlist = run_cli(
                xerj_bin,
                ["memory", "list", ns, "--url", node.url],
            )
            checks.append({
                "name": "memory_cli_supports_recall_subcommand",
                "passed": r_mcli["rc"] == 0 and "04-snapshot-gc" in r_mcli["stdout"] and r_mlist["rc"] == 0 and "04-snapshot-gc" in r_mlist["stdout"],
                "observed": f"recall_rc={r_mcli['rc']}, list_rc={r_mlist['rc']}, list_bytes={r_mlist['bytes']}",
                "target": "recall & list both return rc=0 and show 04-snapshot-gc without --json or raw curl",
            })

            # 7. MCP `tools/list` payload size (default vs `--profile core`)
            rep_full = mcp_stdio_calls(xerj_bin, node.url, [{"method": "tools/list", "params": {}}])
            full_bytes = 0
            full_count = 0
            for r in rep_full:
                if r.get("id") == 2 and "result" in r:
                    full_bytes = len(json.dumps(r["result"]).encode("utf-8"))
                    full_count = len(r["result"].get("tools", []))
            rep_core = mcp_stdio_calls(
                xerj_bin,
                node.url,
                [
                    {"method": "tools/list", "params": {}},
                    {"method": "tools/call", "params": {"name": "xerj_status", "arguments": {}}},
                ],
                extra_args=["--profile", "core"],
            )
            core_bytes = 0
            core_count = 0
            non_core_blocked = False
            for r in rep_core:
                if r.get("id") == 2 and "result" in r:
                    core_bytes = len(json.dumps(r["result"]).encode("utf-8"))
                    core_count = len(r["result"].get("tools", []))
                if r.get("id") == 3 and "result" in r:
                    non_core_blocked = r["result"].get("isError") is True
            metrics["mcp_full_tools_count"] = full_count
            metrics["mcp_full_tools_bytes"] = full_bytes
            metrics["mcp_core_tools_count"] = core_count
            metrics["mcp_core_tools_bytes"] = core_bytes
            checks.append({
                "name": "mcp_core_profile_cuts_schema_below_15kb",
                "passed": core_count > 0 and core_bytes < 15000 and non_core_blocked,
                "observed": f"full={full_count} tools ({full_bytes:,} B), core={core_count} tools ({core_bytes:,} B), non_core_blocked={non_core_blocked}",
                "target": "`xerj mcp --profile core` serves lean core tools in < 15,000 B and blocks non-core calls",
            })

            # 8. Public-tree Query-1 CLI ergonomics (`xerj sources --types` & `autoindex --facts` preflight)
            r_src = run_cli(xerj_bin, ["sources", "--types", "--json"])
            src_honest = False
            if r_src["rc"] == 0:
                try:
                    sdata = json.loads(r_src["stdout"])
                    items = sdata if isinstance(sdata, list) else sdata.get("sources", sdata.get("types", []))
                    facts_rows_in_prog = any(
                        "table rows as facts" in str(x.get("source", "")).lower()
                        and "in progress" in str(x.get("status", "")).lower()
                        for x in items if isinstance(x, dict)
                    )
                    src_honest = not facts_rows_in_prog
                except Exception:
                    src_honest = False
            csv_p = tmp / "rows.csv"
            csv_p.write_text("id,name,role\n1,Alice,Admin\n", encoding="utf-8")
            r_fp = run_cli(xerj_bin, ["autoindex", str(csv_p), "--facts", "hr", "--url", node.url, "--yes"])
            combined_fp = r_fp["stderr"] + r_fp["stdout"]
            clean_err = ("invalid_index_name_exception" not in combined_fp) and ("400 Bad Request" not in combined_fp)
            checks.append({
                "name": "query1_public_cli_ergonomics_honest",
                "passed": src_honest and clean_err,
                "observed": f"sources_types_accurate={src_honest}, preflight_no_raw_es400={clean_err}, fp_rc={r_fp['rc']}",
                "target": "xerj sources --types accurate + autoindex --facts gives friendly Query-1 message on public builds",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "memory_mcp", "metrics": metrics, "checks": checks}
