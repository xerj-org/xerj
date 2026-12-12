# XERJ `rc.107` Competitive Landscape & Live Cold Benchmarks (Vector DBs, Hybrid Search, Agentic Memory & Multi-Agent Harnesses)

**Date:** 2026-12-12
**Host:** Linux `aarch64` · **Cold execution:** `XERJ_DISABLE_QUERY_CACHE=1`, `XERJ_DISABLE_FEEDBACK=true`, sequential isolated runs, fresh data dirs
**Harness:** [`scripts/bench/competitive-suite/run_competitive.py`](../../scripts/bench/competitive-suite/run_competitive.py) · **Raw JSON:** [`rc107-vs-qdrant-meili.json`](../../scripts/bench/competitive-suite/results/rc107-vs-qdrant-meili.json)

---

## 1. Live Apples-to-Apples Cold Benchmark: XERJ `rc.107` vs Qdrant `v1.20.3` vs Meilisearch `v1.60.1`

Same **5,000-document deterministic corpus** (`128`-dim L2-normalized vectors + text + `category`/`priority` metadata), same **30 fresh query vectors & text queries**, recall@10 verified against exact NumPy brute-force ground truth:

| Metric | **XERJ `rc.107`** (All-in-One) | **Qdrant `v1.20.3`** (~35.9k★, Vector DB) | **Meilisearch `v1.60.1`** (~44k+★, Search) | **Qdrant + Meilisearch Combined** (2 services) |
|---|---:|---:|---:|---:|
| **Binary size (`aarch64`)** | **135.0 MB** (1 binary) | 79.9 MB | 333.2 MB | **413.1 MB** (3.1× larger, 2 daemons) |
| **Cold startup to `/health`** | **91.9 ms** | 123.4 ms | 95.1 ms | 218.5 ms |
| **Disk footprint (5k docs)** | **24.84 MB** | 648.51 MB *(26.1× larger)* | 8.29 MB *(text only, no vectors)* | **656.80 MB** *(26.4× larger)* |
| **Idle RAM RSS (5k docs)** | **309.9 MB** | 233.1 MB | 170.5 MB | **403.6 MB** *(1.3× larger)* |
| **Unfiltered kNN `k=10` p50 / p95** | **1.60 / 3.16 ms** (**1.000** recall@10) | **0.59 / 1.30 ms** (**1.000** recall@10) | N/A | — |
| **Unfiltered kNN `k=60` p50 / p95** | **2.11 / 4.23 ms** | **0.49 / 0.77 ms** | N/A | — |
| **Filtered kNN `k=10` p50 / p95** | **2.46 / 5.10 ms** (**1.000** recall@10) | **0.42 / 0.66 ms** (**1.000** recall@10) | N/A | — |
| **Full-Text Search p50 / p95** | **4.23 / 4.77 ms** | N/A | **1.14 / 1.79 ms** | — |
| **Filtered FTS p50 / p95** | **6.94 / 8.37 ms** | N/A | **0.75 / 1.37 ms** | — |
| **5k-doc ingest wall / docs·s** | 3.35 s (1,494 docs/s, JSON+FTS+vec) | **0.29 s** (17,301 docs/s, vec only) | **0.09 s** (53,192 docs/s, text only) | — |
| **Zero-config `autoindex` (35-lang AST, PDF/DOCX/SQLite/mbox)** | **Built-in** | No | No | No |
| **Built-in local neural embedder (`all-MiniLM-L6-v2`)** | **Built-in** | No | No | No |
| **Agentic Memory (`/_memory`) + Second Brain (`/_graph`)** | **Built-in** | No | No | No |
| **Native MCP Server (`full` + `--profile core`)** | **Built-in (25 / 5 tools)** | External | External | External |
| **ES 8.x Wire Compatibility** | **0-failed CI gate (1,574/1,583)** | No | No | No |

### Honest Takeaway
- **Where specialists win:** If you ONLY need raw billion-scale vector ANN throughput, **Qdrant** (`0.59 ms` kNN, `17.3k` docs/s) or **Milvus** wins on raw vector speed. If you ONLY need instant typo-tolerant web storefront search, **Meilisearch** (`1.14 ms` FTS, `53.2k` docs/s) wins on raw text-only speed.
- **Where XERJ wins cleanly:** AI coding agents and multi-agent harnesses do **not** need a single-purpose vector DB — they need **hybrid BM25 + neural vectors + zero-config code/doc ingestion + AST symbol lookup + agentic memory + link graph + MCP + `NOT FOUND` abstention**. XERJ delivers single-digit-ms kNN (`1.60 ms`, `1.000` recall@10) and FTS (`4.23 ms`) with **26× smaller disk than Qdrant**, **3.1× smaller binary and lower RAM than Qdrant+Meilisearch**, and **zero external embedder/memory/graph services**.

---

## 2. Live Agentic Memory Benchmark & Market Comparison (Top GitHub-Star Frameworks)

### Live Cold Test (`100` notes: `10` contradiction pairs `v1 → v2`, `80` background ops notes, `5` unrelated prompts)

| Metric | **XERJ `/_memory` + `xerj prefetch --memory`** (`--embed-mode auto`, neural) | **DIY SQLite FTS5** (Keyword Baseline) | **LLM-Extraction Memory Layers** (Mem0 / Graphiti / Cognee pattern) |
|---|---:|---:|---|
| **Contradiction `v2 > v1` top-1** | **10/10 (100%)** | 10/10 (exact keyword only) | High (LLM-resolved) |
| **Unrelated-prompt abstention** | **5/5 (100%, 0 B noise)** | 5/5 (keyword miss only) | Often returns top-k noise without gate |
| **Recall latency (`p50` / `p95`)** | **24.91 ms / 32.66 ms** (CLI E2E) | 0.01 ms (in-process, no semantic) | 100–500 ms+ (plus 500–3,000 ms LLM write) |
| **External LLM API calls per write** | **0 (`$0` token cost, offline-safe)** | 0 | 1–2 LLM calls/write (token cost + API key) |
| **Built-in neural paraphrase recall** | **Yes (`all-MiniLM-L6-v2`)** | No | Requires external embedding API |
| **Bi-temporal / valid-time & graph edges** | **Yes (`valid_from`/`valid_to`, `supersedes@1`, `/_graph`)** | No | Graphiti/Cognee: Yes (needs Neo4j/graph DB) |

### Market Matrix by GitHub Stars (2026)

| Category | Project | Approx. Stars | Language / Stack | Primary Strength | Trade-off vs XERJ Single Binary |
|---|---|---:|---|---|---|
| **Vector DB** | **Milvus** | ~46.8k★ | Go / C++ | Billion-scale distributed Kubernetes clusters | Heavy multi-service deployment; no code AST, memory, or MCP |
| **Search** | **Meilisearch** | ~44.0k★ | Rust | Typo-tolerant app/e-commerce search | 333 MB binary; no built-in embedder, AST, memory, or ES DSL |
| **Vector DB** | **Qdrant** | ~35.9k★ | Rust | Sub-ms in-graph filtered HNSW | 648 MB disk for 5k docs; needs separate FTS, embedder, memory |
| **Vector DB** | **Chroma** | ~29.8k★ | Python / Rust | Simple Python RAG prototyping | Python runtime dependency; not a full search/AST/graph engine |
| **Search** | **Typesense** | ~24.0k★ | C++ | In-memory typo-tolerant search | RAM-bound; no agentic memory, Second Brain, or AST |
| **Vector DB** | **Weaviate** | ~17.0k★ | Go | Multi-tenant cloud RAG | No local CLI/AST/git-worktree/MCP coding workflow |
| **Vector DB** | **LanceDB** | ~13.0k★ | Rust / Python | Embedded Apache Arrow serverless vectors | No full ES-compat server, AST symbol engine, or MCP daemon |
| **Memory** | **Mem0** | ~70.4k★ | Python | Drop-in LLM-extracted personalization layer | Requires external LLM + Vector DB + optional Graph DB |
| **Memory** | **Cognee** | ~33.9k★ | Python | Local knowledge graph over docs/code | Python + LLM extraction pipeline; slower write path |
| **Memory** | **Graphiti (Zep)** | ~33.5k★ | Python | Bi-temporal entity knowledge graph | Requires external Graph DB (Neo4j/FalkorDB) + LLM extraction |
| **Facts / GraphRAG** | **FalkorDB** | ~10.5k+★ | Rust / GraphBLAS | Ultra-fast sparse-matrix OpenCypher property graph for GraphRAG & entity/fact memory (used under Mem0, Cognee, Graphiti) | Graph-only backend (Redis-module/server); requires external LLM extraction, separate FTS/vector/embedder, and separate MCP server — whereas XERJ bundles `/_graph` Second Brain (deterministic `mdlink`/`wikilink`/`pathcite`/`supersedes` edges) + `/_memory` + release-binary `/_facts` (Query-1) + FTS/Vector/AST/MCP in one binary |
| **Memory** | **Supermemory** | ~32.2k★ | TypeScript | Cross-app SaaS/coding context engine | Cloud/TS stack; not a local Rust search+vector+AST engine |
| **Memory** | **Letta (MemGPT)** | ~25.7k★ | Python / TS | OS-style self-editing stateful agent runtime | Full agent runtime, not a drop-in search/memory substrate |
| **Unified** | **XERJ `rc.107`** | — | **Single Rust Binary** | **Search + Vector + Neural Embedder + 35-lang AST + Memory + Second Brain + MCP + Corpus Hub** | Single-node focus (not billion-vector K8s); trades raw 50k/s single-purpose ingest for zero-config all-in-one agent workflows |

---

## 3. Multi-Agent & Swarm Harness Positioning (2026)

Modern 2026 multi-agent stacks (**LangGraph**, **CrewAI**, **OpenHands**, **Claude Code Agent Teams**, **Codex CLI**, **AG2**) are converging on **Supervisor–Worker topologies** over **MCP** + **Git worktrees** + **shared memory**:
- **How XERJ fits directly into every harness:**
  - **Shared Swarm Memory (`/_memory/{swarm_ns}`):** Coordinator writes architecture contracts; parallel workers write findings & checkpoints with `0` LLM extraction cost (`25 ms` recall, `10/10` contradiction handling, `0 B` noise abstention).
  - **Worktree Isolation (`--prefix wt-a`, `--prefix wt-b`):** Collision refusal prevents parallel worktree agents from overwriting each other's index; `xerj autoindex remove` cleans up safely.
  - **Lean MCP (`xerj mcp --profile core`):** Cuts `tools/list` schema overhead by **-74%** (`53.6 KB → 13.9 KB`) while strictly enforcing the 5 core tools, aligning directly with 2026 MCP Tool Search / context-budget discipline.
