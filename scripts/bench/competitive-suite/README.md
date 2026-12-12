# Five-engine cold benchmark

`run_competitive.py` starts XERJ, Qdrant, Meilisearch, Weaviate and Typesense
one at a time as local processes, each from its official release binary, on a
fresh data directory with the engine's defaults. Every engine gets the same
corpus and the same queries:

- 5,000 documents: a 128-d L2-normalised vector, `title` and `body` text, a
  `category` keyword (10 values) and a `priority` integer;
- 30 queries, each with a query vector and a three-word text query;
- ground truth for recall@10 is exact NumPy brute force over cosine similarity.

The vectors are 20 cluster centroids plus heavy per-dimension noise, so nearest
neighbours are not well separated. That makes the set hard for approximate
search at default settings, which is on purpose: it shows each engine's
default recall, not its best tuned recall.

## Tracks

| Track | What is timed or counted |
|---|---|
| `startup_ms` | process start to the first HTTP 200 from the health endpoint, empty data dir |
| `restart_ms` | the same, restarted on the loaded data dir |
| `ingest_docs_s` | 5,000 documents in batches of 500, until searchable (XERJ `_refresh`, Qdrant `wait=true`, Meilisearch task done, Weaviate and Typesense synchronous) |
| `rss_mb` | VmRSS of the engine process after ingest |
| `disk_apparent_mb`, `disk_allocated_mb` | sum of file sizes, and of allocated blocks, in the data dir after ingest |
| `knn10_*`, `knn60_*` | unfiltered vector search, k=10 (with recall@10) and k=60 |
| `filtered_knn10_*` | vector search restricted to `category = cat_3`, with recall@10 against the filtered ground truth |
| `fts_*`, `filtered_fts_*` | text query over `title` and `body`, without and with the category filter |
| `hybrid_*` | text + vector in one request, the engine's own fusion |
| `agg_p50_ms`, `agg_exact` | a count per `category` (terms aggregation or facet), and whether the ten counts sum to 5,000 |

Latencies are client-side wall time per request (p50, p95 over 30 queries, 10
for the count), one request at a time, with XERJ's query cache off
(`XERJ_DISABLE_QUERY_CACHE=1`) and every other engine at its defaults.

## Read the numbers like-for-like

- **Qdrant full-text and hybrid are not BM25.** The harness uses Qdrant's
  payload full-text match as a filter: it matches, it does not rank. Its
  `fts_kind` says so. Do not put those rows next to BM25 rows.
- **At 5,000 points Qdrant searches exactly.** The collection stays below
  Qdrant's HNSW indexing threshold, so its recall@10 of 1.0 is brute force.
  XERJ also returns the exact top 10 at this size. Neither number is an
  approximate-search result.
- **Default search parameters decide recall here.** Typesense's default
  search-time `ef` gives low recall on this set; the harness repeats the
  unfiltered k=10 queries with `ef:200` and records `knn10_recall_ef200`.
  Meilisearch exposes no per-query knob.
- **No embedding model runs.** Every engine indexes the corpus's own
  vectors. XERJ starts with `--embed-mode lexical`, so its default `auto`
  mode does not load the built-in neural model; Weaviate runs with no
  vectorizer module, Meilisearch with a `userProvided` embedder.
- **Compare allocated disk, not apparent size.** Qdrant preallocates sparse
  files, so its apparent size grows with the number of CPUs and is many times
  the blocks it allocates for this corpus.
- **First start includes bootstrap work.** XERJ creates its system indexes on
  an empty data dir; `restart_ms` shows the loaded-dir start.
- **Thread pools follow the visible CPUs.** On a many-core host, RSS and
  startup grow with the core count for most engines. `--server-cpus 0-7
  --client-cpus 8-11` pins the engine and the client to fixed CPU sets so the
  numbers resemble an 8-core machine and the client does not compete with the
  engine.

## Run it

Python 3.10+ with NumPy. Download each engine's official release binary into
its own directory and check it against the digest the release publishes
(GitHub shows a sha256 for each release asset; Typesense publishes binaries on
dl.typesense.org without one, so record the sha256 you downloaded).

```sh
python3 scripts/bench/competitive-suite/run_competitive.py \
  --xerj ./xerj --qdrant ./qdrant --meilisearch ./meilisearch \
  --weaviate ./weaviate --typesense ./typesense-server \
  --runs 3 --server-cpus 0-7 --client-cpus 8-11 \
  --out scripts/bench/competitive-suite/results/<date>-<xerj-version>-<arch>.json
```

Any subset of engines works. Ports 19710-19761 on 127.0.0.1 must be free.
Temporary data dirs go under `$TMPDIR` and are removed after each run.

The output records, per engine: the version read from the binary (Weaviate:
`/v1/meta`), the binary's size and sha256, every run, and the per-metric median
with its min and max. Host CPU model, CPU count, kernel and memory are recorded
once. Only release builds belong in `results/`.
