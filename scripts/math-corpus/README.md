# Math corpus: nLab ingest and informal-to-Lean candidates

Two offline scripts. They do not start a server, publish a pack, or touch
`xerj.org` / `hub.xerj.org`.

`ingest_nlab.py` reads a checkout of
[ncatlab/nlab-content](https://github.com/ncatlab/nlab-content) and writes
gzipped JSONL shards plus `manifest.json`. `msc_guess` is set only when a
`category:` tag's normalized text equals an MSC 2020 entry. The mirror has
no LICENSE file; excerpts are a capped plain-text lead.

`match_informal_to_lean.py` indexes column-0 declarations in a Mathlib
checkout and writes two trees:

- `data/math-corpus/candidate-matches/` — `status` is always `candidate`,
  with `candidate_matches` (score and signals). Citation/URL overlap can
  raise a score here.
- `data/math-corpus/verified-formalizations/` — copies of literature-bridge
  rows that were already `formalized` by an exact id. No `candidate_matches`.

The benchmark in `candidate-matches/benchmark.json` is the held-out half of
formalized Mathlib 100 Theorems and Wikidata joins
(`sha256(literature_id)` first byte odd). Precision@k is
`|relevant ∩ top k| / k`. Recall@5 is `|relevant ∩ top 5| / |relevant|`.
That run does not use citation or the known Lean name as a feature.

```sh
python3 scripts/math-corpus/ingest_nlab.py \
  --source /path/to/nlab-content \
  --msc-csv /path/to/MSC_2020.csv \
  --out data/math-corpus/nlab-full

python3 scripts/math-corpus/match_informal_to_lean.py \
  --mathlib /path/to/mathlib4 \
  --nlab data/math-corpus/nlab-full \
  --literature /path/to/literature-shards \
  --canon /path/to/canon-shards \
  --out data/math-corpus/candidate-matches \
  --verified data/math-corpus/verified-formalizations
```

Mathlib must be commit `02a839bc624a28155c9f37ede1e7945c955633f4`. A missing
source, a missing `Mathlib/` tree, or a different commit exits 2 and writes
no output directory.

```sh
python3 -m unittest discover -s scripts/math-corpus/tests -v
```
