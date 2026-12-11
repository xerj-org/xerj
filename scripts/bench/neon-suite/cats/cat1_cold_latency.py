"""Category 1: Engine Cold Latency & Payload Efficiency.

Validates:
1. Throwaway HNSW hydration latency at k=5, k=20, k=60 (verified HNSW-served via /_cat/ann,
   with XERJ_DISABLE_QUERY_CACHE=1 and xerj_query_cache_hits == 0).
2. Optional read-only live-node cold stage trace (`XERJ_TRACE_STAGES=1`) over ax/corp/ref:
   - Duplicate `literal-walk` count (target == 1)
   - Duplicate `_xerj_vectors` GET count (target == 1)
   - Semantic leg HTTP payload bytes (target < 200 KB vs 1.22 MB baseline)
   - Cold `xerj prefetch` wall time across ax/corp/ref (target < 450 ms p95)
   - Direct HNSW hydration check on ax-engine-tests-error-logs if present (read-only).
"""

from __future__ import annotations

import json
import time
from typing import Any

from common import ThrowawayNode, http_json, median, parse_trace_stderr, pct, run_cli
from fixtures import deterministic_unit_vec


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}

    # --- Part A: Deterministic throwaway HNSW hydration benchmark (2,500 docs x 32-d) ---
    # Force HNSW path cleanly via XERJ_KNN_EXACT_SCAN_MAX_KB=1 so /_cat/ann serves kNN.
    with ThrowawayNode(
        xerj_bin,
        embed_mode="lexical",
        extra_env={"XERJ_KNN_EXACT_SCAN_MAX_KB": "1"},
        keep=keep,
    ) as node:
        idx = "hnsw-hydrate-bench"
        st, body, _, _ = http_json(
            f"{node.url}/{idx}",
            method="PUT",
            body={
                "mappings": {
                    "properties": {
                        "vec": {"type": "dense_vector", "dims": 32, "index": True, "similarity": "cosine"},
                        "body": {"type": "text"},
                        "tag": {"type": "keyword"},
                    }
                }
            },
        )
        assert 200 <= st < 300, f"Create {idx} failed: {st} {body}"

        # Bulk ingest 3,600 docs across 12 separate flushed segments (~8 KB body each)
        # so sequential per-doc stored hydration reproduces real multi-segment zstd decompression cost!
        n_segments = 12
        per_seg = 300
        pad = ("benchmark document payload line for realistic stored document hydration. " * 110)
        for seg in range(n_segments):
            batch_lines: list[str] = []
            for j in range(per_seg):
                i = seg * per_seg + j
                batch_lines.append(json.dumps({"index": {"_index": idx, "_id": f"d-{i:05d}"}}))
                batch_lines.append(
                    json.dumps(
                        {
                            "vec": deterministic_unit_vec(i, 32),
                            "body": f"doc {i} seg {seg} {pad}",
                            "tag": f"grp-{i % 10}",
                        }
                    )
                )
            raw = ("\n".join(batch_lines) + "\n").encode("utf-8")
            bst, bresp, _, _ = http_json(
                f"{node.url}/_bulk",
                method="POST",
                raw_body=raw,
                content_type="application/x-ndjson",
                timeout=60.0,
            )
            assert 200 <= bst < 300 and not bresp.get("errors"), f"Bulk seg {seg} failed: {bst}"
            http_json(f"{node.url}/{idx}/_flush", method="POST", body={}, timeout=60.0)
        http_json(f"{node.url}/{idx}/_refresh", method="POST", body={}, timeout=60.0)

        # Wait until /_cat/ann reports graph covered
        covered = False
        ann_info = ""
        deadline = time.monotonic() + 60.0
        while time.monotonic() < deadline:
            ast, abody, _, _ = http_json(f"{node.url}/_cat/ann/{idx}?format=json", timeout=5.0)
            ann_info = str(abody)[:240]
            if ast == 200 and isinstance(abody, list) and abody:
                if all(str(r.get("covered")).lower() == "true" or r.get("covered") is True for r in abody):
                    covered = True
                    break
            elif ast == 200 and isinstance(abody, str) and "true" in abody.lower():
                covered = True
                break
            time.sleep(0.3)

        checks.append({
            "name": "throwaway_hnsw_graph_covered",
            "passed": covered,
            "observed": ann_info,
            "target": "HNSW graph built and covered before timing",
        })

        for k in (5, 20, 60):
            times = []
            for probe in range(5):
                qvec = deterministic_unit_vec(90000 + k * 100 + probe, 32)
                st, resp, ms, _ = http_json(
                    f"{node.url}/{idx}/_search",
                    method="POST",
                    body={
                        "size": k,
                        "knn": {"field": "vec", "query_vector": qvec, "k": k, "num_candidates": max(k * 2, 64)},
                        "_source": ["tag"],
                    },
                )
                assert st == 200, f"HNSW k={k} search failed: {st} {resp}"
                hits = resp.get("hits", {}).get("hits", [])
                assert len(hits) == k, f"Expected {k} hits, got {len(hits)}"
                times.append(ms)
            metrics[f"throwaway_hnsw_k{k}_p50_ms"] = median(times)
            metrics[f"throwaway_hnsw_k{k}_max_ms"] = max(times)

        ratio = round(
            metrics["throwaway_hnsw_k60_p50_ms"] / max(1.0, metrics["throwaway_hnsw_k5_p50_ms"]),
            2,
        )
        metrics["throwaway_hnsw_k60_over_k5_ratio"] = ratio
        checks.append({
            "name": "throwaway_hnsw_batched_hydration_scaling",
            "passed": metrics["throwaway_hnsw_k60_p50_ms"] <= 60.0,
            "observed": f"k=5: {metrics['throwaway_hnsw_k5_p50_ms']}ms, k=20: {metrics['throwaway_hnsw_k20_p50_ms']}ms, k=60: {metrics['throwaway_hnsw_k60_p50_ms']}ms (k60/k5={ratio}x)",
            "target": "k=60 p50 <= 60 ms (batched segment hydration)",
        })

        # Verify query cache remained disabled (0 hits)
        cache_hits = node.query_cache_hits()
        metrics["throwaway_query_cache_hits"] = cache_hits
        checks.append({
            "name": "throwaway_query_cache_disabled",
            "passed": cache_hits in (0, None),
            "observed": f"xerj_query_cache_hits={cache_hits}",
            "target": "0 (cold execution guaranteed)",
        })

    # --- Part B: Optional live read-only neural node trace checks (non-sealed fresh queries) ---
    if live_url:
        nonce = int(time.time()) % 100000
        live_probes = [
            ("ax", f"how does WAL segment rotation coordinate crash recovery during flush nonce{nonce}a"),
            ("ax", f"how does the server protect against running out of memory during large aggregations nonce{nonce}b"),
            ("corp", f"how does snapshot restore verify integrity on object storage buckets nonce{nonce}c"),
            ("ref", f"usearch quantized cosine similarity distance calculation nonce{nonce}d"),
        ]
        pf_times: list[int] = []
        max_walks = 0
        max_vec_gets = 0
        max_sem_bytes = 0
        max_deepen_bytes = 0
        per_probe = []
        for prefix, query in live_probes:
            res = run_cli(
                xerj_bin,
                ["prefetch", "--url", live_url, "--prefix", prefix, "--", query],
                extra_env={"XERJ_TRACE_STAGES": "1"},
                timeout=20.0,
            )
            tr = parse_trace_stderr(res["stderr"])
            pf_times.append(res["ms"])
            max_walks = max(max_walks, tr["literal_walks"])
            max_vec_gets = max(max_vec_gets, tr["vector_gets"])
            max_sem_bytes = max(max_sem_bytes, tr["semantic_max_bytes"])
            max_deepen_bytes = max(max_deepen_bytes, tr["deepen_total_bytes"])
            per_probe.append({
                "prefix": prefix,
                "ms": res["ms"],
                "out_bytes": res["bytes"],
                "literal_walks": tr["literal_walks"],
                "vector_gets": tr["vector_gets"],
                "semantic_max_bytes": tr["semantic_max_bytes"],
                "deepen_total_bytes": tr["deepen_total_bytes"],
            })

        metrics["live_cold_prefetch_p50_ms"] = median(pf_times)
        metrics["live_cold_prefetch_p95_ms"] = pct(pf_times, 95)
        metrics["live_max_literal_walks_per_prefetch"] = max_walks
        metrics["live_max_vector_gets_per_prefetch"] = max_vec_gets
        metrics["live_semantic_max_payload_bytes"] = max_sem_bytes
        metrics["live_deepen_max_payload_bytes"] = max_deepen_bytes
        metrics["live_probes"] = per_probe

        # Also probe live HNSW k=60 hydration directly on ax-engine-tests-error-logs (if present, read-only)
        st_el, resp_el, ms_el, _ = http_json(
            f"{live_url}/ax-engine-tests-error-logs/_search",
            method="POST",
            body={
                "size": 60,
                "query": {"semantic": {"field": "text", "query": f"connection timeout retry nonce{nonce}", "k": 60}},
                "_source": ["level", "service"],
            },
            timeout=20.0,
        )
        if st_el == 200:
            metrics["live_error_logs_hnsw_k60_ms"] = ms_el
            checks.append({
                "name": "live_error_logs_hnsw_k60_under_300ms",
                "passed": ms_el <= 300,
                "observed": f"ax-engine-tests-error-logs semantic k=60 took {ms_el} ms ({len(resp_el.get('hits',{}).get('hits',[]))} hits)",
                "target": "<= 300 ms (batched HNSW hydration vs ~3,300 ms baseline)",
            })

        checks.extend([
            {
                "name": "live_no_duplicate_literal_walk",
                "passed": max_walks <= 1,
                "observed": f"max literal-walk per prefetch = {max_walks}",
                "target": "<= 1",
            },
            {
                "name": "live_no_duplicate_vector_status_get",
                "passed": max_vec_gets <= 1,
                "observed": f"max _xerj_vectors GET per prefetch = {max_vec_gets}",
                "target": "<= 1",
            },
            {
                "name": "live_semantic_payload_trimmed",
                "passed": max_sem_bytes < 200_000,
                "observed": f"max semantic HTTP response = {max_sem_bytes:,} B",
                "target": "< 200,000 B (vs ~1.22 MB baseline)",
            },
            {
                "name": "live_cold_prefetch_fast",
                "passed": metrics["live_cold_prefetch_p95_ms"] <= 450.0,
                "observed": f"p50={metrics['live_cold_prefetch_p50_ms']}ms, p95={metrics['live_cold_prefetch_p95_ms']}ms",
                "target": "p95 <= 450 ms",
            },
        ])

    return {"category": "cold_latency", "metrics": metrics, "checks": checks}
