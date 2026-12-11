"""Category 6: Second Brain (/_graph) — Precision, Ergonomics & Turn-1 Integration.

Validates on a deterministic throwaway node (using `--embed-mode auto` -> neural BERT!)
with our synthetic interlinked vault:
1. `GET /_graph/{brain}/overview` reports `"embedder": "neural"` (not `"lexical-feature-hash"`!)
   and exposes human-readable file paths/titles alongside hub IDs.
2. `pathcite@1` precision: `docs/research/nested/report.md`'s `../README.md` resolves to
   `docs/research/README.md` (NOT root `README.md`), and bare prose mentions of external
   `AGENTS.md` / `README.md` create 0 false edges to root `AGENTS.md` / `README.md`.
3. File-level `ego?path=docs/architecture.md` works directly in 1 call (aggregating all section
   docs of `docs/architecture.md` and returning outbound links to `BRAIN_SPEC.md`, `policy-v2.md`,
   and `CONSOLE_READER.md` — fixing the B2 H2H +49% wall-time bug!).
4. Built-in `supersedes` edge detection from `SUPERSEDED BY [[policy-v2]]`.
5. Turn-1 Second Brain integration: `xerj prefetch` on `"Atlas Architecture"` surfaces 1-hop
   high-signal linked docs (`BRAIN_SPEC.md` / `CONSOLE_READER.md` / `linked:`) automatically!
"""

from __future__ import annotations

import shutil
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, http_json, run_cli
from fixtures import build_corp_second_brain


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-brain-"))
    try:
        vault = build_corp_second_brain(tmp / "vault")
        # Use embed_mode="auto" so we directly validate rc.106's default auto-neural reporting bug!
        with ThrowawayNode(xerj_bin, embed_mode="auto", keep=keep) as node:
            _, ident, _, _ = http_json(f"{node.url}/v1/embedding/identity")
            node_backend = (ident.get("data") or {}).get("backend", "unknown")
            metrics["node_identity_backend"] = node_backend

            ai = run_cli(
                xerj_bin,
                ["autoindex", str(vault), "--url", node.url, "--prefix", "sb", "--brain", "sb", "--yes"],
                timeout=90.0,
            )
            assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"
            metrics["autoindex_ms"] = ai["ms"]

            # 1. Overview embedder accuracy & human-readable hub paths
            st_ov, ov, ov_ms, _ = http_json(f"{node.url}/_graph/sb/overview")
            assert st_ov == 200, f"overview failed: {st_ov} {ov}"
            metrics["overview_ms"] = ov_ms
            ov_embedder = ov.get("embedder")
            embedder_matches = (node_backend != "neural") or (
                isinstance(ov_embedder, str)
                and bool(ov_embedder.strip())
                and ov_embedder not in ("lexical-feature-hash", "lexical")
            )
            hubs_raw = ov.get("hubs") or {}
            if isinstance(hubs_raw, dict):
                hub_list = (hubs_raw.get("out") or []) + (hubs_raw.get("in") or [])
            elif isinstance(hubs_raw, list):
                hub_list = hubs_raw
            else:
                hub_list = []
            hubs_have_path = bool(hub_list) and any(
                isinstance(h, dict) and (h.get("path") or h.get("ax_path") or h.get("title"))
                for h in hub_list
            )
            checks.append({
                "name": "brain_overview_reports_true_neural_embedder",
                "passed": embedder_matches,
                "observed": f"identity={node_backend!r}, overview.embedder={ov_embedder!r}",
                "target": "overview.embedder == 'neural' on auto-neural nodes",
            })
            checks.append({
                "name": "brain_overview_hubs_include_readable_paths",
                "passed": hubs_have_path,
                "observed": f"hub_count={len(hub_list)}, sample={hub_list[0] if hub_list else None}",
                "target": "hubs include human-readable path/ax_path (not opaque hex IDs only)",
            })

            # 2. `pathcite@1` precision (no false edges to root AGENTS.md or wrong root README.md)
            st_ed, ed, _, _ = http_json(
                f"{node.url}/.xerj-memory-sb-edges/_search",
                method="POST",
                body={"size": 200, "query": {"term": {"src_file": "docs/research/nested/report.md"}}},
            )
            report_edges = [h.get("_source", {}) for h in (ed.get("hits", {}).get("hits") or [])]
            # Look up doc_ids of root README.md and root AGENTS.md
            _, docs_resp, _, _ = http_json(
                f"{node.url}/sb-docs/_search",
                method="POST",
                body={"size": 100, "query": {"match_all": {}}, "_source": ["ax_path", "ax_locator"]},
            )
            root_readme_ids = set()
            root_agents_ids = set()
            nested_readme_ids = set()
            for h in (docs_resp.get("hits", {}).get("hits") or []):
                p = (h.get("_source") or {}).get("ax_path", "")
                if p == "README.md":
                    root_readme_ids.add(h["_id"])
                elif p == "AGENTS.md":
                    root_agents_ids.add(h["_id"])
                elif p == "docs/research/README.md":
                    nested_readme_ids.add(h["_id"])

            false_root_agents = [e for e in report_edges if e.get("type") == "pathcite" and e.get("dst") in root_agents_ids]
            false_root_readme = [e for e in report_edges if e.get("type") == "pathcite" and e.get("dst") in root_readme_ids]
            true_nested_readme = [e for e in report_edges if e.get("type") in ("mdlink", "pathcite") and e.get("dst") in nested_readme_ids]
            metrics["pathcite_false_edges_from_report"] = len(false_root_agents) + len(false_root_readme)
            checks.append({
                "name": "brain_pathcite_zero_false_root_edges",
                "passed": len(false_root_agents) == 0 and len(false_root_readme) == 0 and len(true_nested_readme) >= 1,
                "observed": f"false_root_AGENTS={len(false_root_agents)}, false_root_README={len(false_root_readme)}, true_nested_README={len(true_nested_readme)}",
                "target": "0 false edges to root AGENTS.md/README.md; ../README.md resolves to docs/research/README.md",
            })

            # 3. File-level `ego?path=docs/architecture.md` (aggregates all section docs automatically!)
            st_ep, ep, ep_ms, _ = http_json(
                f"{node.url}/_graph/sb/ego?path=docs/architecture.md&hops=1&direction=out&include_nodes=true"
            )
            metrics["ego_by_path_ms"] = ep_ms
            ep_str = str(ep)
            ep_ok = (
                st_ep == 200
                and "BRAIN_SPEC.md" in ep_str
                and "CONSOLE_READER.md" in ep_str
                and "policy-v2.md" in ep_str
            )
            checks.append({
                "name": "brain_ego_by_path_aggregates_all_sections",
                "passed": ep_ok,
                "observed": f"status={st_ep}, ms={ep_ms}, has_spec={'BRAIN_SPEC.md' in ep_str}, has_console={'CONSOLE_READER.md' in ep_str}, has_policy={'policy-v2.md' in ep_str}",
                "target": "HTTP 200 returning all 3 outbound linked docs across early + late sections in 1 call",
            })

            # 4. Built-in `supersedes` edge detection from `SUPERSEDED BY [[policy-v2]]`
            _, sup_resp, _, _ = http_json(
                f"{node.url}/.xerj-memory-sb-edges/_search",
                method="POST",
                body={"size": 20, "query": {"term": {"type": "supersedes"}}},
            )
            sup_count = len(sup_resp.get("hits", {}).get("hits") or [])
            checks.append({
                "name": "brain_auto_detects_supersedes_edge",
                "passed": sup_count >= 1,
                "observed": f"supersedes_edges={sup_count}",
                "target": ">= 1 supersedes edge auto-detected from policy-v1 -> policy-v2",
            })

            # 5. Turn-1 1-hop Second Brain links surfaced inside `xerj prefetch`
            r_pf = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "sb", "--", "Atlas Architecture memory and graph subsystem"],
                cwd=vault,
            )
            out_pf = r_pf["stdout"]
            has_linked = ("linked:" in out_pf.lower() or "links:" in out_pf.lower()) and (
                "BRAIN_SPEC.md" in out_pf or "CONSOLE_READER.md" in out_pf
            )
            checks.append({
                "name": "brain_prefetch_surfaces_1hop_linked_docs",
                "passed": has_linked,
                "observed": f"has_linked_line_with_target={has_linked}, ms={r_pf['ms']}, bytes={r_pf['bytes']}",
                "target": "xerj prefetch automatically attaches 1-hop high-signal brain links on Turn 1",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "second_brain", "metrics": metrics, "checks": checks}
