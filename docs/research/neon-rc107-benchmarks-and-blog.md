# rc.106 → rc.107 (Neon): development scorecard and the rc.105 user report it answers

**Branch:** `rc107-neon` (developed on `rc106-candidate3`); rc.107 ships this branch's code
**Suite:** [`scripts/bench/neon-suite/`](../../scripts/bench/neon-suite/) (`run.py`, `compare.py`)
**Raw reports for the table below:** [`data/rc107-neon/`](./data/rc107-neon/) (binary sha256 in each file's `meta`)
**Status:** the rc.107 column below is a **development build** of the
branch (`c485455a9`, it reported `xerj v1.0.0-rc.106`); the rc.106 column is
the published release binary. Both were measured on 2026-12-12 with the suite
as committed on the branch, with one check corrected (see the
[data README](./data/rc107-neon/README.md)). Everything is re-run on the
rc.107 release build before it is quoted, and the release gate (ES-YAML 0
failed, the scoped crate tests, the MCP schema check) is the record, not the
branch's own runs.

---

## 1. The 15-category scorecard

Cold runs: throwaway nodes with `XERJ_DISABLE_QUERY_CACHE=1` and
`XERJ_DISABLE_FEEDBACK=true`, each checking `xerj_query_cache_hits == 0` on
`/v1/metrics`; x86_64 Linux, no live node, each binary run from its own
source tree. Every node is lexical (`--embed-mode lexical`,
`XERJ_AUTO_NEURAL=0`) except C7's, which the suite starts with
`--embed-mode neural`. Six more checks (five in `cold_latency`, one in `corp_brain`) read a
live node with a large private corpus (`--live-url`); they are not in these
totals.

| # | Category | rc.106 | rc.107 dev | What the rc.107 change was |
|---|---|---:|---:|---|
| C1 | `cold_latency` | 3/3 | 3/3 | vector candidates hydrated in one batch (`get_documents_uncounted` in `index.rs`); one literal walk and one vector-status read per prefetch; the semantic leg no longer fetches whole `body` fields |
| C2 | `rg_rerank` | 3/5 | 5/5 | `--budget` scales the per-file cap instead of stopping at 20; `-g '!sub/**'` excludes the subdirectory; word lists and JSON dumps demoted |
| C3 | `coding_ast` | 2/8 | 8/8 | the four AST bugs (passage offset past line 1,000 on `code@<start>` chunks, attribute line numbers in compact `xerj_def`, MCP `lang: "rs"`, `def --brief` flags); compact `xerj search` still points two lines late at an attributed struct (audit P0-6 b); `(of N lines)` file-extent cues; partial camelCase / snake_case lookup |
| C4 | `multiturn_abstention` | 1/5 | 5/5 | prefetch abstains (0 bytes) on conversational follow-ups; explicit `NOT FOUND` on the CLI and `not_found: true` over MCP; no benchmark-shaped prompt parser or stop words |
| C5 | `corp_brain` | 4/4 | 4/4 | exact filename-stem boost, so a file named in the question ranks first |
| C6 | `second_brain` | 1/6 | 6/6 | no false `pathcite` root edges; `ego?path=`; `/overview` names the node's embedder (the neural model on an `auto` node whose model loads) and shows paths; built-in `supersedes@1` detector; 1-hop `linked:` lines in `xerj prefetch` |
| C7 | `memory_mcp` | 1/8 | 8/8 | newer note wins a contradiction; unrelated prompts inject nothing; the installer accepts `xerj init --hooks --mode prefetch,memory` (the Rust prompt hook does not recall memories yet); `xerj memory recall/list/forget`; MCP `--profile core` |
| C8 | `progressive_autoindex` | 1/4 | 4/4 | a folder with no index answers the first query from a disk scan |
| C9 | `ts_monorepo_why_not_ru` | 0/4 | 4/4 | section 2 below |
| C10 | `incremental_pr_drift` | 4/4 | 4/4 | none needed on rc.106 |
| C11 | `jsonl_logs_and_rag` | 4/4 | 4/4 | none needed |
| C12 | `reference_coding` | 8/8 | 8/8 | hub find text shows licence class and pack size; the no-coverage footer names `xerj autoindex` |
| C13 | `greenfield_multisession` | 2/5 | 5/5 | memory recall and upsert from the CLI, the first answer on an unindexed folder |
| C14 | `security_audit_taint` | 6/6 | 6/6 | none needed on rc.106 |
| C15 | `harness_modern_patterns` | 4/6 | 6/6 | `xerj memory recall` for the postmortem check; the skills check parses the development build's answer layout |
| | **Total** | **44/80** | **80/80** | |

Several rc.106 failures are features that do not exist before rc.107
(`xerj memory list`, `--mode prefetch,memory`, `--profile core`, the explicit
`NOT FOUND`), and a few checks parse the development build's output layout
(C3's `ast_bug2` wants numbered `6: pub struct ...` lines where rc.106 prints
the right line in another layout; C15's skills check skips the two header
lines the development build prints, so on rc.106, which prints none, it reads
the footer instead of the top hit). So the rc.106 column measures what is
missing and what is laid out differently as well as what is broken. The
branch's own runs (rc.105 30/68, rc.106 36/69 and rc.107 69/69 on twelve
categories, then 86/86 on fifteen) used earlier suite revisions and the live
node, and are superseded by this table.

Two harness notes. `multiturn_abstention`'s two fairness checks read source
files of the tree the suite sits in, not the binary, so each binary here ran
from its own tree. `security_audit_taint`'s blast-radius check runs
`xerj refs` in the caller's working directory; the
[data README](./data/rc107-neon/README.md) has the one-line correction these
runs used and the totals without it.

C7's MCP check, measured as the JSON-RPC response line of `tools/list`
(request id 2): rc.106 shows **10 tools in 8,013 bytes** by default and all
25 in 68,887 bytes with `--tools all`. The development build shows **all 25
in 52,128 bytes** by default and **5 in 13,580 bytes** with `--profile core`,
which also refuses calls to the other tools; it has no `--tools` flag. Which
default rc.107 ships is settled on the release build [R].

---

## 2. The rc.105 user report and what answers it

A user who evaluated rc.105 on a TypeScript monorepo wrote down why they
stopped. Each complaint became a check in C9 (and some in C3 and C4).

| Complaint | rc.107 change | Check |
|---|---|---|
| No partial identifier search: `replaceLiveDocument` did not find `replaceLiveDocumentHtml`, `update_doc_content` did not find `brain_update_doc_content` | case-insensitive `*<ident>*` wildcard below the exact `term` in `xerj def`, and camelCase / snake_case sub-word expansion in `xerj search` with `operator: and`, so an absent compound identifier still abstains | `ts_why_not_ru_partial_camel_and_snake_def` |
| Noise files (`.arb` translations, Grafana JSON, compiled bundles, logs, JSONL) crowded out code | `compact::demote_noise_sponges_entries` ranks them behind source and docs unless the query names them | `ts_why_not_ru_source_beats_arb_grafana_and_bundle` |
| No way to trust a "this does not exist" answer, so the agent fell back to `rg` | `not_found: true, hits: []` over MCP, `NOT FOUND: ...` on `xerj search` stdout (only when an index exists), nothing from `xerj prefetch` | `search_explicit_not_found_on_absent_identifier`, `ts_why_not_ru_not_found_on_absent_symbol` |
| An hour of upfront neural indexing before the first useful answer | deferred background backfill (rc.106) plus a disk-scan answer on a folder with no index (`floor::scan_cwd_stage0`) | `progressive_autoindex`, `ts_why_not_ru_zero_wait_unindexed_first_query` |
| The MCP tool schema cost context on every session | `xerj mcp --profile core`: 5 tools in 13,580 bytes, other tools refused. The development build's default lists all 25 (52,128 bytes); rc.106's listed 10 (8,013 bytes) | `mcp_core_profile_cuts_schema_below_15kb` |
| On Windows, `localhost` resolved to `::1` first and added about a second per CLI call | `localnode::default_url()` and the port probe use `127.0.0.1` | `localnode` unit tests |
| Field-report instructions the user had not asked for | consent-only since rc.106 (`c4bd39079`): an agent sends a report or a hub rating on its user's OK, or on its own only in YOLO mode with a build whose `xerj feedback --help` lists `--yolo` (rc.106 and the development build list none) | `scripts/seo/test_llms_field_report.py` |

---

## 3. Caveats

- **First semantic query after start.** On a node whose passage field needs
  exact vectors, the first semantic query after process start builds the
  per-segment vector column cache once; later cold queries do not pay it.
- **Progressive autoindex is stage 0 only.** rc.107 answers the first query
  on an unindexed folder from disk; priority-queued background indexing of
  hot files is not in this release.
- **Development numbers.** The rc.107 column, the live-node latencies the
  branch reported (HNSW k=60, prefetch p50/p95, payload bytes) and its gate
  counts were measured on development builds. They are not quoted until the
  release build reproduces them.

## 4. Reproduce

From the root of each binary's own source tree (the fairness checks read
it; for rc.106, copy `scripts/bench/neon-suite/` into a checkout of
`v1.0.0-rc.106`), with the blast-radius correction applied:

```sh
XERJ_AUTO_NEURAL=0 python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc106 --label rc106
XERJ_AUTO_NEURAL=0 python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc107 --label rc107
python3 scripts/bench/neon-suite/compare.py \
  --baseline scripts/bench/neon-suite/results/rc106.json \
  --candidate scripts/bench/neon-suite/results/rc107.json
```

Add `--live-url <node>` only for a node you run yourself; the live checks
read from it and never write.
