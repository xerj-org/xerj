# Retrieval engines and agent-memory layers, December 2026: landscape and a cold benchmark harness

**Date:** 2026-12-12
**Harness:** [`scripts/bench/competitive-suite/run_competitive.py`](../../scripts/bench/competitive-suite/run_competitive.py) ([README](../../scripts/bench/competitive-suite/README.md))
**Status:** method and landscape only. Engine numbers are published from a
release build of XERJ run through this harness, never from a development
build, and only with the conditions they were measured under.

---

## 1. What the harness compares

Five engines that ship as a standalone release binary for Linux, started as
local processes, each on a fresh data dir with its defaults:

| Engine | Version used for the harness | Release asset | sha256 |
|---|---|---|---|
| XERJ | latest release (`xerj --version` is recorded) | `xerj-<version>-<target>.tar.gz` from GitHub Releases | checked against the release's `SHA256SUMS` |
| Qdrant | 1.20.3 | `qdrant-aarch64-unknown-linux-musl.tar.gz` | `d6e2c5b7f2bd4a35a9aca8ca810bb22cae4a1eee4038cb92b458cac346c4bf41` (matches GitHub's published digest) |
| Meilisearch | 1.60.1 | `meilisearch-linux-aarch64` (community edition) | `c5a527e4b6eef3e1e31d557439388669711a4443f978899349cb50d8a47772a1` (matches GitHub's published digest) |
| Weaviate | 1.41.3 | `weaviate-v1.41.3-linux-arm64.tar.gz` | `d55aa99b23af7a064e30296b2931c388074f5ed597522f8ec6d433755abd6975` (matches GitHub's published digest) |
| Typesense | 30.2 (the latest release, April 2026; the first version used 29.0 from June 2025) | `typesense-server-30.2-linux-arm64.tar.gz` from dl.typesense.org | `a9b9d6e2927c863900306290e8532c17f66bdff34ef2ad043b24ed4ccec8a6bc` (no digest published; this is the downloaded file's) |

For x86_64 hosts the same versions ship as `qdrant-x86_64-unknown-linux-musl.tar.gz`
(`3d0dc4b50492afa37fb4657a605211e86c8e4c9ba53f31161f72ed5c60fc24a2`),
`meilisearch-linux-amd64`
(`26c0be1309175050ce9b4d86b0f7653575af77595c1c4504a9892c1d1ecf7a27`) and
`weaviate-v1.41.3-linux-amd64.tar.gz`
(`c41b2135283ab73e750c2e82b9c34a14f7abe91b0f4ae5d38a8d79d51e86c274`), each
matching GitHub's published digest, and
`typesense-server-30.2-linux-amd64.tar.gz`
(`cd791605e7c6cc7be457794f534cd4b9f9d361781adb10e40020efc22840ebc3`, the
downloaded file's; no digest published).

The corpus is synthetic and deterministic (seed `20261211`): 5,000 documents
with a 128-d vector, two text fields, a keyword and an integer, and 30 queries.
Tracks: first start, restart, ingest, RSS, disk (apparent and allocated),
kNN k=10 with recall@10, kNN k=60, filtered kNN with recall@10, full-text,
filtered full-text, hybrid, and a per-category count. The README lists exactly
what each track times.

### Like-for-like rules found while auditing the first version

The first version of this harness (rc107-neon branch) reported several
differences that were artefacts of how they were measured. The current harness
records what is needed to read them correctly:

| First-version claim | What was actually measured | Now |
|---|---|---|
| Qdrant uses 37× more disk than XERJ | The apparent size of Qdrant's sparse, preallocated files, which grows with the number of CPUs; the blocks Qdrant actually allocates for this corpus are a small fraction of it | `disk_allocated_mb` recorded next to `disk_apparent_mb`; compare allocated |
| XERJ beats Typesense on recall@10 (1.000 vs 0.343) | Typesense's default search-time `ef`; with `ef:200` the same queries come close to the exact top 10 | `knn10_recall_ef200` recorded for Typesense |
| XERJ and Qdrant both reach recall@10 = 1.000 | Exact search: Qdrant stays below its HNSW indexing threshold at 5,000 points, and XERJ returns the exact top 10 at this size | stated in the README; not an approximate-search comparison |
| Qdrant leads full-text and hybrid latency | An unranked payload text-match filter, not BM25 | `fts_kind` recorded per engine; Qdrant rows are not BM25 rows |
| Fastest cold start | One run of first start on an empty dir, on an unrecorded host | `startup_ms` and `restart_ms` both recorded, median of N runs, host recorded |
| Idle RAM per engine | RSS on a host whose CPU count was not recorded; most engines size thread pools by visible CPUs | host CPU count recorded; `--server-cpus` pins the engine |
| Typesense v29.0 | A June 2025 release; 30.2 (April 2026) is the latest | 30.2 |
| An "agentic capabilities" score of 8/8 vs 0/8 | A checklist, not a measurement; several competitors ship an embedder or an MCP server | removed |
| A 100-note agent-memory track | No harness was committed for it | removed until a harness exists |

---

## 2. Landscape (GitHub stars read 2026-12-11)

Stars change daily; they are here to say how widely used each project is, not
to rank them.

| Category | Project | Stars | Language | Licence | Runs as | Benchmarked by the harness |
|---|---|---:|---|---|---|---|
| Vector DB | Milvus | 46,850 | Go / C++ | Apache-2.0 | server (Docker / Kubernetes); Milvus Lite in Python | no |
| Search | Meilisearch | 60,194 | Rust | MIT core; Enterprise Edition parts BUSL-1.1 | single binary | yes |
| Vector DB | Qdrant | 36,002 | Rust | Apache-2.0 | single binary | yes |
| Vector DB | Chroma | 29,861 | Rust / Python | Apache-2.0 | Python package or server | no |
| Search | Typesense | 27,230 | C++ | GPL-3.0 | single binary | yes |
| Vector DB | Weaviate | 16,992 | Go | BSD-3-Clause, some parts under the Weaviate License | single binary | yes |
| Vector DB | LanceDB | 12,070 | Rust | Apache-2.0 | embedded library | no |
| Graph DB | FalkorDB | 10,589 | Rust | SSPL-1.0 or AGPL-3.0 | Redis module | no |
| Agent memory | Mem0 | 70,374 | Python | Apache-2.0 | library + LLM + vector store | no |
| Agent memory | Cognee | 33,964 | Python | Apache-2.0 | library + LLM + graph / vector store | no |
| Agent memory | Graphiti (Zep) | 33,492 | Python | Apache-2.0 | library + LLM + graph database | no |
| Agent memory | Supermemory | 32,176 | TypeScript | MIT | service | no |
| Agent runtime | Letta (MemGPT) | 25,719 | Python | Apache-2.0 | agent server | no |

Where XERJ sits: one Rust binary, run as a single node, that indexes mixed
files (`xerj autoindex`), code with tree-sitter definitions (`xerj def`),
BM25 full-text, dense vectors and hybrid fusion, namespaced agent memory
(`/_memory`), a link graph (`/_graph`), an MCP server, and an
Elasticsearch-8.x-compatible REST API as an adoption bridge. Since rc.106 a
new `semantic_text` index gets the built-in all-MiniLM-L6-v2 model (weights
downloaded once on first use; lexical feature hashing when the model cannot
load); `XERJ_AUTO_NEURAL=0` or `--embed-mode lexical` keeps lexical feature
hashing, and older indexes stay as they were built.

Differences that are design facts, not measurements:

- XERJ's `/_memory` stores and recalls without calling an LLM on write. Mem0,
  Cognee and Graphiti extract facts or entities with an LLM when a memory is
  added, which is what they are for: structured memory at the cost of an LLM
  call per write.
- Qdrant, Weaviate, Meilisearch and Typesense are retrieval engines; the
  agent-facing layer (file extraction, code definitions, MCP) is built around
  them. Several ship part of it: Weaviate and Typesense can embed text
  server-side, Meilisearch can call embedders, and Qdrant and Weaviate
  publish official MCP servers.

When another project is the better fit (design facts, not measurements):

- **Milvus** for vector search spread across many machines, and **Qdrant**
  when vectors with payload filters and quantization are the whole job.
- **Meilisearch** and **Typesense** for typo-tolerant, search-as-you-type
  product and site search.
- **Weaviate** when you want vectorizer and generative modules and
  multi-tenancy built into the database.
- **Chroma** and **LanceDB** for a vector store embedded in a Python
  application.
- **FalkorDB** when the workload is graph traversal in Cypher.
- **Mem0**, **Cognee** and **Graphiti** when you want an LLM to extract
  facts, entities or a temporal graph from every memory, and **Letta** for a
  stateful agent runtime rather than a retrieval engine.

---

## 3. Results

None are published here yet. A result belongs in
`scripts/bench/competitive-suite/results/` only when it was produced from a
release build of every engine, with the host and the CPU pinning recorded by
the harness, and its rows are read with the rules in section 1.

```sh
python3 scripts/bench/competitive-suite/run_competitive.py \
  --xerj ./xerj --qdrant ./qdrant --meilisearch ./meilisearch \
  --weaviate ./weaviate --typesense ./typesense-server \
  --runs 3 --server-cpus 0-7 --client-cpus 8-11 \
  --out scripts/bench/competitive-suite/results/<date>-<xerj-version>-<arch>.json
```
