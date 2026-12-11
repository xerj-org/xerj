# Hybrid search: keyword + vector in one query

## The problem

You run a help-desk search box. A user types **"reset password"**. Two
things are true at once:

- The best answer might share **no keywords** with the query. An article
  titled *"Regain entry to a locked-out account"* is exactly what they
  need, but BM25 never sees it — there's no lexical overlap.
- A keyword-exact article might be **off-topic**. *"Password complexity
  and rotation policy"* contains "password," so BM25 loves it, but a
  semantic ranker knows it's about policy, not recovery.

Keyword search (BM25) is precise on exact terms and useless on synonyms.
Vector search (kNN) captures meaning but drops exact-term matches whose
embeddings drift. The usual "fix" is to run **two systems** — a lexical
engine and a vector DB — then stitch and re-rank the results in your
application. That's two deployments, two writes on every ingest, and a
fusion step you have to build and maintain yourself.

## Why XERJ

XERJ indexes the text field and the `dense_vector` field in the **same
index**, and fuses BM25 and kNN in a **single `hybrid` query**. One
request goes out, one ranked list comes back — already fused with
Reciprocal Rank Fusion (RRF). No second datastore, no client-side
re-ranking.

## The solution

### 1. One index, two modalities

A `text` field for BM25 and a `dense_vector` field for kNN:

```json
PUT /helpdesk
{
  "mappings": {
    "properties": {
      "title": { "type": "text" },
      "vec":   { "type": "dense_vector", "dims": 4, "similarity": "cosine" }
    }
  }
}
```

> The vectors in this recipe are hand-authored 4-dim *topic* vectors so
> the demo is deterministic and you can see exactly why each result
> ranks where it does. In production you fill `vec` with a real embedding
> model — or skip the vectors entirely and use a `semantic_text` field,
> which auto-embeds on ingest. (From rc.106 a new index gets the built-in
> neural model when the node can load it; an index built earlier, or on an
> offline node, uses the lexical embedder, good for demos and keyword-semantic
> overlap. `embedding.default_endpoint` plugs in an external `/v1/embeddings`
> service.)

### 2. The corpus

Each doc has a title (for BM25) and a topic vector (for kNN). Topic axes
are `[auth_recovery, security_policy, cooking, generic]`:

| id | title | vector | keyword "password"? | near query vector? |
|----|-------|--------|:--:|:--:|
| d1 | Reset your password | `[1.00, 0.15, 0, 0.10]` | yes | yes |
| d2 | Regain entry to a locked-out account | `[0.95, 0.10, 0, 0.15]` | **no** | yes |
| d3 | Password complexity and rotation policy | `[0.15, 1.00, 0, 0.10]` | yes | **no** |
| d4 | How to bake sourdough bread | `[0.00, 0.00, 1.0, 0.10]` | no | no |
| d5 | Change your account password | `[0.85, 0.25, 0, 0.20]` | yes | yes |

The user's intent in both modalities: text `"reset password"`, vector
`[1.0, 0.20, 0.0, 0.10]` (an "auth recovery" direction).

### 3. Watch each modality fail on its own

**Pure BM25** — `{"match": {"title": "reset password"}}`:

```
d1  score=2.2742  Reset your password
d5  score=0.5784  Change your account password
d3  score=0.5300  Password complexity and rotation policy
```

It **misses d2** entirely — "Regain entry to a locked-out account" has no
shared keywords, so it can never be a BM25 hit.

**Pure kNN** — `{"knn": {"field": "vec", "query_vector": [...], "k": 3}}`,
showing the 3 nearest:

```
d1  score=0.9994  Reset your password
d2  score=0.9971  Regain entry to a locked-out account
d5  score=0.9942  Change your account password
```

It surfaces d2 (great!) but **misses d3** — the password-policy article's
topic vector points at "security_policy," far from the query, so it falls
below the top-3 cutoff.

### 4. Hybrid recovers both — one query

```json
POST /helpdesk/_search
{
  "size": 5,
  "query": {
    "hybrid": {
      "queries": [
        { "query": { "match": { "title": "reset password" } }, "weight": 1.0 },
        { "query": { "knn": { "field": "vec",
                              "query_vector": [1.0, 0.2, 0.0, 0.1],
                              "k": 3 } }, "weight": 1.0 }
      ],
      "fusion": "rrf"
    }
  }
}
```

Real response (trimmed to `title`, printed verbatim by the script):

```json
{
  "hits": {
    "total": { "value": 4, "relation": "eq" },
    "max_score": 0.03279,
    "hits": [
      { "_id": "d1", "_score": 0.03279, "_source": { "title": "Reset your password" } },
      { "_id": "d5", "_score": 0.032, "_source": { "title": "Change your account password" } },
      { "_id": "d2", "_score": 0.01613, "_source": { "title": "Regain entry to a locked-out account" } },
      { "_id": "d3", "_score": 0.01587, "_source": { "title": "Password complexity and rotation policy" } }
    ]
  }
}
```

**d2** (only kNN found it) and **d3** (only BM25 found it) are now *both*
on the page, and **d1** — the doc that matched on *both* keyword and
vector — is still ranked #1. Watch **d5**: BM25 ranks it #2 and kNN
ranks it #3 — first in neither — yet because *both* signals agree on it,
fusion keeps it at **#2**, ahead of d2 and d3, each of which only one
modality found. That's the whole point: fusion rewards agreement between the
two signals while still admitting the strong single-signal hits that
either method alone would have dropped.

Only **four** docs come back, not five: d4 ("How to bake sourdough
bread") is in *neither* sub-query's result set — it shares no keywords
and its topic vector falls outside the kNN `k:3` cutoff — so RRF never
sees it. Fusion ranks the *union* of the sub-query hits, nothing more.

## How the fusion works

`"fusion": "rrf"` uses Reciprocal Rank Fusion: each sub-query contributes
`weight / (k + rank)` for a doc (default `k = 60`, `rank` is 1-based),
summed across sub-queries. It ranks by *position*, not raw score, so
BM25's `0.5`–`2.3` scores and kNN's `~0.99` cosines never have to be
normalized onto a common scale — a persistent headache when you fuse two
systems yourself. The scores above fall straight out of this formula:

- **d1** is rank 1 in *both* lists → `1/(60+1) + 1/(60+1) = 0.03279`.
- **d5** is rank 2 in the BM25 list and rank 3 in the kNN list →
  `1/62 + 1/63 = 0.03200`, still beating either single-list hit because
  two contributions stack.
- **d2** is rank 2 in the kNN list only → `1/(60+2) = 0.01613`.
- **d3** is rank 3 in the BM25 list only → `1/(60+3) = 0.01587`.

Other `fusion` options:

- `"rrf"` or `{"type": "rrf", "k": 40}` — rank-based, the safe default.
  `rank_constant` is accepted as another name for `k` (it is what the ES
  `rrf` retriever calls it); give one or the other, not both.
- `"linear"` — weighted sum of min-max-normalised sub-query scores (use
  `weight` to tilt toward keyword or vector).

## Weighting the legs

Each sub-query's `weight` multiplies its RRF contribution: a document at
1-based rank `r` in leg `i` adds `weight_i / (k + r)`. The default is
`1.0` for every leg, which is plain, equal-weight RRF. Weights must be
numbers `>= 0`; anything else (a string, a negative number) is a 400
rather than a silent `1.0`.

```json
{ "query": { "hybrid": {
    "queries": [
      { "query": { "match": { "title": "reset password" } }, "weight": 0.5 },
      { "query": { "knn": { "field": "vec", "query_vector": [1.0, 0.2, 0.0, 0.1], "k": 50 } }, "weight": 1.0 }
    ],
    "fusion": { "type": "rrf", "k": 60 }
} } }
```

With `0.5` on the keyword leg, a document that only BM25 found at rank 1
scores `0.5/61 = 0.0082`, below a document that only kNN found at rank 30
(`1/90 = 0.0111`): the vector ranking leads and BM25 mostly reorders
documents both legs agree on.

- **Raise `k`** (say 60 to 200) to flatten the rank curve, so agreement
  between the legs counts for more than a single top rank. **Lower it**
  to let each leg's first few hits dominate.
- **`weight: 0`** on a leg removes its contribution to the score, but the
  documents that leg found are still in the fused list (scored on the
  other legs, or `0`). To drop a leg, leave it out.

### When kNN alone is the better query

Equal-weight RRF assumes both legs are roughly as good. When one is
clearly stronger, fusion can pull the stronger ranking down toward the
weaker one. [#3016](https://github.com/xerj-org/xerj/issues/3016)
reports exactly that on BEIR SciFact and FiQA-2018 with strong embedders:
equal-weight hybrid scored below kNN alone, and the same happened in a
SQLite FTS5 + sqlite-vec stack, so it is a property of the fusion, not of
one engine. Prefer kNN alone, or down-weight the keyword leg, when:

- your embedder is a strong neural model trained for retrieval, and
- your queries are natural-language questions rather than codes, names,
  error strings or rare terms (those are where BM25 earns its place).

Keep hybrid when queries carry exact identifiers, when your embedder is
the built-in lexical one, or when you have not measured. Pick by running
both on a few dozen of your own queries with known good answers (nDCG@10
or recall@10). XERJ's default stays equal-weight RRF, because no weighted
default has been measured across corpora yet.

## Reproduce it yourself

No dependencies beyond the Python 3 standard library — no pip install, no
API keys, no external service. Point it at a running XERJ:

```bash
# 1. start a throwaway XERJ (insecure, local data dir) on the default port 9200
xerj --insecure --data-dir /tmp/xerj-hybrid \
     --config <(printf '[server]\nes_compat_port = 9200\n')

# 2. in another shell, run the example (defaults to http://localhost:9200)
python3 docs/examples/hybrid-search/hybrid_search.py
```

The script reads its target from `XERJ_URL` (default
`http://localhost:9200`); the legacy `BASE` alias still works. To hit a
server on another port:

```bash
XERJ_URL=http://localhost:9485 python3 docs/examples/hybrid-search/hybrid_search.py
```

Expected tail (verified live):

```
--- assertions ---
PASS  BM25 alone MISSES d2 (locked-out account: no shared keywords)
PASS  kNN alone MISSES d3 (password policy: topic vector too far)
PASS  Hybrid surfaces BOTH d2 and d3 in a single query
PASS  d1 (keyword + vector match) still ranks #1 under fusion

BM25 ids  : ['d1', 'd5', 'd3']
kNN  ids  : ['d1', 'd2', 'd5']
Hybrid ids: ['d1', 'd5', 'd2', 'd3']

OK
```

The four assertions, the scores and all three id lists are
deterministic: the same request returns the same page on every run and
after a restart. That holds for tied scores too — see the note on ties
below.

## Notes & limits

- **`knn` in a query scores every doc that has the field**, ranked by
  cosine; `size` (or `from`+`size`) is the cutoff the user sees. So `k:3`
  plus `size:3` means "show the 3 nearest." For a hard candidate cap
  independent of `size`, keep `k` small — it's carried on the sub-query.
- **Score scales differ by fusion.** RRF returns small fused scores
  (`0.016–0.033` here) — compare docs *within* a response, not against
  BM25/cosine absolutes.
- **Tied fused scores are ordered by arrival.** Under RRF ties are
  common: a document found only by one leg at rank *r* and a document
  found only by the other leg at rank *r* score exactly the same
  (`1/(k+r)` each), and so do two documents at swapped ranks (1,2) and
  (2,1). XERJ orders a tie the way it orders every score-ranked page:
  fused `_score` descending, then the order the documents were indexed
  (`_seq_no`, the ES `_doc` order), then `_id`. The page is the same on
  every run and after a restart, whether the documents are still in
  memory or already flushed, so `from`/`size` paging does not skip or
  repeat a document at a page boundary, and listing the legs in another
  order does not reorder an equal-weight request. Before
  [#940](https://github.com/xerj-org/xerj/issues/940) a tie followed
  hash-map iteration order, which changed from one process to the next.
  Before [#3017](https://github.com/xerj-org/xerj/issues/3017) the same
  held one level down: a `knn` leg served from the HNSW graph returned
  equally similar neighbours in graph order, and the graph differs between
  the indexing process, a restart and a second node, so RRF positions (and
  the fused scores built from them) could change. Every kNN executor now
  ranks its neighbours in the same score, `_seq_no`, `_id` order.
- **Vector quality is your embeddings' job.** This recipe supplies
  vectors directly for a deterministic demo. For real semantic recall,
  generate `dense_vector` values with a production embedding model, or
  use a `semantic_text` field with an external `inference_id`.
