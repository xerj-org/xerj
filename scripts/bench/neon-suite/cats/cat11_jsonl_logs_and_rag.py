"""Category 11: Structured JSONL Incident Logs, CJK/Bilingual RAG & Facet Accounting.

Covers JSONL log analytics, incident response drills, CJK/bilingual queries, and
hits.total vs _index aggregation accounting parity from production field reports.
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
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-opsrag-"))
    try:
        corpus = tmp / "ops_corpus"
        (corpus / "logs").mkdir(parents=True)
        (corpus / "runbooks").mkdir(parents=True)
        (corpus / "specs").mkdir(parents=True)

        rows = []
        for i in range(40):
            rows.append(json.dumps({
                "ts": f"2026-12-01T10:{i:02d}:00Z",
                "level": "INFO",
                "service": "gateway",
                "trace_id": f"tr-info-{i:04d}",
                "msg": f"health check ok worker {i}",
            }))
        rows.append(json.dumps({
            "ts": "2026-12-01T10:45:12Z",
            "level": "ERROR",
            "service": "shard-router",
            "trace_id": "tr-9941-pool",
            "msg": "upstream connection pool exhausted on shard 4 during write burst",
        }))
        (corpus / "logs" / "service.jsonl").write_text("\n".join(rows) + "\n", encoding="utf-8")
        (corpus / "runbooks" / "pool-exhaustion.md").write_text(
            "# Runbook: Upstream Connection Pool Exhausted\n\n"
            "When `shard-router` logs `upstream connection pool exhausted on shard 4`, "
            "drain write bursts and raise `max_pool_conns` from 64 to 128.\n",
            encoding="utf-8",
        )
        (corpus / "specs" / "cjk_margin_rules.md").write_text(
            "# 融资融券交易细则 (Margin Trading Rules)\n\n"
            "第147条：客户维持担保比例低于130%时，应当在两个交易日内追加担保物。\n",
            encoding="utf-8",
        )

        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ai = run_cli(
                xerj_bin,
                ["autoindex", str(corpus), "--url", node.url, "--prefix", "opsrag", "--no-graph", "--yes"],
                timeout=60.0,
            )
            assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"
            metrics["autoindex_ms"] = ai["ms"]

            # 1. Structured JSONL ERROR filter + message query -> exact trace_id top-1
            st_dsl, dsl_resp, dsl_ms, _ = http_json(
                f"{node.url}/opsrag-*/_search",
                method="POST",
                body={
                    "size": 5,
                    "query": {
                        "bool": {
                            "must": [{"match": {"msg": "connection pool exhausted"}}],
                            "filter": [{"term": {"level": "ERROR"}}],
                        }
                    },
                },
            )
            dsl_hits = dsl_resp.get("hits", {}).get("hits") or []
            top_trace = (dsl_hits[0].get("_source") or {}).get("trace_id") if dsl_hits else None
            metrics["ops_dsl_ms"] = dsl_ms
            checks.append({
                "name": "ops_jsonl_structured_error_filter_and_trace_id",
                "passed": st_dsl == 200 and top_trace == "tr-9941-pool",
                "observed": f"status={st_dsl}, top_trace={top_trace!r}, ms={dsl_ms}",
                "target": "structured level=ERROR + msg query returns tr-9941-pool top-1",
            })

            # 2. Incident search surfaces runbook cleanly
            r_inc = run_cli(
                xerj_bin,
                ["search", "--url", node.url, "--prefix", "opsrag", "upstream connection pool exhausted shard 4"],
                cwd=corpus,
            )
            checks.append({
                "name": "ops_incident_search_surfaces_runbook",
                "passed": "pool-exhaustion.md" in r_inc["stdout"],
                "observed": f"has_runbook={'pool-exhaustion.md' in r_inc['stdout']}, ms={r_inc['ms']}",
                "target": "incident query surfaces runbooks/pool-exhaustion.md",
            })

            # 3. CJK compound & statute citation recall
            r_cjk1 = run_cli(xerj_bin, ["search", "--url", node.url, "--prefix", "opsrag", "融资融券交易细则"], cwd=corpus)
            r_cjk2 = run_cli(xerj_bin, ["search", "--url", node.url, "--prefix", "opsrag", "第147条"], cwd=corpus)
            cjk1_ok = "cjk_margin_rules.md" in r_cjk1["stdout"]
            cjk2_ok = "cjk_margin_rules.md" in r_cjk2["stdout"]
            checks.append({
                "name": "rag_cjk_compound_and_statute_recall",
                "passed": cjk1_ok and cjk2_ok,
                "observed": f"compound_ok={cjk1_ok}, statute_147_ok={cjk2_ok}",
                "target": "both CJK compound and 第147条 statute surface cjk_margin_rules.md",
            })

            # 4. hits.total matches sum of _index terms aggregation buckets
            st_fac, fac_resp, _, _ = http_json(
                f"{node.url}/opsrag-*/_search",
                method="POST",
                body={
                    "size": 0,
                    "query": {"match_all": {}},
                    "aggs": {"by_idx": {"terms": {"field": "_index", "size": 20}}},
                },
            )
            total_val = (fac_resp.get("hits", {}).get("total") or {}).get("value", -1)
            buckets = fac_resp.get("aggregations", {}).get("by_idx", {}).get("buckets") or []
            bucket_sum = sum(b.get("doc_count", 0) for b in buckets)
            checks.append({
                "name": "rag_hits_total_matches_index_facet_count",
                "passed": st_fac == 200 and total_val > 0 and total_val == bucket_sum,
                "observed": f"hits.total={total_val}, sum(by_idx)={bucket_sum}",
                "target": "hits.total.value == sum(_index terms buckets)",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "jsonl_logs_and_rag", "metrics": metrics, "checks": checks}
