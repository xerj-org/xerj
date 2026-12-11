# XERJ `v1.0.0-rc.105` → `rc.106` → `rc.107` (Neon) Engineering Benchmarks & Release Notes

**Branch:** `rc107-neon` / `neon-all-usecases`
**Validation Suite:** `scripts/bench/neon-suite/run.py` (11 real-world categories, 61 cold checks, `XERJ_DISABLE_QUERY_CACHE=1`, `xerj_query_cache_hits == 0` verified via `/v1/metrics`)
**Hard CI Gates Verified on `rc.107`:**
- **ES-YAML Conformance Suite:** **1,574 passed · 0 failed · 9 skipped** (1,583 total)
- **MCP Published Schema Drift (`scripts/mcp-schema-check.sh`):** **PASS** (25 tools)
- **Workflow Timeout Guard (`.github/scripts/workflow-timeout-guard.py`):** **PASS** (41 jobs across 13 workflows)
- **Scoped Crate Unit Tests:** `xerj-common` (`passage` 24/24, `code_query` 14/14, `localnode` 19/19), `xerj-mcp` (308/308), `xerj-autoindex` (`tinygrep` 13/13, `def` 12/12, `detect::pathcite` 6/6, `detect::supersedes` 1/1, `search_hints` 18/18, `memory_cli` 1/1), `xerj-api` (`graph_api`).

---

## 1. Apples-to-Apples Cold 3-Way Scorecard (`rc.105` vs `rc.106` vs `rc.107`)

All three binaries ran on the same Linux `aarch64` host, against identical deterministic synthetic fixtures and the same read-only live corpus (`l16-data` on `127.0.0.1:19560`), with query cache disabled (`XERJ_DISABLE_QUERY_CACHE=1`) and feedback disabled (`XERJ_DISABLE_FEEDBACK=true`).

| # | Category | Official `rc.105` | Official `rc.106` | **`rc.107` (Neon)** | Headline Verified Improvement |
|---|---|---:|---:|---:|---|
| C1 | `cold_latency` | 7/7* | 6/8 | **7/8** | Live semantic payload `983,918 B → 75,387 B` (**-92.3%**); deepen payload `1,651,244 B → 179,633 B` (**-89.1%**); live HNSW `k=60` `3,341 ms (rc106-cand3) → 11 ms` (**-99.7%**) |
| C2 | `rg_rerank` | 0/5 | 3/5 | **5/5** | `--budget 50000` shows `45/45` (vs `20/45` silent cap); `-g '!sub/**'` fixed; `-87.3%` bytes vs raw `grep` |
| C3 | `coding_ast` | 0/8 | 2/8 | **7/8** | Fixes AST bugs 2/3/4, sibling outline dump, `(of N lines)` extent cues, noise-sponge demotion, and partial camelCase/snake_case symbol lookup |
| C4 | `multiturn_abstention` | 3/5 | 3/5 | **5/5** | Conversational follow-up abstention `30% → 100%` (`6,667 B → 0 B`), `100%` recall on real queries, explicit **`NOT FOUND`** on CLI + MCP |
| C5 | `corp_brain` | 2/5 | 4/5 | **4/5** | Synthetic corp supersession, filename, July 8 finding, and anti-Reddit-JSONL checks 4/4 |
| C6 | `second_brain` | 1/6 | 0/6 | **6/6** | `pathcite` false root edges `2 → 0`; `ego?path=` in `1–2 ms`; `/overview` reports neural `embedder` + readable paths; `supersedes@1` auto-detected; Turn-1 1-hop `linked:` in `xerj prefetch` |
| C7 | `memory_mcp` | 1/8 | 1/8 | **8/8** | Newer `v2` wins contradictions; unrelated neural prompts `3,451 B → 0 B`; Rust `xerj init --hooks --mode prefetch,memory`; `xerj memory recall/list/forget`; MCP `--profile core` `13,915 B` (`< 15 KB` vs `53,617 B` full) |
| C8 | `progressive_autoindex` | 1/4 | 1/4 | **4/4** | Stage-0 unindexed Query 1 in **`27–32 ms`** (`0 s` upfront setup), **`8/8` top-1**, `7/8` truth-line shown, topic-shift Q6 clean, `0` raw-prompt leaks |
| C9 | `ts_monorepo_why_not_ru` | 0/4 | 0/4 | **4/4** | Directly resolves the rc.105 TypeScript monorepo rejection report (`replaceLiveDocument` → `replaceLiveDocumentHtml`, `update_doc_content` → `brain_update_doc_content`, `.arb`/Grafana/`.min.js` demoted, explicit `NOT FOUND`, `33 ms` unindexed Q1) |
| C10 | `incremental_pr_drift` | 3/4 | 4/4 | **4/4** | Added file surfaces in `67 ms` reindex; deleted file leaves 0 ghost hits; unchanged rerun keeps doc count invariant (`34 ms`); dirty uncommitted PR edits visible via prefetch disk floor (`31 ms`) |
| C11 | `jsonl_logs_and_rag` | 4/4 | 4/4 | **4/4** | Structured `level=ERROR` + `trace_id` top-1 (`2 ms`), incident runbook retrieval, CJK compound + `第147条` statute recall, exact `hits.total == sum(_index)` parity |
| **Total** | **11 Categories** | **22/60 (36.7%)** | **28/61 (45.9%)** | **58/61 (95.1%)** | **+30 newly passing checks vs official `rc.106`, +36 vs `rc.105`, 0 regressions** |

*\*`rc.105` skipped 1 live check (`live_error_logs_hnsw_k60_under_300ms` / `XERJ_TRACE_STAGES` unavailable in rc.105).*

Raw machine-readable reports committed under `scripts/bench/neon-suite/results/`:
- `rc105-final-11cat.json` / `rc105-final-11cat.md`
- `rc106-final-11cat.json` / `rc106-final-11cat.md`
- `rc107-final-11cat.json` / `rc107-final-11cat.md`

---

## 2. How `rc.107` Directly Addresses Real User Rejection Feedback (`xerj-why-not.ru.md` on `rc.105`)

| rc.105 User Complaint (`xerj-why-not.ru.md`) | Verified `rc.107` Fix | Proof in Suite |
|---|---|---|
| No partial identifier search (`replaceLiveDocument` missed `replaceLiveDocumentHtml`, `update_doc_content` missed `brain_update_doc_content`) | Case-insensitive `wildcard` (`*<ident>*`) below exact `term` boost in `xerj def` + camelCase/snake_case sub-word expansion in `xerj search`/`xerj_search` | `ts_why_not_ru_partial_camel_and_snake_def` (**PASS**, `0/4 → 4/4`) |
| Noise files (`.arb`, Grafana JSON, compiled bundles, logs, JSONL) crowded out code | `compact::demote_noise_sponges_entries` demotes `.arb`, Grafana/dashboard JSON, `.min.js`, `.log`, `.jsonl`, lockfiles, and wordlists behind source/docs unless explicitly queried | `ts_why_not_ru_source_beats_arb_grafana_and_bundle` (**PASS**) |
| Agents cannot trust XERJ to say something does not exist (noise forces `rg` fallback) | `compact::apply_not_found_abstention` emits `not_found: true, hits: []` in MCP, explicit `NOT FOUND: ...` on `xerj search` stdout, and `0 B` in `xerj prefetch` | `search_explicit_not_found_on_absent_identifier`, `ts_why_not_ru_not_found_on_absent_symbol` (**PASS**) |
| 60-min upfront neural indexing & stale-index barrier | Deferred background neural backfill (`rc.106`) + **Stage-0 zero-wait fallback** (`floor::scan_cwd_stage0`) answers Q1 on unindexed repos in `27–33 ms` + dirty PR disk floor | `progressive_autoindex` (**4/4**), `ts_why_not_ru_zero_wait_unindexed_first_query` (**33 ms**) |
| 25-tool MCP schema context tax on every session | `xerj mcp --profile core` serves 5 core tools in **`13,915 B`** vs `53,617 B` full (**-74.0%**) | `mcp_core_profile_cuts_schema_below_15kb` (**PASS**) |
| Windows `localhost` → IPv6 `::1` fallback added 1.0 s per CLI call | `localnode::default_url()` & port probe now target `127.0.0.1` directly | `localnode` unit tests (**19/19 PASS**) |
| Unsolicited field-report instructions | Consent-only (`52b430867`) | Verified |

---

## 3. Honest Remaining Gaps (Tracked Open, Never Hidden)

3 of 61 checks remain open and are reported transparently:
1. **`live_cold_prefetch_p95_ms`** (`~890–910 ms` vs `<= 450 ms` target on the 23-index live `ax` corpus): `deepen-text` payload was cut **-89.1%** (`1.65 MB → 179 KB`) and semantic leg payload was cut **-92.3%** (`984 KB → 75 KB`), leaving the single `POST /ax-*/_search` BM25 fan-out across 23 wildcard indices (~467 ms) as the next engine optimization target.
2. **`ast_bug1_symbol_passage_on_chunked_section`**: `symbol_passage` unit test passes (`24/24`), while the end-to-end `xerj code` corpus check still needs investigation of how `xerj corpus index` stores `symbols` on >1,000-line chunked files.
3. **`live_corp_filename_query_hits_scorecard_and_july8_finding`**: exact `SCORECARD.md` vs `USER_FEEDBACK_SCORECARD_RC4.md` on the live `corp` corpus (synthetic corp check passes 4/4).

---

## 4. Reproducing the 3-Way Benchmark

```bash
python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc105 --label rc105
python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc106 --label rc106
python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj-rc107 --label rc107
python3 scripts/bench/neon-suite/compare.py \
  --baseline scripts/bench/neon-suite/results/rc106.json \
  --candidate scripts/bench/neon-suite/results/rc107.json
```
