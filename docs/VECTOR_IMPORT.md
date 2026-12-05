# Vector DB importers

Copy an existing vector collection — vectors, ids, and payload — into XERJ with
one `xerj autoindex` command:

- **Qdrant** (`qdrant://` / `qdrants://`)
- **Chroma** (`chroma://` / `chromas://`, v2 REST API)
- **Pinecone** (`pinecone://`, serverless `vectors/list` + `vectors/fetch`)
- **pgvector** (`postgres://` / `postgresql://` with `--pgvector-table <table>`)

The importer inspects the source's dimensions, similarity metric, and point
count, creates the target XERJ index with a matching `dense_vector` mapping,
streams pages through `_bulk` using parallel writers (`--workers`, default 4),
tracks progress in a resumable journal, checks the imported count against the
source's count, and optionally runs a kNN top-1 verification against the source.

## Quick start

```sh
# Qdrant
xerj autoindex qdrant://localhost:6333/docs

# Chroma (dry run first)
xerj autoindex chroma://localhost:8000/notes --dry-run

# Pinecone (serverless)
PINECONE_API_KEY=... xerj autoindex pinecone://products?namespace=en

# pgvector (supports TLS via xerj-sources PgConn, including sslmode=require)
xerj autoindex postgres://app@localhost:5432/app?sslmode=require --pgvector-table items
```

Run `xerj autoindex --help-vector` for the full flag reference.

## Sources and URLs

| Source | URL shape | Similarity mapping | Auth |
|---|---|---|---|
| Qdrant | `qdrant://host:6333/<collection>` (`qdrants://` for HTTPS) | `Cosine` → `cosine`, `Dot` → `max_inner_product`, `Euclid` → `l2_norm` (`Manhattan` refused) | `$QDRANT_API_KEY` or `--source-api-key` |
| Chroma | `chroma://host:8000/<collection>[?tenant=t&database=d]` (`chromas://` for HTTPS) | `cosine` → `cosine`, `ip` → `max_inner_product`, `l2` → `l2_norm` | `$CHROMA_TOKEN` or `--source-api-key` |
| Pinecone | `pinecone://<index-name>[?namespace=ns]` | `cosine` → `cosine`, `dotproduct` → `max_inner_product`, `euclidean` → `l2_norm` | `$PINECONE_API_KEY` or `--source-api-key` |
| pgvector | `postgres://[user[:pass]@]host:5432/db[?sslmode=...] --pgvector-table [schema.]table` | `vector_cosine_ops` → `cosine`, `vector_ip_ops` → `max_inner_product`, `vector_l2_ops` → `l2_norm` (defaults to `cosine` with notice when no vector index exists) | Password in URL or `$PGPASSWORD` |

Notes:

- **Target index and mapping:** Defaults to `vec-<collection>` (override with
  `--index <NAME>`). The dense vector field defaults to `vector` (override with
  `--vector-field <NAME>`). Any payload field named `vector` or `document` is
  renamed `payload_<key>` rather than overwriting the vector or Chroma document
  text.
- **pgvector TLS and keyset paging:** Uses `xerj-sources`'s pure-Rust Postgres
  wire client (`PgConn`) with `rustls` TLS, so `sslmode=require` / `prefer` /
  `disable` work without a C/`libpq` dependency. Pages using keyset pagination
  (`WHERE t."id" > $cursor ORDER BY t."id"`) so integer and string keys page
  in native column order.
- **Resume journal and count check:** After each contiguous prefix of
  acknowledged `_bulk` batches, the cursor is saved atomically under
  `~/.xerj/vecimport` (or `--state-dir`). Re-running resumes where it left off;
  pass `--fresh` to start over. After copying, a mismatch between the source's
  reported count and imported count emits a warning and exits non-zero (`1`).
- **Verification (`--verify N`, default 100):** Reservoir-samples `N` imported
  points, verifies each point is its own top-1 in XERJ, then queries both XERJ
  and the source with a 5% RMS-perturbed vector and reports top-1 agreement.

## Verification status and known limits

- **Qdrant, Chroma, and pgvector:** Verified against live containers (20,000
  Qdrant points, 3,000 Chroma points, 5,000 pgvector rows; 100/100 perturbed
  top-1 agreement on a 100-vector sample each) plus unit tests.
- **Pinecone:** Tested against a mocked HTTP server in unit tests; not yet run
  against a live Pinecone cloud index.
- **Scale benchmark:** A 1M x 384-d throughput and memory run against live
  containers has not yet been recorded.
