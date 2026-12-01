# arXiv `math.*` theorem statements

Resumable extractor for theorem, lemma, proposition, corollary, conjecture,
and definition statements. Statement text is copied from a fetched source.
The tool does not invent identifiers, titles, years, MSC codes, or counts.

Run from the repository root:

```bash
export PYTHONPATH=scripts/math-corpus
python3 -m arxiv_theorems --help
```

Python 3.12 and the standard library are enough for verify, pack, ar5iv, and
e-print parsing. `ingest-hf` and `export-bulk` Parquet output need `pyarrow`.

## Sources

| Command | What it fetches | What it refuses |
|---|---|---|
| `ingest-hf` | [uw-math-ai/theorem-search-dataset-permissive](https://huggingface.co/datasets/uw-math-ai/theorem-search-dataset-permissive) (CC BY 4.0). Paper: <https://arxiv.org/abs/2602.05216>. | Non-arXiv rows, papers with no `math.[A-Z]{2}` category, licenses outside CC BY 2.0/3.0/4.0, CC0, and CC public domain, `manual` rows, slogan rows. |
| `fetch-live` | ar5iv HTML and arXiv e-print TeX, only for ids already kept by `ingest-hf`. | Ids that are not in that permissive paper table. |
| `universe` | `opensearch:totalResults` for `cat:math.*` from `export.arxiv.org`. | `cat:math*` is recorded as a different query and is not the coverage denominator. |
| `harvest-oai` | arXiv OAI-PMH `metadataPrefix=arXiv`, `set=math`. MSC codes are exact `NNLNN` tokens. | Wildcard classes such as `05Axx` (the missing digits are not in the source). |
| `openalex` | OpenAlex work metadata for explicit ids. | It does not overwrite `year` or `msc_codes`. |

`year` is the announcement year encoded by the arXiv id (new-style `YYMM` from April 2007, old-style `archive/YYMMNNN` from 1991 through March 2007). It is not a journal year and not the OAI `created` date.

## Commands

```bash
python3 -m arxiv_theorems universe --out data/math-corpus/arxiv-theorems/bulk/universe.json

python3 -m arxiv_theorems ingest-hf \
  --paper paper.parquet --theorem theorem.parquet \
  --dest data/math-corpus/arxiv-theorems/bulk/hf

python3 -m arxiv_theorems harvest-oai \
  --dest data/math-corpus/arxiv-theorems/bulk/oai-2018 \
  --from-date 2018-01-01 --max-pages 40 --min-interval 3

python3 -m arxiv_theorems fetch-live \
  --hf-dir data/math-corpus/arxiv-theorems/bulk/hf \
  --dest data/math-corpus/arxiv-theorems/bulk/live \
  --ar5iv-per-category 2 --eprint-per-category 1

python3 -m arxiv_theorems pack \
  --universe data/math-corpus/arxiv-theorems/bulk/universe.json \
  --hf-dir data/math-corpus/arxiv-theorems/bulk/hf \
  --live-dir data/math-corpus/arxiv-theorems/bulk/live \
  --oai-dir data/math-corpus/arxiv-theorems/bulk/oai-2018 \
  --out data/math-corpus/arxiv-theorems \
  --max-bytes 42000000

python3 -m arxiv_theorems verify --data-dir data/math-corpus/arxiv-theorems

python3 -m arxiv_theorems export-bulk \
  --hf-dir data/math-corpus/arxiv-theorems/bulk/hf \
  --live-dir data/math-corpus/arxiv-theorems/bulk/live \
  --oai-dir data/math-corpus/arxiv-theorems/bulk/oai-2018 \
  --out data/math-corpus/arxiv-theorems/bulk/export
```

`data/math-corpus/arxiv-theorems/bulk/` is gitignored. The size cap applies to the committed shards. `export-bulk` writes the full JSONL and Parquet set for an operator upload.

## Resume

- `ingest-hf` rewrites its output directory. Do not point `--dest` at a committed wave.
- `harvest-oai` reads `checkpoint.json` in its dest directory and continues from the resumption token. A killed request leaves the last completed page intact.
- `fetch-live` records finished ids in `bulk/live/checkpoint.json` and skips them.
- `pack` scans existing shards and adds a new part until `--max-bytes` of shard gzip bytes is reached. A second pack at the same budget writes nothing and does not change checksums.
- `verify` only reads. Exit 2 means the data directory or manifest is missing. Exit 1 means a checksum or a count does not match the shards.

## Negative control

`verify` on a missing directory exits 2 and creates nothing. `pack --max-bytes 0` exits 2 and creates nothing, including when the output path does not exist yet. `pack` refuses a symlink anywhere in the output tree.

```bash
python3 -m arxiv_theorems verify --data-dir /tmp/xerj-math-missing-wave
python3 -m arxiv_theorems pack --universe /tmp/no-such-universe.json \
  --hf-dir /tmp/no-such-hf --out /tmp/xerj-math-should-not-exist --max-bytes 0
```

Appending another `verify` after the failing command still does not create the missing directory. Neither command uploads, installs, or serves anything.

## R2

`export-bulk` writes local files only. Uploading them is a separate operator step and is not run by this tool. Do not point an upload at a production bucket from this repository's deploy config. A later operator with their own bucket can copy `bulk/export/` with their own client. This environment does not have R2 credentials, and this pipeline does not call Cloudflare.

## Tests

```bash
PYTHONPATH=scripts/math-corpus python3 -m unittest discover -s scripts/math-corpus/arxiv_theorems/tests
```
