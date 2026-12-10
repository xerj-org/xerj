# rg gate — XERJ search must never be worse than an agent's first `rg`

Product rule (2026-12-09): *we must always have a better rg/grep experience — this
is the gate.* This harness measures XERJ's three agent-facing search paths against
the call a coding agent actually makes first, over the same questions and the same
folders, and **exits non-zero when XERJ loses any gated cell**.

```
XERJ_BIN=/path/to/xerj XERJ_URL=http://127.0.0.1:19260 bash scripts/bench/rg-gate/run.sh dev      # inspectable sets
XERJ_BIN=/path/to/xerj XERJ_URL=http://127.0.0.1:19260 bash scripts/bench/rg-gate/run.sh heldout  # aggregates only
python3 scripts/bench/rg-gate/rg_gate.py --rescore <out-dir>                                      # re-print a run
```

Needs a running node that autoindexed the bench corpora (prefix `ax` =
`xerj-6dc137b19`, `corp` = `corp-brain-6dc137b19`, `ref` = `ref-peers-2026-12-08`,
all under `$XERJ_BENCH_DATA/corpus`), `rg` on `PATH`, and `python3`. It builds and
starts nothing.

## Replies on rc.106 main

The gate was written against rc106-candidate3, where `xerj_search` answered
in compact JSON and `xerj search` printed that reply. On main, `xerj_search`
answers a plain query in text (#3873), `xerj prefetch` prints that text under
a label, and `xerj search` keeps its own output (#3881). `rg_gate.py`
reads all three with `parse_answer` (`─── path:line` heads, the `(also :N)`
lines, `N: text` lines of a file the rg floor added, and the `also:` row);
a JSON reply (`format: "json"`) is still read by `parse_mcp`. The question
sets and corpora named below are not in the repository; candidate3's numbers
were measured on its own reply and do not carry over to main's.

## Arms

| arm | what runs, per query form |
|---|---|
| `mcp` | one `xerj_search` `tools/call` through `xerj mcp` (stdio, one server process) |
| `cli` | `xerj search --prefix P -- QUERY` (text) |
| `prefetch` | `xerj prefetch --prefix P QUERY` (text; its own defaults: 6000 B, 10 files, 4 s — the budget the hooks pass — fail-open = empty) |
| `rg` | identifier form: `rg -n -F IDENT` (every `path:line:text`), files ranked by match count. Keyword form: `rg -c -i -F -e TERM` per word of 3+ characters, shown as a files-with-matches list (the Grep tool default), files ranked by distinct words matched, then matches. Same conventions as `heldout-eval/heldout_eval.py` and `rank-eval/rg_eval.py`. |

`rg` takes no sentence, so natural-language forms are XERJ-only: reported, not gated.

## Metrics (per set x scenario x arm, over keyword + identifier forms)

- `top1` / `top3` / `top10`: a truth file among the first k distinct files of the reply.
- `mrr10`: MRR@10 over distinct files.
- `line`: a truth line is cited within ±3 lines (`path:N`, a numbered `N: text` line
  under that path, `also`) or its text is shown under its path. rg's identifier arm
  scores 1.0 here by construction of the held-out set (the identifier occurs in the
  truth range and `rg -n` prints every occurrence); its keyword arm scores 0 (a file
  list has no lines).
- `bytes`: UTF-8 bytes of the reply text the agent reads (rg: uncapped stdout).
- `p50ms` / `p95ms`: wall time per call (the three XERJ arms run concurrently, one
  call at a time each).
- `rg3in10` (informational): share of queries whose rg top-3 files are all in the
  XERJ reply's top 10.

## The gate

For every set, scenario (`code`, `corp`, `ref`, `feedback`, `ALL`) and XERJ arm:

| metric | passes when | tolerance |
|---|---|---|
| top10 recall | `xerj >= rg - 0.0` | none |
| top1 | `xerj >= rg - 0.0` | none |
| line shown | `xerj >= rg - 0.0` | none |
| mean bytes | `xerj <= 1.0 x rg` | none |

Zero tolerance on purpose: with n = 20 a single question is 0.05, and "never
worse than rg" is the requirement, so one lost question fails the gate. The run
prints losing cells first and exits 1.

## Question sets

| set | file | what it is |
|---|---|---|
| `dev` | `$XERJ_BENCH_DATA/rank-eval/queries.json` | 126 forms of 30 hand-written questions (code + corp; 3 have user-feedback truths and score as `feedback`). Inspectable; tune against it. |
| `dev-synth` | `dev-synth.jsonl` (from `make_synth.py`, seed 4242) | 106 mechanically drawn forms for the two scenarios `dev` lacks: `ref` (a definition in a peer repo; ident = its name, keyword = its doc comment's words) and `feedback` (a record or Markdown line in `user-feedback/`; keyword = its 4 rarest words). Its words are copied from the truth line, so it measures the literal floor, not ranking quality. |
| `dev-l12` | `dev-l12.jsonl` (sampler `l12_sample.py`, seeds 1212+k; run with `SYNTH_SET=$PWD/scripts/bench/rg-gate/dev-l12.jsonl run.sh dev`, it then reports as `dev-synth`) | 40 hand-written questions, 120 forms, in the two weakest held-out scenarios: `ref` (26: task-style questions about fjall / lsm-tree / redb / tantivy / usearch / instant-distance internals, half of the natural forms naming no project) and `feedback` (14: 7 JSONL records, 4 field reports, 3 summaries). Drawn the way the held-out set was (stratified, sqrt(lines) weights, one anchor per file, question within +-60 lines), truths found with rg/sed only; a record duplicated across `raw`/`enriched`/`pointers` files lists every copy. Inspectable; tune against it. |
| `heldout` | `$XERJ_BENCH_DATA/heldout-eval/heldout.jsonl` (sha256 `306101ba…233c`) | 100 questions, 300 forms (code 40 / corp 30 / ref 20 / feedback 10). Never inspected; the harness prints and writes **aggregates only** for it (no question text, no per-question rows). Run it at the end of a change, not while tuning. |

The scenario of a dev row: `q*` ids are the code corpus; `c*` ids the corp corpus,
`feedback` when the truth is under `user-feedback/`.

## Outputs

`<out>/<set>.summary.json` (meta incl. set sha256, binary, tolerances; every
aggregate; every gate cell). For inspectable sets also `<set>.rows.json` (per
query, per arm: rank, line, bytes, ms, first files) and `<set>.raw.jsonl` (the
reply text each XERJ arm returned).

## Stage timings (`stages.py`)

Where the time of one `xerj search` / `xerj prefetch` call goes. A binary with the
stage tracer (`engine/crates/xerj-mcp/src/trace.rs`) prints, with
`XERJ_TRACE_STAGES=1`, one `xerj-trace +START ms DURATION ms STAGE NOTE` line per
stage on stderr (mapping and identity reads, each leg's HTTP call with the node's
`took`, hybrid fusion, the rg-floor literal walk, staleness, answer lines, render).
`stages.py` runs the dev sets one call at a time — with several `--bin LABEL=PATH`,
each query once per binary, back to back, the order alternating per query — and
`stages_report.py` summarises: wall p50/p90, how many prefetch pages were ranked vs
literal, the score, and with `--stages` each stage's median start, duration and end.

```
python3 scripts/bench/rg-gate/stages.py --bin base=/path/old/xerj --bin fix=/path/new/xerj \
  --url http://127.0.0.1:19260 --home "$HOME" --set dev --arm prefetch --out runs/ab-dev-prefetch.jsonl
python3 scripts/bench/rg-gate/stages_report.py runs/ab-dev-prefetch.jsonl --by label,scenario,form
python3 scripts/bench/rg-gate/stages_report.py runs/ab-dev-prefetch.jsonl --stages --label fix --scenario code
```

Start the node with `XERJ_DISABLE_QUERY_CACHE=1` to time every call as never seen;
with the cache on, a repeated body is answered from it.
