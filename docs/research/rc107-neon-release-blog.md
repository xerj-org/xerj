# rc.107 (Neon) release post: source text and the numbers it still needs

This is the text behind
[`landing/blog/rc107-neon-agentic-retrieval.html`](../../landing/blog/rc107-neon-agentic-retrieval.html).
rc.107 is the code of the `rc107-neon` branch. Every value marked **[R]** is a
placeholder until the **release build** is measured; in the HTML each one
sits in an element carrying a `data-rc107-refresh` key from the table below.
A fix stays in the post only if the release binary has it.

| Key | What | How to refresh |
|---|---|---|
| `suite_rc107` | cold regression checks passed, out of total | `python3 scripts/bench/neon-suite/run.py --bin <rc.107 release binary> --label rc107-release`, from the root of the release tree, with the `cat14` change in [data/rc107-neon/README.md](./data/rc107-neon/README.md) (without it, one check passes for the wrong reason from the repository root and fails from any other directory). Add `--live-url` only for a node you own; without it the suite has 80 checks |
| `suite_cat_*` | per-category passed/total | the JSON report of the same run |
| `es_yaml` | ES-YAML conformance: failed (must be 0) | the release gate run |
| `fix_summary`, `fix_*` | whether the release binary has each fix; `fix_summary` also sets the counts in the page description (`scripts/seo/pagedata.py`, then `python3 scripts/seo/fix_heads.py --write`) | `python3 docs/research/data/rc107-neon/first_run_bugs.py --suite scripts/bench/neon-suite --bin <rc.107 release binary> --label rc107-release --out <report.json>` (section 1) |
| `changes_list` | the items in section 2 | each item's check on the release binary |
| `release_date` | publish date | the release |

The placeholders now in the HTML come from a development build of
`rc107-neon` at `c485455a9` (it reports `xerj v1.0.0-rc.106`), measured on
2026-12-12 on x86_64 Linux, throwaway nodes only, every node lexical except
the `memory_mcp` category's, which the suite starts with `--embed-mode neural`.
It passes 80/80 checks of the branch's suite; the published rc.106 binary
passes 44/80 on the same suite. The branch's own figure, 86/86, adds six
checks that read a private live node; a reader cannot run those, so the post
uses the 80-check suite. Raw reports:
[`data/rc107-neon/`](./data/rc107-neon/).

---

## Title

rc.107 (Neon): the first-run bugs zero-state agents found

## Lede

Unit tests prove what you already thought to test. Before rc.107 we gave six
AI agents with no prior context a fresh sandbox, the `--help` text and
`llms.txt`, and one real job each: a cold repository, reference coding, MCP
only, a second brain, agent memory, logs and multilingual documents. They hit
first-run bugs no unit test had caught: seven that rc.106 has, and three in
features new in this release. rc.107 fixes all of them but two [R].

Stat tiles: **6** zero-state agents · **80/80** cold regression checks [R] ·
ES-YAML conformance **0 failed** [R].

## 1. What the agents hit

Each row was reproduced on 2026-12-12 with
[`first_run_bugs.py`](./data/rc107-neon/first_run_bugs.py) on the published
rc.106 binary and on the `c485455a9` development build (reports:
`data/rc107-neon/first-run-bugs-*.json`). "New in rc.107" marks a bug in a
feature the branch added; no release had it.

| Sandbox | Bug | rc.106 | Development build (`c485455a9`) |
|---|---|---|---|
| Cold repository | `xerj rg PATTERN` with no path, from a subprocess whose stdin is an empty pipe, read the pipe instead of searching `.` | has it: exit 2, `rg without a path reads piped stdin, and no real rg was found on PATH` | fixed [R]: finds the line (`tinygrep.rs` checks `FIONREAD` on FIFOs) |
| Cold repository | `xerj def --brief` printed a Rust struct's `#[derive]` line, or a Python function's decorator, as its signature | has it: `src/cache.rs:6 struct #[derive(Debug, Clone)]`, `limiter.py:6 function @functools.lru_cache(maxsize=None)` | fixed [R]: `src/cache.rs:6 struct pub struct ResponseCacheConfig`, `limiter.py:6 function def rate_limit_key(user):` |
| Cold repository | compact `xerj search` and MCP `xerj_search` point at an attributed struct two lines past its declaration (two attribute lines, struct on line 6) | has it: `src/cache.rs:8 [struct] (also :6)` | **not fixed** [R]: the header and the MCP `loc` still say `src/cache.rs:8`; the numbered lines under the header are right (`6: pub struct ResponseCacheConfig {`) |
| Cold repository | `xerj search` with no index printed `NOT FOUND` on stdout while stderr said no index existed | new in rc.107: rc.106 prints `no indices named ax-* — this is not a search result` | fixed before release: stdout empty, the message on stderr, exit 1 |
| Reference coding | a question no hub pack covers listed the nearest packs and ended `routing: no_corpus; ask one with xerj_hub_ask {question, corpus}`; MCP `xerj_hub_find` text had no licence class or pack size | has it | fixed [R]: the footer says no hub corpus covers the topic and names `xerj autoindex`; CLI and MCP lines show licence class and size. The five nearest packs are still listed |
| MCP only | `--profile core` filtered `tools/list` but `tools/call` still ran every tool, and the flag was missing from `xerj mcp --help` | new in rc.107: rc.106 has `--tools`, no `--profile` | fixed before release: a non-core call answers `tool 'xerj_brain_overview' is not enabled under --profile core` (an MCP error); the flag is in the help |
| Second brain | a Markdown policy containing a pipe table was indexed as bulk text lines (`text`) instead of prose (`body`) | has it | fixed [R]: the section is stored as prose in `body` (`sniff.rs`: headings or pipe tables keep prose). The audit's further effects (link detectors skipping the file, the superseded version ranking first) were not reproduced: on a two-policy fixture both binaries extract the same `mdlink` and `pathcite` edges |
| Agent memory | `xerj memory list` printed nothing without `--json` | new in rc.107: rc.106 has only `xerj memory store` | fixed before release: one line per memory |
| Agent memory | the `UserPromptSubmit` hook printed nothing when run from a subdirectory of the project | has it: from `proj/` it prints the prefetch block, from `proj/sub/` nothing (`same_cwd` requires the exact root) | fixed [R]: the same block from `proj/sub/` |
| Logs and RAG | templated JSONL `msg` values were typed `keyword`, so `match` on `msg` returned no hits | has it: five messages over 500 rows map to `keyword`; `match` on `msg` for `timeout` returns 0 | **not fixed** [R] (audit P0-3): same result |

Two of the eight fixes have a check in
[`scripts/bench/neon-suite/`](../../scripts/bench/neon-suite/) that fails on
rc.106 and passes on the development build:
`memory_cli_supports_recall_subcommand` (`xerj memory list`) and
`mcp_core_profile_cuts_schema_below_15kb` (the profile, including the refused
call). `ast_bug4_def_brief_flags_and_no_noise_files` also fails on rc.106,
but because rc.106 reads `--kind struct` as the symbol, not because of the
`#[derive]` line, and `rust_init_hooks_supports_prefetch_memory_mode` installs
the hooks without running one from a subdirectory. The other rows are covered
by `first_run_bugs.py` only, which is why the post does not say that every
fix is pinned by a regression check.

## 2. What else changed

Each item stays only if the release binary has it [R]. Checked on the
development build:

- Partial identifiers: `xerj def replaceLiveDocument` finds
  `replaceLiveDocumentHtml`; `update_doc_content` finds
  `brain_update_doc_content` (suite: `partial_identifier_camel_and_snake_match`,
  `ts_why_not_ru_partial_camel_and_snake_def`).
- An explicit `NOT FOUND` for a symbol that does not exist: on `xerj search`
  stdout and as `not_found: true` over MCP, so an agent does not fall back to
  grep to double-check (`search_explicit_not_found_on_absent_identifier`,
  `ts_why_not_ru_not_found_on_absent_symbol`).
- Noise files (`.arb` translations, Grafana dashboards, minified bundles,
  logs, JSONL dumps, lockfiles, word lists) rank behind source and docs unless
  the query names them (`ts_why_not_ru_source_beats_arb_grafana_and_bundle`).
- A folder with no index answers the first query from a disk scan
  (`progressive_q1_answers_unindexed_repo_under_150ms`,
  `ts_why_not_ru_zero_wait_unindexed_first_query`).
- `xerj memory recall | list | forget`; `POST /_memory/{ns}` with an existing
  id answers `200` and `created: false` (`memory_cli_supports_recall_subcommand`,
  `memory_upsert_returns_200_created_false`).
- `xerj prefetch --memory` weighs recency: on the suite's dated notes the newer
  of two contradicting notes ranks first, where rc.106 ranks the older one first
  (`memory_prefetch_ranks_newer_v2_above_obsolete_v1`; the same order on a
  lexical node). Two notes stored a moment apart are ranked by word overlap.
  The save date in each header is not new: rc.106 prints it too when a note
  carries `metadata.saved_at`.
- Not in the post: `xerj init --hooks --mode prefetch,memory`. The installer
  accepts the mode (`rust_init_hooks_supports_prefetch_memory_mode` checks
  only that) and adds a `PostToolUse` (`Write|Edit`) group, but the Rust
  prompt hook never passes a memory namespace to `xerj prefetch`: with memories
  stored, its output is byte-for-byte the same with and without `memory`, and
  the `Write` hook prints nothing.
- Second brain: `GET /_graph/{brain}/ego?path=` aggregates every section of a
  file; `/overview` shows readable paths; no false `pathcite` edges to root
  files such as `AGENTS.md` (`brain_ego_by_path_aggregates_all_sections`,
  `brain_overview_hubs_include_readable_paths`,
  `brain_pathcite_zero_false_root_edges`). `/overview` also names the
  embedder the node runs for new semantic indexes: on an `auto` node whose
  built-in model loads it says the neural model, where rc.106's `embedder_id`
  says `lexical-feature-hash` (source: `graph_api.rs`). It reports the node's
  setting, not the embedder each existing index was built with.
- The CLI's local-node default is `http://127.0.0.1:<port>` (rc.106:
  `http://localhost:<port>`), so Windows does not try `::1` first
  (`localnode::default_url`). A user reported about a second per CLI call
  from that; it was not measured here, so the post names the change, not a
  speed-up.
- `xerj --help` lists the daily commands (`search`, `def`, `refs`, `rg`,
  `prefetch`, `batch-search`, `memory`).

## 3. Scorecard

The 80-check run of the cold suite, throwaway nodes only, every node lexical
except `memory_mcp`'s (neural) [R, all values]. The use cases behind each category:
[agent-harness-usecases-matrix-41.md](./agent-harness-usecases-matrix-41.md).

| Category | rc.106 release | `rc107-neon` dev build [R] |
|---|---:|---:|
| cold_latency | 3/3 | 3/3 |
| rg_rerank | 3/5 | 5/5 |
| coding_ast | 2/8 | 8/8 |
| multiturn_abstention | 1/5 | 5/5 |
| corp_brain | 4/4 | 4/4 |
| second_brain | 1/6 | 6/6 |
| memory_mcp | 1/8 | 8/8 |
| progressive_autoindex | 1/4 | 4/4 |
| ts_monorepo_why_not_ru | 0/4 | 4/4 |
| incremental_pr_drift | 4/4 | 4/4 |
| jsonl_logs_and_rag | 4/4 | 4/4 |
| reference_coding | 8/8 | 8/8 |
| greenfield_multisession | 2/5 | 5/5 |
| security_audit_taint | 6/6 | 6/6 |
| harness_modern_patterns | 4/6 | 6/6 |
| **Total** | **44/80** | **80/80** |

The rc.106 column measures what is missing as well as what is broken. Several
rc.106 failures are features rc.106 does not have (`xerj memory list`,
`--mode prefetch,memory`, `--profile core`, the explicit `NOT FOUND`), and
some checks read the development build's output layout: for example
`ast_bug2_compact_def_attribute_line_numbers` looks for numbered lines
(`6: pub struct ...`), while rc.106's MCP `xerj_def` answers
`src/cache.rs:6 [struct]` with the right line in another layout. The post
shows only the rc.107 column.

## 4. Reproduce and install

```sh
# from the root of the rc.107 tree. XERJ_AUTO_NEURAL=0 keeps `auto` nodes lexical; the memory_mcp
# category still starts one node with --embed-mode neural, which loads the built-in model
XERJ_AUTO_NEURAL=0 python3 scripts/bench/neon-suite/run.py --bin ./xerj --label rc107
python3 docs/research/data/rc107-neon/first_run_bugs.py \
  --suite scripts/bench/neon-suite --bin ./xerj --label rc107 --out first-run-bugs-rc107.json
curl -fsSL https://xerj.org/get | XERJ_VERSION=v1.0.0-rc.107 sh
xerj --version
```

## What was removed from the first draft, and why

| First-draft claim | Why it is not in the post |
|---|---|
| "Built, audited and verified by Gemini 4 Neon" | A release is verified by its gates, not by the model that wrote code for it. The branch's commit messages credit "Gemini 4 Neon"; the repository records no transcript or run log that shows which model or harness produced the commits, so the post names none. |
| "rc.107 fixes all but one" | The compact `xerj search` locator for an attributed struct (audit P0-6 b) is still two lines late on the development build (section 1), so it is two. |
| An agent-harness token and wall-clock comparison (10 paired tasks) | No transcripts or raw results were committed. |
| Live HNSW k=60 3,341 ms → 12 ms; live prefetch p95 379 ms; payload 984 KB → 141 KB | Measured on a private corpus with a development build; not reproducible by a reader. |
| Five-engine latency, disk, startup and recall table | Its first version compared unlike measurements; [rc107-competitive-landscape-and-benchmarks.md](./rc107-competitive-landscape-and-benchmarks.md) lists them. Competitive numbers are published only from a release build. |
| 100-note memory track vs Mem0, Cognee, Graphiti, FalkorDB, with star counts | No harness was committed for it. |
| 199×–375× fewer bytes than `grep -rn`, 30.1× on a security audit | Agent-session observations on a development build, with no raw output committed. |
| `--profile core` −74% | Measured against the development build's own default, which lists all 25 tools (52,128 → 13,580 bytes of `tools/list`). rc.106's default listed 10 tools in 8,013 bytes, fewer bytes than the core profile. |
| Unit-test counts (`xerj-common` 552/552, `xerj-mcp` 308/308) | Development-branch counts; the release gate is the record. |
| 86/86 cold checks; rc.106 47/86; rc.105 30/68 | The 86 include six checks against a private live node, and the rc.105 and rc.106 runs used an earlier suite revision. Replaced by the 80-check run above. |
| "each fix is pinned by a cold check" | Six of the eight fixes have no check that fails on rc.106 (section 1). |
