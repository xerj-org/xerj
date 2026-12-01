# arXiv math.* theorem statements, wave 1

Committed shards are real statements copied from fetched sources. Counts below
are the `manifest.json` produced by `verify` on 2026-12-01. This directory
does not invent arXiv ids, titles, years, MSC codes, or totals.

The code that built the wave is `scripts/math-corpus/arxiv_theorems/`. License
for the statement text is `DATA_LICENSE.txt` (CC BY 4.0 dataset plus the
paper licenses), not the Apache-2.0 license of the engine.

## Measured wave

Universe denominator, fetched from `https://export.arxiv.org/api/query` at
`2026-12-01T11:09:55Z`:

| Query | `opensearch:totalResults` |
|---|---|
| `cat:math.*` (coverage denominator) | 711497 |
| `cat:math*` (recorded, not the denominator) | 762426 |

`cat:math*` is a different query. Coverage uses only `cat:math.*`.

Committed git wave (`manifest.json` `committed`, shard gzip bytes 41999837,
directory about 43 MB excluding `bulk/`):

| | |
|---|---|
| Statements | 320044 |
| Unique arXiv papers | 19004 |
| Unique statement hashes | 320044 |
| Coverage of 711497 | 2.670988% (19004/711497) |
| Statements with an exact MSC code | 790 |
| Statements with no exact MSC code | 319254 |
| Primary categories | 103 |
| `math.*` categories on those papers | 31 |

By environment (statements; these six sum to 320044):

| env_type | statements |
|---|---|
| theorem | 98896 |
| lemma | 109988 |
| proposition | 73844 |
| corollary | 36999 |
| definition | 311 |
| conjecture | 6 |

By source (statements; these five sum to 320044):

| source_method | statements |
|---|---|
| `hf-permissive:plastex` | 288439 |
| `hf-permissive:tex` | 27838 |
| `hf-permissive:regex` | 2123 |
| `ar5iv-html` | 1036 |
| `arxiv-eprint-latex` | 608 |

`year` is the announcement year encoded by the arXiv id. It is not a journal
year. Eight stored titles were re-fetched from the arXiv API on
2026-12-01T11:22:55Z and all eight matched (`spot_checks` in the manifest).

OpenAlex was queried for six committed ids. All six resolved. The OpenAlex
`publication_year` matched the identifier year for 3 of the 6. Those years
were not copied onto statements. One returned year was 2026 for `0710.5415`,
whose identifier year is 2007 and whose arXiv `published` timestamp is
2007-10-29; that OpenAlex year was left unused.

## What the full local export contains

`export-bulk` wrote a gitignored tree at `bulk/export/` (371429528 bytes on
this machine):

| | |
|---|---|
| Statements after cross-source dedup | 1154761 |
| Unique arXiv papers | 70617 |
| Coverage of 711497 | 9.925130% (70617/711497) |
| Parquet parts | 24 (`statements-00000.parquet` through `statements-00023.parquet`) |
| JSONL | `bulk/export/statements.jsonl.gz` |
| Exported at | 2026-12-01T11:24:05Z |

That export is the deduplicated union of the permissive Hugging Face ingest
and the live ar5iv / e-print parses. It is not in git. `SHA256SUMS` does not
hash `bulk/`.

Hugging Face ingest of `uw-math-ai/theorem-search-dataset-permissive`
(CC BY 4.0; paper `https://arxiv.org/abs/2602.05216`), read from the parquet
bytes recorded in `manifest.json` `sources`:

| | |
|---|---|
| Paper rows in the parquet | 197889 |
| Math papers kept (license allow-list and a `math.[A-Z]{2}` category) | 82803 |
| Of those, papers with at least one kept statement | 70617 |
| Kept statements before the live merge | 1153145 |

Skipped while reading that parquet, from `bulk/hf/stats.json`: `not_math`
115019, `theorem_without_kept_paper` 82833, `duplicate_statement` 3672,
`not_arxiv_id` 67, `manual_parsing` 43, `short_or_empty_body` 18,
`schema_rejected` 7, `oversized_body` 2. Slogan rows were not read.
`manual` rows were dropped.

Live parse, 0 HTTP errors: ar5iv HTML for 60 permissive ids (1036 statements
before dedup) and arXiv e-print TeX for 30 permissive ids (621 statements
before dedup). Definitions and conjectures in this wave come from that live
parse. The Hugging Face `name` column in this release only used theorem,
lemma, proposition, and corollary.

OAI-PMH `set=math`, `metadataPrefix=arXiv`, `from=2018-01-01`, stopped after
40 pages / 52000 records because `--max-pages 40` was reached. The local
resumption token in `bulk/oai-2018/checkpoint.json` points at datestamp
2019-05-29. That harvest is incomplete. Exact MSC codes from it, plus
`\subjclass` on e-prints, are why 790 committed statements have MSC codes and
the rest are sharded under `shards/msc-unknown/<category>/`. Wildcard classes
such as `05Axx` were not stored.

## Resume through the rest of the 711497

`bulk/` is local state. A new machine repeats the download, then continues.
Already committed statement ids are skipped, so a second `pack` at the same
`--max-bytes` adds nothing.

```bash
export PYTHONPATH=scripts/math-corpus

# 1. Permissive theorem parquet (CC BY 4.0). Do not commit these files.
python3 -m arxiv_theorems ingest-hf \
  --paper paper.parquet --theorem theorem.parquet \
  --dest data/math-corpus/arxiv-theorems/bulk/hf

# 2. Optional: keep harvesting MSC metadata. If bulk/oai-2018/checkpoint.json
#    is still present, this continues from the resumption token.
python3 -m arxiv_theorems harvest-oai \
  --dest data/math-corpus/arxiv-theorems/bulk/oai-2018 \
  --from-date 2018-01-01 --max-pages 400 --min-interval 3

# 3. Optional: more direct parses. Finished ids are skipped.
python3 -m arxiv_theorems fetch-live \
  --hf-dir data/math-corpus/arxiv-theorems/bulk/hf \
  --dest data/math-corpus/arxiv-theorems/bulk/live \
  --ar5iv-per-category 2 --eprint-per-category 1

# 4. Grow the committed wave. Raise max-bytes only if the git tree may grow.
#    42000000 is the cap that produced this wave's 41999837 shard bytes.
python3 -m arxiv_theorems pack \
  --universe data/math-corpus/arxiv-theorems/bulk/universe.json \
  --hf-dir data/math-corpus/arxiv-theorems/bulk/hf \
  --live-dir data/math-corpus/arxiv-theorems/bulk/live \
  --oai-dir data/math-corpus/arxiv-theorems/bulk/oai-2018 \
  --out data/math-corpus/arxiv-theorems \
  --max-bytes 42000000

python3 -m arxiv_theorems verify --data-dir data/math-corpus/arxiv-theorems
```

`checkpoint.json` `packed_statements` is the durable total.
`last_invocation_added` is only the last pack that wrote shards.

Papers outside the license allow-list are not written. Reaching all 711497
papers means parsing the rest locally and keeping redistribution off unless a
license URL is on the allow-list. The arXiv non-exclusive distribution license
is not on that list.

## Bulk files for an operator-owned bucket

`export-bulk` writes local files only. This run did not upload them and did
not call Cloudflare. Do not point a copy at a production bucket from this
repo's deploy config.

```bash
python3 -m arxiv_theorems export-bulk \
  --hf-dir data/math-corpus/arxiv-theorems/bulk/hf \
  --live-dir data/math-corpus/arxiv-theorems/bulk/live \
  --oai-dir data/math-corpus/arxiv-theorems/bulk/oai-2018 \
  --out data/math-corpus/arxiv-theorems/bulk/export
```

An operator who has their own bucket can copy `bulk/export/` with their own
client. That copy is not part of this pipeline.

## Checks that write nothing

Both of these exited 2 on 2026-12-01 and left the destination path absent.
`verify` of the real wave, appended after the failing `pack`, still only
reads. The committed `SHA256SUMS` was unchanged.

```bash
python3 -m arxiv_theorems verify --data-dir /tmp/xerj-math-missing-wave
python3 -m arxiv_theorems pack \
  --universe data/math-corpus/arxiv-theorems/bulk/universe.json \
  --hf-dir data/math-corpus/arxiv-theorems/bulk/hf \
  --out /tmp/xerj-math-zero-bytes --max-bytes 0
```

`pack` also refuses a symlink anywhere under the output directory outside
`bulk/`.

## Tests

```bash
PYTHONPATH=scripts/math-corpus python3 -m unittest discover -s scripts/math-corpus/arxiv_theorems/tests
```
