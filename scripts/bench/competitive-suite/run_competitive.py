#!/usr/bin/env python3
"""Five-engine cold benchmark: XERJ, Qdrant, Meilisearch, Weaviate, Typesense.

Every engine is an official release binary started as a local process on a
fresh data directory, loaded with the same deterministic 5,000-document
corpus (128-d L2-normalised vectors + title/body text + category/priority),
and queried with the same 30 queries. Recall@10 is scored against exact
NumPy brute force.

Tracks: binary size, first start on an empty data dir, restart on the loaded
dir, bulk ingest, RSS after ingest, disk (apparent and allocated bytes), kNN
k=10 (+ recall@10), kNN k=60, filtered kNN k=10 (+ recall@10), full-text,
filtered full-text, hybrid, and a terms/facet count over `category`.

Each engine runs with its defaults. Two tracks are not like-for-like and are
labelled in the output: Qdrant has no BM25 scorer here, so its full-text and
hybrid tracks are an unranked payload text-match filter (`fts_kind`); and
at 5,000 points Qdrant stays below its HNSW indexing threshold, so its kNN is
exact.

Versions are read from the binaries (or `/v1/meta` for Weaviate), never typed
in. `--runs N` repeats every engine N times, round-robin; `median` is the
per-metric median over runs. `--server-cpus` / `--client-cpus` pin the
engine and this client to fixed CPU sets so that a many-core host does not
inflate per-core thread pools.

Usage:
  python3 run_competitive.py --xerj ./xerj --qdrant ./qdrant \
      --meilisearch ./meilisearch --weaviate ./weaviate \
      --typesense ./typesense-server --runs 3 --out results/run.json
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable

import numpy as np

HARNESS_VERSION = 2
POLL_S = 0.01
START_TIMEOUT_S = 60.0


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
            data = bytes(body)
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
            except ValueError:
                return r.status, raw.decode("utf-8", "replace"), ms
    except urllib.error.HTTPError as e:
        raw = e.read()
        ms = (time.perf_counter() - t0) * 1000.0
        try:
            return e.code, json.loads(raw), ms
        except ValueError:
            return e.code, raw.decode("utf-8", "replace"), ms


def proc_rss_mb(pid: int) -> float:
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return round(int(line.split()[1]) / 1024.0, 1)
    except OSError:
        pass
    return 0.0


def dir_size_mb(path: Path) -> tuple[float, float]:
    """(apparent MiB, allocated MiB). Allocated counts real blocks, so a
    sparse or preallocated file is not charged for bytes it never wrote."""
    apparent = 0
    allocated = 0
    for p in path.rglob("*"):
        try:
            st = p.lstat()
        except OSError:
            continue
        if p.is_file() and not p.is_symlink():
            apparent += st.st_size
            allocated += st.st_blocks * 512
    mib = 1024.0 * 1024.0
    return round(apparent / mib, 2), round(allocated / mib, 2)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_cpus(spec: str | None) -> set[int] | None:
    if not spec:
        return None
    out: set[int] = set()
    for part in spec.split(","):
        if "-" in part:
            a, b = part.split("-", 1)
            out.update(range(int(a), int(b) + 1))
        else:
            out.add(int(part))
    return out


def host_info() -> dict[str, Any]:
    cpu = platform.machine()
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.lower().startswith(("model name", "cpu part")):
                cpu = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    try:
        out = subprocess.run(["lscpu"], capture_output=True, text=True, timeout=10).stdout
        for line in out.splitlines():
            if line.startswith("Model name:"):
                cpu = line.split(":", 1)[1].strip()
                break
    except (OSError, subprocess.SubprocessError):
        pass
    mem_gib = 0.0
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                mem_gib = round(int(line.split()[1]) / 1024.0 / 1024.0, 1)
    except OSError:
        pass
    return {
        "os": platform.system(),
        "arch": platform.machine(),
        "kernel": platform.release(),
        "cpu": cpu,
        "logical_cpus": os.cpu_count(),
        "mem_gib": mem_gib,
        "python": platform.python_version(),
        "numpy": np.__version__,
    }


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
        docs.append({
            "id": i + 1,
            "title": f"Module {t_key}-{i:04d} engineering specification",
            "body": f"Document {i} covers {t_words} in subsystem {t_key} priority {i % 100} cluster {c}.",
            "category": f"cat_{i % 10}",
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


class Server:
    """One engine process: start, wait for health, stop. Restartable on the
    same data dir so first-start and restart are timed the same way."""

    def __init__(self, cmd: list[str], env: dict[str, str], cwd: Path, health_url: str,
                 health_headers: dict[str, str] | None, cpus: set[int] | None):
        self.cmd, self.env, self.cwd = cmd, env, cwd
        self.health_url, self.health_headers, self.cpus = health_url, health_headers, cpus
        self.proc: subprocess.Popen | None = None

    def start(self) -> float:
        def pin() -> None:
            if self.cpus:
                os.sched_setaffinity(0, self.cpus)

        t0 = time.perf_counter()
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            env=self.env, cwd=str(self.cwd), preexec_fn=pin,
        )
        while time.perf_counter() - t0 < START_TIMEOUT_S:
            if self.proc.poll() is not None:
                raise RuntimeError(f"{self.cmd[0]} exited with {self.proc.returncode} before becoming healthy")
            try:
                if http_json(self.health_url, headers=self.health_headers, timeout=1.0)[0] == 200:
                    return round((time.perf_counter() - t0) * 1000.0, 1)
            except (OSError, urllib.error.URLError):
                pass
            time.sleep(POLL_S)
        raise RuntimeError(f"{self.cmd[0]} not healthy after {START_TIMEOUT_S}s")

    @property
    def pid(self) -> int:
        assert self.proc is not None
        return self.proc.pid

    def stop(self) -> None:
        if self.proc is None:
            return
        self.proc.terminate()
        try:
            self.proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=10)
        self.proc = None


def finish(out: dict[str, Any], docs: list[dict], ingest_s: float,
           knn10_ms, rec10, knn60_ms, fknn10_ms, frec10, fts_ms, ffts_ms, hyb_ms, agg_ms) -> dict[str, Any]:
    out.update({
        "ingest_s": ingest_s,
        "ingest_docs_s": round(len(docs) / max(0.001, ingest_s), 1),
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
    })
    return out


def footprint(out: dict[str, Any], server: Server, data: Path) -> None:
    out["rss_mb"] = proc_rss_mb(server.pid)
    out["disk_apparent_mb"], out["disk_allocated_mb"] = dir_size_mb(data)


def restart(out: dict[str, Any], server: Server) -> None:
    server.stop()
    out["restart_ms"] = server.start()


def bench_xerj(binary: str, ds, cpus) -> dict[str, Any]:
    docs, q_vecs, q_texts, gt_u, gt_f = ds
    tmp = Path(tempfile.mkdtemp(prefix="comp-xerj-"))
    port = 19710
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env.update({"XERJ_DISABLE_QUERY_CACHE": "1", "XERJ_DISABLE_FEEDBACK": "true", "XERJ_AUTO_NEURAL": "0"})
    server = Server([binary, "--data-dir", str(tmp / "data"), "--port", str(port), "--insecure", "--embed-mode", "lexical"],
                    env, tmp, f"{url}/_cluster/health", None, cpus)
    out: dict[str, Any] = {"fts_kind": "bm25 multi_match", "params": {"knn": "num_candidates=100 (k=10), 120 (k=60)", "hybrid": "rrf(multi_match, knn k=20)"}}
    try:
        out["startup_ms"] = server.start()
        st, resp, _ = http_json(f"{url}/bench", method="PUT", body={"mappings": {"properties": {
            "title": {"type": "text"}, "body": {"type": "text"}, "category": {"type": "keyword"},
            "priority": {"type": "integer"},
            "vec": {"type": "dense_vector", "dims": len(docs[0]["vec"]), "similarity": "cosine"},
        }}})
        assert st in (200, 201), f"xerj create failed: {st} {resp}"

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            lines = []
            for d in docs[start:start + 500]:
                lines.append(json.dumps({"index": {"_index": "bench", "_id": str(d["id"])}}))
                lines.append(json.dumps({k: d[k] for k in ("title", "body", "category", "priority", "vec")}))
            st, resp, _ = http_json(f"{url}/_bulk", method="POST", body="\n".join(lines) + "\n",
                                    headers={"Content-Type": "application/x-ndjson"})
            assert st == 200 and not (isinstance(resp, dict) and resp.get("errors")), f"xerj bulk failed: {st}"
        http_json(f"{url}/bench/_refresh", method="POST")
        ingest_s = round(time.perf_counter() - t_ing, 3)
        for _ in range(100):
            _, ann, _ = http_json(f"{url}/_cat/ann?format=json")
            if isinstance(ann, list) and any(a.get("index") == "bench" and a.get("covered") for a in ann):
                break
            time.sleep(0.05)
        _, cnt, _ = http_json(f"{url}/bench/_count")
        assert isinstance(cnt, dict) and cnt.get("count") == len(docs), f"xerj count {cnt}"
        footprint(out, server, tmp / "data")

        def knn(qv, k, nc, flt=None):
            body: dict[str, Any] = {"size": k, "_source": ["category"], "knn": {"field": "vec", "query_vector": qv.tolist(), "k": k, "num_candidates": nc}}
            if flt:
                body["knn"]["filter"] = flt
            st, resp, ms = http_json(f"{url}/bench/_search", method="POST", body=body)
            assert st == 200, f"xerj knn {st} {resp}"
            return {int(h["_id"]) for h in resp["hits"]["hits"]}, ms

        knn10_ms, rec10, knn60_ms, fknn10_ms, frec10 = [], [], [], [], []
        for i, qv in enumerate(q_vecs):
            ids, ms = knn(qv, 10, 100)
            knn10_ms.append(ms)
            rec10.append(len(ids & gt_u[i]) / 10.0)
        for qv in q_vecs:
            knn60_ms.append(knn(qv, 60, 120)[1])
        for i, qv in enumerate(q_vecs):
            ids, ms = knn(qv, 10, 100, {"term": {"category": "cat_3"}})
            fknn10_ms.append(ms)
            frec10.append(len(ids & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        mm = lambda qt: {"multi_match": {"query": qt, "fields": ["title^2", "body"]}}  # noqa: E731
        for i, qt in enumerate(q_texts):
            for bucket, query in (
                (fts_ms, mm(qt)),
                (ffts_ms, {"bool": {"must": [mm(qt)], "filter": [{"term": {"category": "cat_3"}}]}}),
                (hyb_ms, {"hybrid": {"queries": [
                    {"query": mm(qt), "weight": 1.0},
                    {"query": {"knn": {"field": "vec", "query_vector": q_vecs[i].tolist(), "k": 20}}, "weight": 1.0},
                ], "fusion": "rrf"}}),
            ):
                st, resp, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 10, "_source": ["title", "category"], "query": query})
                assert st == 200, f"xerj search {st} {resp}"
                bucket.append(ms)

        agg_ms, agg_exact = [], False
        for _ in range(10):
            st, resp, ms = http_json(f"{url}/bench/_search", method="POST", body={"size": 0, "aggs": {"by_cat": {"terms": {"field": "category", "size": 20}}}})
            assert st == 200
            agg_ms.append(ms)
            bkts = resp.get("aggregations", {}).get("by_cat", {}).get("buckets", [])
            agg_exact = len(bkts) == 10 and sum(b["doc_count"] for b in bkts) == len(docs)
        out["agg_exact"] = agg_exact
        finish(out, docs, ingest_s, knn10_ms, rec10, knn60_ms, fknn10_ms, frec10, fts_ms, ffts_ms, hyb_ms, agg_ms)
        restart(out, server)
        return out
    finally:
        server.stop()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_qdrant(binary: str, ds, cpus) -> dict[str, Any]:
    docs, q_vecs, q_texts, gt_u, gt_f = ds
    tmp = Path(tempfile.mkdtemp(prefix="comp-qdrant-"))
    port = 19720
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env.update({
        "QDRANT__SERVICE__HTTP_PORT": str(port), "QDRANT__SERVICE__GRPC_PORT": str(port + 1),
        "QDRANT__STORAGE__STORAGE_PATH": str(tmp / "storage"), "QDRANT__STORAGE__SNAPSHOTS_PATH": str(tmp / "snapshots"),
        "QDRANT__TELEMETRY_DISABLED": "true",
    })
    server = Server([binary], env, tmp, f"{url}/readyz", None, cpus)
    out: dict[str, Any] = {"fts_kind": "payload full-text match filter, unranked (no BM25 scorer)", "params": {"knn": "defaults (exact below indexing threshold)"}}
    try:
        out["startup_ms"] = server.start()
        assert http_json(f"{url}/collections/bench", method="PUT", body={"vectors": {"size": len(docs[0]["vec"]), "distance": "Cosine"}})[0] == 200
        http_json(f"{url}/collections/bench/index", method="PUT", body={"field_name": "category", "field_schema": "keyword"})
        http_json(f"{url}/collections/bench/index", method="PUT", body={"field_name": "body", "field_schema": "text"})

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            pts = [{"id": d["id"], "vector": d["vec"], "payload": {k: d[k] for k in ("title", "body", "category", "priority")}} for d in docs[start:start + 500]]
            assert http_json(f"{url}/collections/bench/points?wait=true", method="PUT", body={"points": pts})[0] == 200
        ingest_s = round(time.perf_counter() - t_ing, 3)
        _, cnt, _ = http_json(f"{url}/collections/bench/points/count", method="POST", body={"exact": True})
        assert cnt.get("result", {}).get("count") == len(docs), f"qdrant count {cnt}"
        footprint(out, server, tmp / "storage")

        def query(body):
            st, resp, ms = http_json(f"{url}/collections/bench/points/query", method="POST", body=body)
            assert st == 200, f"qdrant query {st} {resp}"
            return {int(p["id"]) for p in resp.get("result", {}).get("points", [])}, ms

        knn10_ms, rec10, knn60_ms, fknn10_ms, frec10 = [], [], [], [], []
        cat3 = {"must": [{"key": "category", "match": {"value": "cat_3"}}]}
        for i, qv in enumerate(q_vecs):
            ids, ms = query({"query": qv.tolist(), "limit": 10, "with_payload": ["category"]})
            knn10_ms.append(ms)
            rec10.append(len(ids & gt_u[i]) / 10.0)
        for qv in q_vecs:
            knn60_ms.append(query({"query": qv.tolist(), "limit": 60, "with_payload": ["category"]})[1])
        for i, qv in enumerate(q_vecs):
            ids, ms = query({"query": qv.tolist(), "limit": 10, "with_payload": ["category"], "filter": cat3})
            fknn10_ms.append(ms)
            frec10.append(len(ids & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            txt = {"key": "body", "match": {"text": qt}}
            st, _, ms = http_json(f"{url}/collections/bench/points/scroll", method="POST", body={"limit": 10, "with_payload": ["title", "category"], "filter": {"must": [txt]}})
            assert st == 200
            fts_ms.append(ms)
            st, _, ms = http_json(f"{url}/collections/bench/points/scroll", method="POST", body={"limit": 10, "with_payload": ["title", "category"], "filter": {"must": [txt, cat3["must"][0]]}})
            assert st == 200
            ffts_ms.append(ms)
            hyb_ms.append(query({"query": q_vecs[i].tolist(), "limit": 10, "with_payload": ["title", "category"], "filter": {"must": [txt]}})[1])

        agg_ms, agg_exact = [], False
        for _ in range(10):
            st, resp, ms = http_json(f"{url}/collections/bench/facet", method="POST", body={"key": "category", "limit": 20, "exact": True})
            if st == 200:
                agg_ms.append(ms)
                hits = resp.get("result", {}).get("hits", [])
                agg_exact = len(hits) == 10 and sum(h.get("count", 0) for h in hits) == len(docs)
        out["agg_exact"] = agg_exact
        finish(out, docs, ingest_s, knn10_ms, rec10, knn60_ms, fknn10_ms, frec10, fts_ms, ffts_ms, hyb_ms, agg_ms)
        restart(out, server)
        return out
    finally:
        server.stop()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_meilisearch(binary: str, ds, cpus) -> dict[str, Any]:
    docs, q_vecs, q_texts, gt_u, gt_f = ds
    tmp = Path(tempfile.mkdtemp(prefix="comp-meili-"))
    port = 19730
    url = f"http://127.0.0.1:{port}"
    server = Server([binary, "--http-addr", f"127.0.0.1:{port}", "--db-path", str(tmp / "data.ms"), "--no-analytics"],
                    os.environ.copy(), tmp, f"{url}/health", None, cpus)
    out: dict[str, Any] = {"fts_kind": "q (default ranking rules)", "params": {"knn": "userProvided embedder, semanticRatio=1.0", "hybrid": "semanticRatio=0.5"}}
    try:
        out["startup_ms"] = server.start()

        def wait_task(t_resp):
            uid = t_resp.get("taskUid")
            if uid is None:
                return
            while True:
                _, info, _ = http_json(f"{url}/tasks/{uid}")
                if info.get("status") in ("succeeded", "failed", "canceled"):
                    assert info.get("status") == "succeeded", f"meili task failed: {info}"
                    return
                time.sleep(0.01)

        wait_task(http_json(f"{url}/indexes", method="POST", body={"uid": "bench", "primaryKey": "id"})[1])
        wait_task(http_json(f"{url}/indexes/bench/settings/filterable-attributes", method="PUT", body=["category", "priority"])[1])
        wait_task(http_json(f"{url}/indexes/bench/settings/embedders", method="PATCH", body={"default": {"source": "userProvided", "dimensions": len(docs[0]["vec"])}})[1])

        t_ing = time.perf_counter()
        mdocs = [{**{k: d[k] for k in ("id", "title", "body", "category", "priority")}, "_vectors": {"default": d["vec"]}} for d in docs]
        st, task, _ = http_json(f"{url}/indexes/bench/documents", method="POST", body=mdocs, timeout=120.0)
        assert st in (200, 202), f"meili docs failed: {st} {task}"
        wait_task(task)
        ingest_s = round(time.perf_counter() - t_ing, 3)
        _, stats, _ = http_json(f"{url}/indexes/bench/stats")
        assert stats.get("numberOfDocuments") == len(docs), f"meili count {stats}"
        footprint(out, server, tmp / "data.ms")

        def search(body):
            st, resp, ms = http_json(f"{url}/indexes/bench/search", method="POST", body=body)
            assert st == 200, f"meili search {st} {resp}"
            return {int(h["id"]) for h in resp.get("hits", []) if "id" in h}, ms, resp

        sem = {"embedder": "default", "semanticRatio": 1.0}
        knn10_ms, rec10, knn60_ms, fknn10_ms, frec10 = [], [], [], [], []
        for i, qv in enumerate(q_vecs):
            ids, ms, _ = search({"vector": qv.tolist(), "hybrid": sem, "limit": 10, "attributesToRetrieve": ["id", "category"]})
            knn10_ms.append(ms)
            rec10.append(len(ids & gt_u[i]) / 10.0)
        for qv in q_vecs:
            knn60_ms.append(search({"vector": qv.tolist(), "hybrid": sem, "limit": 60, "attributesToRetrieve": ["id", "category"]})[1])
        for i, qv in enumerate(q_vecs):
            ids, ms, _ = search({"vector": qv.tolist(), "hybrid": sem, "filter": "category = 'cat_3'", "limit": 10, "attributesToRetrieve": ["id", "category"]})
            fknn10_ms.append(ms)
            frec10.append(len(ids & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            fts_ms.append(search({"q": qt, "limit": 10, "attributesToRetrieve": ["title", "category"]})[1])
            ffts_ms.append(search({"q": qt, "limit": 10, "filter": "category = 'cat_3'", "attributesToRetrieve": ["title", "category"]})[1])
            hyb_ms.append(search({"q": qt, "vector": q_vecs[i].tolist(), "hybrid": {"embedder": "default", "semanticRatio": 0.5}, "limit": 10, "attributesToRetrieve": ["title", "category"]})[1])

        agg_ms, agg_exact = [], False
        for _ in range(10):
            _, ms, resp = search({"q": "", "limit": 0, "facets": ["category"]})
            agg_ms.append(ms)
            fd = resp.get("facetDistribution", {}).get("category", {})
            agg_exact = len(fd) == 10 and sum(fd.values()) == len(docs)
        out["agg_exact"] = agg_exact
        finish(out, docs, ingest_s, knn10_ms, rec10, knn60_ms, fknn10_ms, frec10, fts_ms, ffts_ms, hyb_ms, agg_ms)
        restart(out, server)
        return out
    finally:
        server.stop()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_weaviate(binary: str, ds, cpus) -> dict[str, Any]:
    docs, q_vecs, q_texts, gt_u, gt_f = ds
    tmp = Path(tempfile.mkdtemp(prefix="comp-weav-"))
    port = 19750
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env.update({
        "AUTHENTICATION_ANONYMOUS_ACCESS_ENABLED": "true", "PERSISTENCE_DATA_PATH": str(tmp / "data"),
        "DEFAULT_VECTORIZER_MODULE": "none", "CLUSTER_HOSTNAME": "node1", "DISABLE_TELEMETRY": "true",
        "RAFT_PORT": "19753", "RAFT_INTERNAL_RPC_PORT": "19754", "CLUSTER_GOSSIP_BIND_PORT": "19755",
        "CLUSTER_DATA_BIND_PORT": "19756", "GRPC_PORT": "19757",
    })
    server = Server([binary, "--host", "127.0.0.1", "--port", str(port), "--scheme", "http"],
                    env, tmp, f"{url}/v1/.well-known/ready", None, cpus)
    out: dict[str, Any] = {"fts_kind": "bm25", "params": {"knn": "defaults (hnsw, dynamic ef)", "hybrid": "alpha=0.5"}}
    try:
        out["startup_ms"] = server.start()
        _, meta, _ = http_json(f"{url}/v1/meta")
        out["reported_version"] = meta.get("version") if isinstance(meta, dict) else None
        st, resp, _ = http_json(f"{url}/v1/schema", method="POST", body={
            "class": "BenchDoc", "vectorizer": "none", "vectorIndexConfig": {"distance": "cosine"},
            "properties": [
                {"name": "doc_id", "dataType": ["int"]}, {"name": "title", "dataType": ["text"]},
                {"name": "body", "dataType": ["text"]}, {"name": "category", "dataType": ["text"], "tokenization": "field"},
                {"name": "priority", "dataType": ["int"]},
            ],
        })
        assert st == 200, f"weaviate schema failed: {st} {resp}"

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            objs = [{"class": "BenchDoc", "properties": {"doc_id": d["id"], "title": d["title"], "body": d["body"], "category": d["category"], "priority": d["priority"]}, "vector": d["vec"]} for d in docs[start:start + 500]]
            st, resp, _ = http_json(f"{url}/v1/batch/objects", method="POST", body={"objects": objs}, timeout=120.0)
            assert st == 200, f"weaviate batch failed: {st}"
            errs = [o for o in resp if isinstance(o, dict) and o.get("result", {}).get("errors")] if isinstance(resp, list) else []
            assert not errs, f"weaviate batch object errors: {errs[:1]}"
        ingest_s = round(time.perf_counter() - t_ing, 3)

        def gql(q: str):
            st, resp, ms = http_json(f"{url}/v1/graphql", method="POST", body={"query": q})
            assert st == 200 and "errors" not in resp, f"weaviate gql failed: {st} {resp}"
            return resp["data"], ms

        data, _ = gql("{ Aggregate { BenchDoc { meta { count } } } }")
        assert data["Aggregate"]["BenchDoc"][0]["meta"]["count"] == len(docs), f"weaviate count {data}"
        footprint(out, server, tmp / "data")

        where3 = 'where: {path: ["category"], operator: Equal, valueText: "cat_3"}'
        knn10_ms, rec10, knn60_ms, fknn10_ms, frec10 = [], [], [], [], []
        for i, qv in enumerate(q_vecs):
            data, ms = gql(f"{{ Get {{ BenchDoc(nearVector: {{vector: {json.dumps(qv.tolist())}}}, limit: 10) {{ doc_id category }} }} }}")
            knn10_ms.append(ms)
            rec10.append(len({int(h["doc_id"]) for h in data["Get"]["BenchDoc"]} & gt_u[i]) / 10.0)
        for qv in q_vecs:
            knn60_ms.append(gql(f"{{ Get {{ BenchDoc(nearVector: {{vector: {json.dumps(qv.tolist())}}}, limit: 60) {{ doc_id category }} }} }}")[1])
        for i, qv in enumerate(q_vecs):
            data, ms = gql(f"{{ Get {{ BenchDoc(nearVector: {{vector: {json.dumps(qv.tolist())}}}, {where3}, limit: 10) {{ doc_id category }} }} }}")
            fknn10_ms.append(ms)
            frec10.append(len({int(h["doc_id"]) for h in data["Get"]["BenchDoc"]} & gt_f[i]) / 10.0)

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            qesc, vstr = json.dumps(qt), json.dumps(q_vecs[i].tolist())
            fts_ms.append(gql(f"{{ Get {{ BenchDoc(bm25: {{query: {qesc}}}, limit: 10) {{ doc_id title category }} }} }}")[1])
            ffts_ms.append(gql(f"{{ Get {{ BenchDoc(bm25: {{query: {qesc}}}, {where3}, limit: 10) {{ doc_id title category }} }} }}")[1])
            hyb_ms.append(gql(f"{{ Get {{ BenchDoc(hybrid: {{query: {qesc}, vector: {vstr}, alpha: 0.5}}, limit: 10) {{ doc_id title category }} }} }}")[1])

        agg_ms, agg_exact = [], False
        for _ in range(10):
            data, ms = gql('{ Aggregate { BenchDoc(groupBy: ["category"]) { groupedBy { value } meta { count } } } }')
            agg_ms.append(ms)
            grps = data["Aggregate"]["BenchDoc"]
            agg_exact = len(grps) == 10 and sum(g["meta"]["count"] for g in grps) == len(docs)
        out["agg_exact"] = agg_exact
        finish(out, docs, ingest_s, knn10_ms, rec10, knn60_ms, fknn10_ms, frec10, fts_ms, ffts_ms, hyb_ms, agg_ms)
        restart(out, server)
        return out
    finally:
        server.stop()
        shutil.rmtree(tmp, ignore_errors=True)


def bench_typesense(binary: str, ds, cpus) -> dict[str, Any]:
    docs, q_vecs, q_texts, gt_u, gt_f = ds
    tmp = Path(tempfile.mkdtemp(prefix="comp-ts-"))
    port = 19760
    url = f"http://127.0.0.1:{port}"
    hdrs = {"X-TYPESENSE-API-KEY": "benchkey"}
    (tmp / "data").mkdir(parents=True, exist_ok=True)
    server = Server([binary, "--data-dir", str(tmp / "data"), "--api-key", "benchkey", "--api-port", str(port),
                     "--api-address", "127.0.0.1", "--peering-port", str(port + 1)],
                    os.environ.copy(), tmp, f"{url}/health", None, cpus)
    out: dict[str, Any] = {"fts_kind": "q over title,body (default ranking)", "params": {"knn": "vector_query k only (default ef)", "hybrid": "alpha=0.5"}}
    try:
        out["startup_ms"] = server.start()
        st, resp, _ = http_json(f"{url}/collections", method="POST", headers=hdrs, body={
            "name": "bench",
            "fields": [
                {"name": "title", "type": "string"}, {"name": "body", "type": "string"},
                {"name": "category", "type": "string", "facet": True}, {"name": "priority", "type": "int32"},
                {"name": "vec", "type": "float[]", "num_dim": len(docs[0]["vec"]), "vec_dist": "cosine"},
            ],
        })
        assert st in (200, 201), f"typesense create failed: {st} {resp}"

        t_ing = time.perf_counter()
        for start in range(0, len(docs), 500):
            ndjson = "\n".join(json.dumps({"id": str(d["id"]), **{k: d[k] for k in ("title", "body", "category", "priority", "vec")}}) for d in docs[start:start + 500])
            st, resp, _ = http_json(f"{url}/collections/bench/documents/import?action=create", method="POST", body=ndjson,
                                    headers={**hdrs, "Content-Type": "text/plain"}, timeout=120.0)
            assert st == 200, f"typesense import {st}"
            lines = [resp] if isinstance(resp, dict) else [json.loads(ln) for ln in str(resp).splitlines() if ln.strip()]
            bad = [ln for ln in lines if not ln.get("success")]
            assert not bad, f"typesense import errors: {bad[:1]}"
        ingest_s = round(time.perf_counter() - t_ing, 3)
        _, coll, _ = http_json(f"{url}/collections/bench", headers=hdrs)
        assert coll.get("num_documents") == len(docs), f"typesense count {coll}"
        footprint(out, server, tmp / "data")

        def msearch(s: dict):
            st, resp, ms = http_json(f"{url}/multi_search", method="POST", headers=hdrs, body={"searches": [{"collection": "bench", **s}]})
            assert st == 200, f"typesense search failed: {st} {resp}"
            res = resp["results"][0]
            assert "error" not in res, f"typesense search error: {res}"
            return res, ms

        def vq(qv, extra: str) -> str:
            return f"vec:([{','.join(f'{x:.6f}' for x in qv.tolist())}], {extra})"

        knn10_ms, rec10, knn60_ms, fknn10_ms, frec10 = [], [], [], [], []
        for i, qv in enumerate(q_vecs):
            res, ms = msearch({"q": "*", "vector_query": vq(qv, "k:10"), "per_page": 10, "include_fields": "id,category"})
            knn10_ms.append(ms)
            rec10.append(len({int(h["document"]["id"]) for h in res.get("hits", [])} & gt_u[i]) / 10.0)
        for qv in q_vecs:
            knn60_ms.append(msearch({"q": "*", "vector_query": vq(qv, "k:60"), "per_page": 60, "include_fields": "id,category"})[1])
        for i, qv in enumerate(q_vecs):
            res, ms = msearch({"q": "*", "vector_query": vq(qv, "k:10"), "filter_by": "category:=cat_3", "per_page": 10, "include_fields": "id,category"})
            fknn10_ms.append(ms)
            frec10.append(len({int(h["document"]["id"]) for h in res.get("hits", [])} & gt_f[i]) / 10.0)

        # Same queries with an explicit search-time ef, to show how much of the
        # default-setting recall gap is a setting rather than the index.
        try:
            ef_rec = []
            for i, qv in enumerate(q_vecs):
                res, _ = msearch({"q": "*", "vector_query": vq(qv, "k:10, ef:200"), "per_page": 10, "include_fields": "id"})
                ef_rec.append(len({int(h["document"]["id"]) for h in res.get("hits", [])} & gt_u[i]) / 10.0)
            out["knn10_recall_ef200"] = round(sum(ef_rec) / len(ef_rec), 4)
        except AssertionError as e:
            out["knn10_recall_ef200"] = f"not accepted: {str(e)[:160]}"

        fts_ms, ffts_ms, hyb_ms = [], [], []
        for i, qt in enumerate(q_texts):
            fts_ms.append(msearch({"q": qt, "query_by": "title,body", "per_page": 10, "include_fields": "title,category"})[1])
            ffts_ms.append(msearch({"q": qt, "query_by": "title,body", "filter_by": "category:=cat_3", "per_page": 10, "include_fields": "title,category"})[1])
            hyb_ms.append(msearch({"q": qt, "query_by": "title,body", "vector_query": vq(q_vecs[i], "k:20, alpha:0.5"), "per_page": 10, "include_fields": "title,category"})[1])

        agg_ms, agg_exact = [], False
        for _ in range(10):
            res, ms = msearch({"q": "*", "query_by": "title", "per_page": 0, "facet_by": "category", "max_facet_values": 20})
            agg_ms.append(ms)
            fc = res.get("facet_counts", [{}])[0].get("counts", [])
            agg_exact = len(fc) == 10 and sum(c.get("count", 0) for c in fc) == len(docs)
        out["agg_exact"] = agg_exact
        finish(out, docs, ingest_s, knn10_ms, rec10, knn60_ms, fknn10_ms, frec10, fts_ms, ffts_ms, hyb_ms, agg_ms)
        restart(out, server)
        return out
    finally:
        server.stop()
        shutil.rmtree(tmp, ignore_errors=True)


def binary_version(name: str, binary: str) -> str | None:
    if name == "weaviate":
        return None
    try:
        r = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.SubprocessError):
        return None
    for line in (r.stdout + "\n" + r.stderr).splitlines():
        line = line.strip()
        if line and any(ch.isdigit() for ch in line):
            return line
    return None


ENGINES: dict[str, Callable[..., dict[str, Any]]] = {
    "xerj": bench_xerj,
    "qdrant": bench_qdrant,
    "meilisearch": bench_meilisearch,
    "weaviate": bench_weaviate,
    "typesense": bench_typesense,
}


def median_of(runs: list[dict[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key in runs[0]:
        vals = [r.get(key) for r in runs]
        if all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in vals):
            out[key] = round(statistics.median(vals), 4)
            if len(vals) > 1:
                out[f"{key}__min"] = min(vals)
                out[f"{key}__max"] = max(vals)
        elif all(v == vals[0] for v in vals):
            out[key] = vals[0]
        else:
            out[key] = vals
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ENGINES:
        ap.add_argument(f"--{name}", default=None, help=f"path to the {name} release binary")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--server-cpus", default=None, help="CPU list for engine processes, e.g. 0-7")
    ap.add_argument("--client-cpus", default=None, help="CPU list for this client, e.g. 8-11")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    chosen = {n: getattr(args, n) for n in ENGINES if getattr(args, n)}
    if not chosen:
        ap.error("give at least one engine binary")
    server_cpus = parse_cpus(args.server_cpus)
    client_cpus = parse_cpus(args.client_cpus)
    if client_cpus:
        os.sched_setaffinity(0, client_cpus)

    ds = generate_dataset(5000, 128, 30)
    results: dict[str, Any] = {
        "harness": "scripts/bench/competitive-suite/run_competitive.py",
        "harness_version": HARNESS_VERSION,
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "host": host_info(),
        "dataset": {"docs": 5000, "dims": 128, "queries": 30, "seed": 20261211, "similarity": "cosine"},
        "settings": {"runs": args.runs, "server_cpus": args.server_cpus, "client_cpus": args.client_cpus,
                     "cache": "XERJ_DISABLE_QUERY_CACHE=1; other engines at defaults"},
        "engines": {},
    }
    for name, binary in chosen.items():
        results["engines"][name] = {
            "version": binary_version(name, binary),
            "binary": Path(binary).name,
            "binary_mb": round(Path(binary).stat().st_size / (1024 * 1024), 1),
            "binary_sha256": sha256_file(binary),
            "runs": [],
        }

    for r in range(args.runs):
        for name, binary in chosen.items():
            print(f"run {r + 1}/{args.runs}: {name}", flush=True)
            try:
                res = ENGINES[name](binary, ds, server_cpus)
            except Exception as e:  # keep the other engines' numbers
                res = {"error": f"{type(e).__name__}: {e}"[:400]}
            res["loadavg_1m_after"] = round(os.getloadavg()[0], 2)
            results["engines"][name]["runs"].append(res)
            print(f"  {name}: {json.dumps(res)[:600]}", flush=True)

    for name, eng in results["engines"].items():
        good = [r for r in eng["runs"] if "error" not in r]
        eng["median"] = median_of(good) if good else None
        if name == "weaviate" and good:
            eng["version"] = good[0].get("reported_version")

    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
    print(f"saved -> {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
