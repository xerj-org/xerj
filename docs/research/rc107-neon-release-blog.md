# rc.107 (Neon) release post: source text and the numbers it still needs

This is the text behind
[`landing/blog/rc107-neon-agentic-retrieval.html`](../../landing/blog/rc107-neon-agentic-retrieval.html).
Every value marked **[R]** is a placeholder until the **release build** is
measured; in the HTML each one sits in an element carrying a
`data-rc107-refresh` key from the table below. A fix stays in the post only if
the release binary has it.

| Key | What | How to refresh |
|---|---|---|
| `suite_rc107` | cold regression checks passed, out of total | `python3 scripts/bench/neon-suite/run.py --bin <rc.107 release binary> --label rc107-release` (add `--live-url` only for a node you own; without it the suite has 80 checks) |
| `suite_cat_*` | per-category passed/total | the JSON report of the same run |
| `es_yaml` | ES-YAML conformance: failed (must be 0) | the release gate run |
| `fix_summary`, `fix_*` | whether the release binary has each fix | the reproduction for that row (section 1) on the release binary |
| `changes_list` | the items in section 2 | each item's check on the release binary |
| `release_date` | publish date | the release |

The placeholders now in the HTML are from a development build of the
`rc107-neon` branch (`c485455a9`): 80/80 on 2026-12-12 on x86_64 Linux, every
node lexical (`--embed-mode lexical`), throwaway nodes only, with the suite
revision that lands with the port. The published rc.106 binary passes 46/80
on the same suite. The branch's own figure, 86/86, adds six checks that read
a private live node; a reader cannot run those, so the post uses the 80-check
suite.

---

## Title

rc.107 (Neon): the first-run bugs zero-state agents found

## Lede

Unit tests prove what you already thought to test. Before rc.107 we gave six
AI agents with no prior context a fresh sandbox, the `--help` text and
`llms.txt`, and one real job each: a cold repository, reference coding, MCP
only, a second brain, agent memory, logs and multilingual documents. They hit
first-run bugs no unit test had caught: six that rc.106 has, and three in
features new in this release. rc.107 fixes all of them but one [R].

Stat tiles: **6** zero-state agents · **80/80** cold regression checks [R] ·
ES-YAML conformance **0 failed** [R].

## 1. What the agents hit

"rc.106" says whether the published rc.106 binary has the bug. Each "Has it"
was reproduced on that binary on 2026-12-12; each "New in rc.107" is a bug in
a feature the branch added, found and fixed before any release had it.

| Sandbox | Bug | rc.106 | Reproduction | rc.107 |
|---|---|---|---|---|
| Cold repository | `xerj rg PATTERN` with no path, from a subprocess whose stdin is an empty pipe, read the pipe instead of searching `.` | has it: exit 2, "rg without a path reads piped stdin" (or no hits when a real `rg` is on `PATH`) | `subprocess.run(["xerj", "rg", "PATTERN"], input="")` in a folder that contains `PATTERN` | fixed [R] (`tinygrep.rs` checks `FIONREAD` on FIFOs) |
| Cold repository | `xerj def --brief` printed a Rust struct's `#[derive]` line; compact `xerj search` reported the struct two lines late | has it: `src/cache.rs:5 struct #[derive(Debug, Clone)]`; `src/cache.rs:7 [struct] (also :5)` | a struct with two attribute lines, `xerj def --brief <Struct>`, `xerj search <Struct>` | fixed [R] (`tiny.rs` skips leading `#[...]` / `@...` lines) |
| Cold repository | `xerj search` with no index printed `NOT FOUND` on stdout while stderr said no index existed | new in rc.107: rc.106 has no `NOT FOUND` line | `xerj search <absent>` against a node with no index | fixed before release |
| Reference coding | a question no pack covers listed the nearest packs and ended `routing: no_corpus; ask one with xerj_hub_ask {question, corpus}`; MCP `xerj_hub_find` text had no licence class or pack size | has it | `xerj hub find "lattice quantum chromodynamics gauge field monte carlo"`, and the MCP tool | fixed [R]: the footer names `xerj autoindex`; the text shows licence class and size |
| MCP only | `--profile core` filtered `tools/list` but `tools/call` still ran every tool; the flag was missing from `xerj mcp --help` | new in rc.107: rc.106 has `--tools`, no `--profile` | `tools/call` of a non-core tool under `--profile core` | fixed before release [R: only if the release keeps `--profile core`] |
| Second brain | a `.md` file containing a pipe table was indexed as `txt-lines` (`text`, not `body`), so the link detectors skipped it | has it: `ax_format: txt-lines` | `xerj autoindex` a folder with a Markdown policy that has a table | fixed [R]: Markdown with headings or tables stays `txt-prose` |
| Agent memory | `xerj memory list` printed nothing without `--json` | new in rc.107: rc.106 has only `xerj memory store` | `xerj memory list <ns>` | fixed before release |
| Agent memory | the `UserPromptSubmit` hook printed nothing when run from a subdirectory of the project | has it: `same_cwd` in `search_hints.rs` requires the exact project root | the prompt hook from `proj/sub/` | fixed [R] (`same_cwd` accepts subdirectories) |
| Logs and RAG | templated JSONL `msg` values were typed `keyword`, so `match` on `msg` returned no hits | has it: five distinct messages over 500 rows map to `keyword`, `match` returns 0 | `xerj autoindex` a JSONL log with templated `msg` | **not fixed in rc.107** (audit P0-3) |

Cold checks in [`scripts/bench/neon-suite/`](../../scripts/bench/neon-suite/)
that fail on rc.106 and pass on the branch cover three of the eight fixes:
`ast_bug4_def_brief_flags_and_no_noise_files` (`def --brief` on an
attributed struct), `memory_cli_supports_recall_subcommand` (`memory list`)
and `mcp_core_profile_cuts_schema_below_15kb` (the profile). The `rg` stdin,
the no-index `NOT FOUND`, the hub footer, the Markdown table, the
subdirectory hook and compact `xerj search` line numbers have no check that
fails on rc.106 (`ast_bug2_compact_def_attribute_line_numbers` passes there),
which is why the post does not say that every fix is pinned by one.

## 2. What else changed

Each item stays only if the release binary has it [R]:

- Partial identifiers: `xerj def replaceLiveDocument` finds
  `replaceLiveDocumentHtml`; `update_doc_content` finds
  `brain_update_doc_content`. An absent compound identifier still answers
  `NOT FOUND`.
- An explicit `NOT FOUND` for a symbol that does not exist: on `xerj search`
  stdout and as `not_found: true` over MCP, so an agent does not fall back to
  grep to double-check.
- Noise files (`.arb` translations, Grafana dashboards, minified bundles,
  logs, JSONL dumps, lockfiles, word lists) rank behind source and docs unless
  the query names them.
- Unindexed folders answer the first query from a disk scan, and uncommitted
  edits show up without a reindex.
- `xerj memory recall | list | forget`; `POST /_memory/{ns}` with an existing
  id answers `200` and `created: false`; `xerj prefetch --memory` prints when a
  memory was saved and prefers the newer of two contradicting notes.
- `xerj init --hooks --mode prefetch,memory` installs prompt-time search and
  memory recall with no Node dependency.
- Second brain: `GET /_graph/{brain}/ego?path=` aggregates every section of a
  file; `/overview` names the embedder the brain was built with (rc.106's
  `embedder_id` reports `lexical-feature-hash` for an `auto` node with no
  embedding endpoint, even when its indexes are neural) and shows readable paths; no false `pathcite` edges to root files
  such as `AGENTS.md`.
- The CLI's local-node default is `http://127.0.0.1:<port>` (rc.106:
  `http://localhost:<port>`), so Windows does not try `::1` first. A user
  reported about a second per CLI call from that; it was not measured here,
  so the post names the change, not a speed-up.
- `xerj --help` lists the daily commands (`search`, `def`, `refs`, `rg`,
  `prefetch`, `memory`).

## 3. Scorecard

The 80-check run of the cold suite, every node lexical, throwaway nodes only
[R, all values]. The use cases behind each category:
[agent-harness-usecases-matrix-41.md](./agent-harness-usecases-matrix-41.md).

| Category | rc.106 release | `rc107-neon` dev build [R] |
|---|---:|---:|
| cold_latency | 3/3 | 3/3 |
| rg_rerank | 3/5 | 5/5 |
| coding_ast | 3/8 | 8/8 |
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
| harness_modern_patterns | 5/6 | 6/6 |
| **Total** | **46/80** | **80/80** |

Several rc.106 failures are features that rc.106 does not have
(`xerj memory list`, `--mode prefetch,memory`, `--profile core`, the explicit
`NOT FOUND`), so that column measures what is missing as well as what is
broken. The post shows only the rc.107 column.

## 4. Reproduce and install

```sh
python3 scripts/bench/neon-suite/run.py --bin ./xerj --label rc107 --embed-mode lexical
curl -fsSL https://xerj.org/get | XERJ_VERSION=v1.0.0-rc.107 sh
xerj --version
```

## What was removed from the first draft, and why

| First-draft claim | Why it is not in the post |
|---|---|
| "Built, audited and verified by Gemini 4 Neon" | A release is verified by its gates, not by the model that wrote code for it. The branch's commit messages credit "Gemini 4 Neon"; the repository records no transcript or run log that shows which model or harness produced the commits, so the post names none. |
| An agent-harness token and wall-clock comparison (10 paired tasks) | No transcripts or raw results were committed. |
| Live HNSW k=60 3,341 ms → 12 ms; live prefetch p95 379 ms; payload 984 KB → 141 KB | Measured on a private corpus with a development build; not reproducible by a reader. |
| Five-engine latency, disk, startup and recall table | Its first version compared unlike measurements; [rc107-competitive-landscape-and-benchmarks.md](./rc107-competitive-landscape-and-benchmarks.md) lists them. Competitive numbers are published only from a release build. |
| 100-note memory track vs Mem0, Cognee, Graphiti, FalkorDB, with star counts | No harness was committed for it. |
| 199×–375× fewer bytes than `grep -rn`, 30.1× on a security audit, `--profile core` −74% | Agent-session observations on a development build, with no raw output committed. rc.106 already lists 10 MCP tools (8,013 bytes) by default. |
| Unit-test counts (`xerj-common` 552/552, `xerj-mcp` 308/308) | Development-branch counts; the release gate is the record. |
| 86/86 cold checks; rc.106 47/86; rc.105 30/68 | The 86 include six checks against a private live node, and the rc.105 and rc.106 runs used an earlier suite revision. Replaced by the 80-check run above. |
| "each fix is pinned by a cold check" | Five of the eight fixes have no check that fails on rc.106 (section 1). |
