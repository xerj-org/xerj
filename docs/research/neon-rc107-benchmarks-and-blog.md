# XERJ `v1.0.0-rc.105` → `rc.106` → `rc.107` (Neon) Engineering Benchmarks & Release Notes

**Branch:** `rc107-neon` / `neon-all-usecases`
**Validation Suite:** `scripts/bench/neon-suite/run.py` (**12 real-world categories, 69 cold checks**, `XERJ_DISABLE_QUERY_CACHE=1`, `xerj_query_cache_hits == 0` verified via `/v1/metrics`)
**Hard CI Gates Verified on `rc.107`:**
- **ES-YAML Conformance Suite:** **1,574 passed · 0 failed · 9 skipped** (1,583 total)
- **MCP Published Schema Drift (`scripts/mcp-schema-check.sh`):** **PASS** (25 tools)
- **Workflow Timeout Guard (`.github/scripts/workflow-timeout-guard.py`):** **PASS** (41 jobs across 13 workflows)
- **Formatting (`rustfmt --edition 2021`):** **PASS** across all touched Rust files
- **Scoped Crate Unit Tests:** `xerj-common` (552/552), `xerj-mcp` (308/308), `xerj-autoindex` (`tinygrep`, `def`, `detect::pathcite`, `detect::supersedes`, `search_hints`, `memory_cli`), `xerj-api` (`graph_api`).

---

## 1. Apples-to-Apples Cold 3-Way Scorecard (`rc.105` vs `rc.106` vs `rc.107`)

All three binaries ran on the same Linux `aarch64` host, against identical deterministic synthetic fixtures and the same read-only live corpus (`l16-data` on `127.0.0.1:19560`), with query cache disabled (`XERJ_DISABLE_QUERY_CACHE=1`) and feedback disabled (`XERJ_DISABLE_FEEDBACK=true`).

| # | Category | Official `rc.105` | Official `rc.106` | **`rc.107` (Neon)** | Headline Verified Improvement |
|---|---|---:|---:|---:|---|
| C1 | `cold_latency` | 7/7* | 6/8 | **8/8 (100%)** | Live cold prefetch **`p50=360.5 ms, p95=379.2 ms`** (`<= 450 ms`); live semantic payload `983,918 B → 141,350 B` (**-85.6%**); live HNSW `k=60` `3,341 ms (rc106-cand3) → 12 ms` (**-99.6%**) |
| C2 | `rg_rerank` | 0/5 | 3/5 | **5/5 (100%)** | `--budget 50000` shows `45/45` (vs `20/45` silent cap); `-g '!sub/**'` fixed; `-87.3%` bytes vs raw `grep` |
| C3 | `coding_ast` | 0/8 | 2/8 | **8/8 (100%)** | Fixes all 4 AST bugs (including `code@<start>` `symbol_passage` past line 1,000), sibling outline dump, `(of N lines)` extent cues, noise-sponge demotion, and partial camelCase/snake_case symbol lookup |
| C4 | `multiturn_abstention` | 3/5 | 3/5 | **5/5 (100%)** | Conversational follow-up abstention `30% → 100%` (`6,667 B → 0 B`), `100%` recall on real queries, explicit **`NOT FOUND`** on CLI + MCP |
| C5 | `corp_brain` | 2/5 | 4/5 | **5/5 (100%)** | Exact filename-stem boost (`SCORECARD.md` clears 1,000-pt coverage tiers), superseding `policy-v2 > v1`, canonical July 8 finding, anti-Reddit-JSONL |
| C6 | `second_brain` | 1/6 | 0/6 | **6/6 (100%)** | `pathcite` false root edges `2 → 0`; `ego?path=` in `2 ms`; `/overview` reports neural `embedder` + readable paths; `supersedes@1` auto-detected; Turn-1 1-hop `linked:` in `xerj prefetch` |
| C7 | `memory_mcp` | 1/8 | 1/8 | **8/8 (100%)** | Newer `v2` wins contradictions; unrelated neural prompts `3,451 B → 0 B`; Rust `xerj init --hooks --mode prefetch,memory`; `xerj memory recall/list/forget`; MCP `--profile core` `13,915 B` (`< 15 KB` vs `53,617 B` full) |
| C8 | `progressive_autoindex` | 1/4 | 1/4 | **4/4 (100%)** | Stage-0 unindexed Query 1 in **`35 ms`** (`0 s` upfront setup), **`8/8` top-1**, `7/8` truth-line shown, topic-shift Q6 clean, `0` raw-prompt leaks |
| C9 | `ts_monorepo_why_not_ru` | 0/4 | 0/4 | **4/4 (100%)** | Directly resolves the rc.105 TypeScript monorepo rejection report (`replaceLiveDocument` → `replaceLiveDocumentHtml`, `update_doc_content` → `brain_update_doc_content`, `.arb`/Grafana/`.min.js` demoted, explicit `NOT FOUND`, `38 ms` unindexed Q1) |
| C10 | `incremental_pr_drift` | 3/4 | 4/4 | **4/4 (100%)** | Added file surfaces in `61 ms` reindex; deleted file leaves 0 ghost hits; unchanged rerun keeps doc count invariant (`41 ms`); dirty uncommitted PR edits visible via prefetch disk floor (`32 ms`) |
| C11 | `jsonl_logs_and_rag` | 4/4 | 4/4 | **4/4 (100%)** | Structured `level=ERROR` + `trace_id` top-1 (`2 ms`), incident runbook retrieval, CJK compound + `第147条` statute recall, exact `hits.total == sum(_index)` parity |
| C12 | `reference_coding` | 8/8 | 8/8 | **8/8 (100%)** | End-to-end agentic reference coding: `xerj hub sync` (514 signed corpora from `hub.xerj.org`), `xerj hub find` repo evaluation (`licence_spdx`, `licence_class`, `pin_date`, `ask_for`), uncovered-topic abstention, offline MCP `xerj_hub_find`, Apache-2.0 vs GPL-3.0 licence detection & do-not-copy banner, honest no-match + MCP `xerj_code_search`, 30-day staleness refusal + `--stale-ok`. Agentic guide: [`docs/recipes/reference-coding-agent-guide.md`](../recipes/reference-coding-agent-guide.md) |
| **Total** | **12 Categories** | **30/68 (44.1%)** | **36/69 (52.2%)** | **69/69 (100.0%)** | **+33 newly passing checks vs official `rc.106`, +39 vs `rc.105`, 0 regressions** |

*\*`rc.105` skipped 1 live check (`live_error_logs_hnsw_k60_under_300ms` / `XERJ_TRACE_STAGES` unavailable in rc.105).*

Raw machine-readable reports committed under `scripts/bench/neon-suite/results/`:
- `rc105-final-11cat.json` + `rc105-refcode.json`
- `rc106-final-11cat.json` + `rc106-refcode.json`
- `rc107-100pct.json` / `rc107-100pct.md`

---

## 2. How `rc.107` Directly Addresses Real User Rejection Feedback (`xerj-why-not.ru.md` on `rc.105`)

| rc.105 User Complaint (`xerj-why-not.ru.md`) | Verified `rc.107` Fix | Proof in Suite |
|---|---|---|
| No partial identifier search (`replaceLiveDocument` missed `replaceLiveDocumentHtml`, `update_doc_content` missed `brain_update_doc_content`) | Case-insensitive `wildcard` (`*<ident>*`) below exact `term` boost in `xerj def` + camelCase/snake_case sub-word expansion in `xerj search`/`xerj_search` | `ts_why_not_ru_partial_camel_and_snake_def` (**PASS**, `0/4 → 4/4`) |
| Noise files (`.arb`, Grafana JSON, compiled bundles, logs, JSONL) crowded out code | `compact::demote_noise_sponges_entries` demotes `.arb`, Grafana/dashboard JSON, `.min.js`, `.log`, `.jsonl`, lockfiles, and wordlists behind source/docs unless explicitly queried | `ts_why_not_ru_source_beats_arb_grafana_and_bundle` (**PASS**) |
| Agents cannot trust XERJ to say something does not exist (noise forces `rg` fallback) | `compact::apply_not_found_abstention` emits `not_found: true, hits: []` in MCP, explicit `NOT FOUND: ...` on `xerj search` stdout, and `0 B` in `xerj prefetch` | `search_explicit_not_found_on_absent_identifier`, `ts_why_not_ru_not_found_on_absent_symbol` (**PASS**) |
| 60-min upfront neural indexing & stale-index barrier | Deferred background neural backfill (`rc.106`) + **Stage-0 zero-wait fallback** (`floor::scan_cwd_stage0`) answers Q1 on unindexed repos in `35–38 ms` + dirty PR disk floor | `progressive_autoindex` (**4/4**), `ts_why_not_ru_zero_wait_unindexed_first_query` (**38 ms**) |
| 25-tool MCP schema context tax on every session | `xerj mcp --profile core` serves 5 core tools in **`13,915 B`** vs `53,617 B` full (**-74.0%**) | `mcp_core_profile_cuts_schema_below_15kb` (**PASS**) |
| Windows `localhost` → IPv6 `::1` fallback added 1.0 s per CLI call | `localnode::default_url()` & port probe now target `127.0.0.1` directly | `localnode` unit tests (**19/19 PASS**) |
| Unsolicited field-report instructions | Consent-only (`52b430867`) | Verified |

---

## 3. Honest Scope & Engineering Caveats

- **Cold-boot `vector_column_cache`:** On a freshly started node with `passage_chunks_require_exact` (`ax-docs`, 45k docs / 236 MB), the very first semantic query after process startup builds the per-segment `vector_column_cache` once (~2 s); subsequent cold queries (`XERJ_DISABLE_QUERY_CACHE=1`, `xerj_query_cache_hits == 0`) run in `p50=360.5 ms, p95=379.2 ms`.
- **Stage 1–3 background progressive autoindex:** `rc.107` ships Stage-0 zero-wait search (`35 ms` Q1 with `0 s` upfront setup) + instant dirty-working-tree disk floor; background priority-queued micro-indexing of hot files into `{prefix}-docs` remains a follow-on item if needed after real-world telemetry.
- **Live node compatibility:** On `l16-data`, `rc.106` (official `main`) creates 14 empty `.xerj_*` console indices in storage format v4; `rc107-neon` is overlaid cleanly onto `origin/main` so it includes format v4 support as well.

---

## 4. Reproducing the 12-Category 3-Way Benchmark

```bash
python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc105 --label rc105
python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc106 --label rc106
python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc107 --label rc107
python3 scripts/bench/neon-suite/compare.py \
  --baseline scripts/bench/neon-suite/results/rc106.json \
  --candidate scripts/bench/neon-suite/results/rc107.json
```
