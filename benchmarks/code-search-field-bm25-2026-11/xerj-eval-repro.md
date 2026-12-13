# In-Process `xerj eval --corpus` Field-Weighted BM25 Reproduction (`#1798`, `#1788`)

This run reproduces field-aware vs flat BM25 code-search ranking **in-process via `EmbeddedIndex`** (`xerj eval --corpus`, zero running HTTP server) with a two-sided paired randomization test (`10,000` rounds, `seed = 42`).

## Corpus & Setup

- **Corpus:** `85` Rust source files from `engine/crates/{xerj-common,xerj-fts,xerj-logs,xerj-cluster}/src` indexed in-memory with three fields: `path`, `symbols` (extracted `pub fn|struct|enum|trait` identifiers), and `body` (up to 16 KB source).
- **Queries & Qrels:** `60` unique public-symbol queries (`<SymbolName> <split tokens>`), 1 relevant source file per query.
- **Wall time:** `9 ms` per full 60-query evaluation in-process.

## Measured Results

| Scorer Configuration | nDCG@10 | Recall@10 | MRR@10 | Δ nDCG@10 vs Flat | W / L / T | Two-sided `p` |
|---|---:|---:|---:|---:|---|---:|
| Flat BM25 (`k1=1.20, b=0.75`, `path=1.0, symbols=1.0, body=1.0`) | 0.9184 | 1.0000 | 0.8913 | baseline | — | — |
| Field-weighted BM25 (`k1=1.20, b=0.75`, `path=2.0, symbols=4.0, body=1.0`) | **0.9569** | 1.0000 | **0.9417** | **+0.0385** | **7 / 0 / 53** | **0.0176** |
| Tuned field-weighted BM25 (`k1=0.90, b=0.40`, `path=2.0, symbols=4.0, body=1.0`) | **0.9569** | 1.0000 | **0.9417** | **+0.0385** | **7 / 0 / 53** | **0.0176** |

## Commands

```bash
xerj eval --corpus corpus.jsonl --qrels qrels.tsv --queries queries.tsv --id-field id \
  --k1 1.2 --b 0.75 --field-weights path=1.0,symbols=1.0,body=1.0 --json > flat.json

xerj eval --corpus corpus.jsonl --qrels qrels.tsv --queries queries.tsv --id-field id \
  --k1 1.2 --b 0.75 --field-weights path=2.0,symbols=4.0,body=1.0 \
  --compare flat.json --iterations 10000 --seed 42
```
