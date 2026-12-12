# rc.107 zero-state agent audit: defect register and extended test plan

**Date:** 2026-12-11
**Binary audited:** a development build of the `rc107-neon` branch (it reported `xerj v1.0.0-rc.106`)
**Method:** six independent AI coding agents with no prior conversation context, each in a fresh sandbox with its own throwaway node and the query cache off (`XERJ_DISABLE_QUERY_CACHE=1`). Each onboarded only from `--help` and the public docs (`landing/llms.txt`, [`docs/recipes/reference-coding-agent-guide.md`](../recipes/reference-coding-agent-guide.md)), ran its use case end to end, and compared XERJ with the tools it already had (`grep`, `jq`, reading files). The branch does not record which model or agent harness ran them: its commit messages credit "Gemini 4 Neon", and no transcript was committed.

Because the build was a development build, some defects below are in
features that were new on the branch and never shipped (for example
`xerj memory list` and `--profile core`); others predate it. The status
column is what the branch's fix commit (`10333dddd`) says it changed,
corrected where a re-run on the branch head disagreed (section 2); the
release build is what confirms it.

---

## 1. The six sandboxes

| Agent | Use case | Where XERJ helped | Where it fell short |
|---|---|---|---|
| A1 | Cold unindexed TypeScript/Rust monorepo; CLI, stage-0 search, autoindex, a dirty PR | compact answers with the definition first, even before indexing; partial camelCase / snake_case `def`; uncommitted edits visible; nothing injected on follow-ups | `grep` was faster for a unique, noise-free symbol; P0-2, P0-6, P0-8 |
| A2 | Reference coding with the Corpus Hub, `xerj corpus`, `xerj code`, MCP | licence banner under restricted hits; honest no-match; 30-day staleness refusal and `--stale-ok`; signed catalogue sync | P1-4 |
| A3 | MCP only: every tool, then the lean profile | compact `xerj_search` answers; `lang: "rs"` and `lang: "rust"` identical; clear errors when the node is down | P0-6 (b), P0-7, P1-1 |
| A4 | Company knowledge and second brain: a Markdown vault with a superseded policy | no false `pathcite` edges; a scraped JSONL dump ranked below the policies; 1-hop links found the superseding document | P0-1, P1-5 |
| A5 | Agent memory: `/_memory`, `xerj memory`, `xerj prefetch --memory`, hooks | bounded recall at 50+ notes; nothing injected for unrelated prompts; upsert and forget | with a dozen short notes, a flat `MEMORY.md` and `grep` is simpler; P0-4, P0-5, P1-3 |
| A6 | Ops JSONL logs, incident runbooks, multilingual CJK documents | one query returned the runbook and the matching error lines; native `terms` aggregations; exact totals | P0-3, P1-2 |

---

## 2. Defect register

Re-run on 2026-12-12 (x86_64, lexical nodes) with
[`data/rc107-neon/first_run_bugs.py`](./data/rc107-neon/first_run_bugs.py),
on the published rc.106 binary and on a development build of the branch head
(`c485455a9`):

- rc.106 has P0-1, P0-3, P0-5, P0-6 (a) and (b), P0-8 and P1-4 (b) and (c).
  P0-2, P0-4 and P0-7 are in features the branch added (`NOT FOUND`,
  `xerj memory list`, `--profile core`), so no release had them.
- The branch head fixes P0-1, P0-2, P0-4, P0-5, P0-6 (a), P0-7, P0-8 and
  P1-4 (b) and (c). It does **not** fix P0-3 (as the register says) or
  P0-6 (b): compact `xerj search` and MCP `xerj_search` still point at
  `src/cache.rs:8` for a struct declared on line 6 under two attribute lines;
  only the numbered lines printed under that header are right.
- P0-1's further effects were not reproduced: on a two-policy fixture,
  rc.106 and the branch head extract the same `mdlink` and `pathcite` edges.
  What differs is the field: rc.106 stores the table section in `text`, the
  branch head in `body`.

### P0: first-run correctness

| ID | Area | Defect | Status on the branch |
|---|---|---|---|
| P0-1 | autoindex sniffer, second brain | a `.md` file containing a Markdown table was classified as `txt-lines` (bulk band, `text` field instead of `body`), skipped by the graph detectors, and outranked by the superseded `v1` | fixed (`sniff.rs`: headings or pipe tables keep `TxtProse`) |
| P0-2 | `xerj search` with no index | stderr said no index matched while stdout printed `NOT FOUND: ...` | fixed (`search_cli.rs`) |
| P0-3 | JSONL typing | templated `msg` values inferred as `keyword`, and the synthesized `text` field missing on most rows, so `match` on `msg` or `text` returned 0 hits | **not addressed** |
| P0-4 | `xerj memory list` | printed nothing without `--json` (it read the wrong response key) | fixed (`memory_cli.rs`) |
| P0-5 | hooks in subdirectories | the `UserPromptSubmit` hook from `xerj init --hooks --mode prefetch,memory` printed nothing when run from a subdirectory | fixed (`search_hints.rs`: `same_cwd` accepts subdirectories of the project root) |
| P0-6 | Rust attributes | (a) `xerj def --brief --kind struct Foo` printed the `#[derive(...)]` line; (b) compact `xerj search` / `xerj_search` reported an attributed struct's `loc` past its attribute lines (two attributes: two lines late) | (a) fixed (`tiny.rs` skips leading `#[...]` / `@...` lines); (b) **not fixed** on `c485455a9` (the numbered lines are right, the `loc` is not) |
| P0-7 | MCP `--profile core` | the profile filtered `tools/list` but `tools/call` still ran every tool, and the flag was missing from `xerj mcp --help` | fixed (`lib.rs`); only relevant if the profile ships |
| P0-8 | `xerj rg` from a subprocess | `xerj rg PATTERN` with no path read an empty pipe as stdin and exited 1 | fixed (`tinygrep.rs` checks `FIONREAD` on FIFOs) |

### P1: precision and contract polish

| ID | Area | Defect | Status on the branch |
|---|---|---|---|
| P1-1 | `xerj_references` ranking | sorted by path, so `.log` lines filled the first page and hid source callers | not in the fix commit |
| P1-2 | CJK compound snippets | `xerj search` printed no snippet lines for a pure-CJK compound | not in the fix commit |
| P1-3 | memory recall | (a) CLI recency re-ranking could override the best semantic hit; (b) CLI recall did not abstain after `forget`; (c) `xerj prefetch --memory` omitted save timestamps | (a) and (c) addressed (recency weight 0.15, `stored_at` and supersession in prefetch); (b) not confirmed |
| P1-4 | hub and reference coding | (a) `no_corpus` vs `no_coverage` wording between the guide and the CLI; (b) an uncovered `xerj hub find` listed unrelated packs and suggested `xerj_hub_ask`; (c) MCP `xerj_hub_find` text omitted pack size and licence class; (d) `xerj code` header line vs `@ line N`; (e) `xerj corpus index` printed two different `next:` lines | (a), (b), (c) addressed; (d), (e) not confirmed |
| P1-5 | second-brain `ego` | neighbours returned as opaque ids without path or title | not confirmed |
| P1-6 | dirty overlay | stderr printed `none matched` just before stdout printed the working-tree match | fixed (`search_cli.rs`) |

### P2: onboarding

| ID | Area | Gap | Status on the branch |
|---|---|---|---|
| P2-1 | `xerj --help` | the daily commands (`search`, `def`, `refs`, `rg`, `prefetch`) were not listed | fixed |
| P2-2 | `llms.txt`, `autoindex map`, `--help` | "the default embedding mode is lexical" on rc.106+ nodes; no mention of the new memory commands or hooks mode | open on `c485455a9`: `xerj --help` still calls lexical the default and `auto` "proxy if an endpoint is set, else lexical", and `xerj code --help` says semantic queries use lexical feature hashing unless the node was started with `--embed-mode neural`, while the server's `auto` gives new semantic indexes the built-in neural model; `xerj init --help` does not list the `memory` hook mode. The release build is checked against the help text |
| P2-3 | flag consistency | `xerj memory` takes a positional namespace and `--api-key`; `xerj prefetch` takes `--memory <NS>` and `--auth` | not in the fix commit |
| P2-4 | version string | the build reported `v1.0.0-rc.106` | set at the release cut |

---

## 3. Extended test plan

Every P0 and P1 defect gets a deterministic cold check in
[`scripts/bench/neon-suite/`](../../scripts/bench/neon-suite/):

1. **Extend the existing categories with the exact traps.**
   - `cat2_rg_rerank`: `xerj rg PATTERN` from a non-TTY subprocess with no path (P0-8).
   - `cat3_coding_ast`: `xerj def --brief --kind struct` prints `pub struct ...`, and compact `xerj search` reports the declaration's own line (P0-6); source callers above `.log` lines in `xerj_references` (P1-1).
   - `cat4_multiturn_abstention`: no `NOT FOUND` on stdout when there is no index (P0-2); no `none matched` on stderr when the working tree matched (P1-6).
   - `cat5_corp_brain`, `cat6_second_brain`: a policy with a Markdown table indexes as `txt-prose` with `body`, its `supersedes` edge is extracted, and `v2` ranks first (P0-1); `ego?path=` neighbours carry path and title (P1-5).
   - `cat7_memory_mcp`: readable `xerj memory list` (P0-4); the hook from `proj/sub/` (P0-5); `--profile core` refuses non-core calls and is in `--help` (P0-7); recall with monotonic scores that abstains after `forget`, and timestamps in `xerj prefetch --memory` (P1-3).
   - `cat11_jsonl_logs_and_rag`: `match` on a templated JSONL `msg` (P0-3); CJK compound snippets (P1-2).
   - `cat12_reference_coding`: consistent `no_corpus` wording, `xerj autoindex` named on no coverage, pack size and licence class in MCP text, the `xerj code` header line, one `next:` line (P1-4).
2. **New categories for 2026 harness patterns.** These became `cat13_greenfield_multisession`, `cat14_security_audit_taint` and `cat15_harness_modern_patterns` (see the [use-case matrix](./agent-harness-usecases-matrix-41.md)). The onboarding-and-parity category this plan first proposed (a `--help` contract and gain gates against raw `grep`) was not built.

## 4. Order of work

1. **Wave A:** the P0 defects, with a unit test and a suite check each.
2. **Wave B:** the P1 defects.
3. **Wave C:** `--help` and `llms.txt` alignment, the new categories, a full cold run, ES-YAML at 0 failed, the MCP schema check, and the six zero-state agents again on the result.
