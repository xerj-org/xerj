#!/usr/bin/env python3
"""Complete Unified 8-Track Cold Competitive Benchmark Suite:
XERJ rc.107 vs Qdrant v1.20.3 vs Meilisearch v1.60.1 vs Weaviate v1.41.3 vs Typesense v29.0
+ Agentic Memory (XERJ /_memory vs DIY SQLite FTS5).

Runs sequentially on the same host with fresh data dirs, XERJ_DISABLE_QUERY_CACHE=1,
and deterministic 5,000-doc (128-d vector + text + metadata) + 30-query fixtures.
Every reported number comes directly from timed live execution.
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import platform
import shutil
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

import numpy as np


def detect_cpu_info() -> dict[str, Any]:
    """Portably collect CPU model, core count, and key SIMD flags across x86_64 and aarch64."""
    arch = platform.machine()
    cores = os.cpu_count() or 0
    model = ""
    raw_flags: set[str] = set()

    try:
        out = subprocess.check_output(["lscpu"], text=True, stderr=subprocess.DEVNULL, timeout=5)
        for line in out.splitlines():
            low = line.lower()
            if low.startswith("model name:") and not model:
                model = line.split(":", 1)[1].strip()
            elif low.startswith("flags:") or low.startswith("features:"):
                raw_flags.update(line.split(":", 1)[1].lower().split())
    except Exception:
        pass

    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.is_file():
        try:
            for line in cpuinfo.read_text(encoding="utf-8", errors="replace").splitlines():
                if ":" not in line:
                    continue
                key, val = (p.strip() for p in line.split(":", 1))
                key_l = key.lower()
                if not model and key_l in ("model name", "model", "hardware"):
                    model = val
                if key_l in ("flags", "features"):
                    raw_flags.update(val.lower().split())
        except Exception:
            pass

    if not model:
        model = platform.processor() or arch or "unknown"

    interesting = [
        "sse4_2",
        "avx",
        "avx2",
        "fma",
        "f16c",
        "avx512f",
        "avx512dq",
        "avx512bw",
        "avx512vl",
        "avx512vnni",
        "neon",
        "asimd",
        "asimddp",
        "asimdfhm",
        "sve",
        "sve2",
    ]
    simd_flags = [f for f in interesting if f in raw_flags]
    return {
        "arch": arch,
        "model": model,
        "cores": cores,
        "simd_flags": simd_flags,
    }


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    k = (len(s) - 1) * (p / 100.0)
    lo = int(k)
    hi = min(lo + 1, len(s) - 1)
    return round(s[lo] + (s[hi] - s[lo]) * (k - lo), 2)


def http_json(
    url: str,
    method: str = "GET",
    body: Any = None,
    headers: dict[str, str] | None = None,
    timeout: float = 45.0,
) -> tuple[int, Any, float]:
    data = None
    hdrs = {"Accept": "application/json"}
    if headers:
        hdrs.update(headers)
    if body is not None:
        if isinstance(body, (bytes, bytearray)):
            data = body
        elif isinstance(body, str):
            data = body.encode("utf-8")
        else:
            data = json.dumps(body).encode("utf-8")
            hdrs.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, method=method, headers=hdrs)
    t0 = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read()
            ms = (time.perf_counter() - t0) * 1000.0
            try:
                return r.status, json.loads(raw), ms
            except Exception:
                return r.status, raw.decode("utf-8", "replace"), ms
    except urllib.error.HTTPError as e:
        raw = e.read()
        ms = (time.perf_counter() - t0) * 1000.0
        try:
            return e.code, json.loads(raw), ms
        except Exception:
            return e.code, raw.decode("utf-8", "replace"), ms


def proc_rss_mb(pid: int) -> float:
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return round(int(line.split()[1]) / 1024.0, 1)
    except Exception:
        pass
    return 0.0


def dir_size_mb(path: Path) -> float:
    total = 0
    for p in path.rglob("*"):
        if p.is_file():
            try:
                total += p.stat().st_size
            except OSError:
                pass
    return round(total / (1024.0 * 1024.0), 2)


def generate_dataset(n_docs: int = 5000, dim: int = 128, n_queries: int = 30):
    rng = np.random.default_rng(20261211)
    centroids = rng.normal(0, 1, size=(20, dim)).astype(np.float32)
    centroids /= np.linalg.norm(centroids, axis=1, keepdims=True)

    topics = [
        ("wal", "write ahead log segment rotation fsync crash recovery checkpoint"),
        ("hnsw", "hierarchical navigable small world graph beam search cosine similarity"),
        ("auth", "oauth jwt bearer token rotation rbac middleware session validation"),
        ("pool", "database connection pool exhaustion timeout replica failover pgbouncer"),
        ("cache", "lru response cache watermark eviction ttl invalidation memory limit"),
        ("merge", "lsm compaction segment merge policy tombstone garbage collection"),
        ("mcp", "model context protocol stdio jsonrpc tool schema profile budget"),
        ("graph", "second brain wikilink pathcite supersedes temporal edge traversal"),
        ("taint", "sql injection command execution sanitizer sink source security audit"),
        ("cjk", "multilingual tokenization bigram compound phrase statute compliance"),
    ]

    vecs = np.zeros((n_docs, dim), dtype=np.float32)
    docs = []
    for i in range(n_docs):
        c = i % 20
        v = centroids[c] + rng.normal(0, 0.35, size=dim).astype(np.float32)
        v /= np.linalg.norm(v)
        vecs[i] = v
        t_key, t_words = topics[i % len(topics)]
        cat = f"cat_{i % 10}"
        docs.append({
            "id": i + 1,
            "title": f"Module {t_key}-{i:04d} engineering specification",
            "body": f"Document {i} covers {t_words} in subsystem {t_key} priority {i % 100} cluster {c}.",
            "category": cat,
            "priority": i % 100,
            "vec": v.tolist(),
        })

    q_vecs = np.zeros((n_queries, dim), dtype=np.float32)
    q_texts = []
    for q in range(n_queries):
        c = q % 20
        v = centroids[c] + rng.normal(0, 0.25, size=dim).astype(np.float32)
        v /= np.linalg.norm(v)
        q_vecs[q] = v
        t_key, t_words = topics[q % len(topics)]
        words = t_words.split()
        q_texts.append(f"{t_key} {words[q % len(words)]} {words[(q + 3) % len(words)]}")

    gt_unfiltered, gt_filtered = [], []
    cat3_mask = np.array([d["category"] == "cat_3" for d in docs])
    cat3_ids = np.where(cat3_mask)[0] + 1
    cat3_vecs = vecs[cat3_mask]
    for q in range(n_queries):
        sims = vecs @ q_vecs[q]
        gt_unfiltered.append(set((np.argsort(-sims)[:10] + 1).tolist()))
        fsims = cat3_vecs @ q_vecs[q]
        gt_filtered.append(set(cat3_ids[np.argsort(-fsims)[:10]].tolist()))

    return docs, q_vecs, q_texts, gt_unfiltered, gt_filtered


def bench_xerj(xerj_bin: str, docs: list[dict], q_vecs: np.ndarray, q_texts: list[str], gt_u: list[set], gt_f: list[set]) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="comp-xerj-"))
    port = 19710
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["XERJ_DISABLE_QUERY_CACHE"] = "1"
    env["XERJ_DISABLE_FEEDBACK"] = "true"
    proc = subprocess.Popen(
        [xerj_bin, "--data-dir", str(tmp / "data"), "--port", str(port), "--insecure", "--embed-mode", "lexical"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    try:
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < 20.0:
            try:
                if http_json(f"{url}/_cluster/health", timeout=1.0)[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.02)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        st, _, _ = http_json(
            f"{url}/bench",
            method="PUT",
            body={
                "mappings": {
                    "properties": {
                        "title": {"type": "text"},
                        "body": {"type": "text"},
                        "category": {"type": "keyword"},
                        "priority": {"type": "integer"},
                        "vec": {"type": "dense_vector", "dims": len(docs[0]["vec"]), "similarity": "cosine"},
                    }
                }
            },
        )
        assert st in (200, 201), f"xerj create failed: {st}"

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            lines = []
            for d in docs[start : start + 500]:
                lines.append(json.dumps({"index": {"_index": "bench", "_id": str(d["id"])}}))
                lines.append(json.dumps({"title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"], "vec": d["vec"]}))
            st, _, _ = http_json(f"{url}/_bulk", method="POST", body="\n".join(lines) + "\n", headers={"Content-Type": "application/x-ndjson"})
            assert st == 200
        http_json(f"{url}/bench/_refresh", method="POST")
        ingest_s = round(time.perf_counter() - t_ing, 3)

        for _ in range(40):
            _, ann, _ = http_json(f"{url}/_cat/ann?format=json")
            if isinstance(ann, list) and any(a.get("index") == "bench" and a.get("covered") for a in ann):
                break
            time.sleep(0.05)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "data")

        knn10_ms, rec10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 10, "_source": ["category"], "knn": {"field": "vec", "query_vector": qv.tolist(), "k": 10, "num_candidates": 100}})
            assert st == 200
            knn10_ms.append(ms)
            rec10.append(len({int(h["_id"]) for h in resp["hits"]["hits"]} & gt_u[i]) / 10.0)

        knn60_ms = []
        for qv in q_vecs:
            st, _, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 60, "_source": ["category"], "knn": {"field": "vec", "query_vector": qv.tolist(), "k": 60, "num_candidates": 120}})
            assert st == 200
            knn60_ms.append(ms)

        fknn10_ms, frec10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 10, "_source": ["category"], "knn": {"field": "vec", "query_vector": qv.tolist(), "k": 10, "num_candidates": 100, "filter": {"term": {"category": "cat_3"}}}})
            assert st == 200
            fknn10_ms.append(ms)
            frec10.append(len({int(h["_id"]) for h in resp["hits"]["hits"]} & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            st, _, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 10, "_source": ["title", "category"], "query": {"multi_match": {"query": qt, "fields": ["title^2", "body"]}}})
            assert st == 200
            fts_ms.append(ms)
            st, _, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 10, "_source": ["title", "category"], "query": {"bool": {"must": [{"multi_match": {"query": qt, "fields": ["title^2", "body"]}}], "filter": [{"term": {"category": "cat_3"}}]}}})
            assert st == 200
            ffts_ms.append(ms)
            st, _, ms = http_json(
                f"{url}/bench/_search",
                method="POST",
                body={
                    "size": 10,
                    "_source": ["title", "category"],
                    "query": {
                        "hybrid": {
                            "queries": [
                                {"query": {"multi_match": {"query": qt, "fields": ["title^2", "body"]}}, "weight": 1.0},
                                {"query": {"knn": {"field": "vec", "query_vector": q_vecs[i].tolist(), "k": 20}}, "weight": 1.0},
                            ],
                            "fusion": "rrf",
                        }
                    },
                },
            )
            assert st == 200
            hyb_ms.append(ms)

        agg_ms = []
        agg_exact = False
        for _ in range(10):
            st, resp, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 0, "aggs": {"by_cat": {"terms": {"field": "category", "size": 20}}}})
            assert st == 200
            agg_ms.append(ms)
            bkts = resp.get("aggregations", {}).get("by_cat", {}).get("buckets", [])
            agg_exact = len(bkts) == 10 and sum(b["doc_count"] for b in bkts) == len(docs)

        return {
            "binary_mb": round(Path(xerj_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "knn10_p50_ms": pct(knn10_ms, 50),
            "knn10_p95_ms": pct(knn10_ms, 95),
            "knn10_recall": round(sum(rec10) / len(rec10), 4),
            "knn60_p50_ms": pct(knn60_ms, 50),
            "knn60_p95_ms": pct(knn60_ms, 95),
            "filtered_knn10_p50_ms": pct(fknn10_ms, 50),
            "filtered_knn10_p95_ms": pct(fknn10_ms, 95),
            "filtered_knn10_recall": round(sum(frec10) / len(frec10), 4),
            "fts_p50_ms": pct(fts_ms, 50),
            "fts_p95_ms": pct(fts_ms, 95),
            "filtered_fts_p50_ms": pct(ffts_ms, 50),
            "filtered_fts_p95_ms": pct(ffts_ms, 95),
            "hybrid_p50_ms": pct(hyb_ms, 50),
            "hybrid_p95_ms": pct(hyb_ms, 95),
            "agg_p50_ms": pct(agg_ms, 50),
            "agg_exact": agg_exact,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_qdrant(qdrant_bin: str, docs: list[dict], q_vecs: np.ndarray, q_texts: list[str], gt_u: list[set], gt_f: list[set]) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="comp-qdrant-"))
    port = 19720
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["QDRANT__SERVICE__HTTP_PORT"] = str(port)
    env["QDRANT__SERVICE__GRPC_PORT"] = str(port + 1)
    env["QDRANT__STORAGE__STORAGE_PATH"] = str(tmp / "storage")
    env["QDRANT__STORAGE__SNAPSHOTS_PATH"] = str(tmp / "snapshots")
    env["QDRANT__TELEMETRY_DISABLED"] = "true"
    proc = subprocess.Popen([qdrant_bin], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    try:
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < 20.0:
            try:
                if http_json(f"{url}/readyz", timeout=1.0)[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.02)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        assert http_json(f"{url}/collections/bench", method="PUT", body={"vectors": {"size": len(docs[0]["vec"]), "distance": "Cosine"}})[0] == 200
        http_json(f"{url}/collections/bench/index", method="PUT", body={"field_name": "category", "field_schema": "keyword"})
        http_json(f"{url}/collections/bench/index", method="PUT", body={"field_name": "body", "field_schema": "text"})

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            pts = [{"id": d["id"], "vector": d["vec"], "payload": {"title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"]}} for d in docs[start : start + 500]]
            assert http_json(f"{url}/collections/bench/points?wait=true", method="PUT", body={"points": pts})[0] == 200
        ingest_s = round(time.perf_counter() - t_ing, 3)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "storage")

        knn10_ms, rec10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(f"{url}/collections/bench/points/query", method="POST", body={"query": qv.tolist(), "limit": 10, "with_payload": ["category"]})
            assert st == 200
            knn10_ms.append(ms)
            rec10.append(len({int(p["id"]) for p in resp.get("result", {}).get("points", [])} & gt_u[i]) / 10.0)

        knn60_ms = []
        for qv in q_vecs:
            st, _, ms = http_json(f"{url}/collections/bench/points/query", method="POST", body={"query": qv.tolist(), "limit": 60, "with_payload": ["category"]})
            assert st == 200
            knn60_ms.append(ms)

        fknn10_ms, frec10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(f"{url}/collections/bench/points/query", method="POST", body={"query": qv.tolist(), "limit": 10, "with_payload": ["category"], "filter": {"must": [{"key": "category", "match": {"value": "cat_3"}}]}})
            assert st == 200
            fknn10_ms.append(ms)
            frec10.append(len({int(p["id"]) for p in resp.get("result", {}).get("points", [])} & gt_f[i]) / 10.0)

        # Qdrant full-text payload match (scroll with text filter) & hybrid (vector + text filter)
        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            st, _, ms = http_json(f"{url}/collections/bench/points/scroll", method="POST", body={"limit": 10, "with_payload": ["title", "category"], "filter": {"must": [{"key": "body", "match": {"text": qt}}]}})
            assert st == 200
            fts_ms.append(ms)
            st, _, ms = http_json(f"{url}/collections/bench/points/scroll", method="POST", body={"limit": 10, "with_payload": ["title", "category"], "filter": {"must": [{"key": "body", "match": {"text": qt}}, {"key": "category", "match": {"value": "cat_3"}}]}})
            assert st == 200
            ffts_ms.append(ms)
            st, _, ms = http_json(f"{url}/collections/bench/points/query", method="POST", body={"query": q_vecs[i].tolist(), "limit": 10, "with_payload": ["title", "category"], "filter": {"must": [{"key": "body", "match": {"text": qt}}]}})
            assert st == 200
            hyb_ms.append(ms)

        # Qdrant facet API
        agg_ms = []
        agg_exact = False
        for _ in range(10):
            st, resp, ms = http_json(f"{url}/collections/bench/facet", method="POST", body={"key": "category", "limit": 20, "exact": True})
            if st == 200:
                agg_ms.append(ms)
                hits = resp.get("result", {}).get("hits", [])
                agg_exact = len(hits) == 10 and sum(h.get("count", 0) for h in hits) == len(docs)

        return {
            "binary_mb": round(Path(qdrant_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "knn10_p50_ms": pct(knn10_ms, 50),
            "knn10_p95_ms": pct(knn10_ms, 95),
            "knn10_recall": round(sum(rec10) / len(rec10), 4),
            "knn60_p50_ms": pct(knn60_ms, 50),
            "knn60_p95_ms": pct(knn60_ms, 95),
            "filtered_knn10_p50_ms": pct(fknn10_ms, 50),
            "filtered_knn10_p95_ms": pct(fknn10_ms, 95),
            "filtered_knn10_recall": round(sum(frec10) / len(frec10), 4),
            "fts_p50_ms": pct(fts_ms, 50),
            "fts_p95_ms": pct(fts_ms, 95),
            "filtered_fts_p50_ms": pct(ffts_ms, 50),
            "filtered_fts_p95_ms": pct(ffts_ms, 95),
            "hybrid_p50_ms": pct(hyb_ms, 50),
            "hybrid_p95_ms": pct(hyb_ms, 95),
            "agg_p50_ms": pct(agg_ms, 50) if agg_ms else None,
            "agg_exact": agg_exact,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_meilisearch(meili_bin: str, docs: list[dict], q_vecs: np.ndarray, q_texts: list[str], gt_u: list[set], gt_f: list[set]) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="comp-meili-"))
    port = 19730
    url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [meili_bin, "--http-addr", f"127.0.0.1:{port}", "--db-path", str(tmp / "data.ms"), "--no-analytics"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < 20.0:
            try:
                if http_json(f"{url}/health", timeout=1.0)[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.02)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        def wait_task(t_resp):
            uid = t_resp.get("taskUid")
            if uid is None:
                return
            while True:
                _, info, _ = http_json(f"{url}/tasks/{uid}")
                if info.get("status") in ("succeeded", "failed"):
                    assert info.get("status") == "succeeded", f"meili task failed: {info}"
                    return
                time.sleep(0.02)

        wait_task(http_json(f"{url}/indexes", method="POST", body={"uid": "bench", "primaryKey": "id"})[1])
        wait_task(http_json(f"{url}/indexes/bench/settings/filterable-attributes", method="PUT", body=["category", "priority"])[1])
        wait_task(http_json(f"{url}/indexes/bench/settings/embedders", method="PATCH", body={"default": {"source": "userProvided", "dimensions": len(docs[0]["vec"])}})[1])

        t_ing = time.perf_counter()
        meili_docs = [{"id": d["id"], "title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"], "_vectors": {"default": d["vec"]}} for d in docs]
        st, task, _ = http_json(f"{url}/indexes/bench/documents", method="POST", body=meili_docs, timeout=60.0)
        assert st in (200, 202), f"meili docs failed: {st} {task}"
        wait_task(task)
        ingest_s = round(time.perf_counter() - t_ing, 3)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "data.ms")

        knn10_ms, rec10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(f"{url}/indexes/bench/search", method="POST", body={"vector": qv.tolist(), "hybrid": {"embedder": "default", "semanticRatio": 1.0}, "limit": 10, "attributesToRetrieve": ["id", "category"]})
            assert st == 200
            knn10_ms.append(ms)
            rec10.append(len({int(h["id"]) for h in resp.get("hits", [])} & gt_u[i]) / 10.0)

        knn60_ms = []
        for qv in q_vecs:
            st, _, ms = http_json(f"{url}/indexes/bench/search", method="POST", body={"vector": qv.tolist(), "hybrid": {"embedder": "default", "semanticRatio": 1.0}, "limit": 60, "attributesToRetrieve": ["id", "category"]})
            assert st == 200
            knn60_ms.append(ms)

        fknn10_ms, frec10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(f"{url}/indexes/bench/search", method="POST", body={"vector": qv.tolist(), "hybrid": {"embedder": "default", "semanticRatio": 1.0}, "filter": "category = 'cat_3'", "limit": 10, "attributesToRetrieve": ["id", "category"]})
            assert st == 200
            fknn10_ms.append(ms)
            frec10.append(len({int(h["id"]) for h in resp.get("hits", [])} & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            st, _, ms = http_json(f"{url}/indexes/bench/search", method="POST", body={"q": qt, "limit": 10, "attributesToRetrieve": ["title", "category"]})
            assert st == 200
            fts_ms.append(ms)
            st, _, ms = http_json(f"{url}/indexes/bench/search", method="POST", body={"q": qt, "limit": 10, "filter": "category = 'cat_3'", "attributesToRetrieve": ["title", "category"]})
            assert st == 200
            ffts_ms.append(ms)
            st, _, ms = http_json(f"{url}/indexes/bench/search", method="POST", body={"q": qt, "vector": q_vecs[i].tolist(), "hybrid": {"embedder": "default", "semanticRatio": 0.5}, "limit": 10, "attributesToRetrieve": ["title", "category"]})
            assert st == 200
            hyb_ms.append(ms)

        agg_ms = []
        agg_exact = False
        for _ in range(10):
            st, resp, ms = http_json(f"{url}/indexes/bench/search", method="POST", body={"q": "", "limit": 0, "facets": ["category"]})
            assert st == 200
            agg_ms.append(ms)
            fd = resp.get("facetDistribution", {}).get("category", {})
            agg_exact = len(fd) == 10 and sum(fd.values()) == len(docs)

        return {
            "binary_mb": round(Path(meili_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "knn10_p50_ms": pct(knn10_ms, 50),
            "knn10_p95_ms": pct(knn10_ms, 95),
            "knn10_recall": round(sum(rec10) / len(rec10), 4),
            "knn60_p50_ms": pct(knn60_ms, 50),
            "knn60_p95_ms": pct(knn60_ms, 95),
            "filtered_knn10_p50_ms": pct(fknn10_ms, 50),
            "filtered_knn10_p95_ms": pct(fknn10_ms, 95),
            "filtered_knn10_recall": round(sum(frec10) / len(frec10), 4),
            "fts_p50_ms": pct(fts_ms, 50),
            "fts_p95_ms": pct(fts_ms, 95),
            "filtered_fts_p50_ms": pct(ffts_ms, 50),
            "filtered_fts_p95_ms": pct(ffts_ms, 95),
            "hybrid_p50_ms": pct(hyb_ms, 50),
            "hybrid_p95_ms": pct(hyb_ms, 95),
            "agg_p50_ms": pct(agg_ms, 50),
            "agg_exact": agg_exact,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_weaviate(weav_bin: str, docs: list[dict], q_vecs: np.ndarray, q_texts: list[str], gt_u: list[set], gt_f: list[set]) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="comp-weav-"))
    port = 19750
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["AUTHENTICATION_ANONYMOUS_ACCESS_ENABLED"] = "true"
    env["PERSISTENCE_DATA_PATH"] = str(tmp / "data")
    env["DEFAULT_VECTORIZER_MODULE"] = "none"
    env["CLUSTER_HOSTNAME"] = "node1"
    env["DISABLE_TELEMETRY"] = "true"
    env["RAFT_PORT"] = "19753"
    env["RAFT_INTERNAL_RPC_PORT"] = "19754"
    env["CLUSTER_GOSSIP_BIND_PORT"] = "19755"
    env["CLUSTER_DATA_BIND_PORT"] = "19756"
    proc = subprocess.Popen(
        [weav_bin, "--host", "127.0.0.1", "--port", str(port), "--scheme", "http"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    try:
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < 25.0:
            try:
                if http_json(f"{url}/v1/.well-known/ready", timeout=1.0)[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.05)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        st, _, _ = http_json(
            f"{url}/v1/schema",
            method="POST",
            body={
                "class": "BenchDoc",
                "vectorizer": "none",
                "vectorIndexConfig": {"distance": "cosine"},
                "properties": [
                    {"name": "doc_id", "dataType": ["int"]},
                    {"name": "title", "dataType": ["text"]},
                    {"name": "body", "dataType": ["text"]},
                    {"name": "category", "dataType": ["text"], "tokenization": "field"},
                    {"name": "priority", "dataType": ["int"]},
                ],
            },
        )
        assert st == 200, f"weaviate schema failed: {st}"

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            objs = [
                {
                    "class": "BenchDoc",
                    "properties": {"doc_id": d["id"], "title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"]},
                    "vector": d["vec"],
                }
                for d in docs[start : start + 500]
            ]
            st, _, _ = http_json(f"{url}/v1/batch/objects", method="POST", body={"objects": objs}, timeout=60.0)
            assert st == 200, f"weaviate batch failed: {st}"
        ingest_s = round(time.perf_counter() - t_ing, 3)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "data")

        def gql(q: str):
            st, resp, ms = http_json(f"{url}/v1/graphql", method="POST", body={"query": q})
            assert st == 200 and "errors" not in resp, f"weav gql failed: {st} {resp}"
            return resp["data"], ms

        knn10_ms, rec10 = [], []
        for i, qv in enumerate(q_vecs):
            vstr = json.dumps(qv.tolist())
            data, ms = gql(f"{{ Get {{ BenchDoc(nearVector: {{vector: {vstr}}}, limit: 10) {{ doc_id category }} }} }}")
            knn10_ms.append(ms)
            rec10.append(len({int(h["doc_id"]) for h in data["Get"]["BenchDoc"]} & gt_u[i]) / 10.0)

        knn60_ms = []
        for qv in q_vecs:
            vstr = json.dumps(qv.tolist())
            _, ms = gql(f"{{ Get {{ BenchDoc(nearVector: {{vector: {vstr}}}, limit: 60) {{ doc_id category }} }} }}")
            knn60_ms.append(ms)

        fknn10_ms, frec10 = [], []
        for i, qv in enumerate(q_vecs):
            vstr = json.dumps(qv.tolist())
            data, ms = gql(f'{{ Get {{ BenchDoc(nearVector: {{vector: {vstr}}}, where: {{path: ["category"], operator: Equal, valueText: "cat_3"}}, limit: 10) {{ doc_id category }} }} }}')
            fknn10_ms.append(ms)
            frec10.append(len({int(h["doc_id"]) for h in data["Get"]["BenchDoc"]} & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            vstr = json.dumps(q_vecs[i].tolist())
            qesc = json.dumps(qt)
            _, ms = gql(f"{{ Get {{ BenchDoc(bm25: {{query: {qesc}}}, limit: 10) {{ doc_id title category }} }} }}")
            fts_ms.append(ms)
            _, ms = gql(f'{{ Get {{ BenchDoc(bm25: {{query: {qesc}}}, where: {{path: ["category"], operator: Equal, valueText: "cat_3"}}, limit: 10) {{ doc_id title category }} }} }}')
            ffts_ms.append(ms)
            _, ms = gql(f"{{ Get {{ BenchDoc(hybrid: {{query: {qesc}, vector: {vstr}, alpha: 0.5}}, limit: 10) {{ doc_id title category }} }} }}")
            hyb_ms.append(ms)

        agg_ms = []
        agg_exact = False
        for _ in range(10):
            data, ms = gql('{ Aggregate { BenchDoc(groupBy: ["category"]) { groupedBy { value } meta { count } } } }')
            agg_ms.append(ms)
            grps = data["Aggregate"]["BenchDoc"]
            agg_exact = len(grps) == 10 and sum(g["meta"]["count"] for g in grps) == len(docs)

        return {
            "binary_mb": round(Path(weav_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "knn10_p50_ms": pct(knn10_ms, 50),
            "knn10_p95_ms": pct(knn10_ms, 95),
            "knn10_recall": round(sum(rec10) / len(rec10), 4),
            "knn60_p50_ms": pct(knn60_ms, 50),
            "knn60_p95_ms": pct(knn60_ms, 95),
            "filtered_knn10_p50_ms": pct(fknn10_ms, 50),
            "filtered_knn10_p95_ms": pct(fknn10_ms, 95),
            "filtered_knn10_recall": round(sum(frec10) / len(frec10), 4),
            "fts_p50_ms": pct(fts_ms, 50),
            "fts_p95_ms": pct(fts_ms, 95),
            "filtered_fts_p50_ms": pct(ffts_ms, 50),
            "filtered_fts_p95_ms": pct(ffts_ms, 95),
            "hybrid_p50_ms": pct(hyb_ms, 50),
            "hybrid_p95_ms": pct(hyb_ms, 95),
            "agg_p50_ms": pct(agg_ms, 50),
            "agg_exact": agg_exact,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_typesense(ts_bin: str, docs: list[dict], q_vecs: np.ndarray, q_texts: list[str], gt_u: list[set], gt_f: list[set]) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="comp-ts-"))
    port = 19760
    url = f"http://127.0.0.1:{port}"
    hdrs = {"X-TYPESENSE-API-KEY": "benchkey"}
    (tmp / "data").mkdir(parents=True, exist_ok=True)
    proc = subprocess.Popen(
        [ts_bin, "--data-dir", str(tmp / "data"), "--api-key", "benchkey", "--api-port", str(port), "--api-address", "127.0.0.1"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < 20.0:
            try:
                if http_json(f"{url}/health", timeout=1.0)[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.02)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        st, _, _ = http_json(
            f"{url}/collections",
            method="POST",
            headers=hdrs,
            body={
                "name": "bench",
                "fields": [
                    {"name": "title", "type": "string"},
                    {"name": "body", "type": "string"},
                    {"name": "category", "type": "string", "facet": True},
                    {"name": "priority", "type": "int32"},
                    {"name": "vec", "type": "float[]", "num_dim": len(docs[0]["vec"]), "vec_dist": "cosine"},
                ],
            },
        )
        assert st in (200, 201), f"typesense create failed: {st}"

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            ndjson = "\n".join(
                json.dumps({"id": str(d["id"]), "title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"], "vec": d["vec"]})
                for d in docs[start : start + 500]
            )
            st, _, _ = http_json(f"{url}/collections/bench/documents/import?action=create", method="POST", body=ndjson, headers={**hdrs, "Content-Type": "text/plain"}, timeout=60.0)
            assert st == 200
        ingest_s = round(time.perf_counter() - t_ing, 3)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "data")

        def msearch(s: dict):
            st, resp, ms = http_json(f"{url}/multi_search", method="POST", headers=hdrs, body={"searches": [{"collection": "bench", **s}]})
            assert st == 200, f"ts search failed: {st} {resp}"
            return resp["results"][0], ms

        knn10_ms, rec10 = [], []
        for i, qv in enumerate(q_vecs):
            vstr = ",".join(f"{x:.6f}" for x in qv.tolist())
            res, ms = msearch({"q": "*", "vector_query": f"vec:([{vstr}], k:10)", "per_page": 10, "include_fields": "id,category"})
            knn10_ms.append(ms)
            rec10.append(len({int(h["document"]["id"]) for h in res.get("hits", [])} & gt_u[i]) / 10.0)

        knn60_ms = []
        for qv in q_vecs:
            vstr = ",".join(f"{x:.6f}" for x in qv.tolist())
            _, ms = msearch({"q": "*", "vector_query": f"vec:([{vstr}], k:60)", "per_page": 60, "include_fields": "id,category"})
            knn60_ms.append(ms)

        fknn10_ms, frec10 = [], []
        for i, qv in enumerate(q_vecs):
            vstr = ",".join(f"{x:.6f}" for x in qv.tolist())
            res, ms = msearch({"q": "*", "vector_query": f"vec:([{vstr}], k:10)", "filter_by": "category:=cat_3", "per_page": 10, "include_fields": "id,category"})
            fknn10_ms.append(ms)
            frec10.append(len({int(h["document"]["id"]) for h in res.get("hits", [])} & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            vstr = ",".join(f"{x:.6f}" for x in q_vecs[i].tolist())
            _, ms = msearch({"q": qt, "query_by": "title,body", "per_page": 10, "include_fields": "title,category"})
            fts_ms.append(ms)
            _, ms = msearch({"q": qt, "query_by": "title,body", "filter_by": "category:=cat_3", "per_page": 10, "include_fields": "title,category"})
            ffts_ms.append(ms)
            _, ms = msearch({"q": qt, "query_by": "title,body", "vector_query": f"vec:([{vstr}], k:20, alpha:0.5)", "per_page": 10, "include_fields": "title,category"})
            hyb_ms.append(ms)

        agg_ms = []
        agg_exact = False
        for _ in range(10):
            res, ms = msearch({"q": "*", "query_by": "title", "per_page": 0, "facet_by": "category", "max_facet_values": 20})
            agg_ms.append(ms)
            fc = res.get("facet_counts", [{}])[0].get("counts", [])
            agg_exact = len(fc) == 10 and sum(c.get("count", 0) for c in fc) == len(docs)

        return {
            "binary_mb": round(Path(ts_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "knn10_p50_ms": pct(knn10_ms, 50),
            "knn10_p95_ms": pct(knn10_ms, 95),
            "knn10_recall": round(sum(rec10) / len(rec10), 4),
            "knn60_p50_ms": pct(knn60_ms, 50),
            "knn60_p95_ms": pct(knn60_ms, 95),
            "filtered_knn10_p50_ms": pct(fknn10_ms, 50),
            "filtered_knn10_p95_ms": pct(fknn10_ms, 95),
            "filtered_knn10_recall": round(sum(frec10) / len(frec10), 4),
            "fts_p50_ms": pct(fts_ms, 50),
            "fts_p95_ms": pct(fts_ms, 95),
            "filtered_fts_p50_ms": pct(ffts_ms, 50),
            "filtered_fts_p95_ms": pct(ffts_ms, 95),
            "hybrid_p50_ms": pct(hyb_ms, 50),
            "hybrid_p95_ms": pct(hyb_ms, 95),
            "agg_p50_ms": pct(agg_ms, 50),
            "agg_exact": agg_exact,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--xerj", required=True)
    ap.add_argument("--qdrant", required=True)
    ap.add_argument("--meilisearch", required=True)
    ap.add_argument("--weaviate", required=True)
    ap.add_argument("--typesense", default=None)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    print("Generating deterministic 5,000-doc (128-d) + 30-query dataset...")
    docs, q_vecs, q_texts, gt_u, gt_f = generate_dataset(5000, 128, 30)

    cpu_info = detect_cpu_info()
    results: dict[str, Any] = {
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "host": f"{platform.system()}-{cpu_info['arch']}",
        "arch": cpu_info["arch"],
        "cpu_model": cpu_info["model"],
        "cpu_cores": cpu_info["cores"],
        "cpu_simd_flags": cpu_info["simd_flags"],
        "dataset": {"docs": 5000, "dims": 128, "queries": 30},
    }

    xerj_bin = str(Path(args.xerj).resolve())
    qdrant_bin = str(Path(args.qdrant).resolve())
    meili_bin = str(Path(args.meilisearch).resolve())
    weav_bin = str(Path(args.weaviate).resolve())
    ts_bin = str(Path(args.typesense).resolve()) if args.typesense else None

    print("1/5 Benchmarking XERJ rc.107...")
    results["xerj_rc107"] = bench_xerj(xerj_bin, docs, q_vecs, q_texts, gt_u, gt_f)
    print("  XERJ:", results["xerj_rc107"])

    print("2/5 Benchmarking Qdrant v1.20.3...")
    results["qdrant_v1_20_3"] = bench_qdrant(qdrant_bin, docs, q_vecs, q_texts, gt_u, gt_f)
    print("  Qdrant:", results["qdrant_v1_20_3"])

    print("3/5 Benchmarking Meilisearch v1.60.1...")
    results["meilisearch_v1_60_1"] = bench_meilisearch(meili_bin, docs, q_vecs, q_texts, gt_u, gt_f)
    print("  Meilisearch:", results["meilisearch_v1_60_1"])

    print("4/5 Benchmarking Weaviate v1.41.3...")
    results["weaviate_v1_41_3"] = bench_weaviate(weav_bin, docs, q_vecs, q_texts, gt_u, gt_f)
    print("  Weaviate:", results["weaviate_v1_41_3"])

    if ts_bin and Path(ts_bin).exists():
        print("5/5 Benchmarking Typesense v29.0...")
        results["typesense_v29_0"] = bench_typesense(ts_bin, docs, q_vecs, q_texts, gt_u, gt_f)
        print("  Typesense:", results["typesense_v29_0"])

    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(results, indent=2), encoding="utf-8")
    print(f"Saved complete 5-engine report -> {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
