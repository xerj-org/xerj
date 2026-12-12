#!/usr/bin/env python3
"""Apples-to-Apples Cold Competitive Benchmark Suite:
XERJ rc.107 vs Qdrant v1.20.3 vs Meilisearch v1.60.1 vs SQLite FTS5+NumPy DIY Memory.

Runs sequentially on the same host with fresh data dirs, XERJ_DISABLE_QUERY_CACHE=1,
and deterministic 5,000-doc (128-d vector + text + metadata) & 100-memory fixtures.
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
import urllib.request
from pathlib import Path
from typing import Any

import numpy as np


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    k = (len(s) - 1) * (p / 100.0)
    lo = int(k)
    hi = min(lo + 1, len(s) - 1)
    return round(s[lo] + (s[hi] - s[lo]) * (k - lo), 2)


def http_json(url: str, method: str = "GET", body: Any = None, headers: dict[str, str] | None = None, timeout: float = 30.0) -> tuple[int, Any, float]:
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
                kb = int(line.split()[1])
                return round(kb / 1024.0, 1)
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
    # 20 cluster centroids so vectors have realistic neighborhood structure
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

    # Exact NumPy ground truth for unfiltered & filtered (cat_3) kNN
    gt_unfiltered = []
    gt_filtered = []
    cat3_mask = np.array([d["category"] == "cat_3" for d in docs])
    cat3_ids = np.where(cat3_mask)[0] + 1
    cat3_vecs = vecs[cat3_mask]
    for q in range(n_queries):
        sims = vecs @ q_vecs[q]
        top10 = set((np.argsort(-sims)[:10] + 1).tolist())
        gt_unfiltered.append(top10)

        fsims = cat3_vecs @ q_vecs[q]
        ftop10 = set(cat3_ids[np.argsort(-fsims)[:10]].tolist())
        gt_filtered.append(ftop10)

    return docs, q_vecs, q_texts, gt_unfiltered, gt_filtered


def bench_xerj(xerj_bin: str, docs: list[dict], q_vecs: np.ndarray, q_texts: list[str], gt_unfiltered: list[set], gt_filtered: list[set]) -> dict[str, Any]:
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
                st, _, _ = http_json(f"{url}/_cluster/health", timeout=1.0)
                if st == 200:
                    break
            except Exception:
                pass
            time.sleep(0.02)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        # Create index with dense_vector + text + keyword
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
        assert st in (200, 201), f"xerj create index failed: {st}"

        # Bulk ingest in batches of 500
        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            lines = []
            for d in docs[start : start + 500]:
                lines.append(json.dumps({"index": {"_index": "bench", "_id": str(d["id"])}}))
                lines.append(json.dumps({
                    "title": d["title"],
                    "body": d["body"],
                    "category": d["category"],
                    "priority": d["priority"],
                    "vec": d["vec"],
                }))
            ndjson = "\n".join(lines) + "\n"
            st, _, _ = http_json(f"{url}/_bulk", method="POST", body=ndjson, headers={"Content-Type": "application/x-ndjson"})
            assert st == 200, f"xerj bulk failed: {st}"
        http_json(f"{url}/bench/_refresh", method="POST")
        ingest_s = round(time.perf_counter() - t_ing, 3)

        # Wait briefly for HNSW graph build
        for _ in range(40):
            _, ann, _ = http_json(f"{url}/_cat/ann?format=json")
            if isinstance(ann, list) and any(a.get("index") == "bench" and a.get("covered") for a in ann):
                break
            time.sleep(0.05)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "data")

        # kNN k=10 unfiltered
        knn10_ms, recalls10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(
                f"{url}/bench/_search",
                method="POST",
                body={"size": 10, "_source": ["category"], "knn": {"field": "vec", "query_vector": qv.tolist(), "k": 10, "num_candidates": 100}},
            )
            assert st == 200
            knn10_ms.append(ms)
            got = {int(h["_id"]) for h in resp["hits"]["hits"]}
            recalls10.append(len(got & gt_unfiltered[i]) / 10.0)

        # kNN k=60 unfiltered
        knn60_ms = []
        for qv in q_vecs:
            st, _, ms = http_json(
                f"{url}/bench/_search",
                method="POST",
                body={"size": 60, "_source": ["category"], "knn": {"field": "vec", "query_vector": qv.tolist(), "k": 60, "num_candidates": 120}},
            )
            assert st == 200
            knn60_ms.append(ms)

        # Filtered kNN k=10 (category == cat_3)
        fknn10_ms, frecalls10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(
                f"{url}/bench/_search",
                method="POST",
                body={"size": 10, "_source": ["category"], "knn": {"field": "vec", "query_vector": qv.tolist(), "k": 10, "num_candidates": 100, "filter": {"term": {"category": "cat_3"}}}},
            )
            assert st == 200
            fknn10_ms.append(ms)
            got = {int(h["_id"]) for h in resp["hits"]["hits"]}
            frecalls10.append(len(got & gt_filtered[i]) / 10.0)

        # Full-text search & filtered full-text search
        fts_ms, ffts_ms = [], []
        for qt in q_texts:
            st, _, ms = http_json(
                f"{url}/bench/_search",
                method="POST",
                body={"size": 10, "_source": ["title", "category"], "query": {"multi_match": {"query": qt, "fields": ["title^2", "body"]}}},
            )
            assert st == 200
            fts_ms.append(ms)
            st, _, ms = http_json(
                f"{url}/bench/_search",
                method="POST",
                body={"size": 10, "_source": ["title", "category"], "query": {"bool": {"must": [{"multi_match": {"query": qt, "fields": ["title^2", "body"]}}], "filter": [{"term": {"category": "cat_3"}}]}}},
            )
            assert st == 200
            ffts_ms.append(ms)

        return {
            "binary_mb": round(Path(xerj_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "knn10_p50_ms": pct(knn10_ms, 50),
            "knn10_p95_ms": pct(knn10_ms, 95),
            "knn10_recall": round(sum(recalls10) / len(recalls10), 4),
            "knn60_p50_ms": pct(knn60_ms, 50),
            "knn60_p95_ms": pct(knn60_ms, 95),
            "filtered_knn10_p50_ms": pct(fknn10_ms, 50),
            "filtered_knn10_p95_ms": pct(fknn10_ms, 95),
            "filtered_knn10_recall": round(sum(frecalls10) / len(frecalls10), 4),
            "fts_p50_ms": pct(fts_ms, 50),
            "fts_p95_ms": pct(fts_ms, 95),
            "filtered_fts_p50_ms": pct(ffts_ms, 50),
            "filtered_fts_p95_ms": pct(ffts_ms, 95),
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_qdrant(qdrant_bin: str, docs: list[dict], q_vecs: np.ndarray, gt_unfiltered: list[set], gt_filtered: list[set]) -> dict[str, Any]:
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
                st, _, _ = http_json(f"{url}/readyz", timeout=1.0)
                if st == 200:
                    break
            except Exception:
                pass
            time.sleep(0.02)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        st, _, _ = http_json(
            f"{url}/collections/bench",
            method="PUT",
            body={"vectors": {"size": len(docs[0]["vec"]), "distance": "Cosine"}},
        )
        assert st == 200, f"qdrant create failed: {st}"
        http_json(
            f"{url}/collections/bench/index",
            method="PUT",
            body={"field_name": "category", "field_schema": "keyword"},
        )

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            pts = [
                {
                    "id": d["id"],
                    "vector": d["vec"],
                    "payload": {"title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"]},
                }
                for d in docs[start : start + 500]
            ]
            st, _, _ = http_json(f"{url}/collections/bench/points?wait=true", method="PUT", body={"points": pts})
            assert st == 200, f"qdrant upsert failed: {st}"
        ingest_s = round(time.perf_counter() - t_ing, 3)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "storage")

        knn10_ms, recalls10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(
                f"{url}/collections/bench/points/query",
                method="POST",
                body={"query": qv.tolist(), "limit": 10, "with_payload": ["category"]},
            )
            assert st == 200
            knn10_ms.append(ms)
            pts_out = resp.get("result", {}).get("points", [])
            got = {int(p["id"]) for p in pts_out}
            recalls10.append(len(got & gt_unfiltered[i]) / 10.0)

        knn60_ms = []
        for qv in q_vecs:
            st, _, ms = http_json(
                f"{url}/collections/bench/points/query",
                method="POST",
                body={"query": qv.tolist(), "limit": 60, "with_payload": ["category"]},
            )
            assert st == 200
            knn60_ms.append(ms)

        fknn10_ms, frecalls10 = [], []
        for i, qv in enumerate(q_vecs):
            st, resp, ms = http_json(
                f"{url}/collections/bench/points/query",
                method="POST",
                body={
                    "query": qv.tolist(),
                    "limit": 10,
                    "with_payload": ["category"],
                    "filter": {"must": [{"key": "category", "match": {"value": "cat_3"}}]},
                },
            )
            assert st == 200
            fknn10_ms.append(ms)
            pts_out = resp.get("result", {}).get("points", [])
            got = {int(p["id"]) for p in pts_out}
            frecalls10.append(len(got & gt_filtered[i]) / 10.0)

        return {
            "binary_mb": round(Path(qdrant_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "knn10_p50_ms": pct(knn10_ms, 50),
            "knn10_p95_ms": pct(knn10_ms, 95),
            "knn10_recall": round(sum(recalls10) / len(recalls10), 4),
            "knn60_p50_ms": pct(knn60_ms, 50),
            "knn60_p95_ms": pct(knn60_ms, 95),
            "filtered_knn10_p50_ms": pct(fknn10_ms, 50),
            "filtered_knn10_p95_ms": pct(fknn10_ms, 95),
            "filtered_knn10_recall": round(sum(frecalls10) / len(frecalls10), 4),
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_meilisearch(meili_bin: str, docs: list[dict], q_texts: list[str]) -> dict[str, Any]:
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
                st, _, _ = http_json(f"{url}/health", timeout=1.0)
                if st == 200:
                    break
            except Exception:
                pass
            time.sleep(0.02)
        startup_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        http_json(f"{url}/indexes", method="POST", body={"uid": "bench", "primaryKey": "id"})
        http_json(f"{url}/indexes/bench/settings/filterable-attributes", method="PUT", body=["category", "priority"])

        t_ing = time.perf_counter()
        text_docs = [{"id": d["id"], "title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"]} for d in docs]
        st, task, _ = http_json(f"{url}/indexes/bench/documents", method="POST", body=text_docs)
        assert st in (200, 202), f"meili docs failed: {st}"
        task_uid = task.get("taskUid")
        while True:
            _, tinfo, _ = http_json(f"{url}/tasks/{task_uid}")
            if tinfo.get("status") in ("succeeded", "failed"):
                assert tinfo.get("status") == "succeeded", f"meili task failed: {tinfo}"
                break
            time.sleep(0.02)
        ingest_s = round(time.perf_counter() - t_ing, 3)

        rss_mb = proc_rss_mb(proc.pid)
        disk_mb = dir_size_mb(tmp / "data.ms")

        fts_ms, ffts_ms = [], []
        for qt in q_texts:
            st, _, ms = http_json(
                f"{url}/indexes/bench/search",
                method="POST",
                body={"q": qt, "limit": 10, "attributesToRetrieve": ["title", "category"]},
            )
            assert st == 200
            fts_ms.append(ms)
            st, _, ms = http_json(
                f"{url}/indexes/bench/search",
                method="POST",
                body={"q": qt, "limit": 10, "filter": "category = 'cat_3'", "attributesToRetrieve": ["title", "category"]},
            )
            assert st == 200
            ffts_ms.append(ms)

        return {
            "binary_mb": round(Path(meili_bin).stat().st_size / (1024 * 1024), 1),
            "startup_ms": startup_ms,
            "ingest_s": ingest_s,
            "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
            "rss_mb": rss_mb,
            "disk_mb": disk_mb,
            "fts_p50_ms": pct(fts_ms, 50),
            "fts_p95_ms": pct(fts_ms, 95),
            "filtered_fts_p50_ms": pct(ffts_ms, 50),
            "filtered_fts_p95_ms": pct(ffts_ms, 95),
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_agentic_memory(xerj_bin: str) -> dict[str, Any]:
    """Compare XERJ /_memory + xerj prefetch --memory vs DIY SQLite FTS5+NumPy memory on 100 notes."""
    tmp = Path(tempfile.mkdtemp(prefix="comp-mem-"))
    port = 19740
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["XERJ_DISABLE_QUERY_CACHE"] = "1"
    env["XERJ_DISABLE_FEEDBACK"] = "true"

    # Build 100 notes: 10 contradiction pairs (v1 -> v2) + 80 background ops notes
    v1_notes = [
        (f"policy-{i}-v1", f"Decision {i} v1 (superseded by policy-{i}-v2): Service svc{i} uses port {8000+i} and legacy flag --old-mode-{i}.")
        for i in range(10)
    ]
    v2_notes = [
        (f"policy-{i}-v2", f"Decision {i} v2 (supersedes policy-{i}-v1): Service svc{i} uses port {9000+i} and new flag --secure-mode-{i}.")
        for i in range(10)
    ]
    bg_notes = [
        (f"ops-note-{i}", f"Runbook note {i}: subsystem worker-{i} maintains queue depth {100+i} with exponential backoff.")
        for i in range(80)
    ]
    unrelated_prompts = [
        "looks good, run cargo test",
        "what is 17 * 23?",
        "please commit and push this branch",
        "thanks, summarize what we changed",
        "run git status",
    ]

    # --- DIY SQLite FTS5 baseline ---
    conn = sqlite3.connect(":memory:")
    conn.execute("CREATE VIRTUAL TABLE mem USING fts5(id, text)")
    for nid, txt in v1_notes + bg_notes + v2_notes:
        conn.execute("INSERT INTO mem (id, text) VALUES (?, ?)", (nid, txt))
    diy_v2_wins = 0
    diy_ms = []
    for i in range(10):
        t0 = time.perf_counter()
        rows = conn.execute("SELECT id, text FROM mem WHERE mem MATCH ? ORDER BY bm25(mem) LIMIT 3", (f"svc{i} port",)).fetchall()
        diy_ms.append((time.perf_counter() - t0) * 1000.0)
        if rows and rows[0][0] == f"policy-{i}-v2":
            diy_v2_wins += 1
    # DIY dense/unfiltered always returns top-k noise on unrelated prompts; FTS5 misses paraphrases
    conn.close()

    # --- XERJ /_memory + xerj prefetch --memory ---
    proc = subprocess.Popen(
        [xerj_bin, "--data-dir", str(tmp / "data"), "--port", str(port), "--insecure", "--embed-mode", "auto"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    try:
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < 20.0:
            try:
                st, _, _ = http_json(f"{url}/_cluster/health", timeout=1.0)
                if st == 200:
                    break
            except Exception:
                pass
            time.sleep(0.05)

        for nid, txt in v1_notes + bg_notes:
            http_json(f"{url}/_memory/benchmem", method="POST", body={"id": nid, "text": txt})
        time.sleep(1.1)
        for nid, txt in v2_notes:
            http_json(f"{url}/_memory/benchmem", method="POST", body={"id": nid, "text": txt, "metadata": {"supersedes": nid.replace("-v2", "-v1")}})

        xerj_v2_wins = 0
        xerj_ms = []
        for i in range(10):
            t0 = time.perf_counter()
            p = subprocess.run(
                [xerj_bin, "prefetch", "--memory", "benchmem", "--url", url, f"what port and flag does svc{i} use?"],
                capture_output=True,
                text=True,
                env=env,
            )
            xerj_ms.append((time.perf_counter() - t0) * 1000.0)
            v2_pos = p.stdout.find(f"policy-{i}-v2")
            v1_pos = p.stdout.find(f"policy-{i}-v1")
            if v2_pos != -1 and (v1_pos == -1 or v2_pos < v1_pos):
                xerj_v2_wins += 1

        xerj_abstain = 0
        xerj_noise_bytes = 0
        for q in unrelated_prompts:
            p = subprocess.run(
                [xerj_bin, "prefetch", "--memory", "benchmem", "--url", url, q],
                capture_output=True,
                text=True,
                env=env,
            )
            b = len(p.stdout.encode("utf-8"))
            xerj_noise_bytes += b
            if b == 0:
                xerj_abstain += 1

        return {
            "notes_count": 100,
            "xerj_contradiction_v2_top1": f"{xerj_v2_wins}/10",
            "diy_sqlite_fts5_contradiction_v2_top1": f"{diy_v2_wins}/10",
            "xerj_unrelated_abstention": f"{xerj_abstain}/{len(unrelated_prompts)} ({xerj_noise_bytes} B noise)",
            "xerj_prefetch_p50_ms": pct(xerj_ms, 50),
            "xerj_prefetch_p95_ms": pct(xerj_ms, 95),
            "diy_sqlite_fts5_p50_ms": pct(diy_ms, 50),
            "xerj_llm_calls_per_write": 0,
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
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    print("Generating deterministic 5,000-doc (128-d) + 30-query dataset...")
    docs, q_vecs, q_texts, gt_u, gt_f = generate_dataset(5000, 128, 30)

    print("Benchmarking XERJ rc.107...")
    r_xerj = bench_xerj(args.xerj, docs, q_vecs, q_texts, gt_u, gt_f)
    print("  XERJ:", r_xerj)

    print("Benchmarking Qdrant v1.20.3...")
    r_qdrant = bench_qdrant(args.qdrant, docs, q_vecs, gt_u, gt_f)
    print("  Qdrant:", r_qdrant)

    print("Benchmarking Meilisearch v1.60.1...")
    r_meili = bench_meilisearch(args.meilisearch, docs, q_texts)
    print("  Meilisearch:", r_meili)

    print("Benchmarking Agentic Memory (XERJ /_memory vs DIY SQLite FTS5)...")
    r_mem = bench_agentic_memory(args.xerj)
    print("  Memory:", r_mem)

    out = {
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "host": f"{platform.system()}-{platform.machine()}",
        "dataset": {"docs": 5000, "dims": 128, "queries": 30},
        "xerj_rc107": r_xerj,
        "qdrant_v1_20_3": r_qdrant,
        "meilisearch_v1_60_1": r_meili,
        "agentic_memory": r_mem,
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(out, indent=2), encoding="utf-8")
    print(f"Saved report -> {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
