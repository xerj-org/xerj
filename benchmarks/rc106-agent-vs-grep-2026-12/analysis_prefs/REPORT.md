# Why agents prefer built-in tools over XERJ (rc106 agent-vs-grep bench, round 1)

Scope: 576 transcripts (failed/ excluded); all XERJ-arm data is rc.105. Re-run `python3 analysis_prefs/extract.py` after new arms land. Accuracy is graded separately (results.md); this file is about tool choice. Raw per-run records: `runs.jsonl`; aggregates and rule definitions: `summary.txt` / `summary.json`; probe: `probe/`.

## Adoption on search suites (qa, corp_qa, code_edit), rc.105 — runs with ≥1 XERJ call

| agent | neutral prompt | `-first` prompt |
|---|---|---|
| opus | 0/70 (0 ToolSearch calls) | 28/70 |
| sonnet | 1/38 | 24/38 |
| haiku | 4/38 | 22/38 |
| deepseek (opencode, qa only) | 8/10 | 9/10 |

code_edit: 0/48 Claude XERJ-arm runs called XERJ, `-first` included.

## Findings (ranked by evidence strength)

- **F1 (strong) Claude Code defers MCP schemas behind ToolSearch; agents that never ask never use XERJ.** XERJ arms start only ~1.5k tokens larger than grep (the 25 schemas are ~13k tokens, not in the prompt). Every Claude run that used a XERJ search tool first ran `ToolSearch select:mcp__xerj__xerj_search`. Blind calls error: "This tool's input schema was not in your prompt when you called it" (7 haiku runs). 208/225 Claude non-user runs never called ToolSearch. opencode loads full schemas; deepseek used XERJ in 80–90% (model family is a confound). Probe quotes: "Grep … because it's already loaded and cheapest"; "the XERJ tools are deferred and can't be called until their schemas load".
- **F2 (strong) Naming one exact tool works; a glob doesn't.** Prompts saying `mcp__xerj__*` → low use; memory prompts naming `xerj_memory_store` → used in 46/48 save sessions (loaded by name). Recall: haiku 8/8, opus 6/8, sonnet 0/8.
- **F3 (strong) One XERJ call, then back to Grep.** Opus `-first` users: 28/28 made exactly one XERJ call; next tool Grep 21, Read 5. Sonnet: Grep next 15/24. Haiku: Grep 9, XERJ again 9 of 22. Quotes: "Noise. Try Grep in files." (opus c03); "Noise from feedback corpora. Let me grep the files directly." (opus c13); "Not useful; search the MCP crate specifically." (sonnet q15).
- **F4 (strong for size) rc.105 replies ~10× Grep's, boilerplate first.** First XERJ result median 20–25k chars vs Grep 1.4–2.9k; 45/96 began with the lexical_on_semantic_text hint. rc.106 compact output addresses this.
- **F5 (strong, few checks) The index misses exact symbols.** `engine/crates/xerj-engine/src/index.rs` (3.66 MB) skipped by the 2 MiB code cap (setup/rc106_ingest.log:618) — truth file for q01, q07, q13. `xerj_def HNSW_EF_FLOOR` → 0 hits; `xerj_search knn_prefers_exact_scan` → 0; `wal_max_size_mb` → a report ranks above config.rs:932. Zero-hit hint lists unrelated values and never mentions the skipped file.
- **F6 (moderate) corp_qa top hits from raw feedback dumps:** 25/39 first results topped by `corp-user-feedback-kibana*` (21 `-raw`), 9 by `corp-docs`.
- **F7 (moderate) 25-tool catalog invites wrong picks** (code_search without corpus; vector_search for a kNN question; hub_* for a hub-router question).
- **F8** First choice is silent: only 4/225 non-user runs had visible text mentioning XERJ before a tool call.
- **F9** Not explained by identifiers in questions (15/16 qa and 14/14 corp are paraphrases); opus `-first` adoption 3/3 on "walk me through" questions, 0/3 where a token is easy to guess.
- **F10** code_edit 0/48: task texts name identifiers (7/8) and the prompt says the index predates edits (inferred cause).
- Not supported: distrust of index freshness (0 hits); description length (untestable while hidden).

## Outcome link (descriptive medians; self-selected by question type, not causal)

| group | calls | turns | billed input | cost |
|---|---|---|---|---|
| opus rc105-first qa, used XERJ (17) | 9 | 7 | 250k | $0.29 |
| opus rc105-first qa, not (31) | 5 | 5 | 120k | $0.11 |
| sonnet rc105-first qa, used (12) | 6.5 | 6 | 186k | $0.114 |
| sonnet rc105-first qa, not (4) | 5.5 | 4 | 111k | $0.078 |
| haiku rc105-first qa, used (10) | 7.5 | 5 | 149k | $0.0069 |
| haiku rc105-first qa, not (6) | 9.5 | 5.5 | 166k | $0.0074 |

## Probe (changes behaviour; not a benchmark result)

12 runs, haiku/sonnet × rc106 neutral/-first × q01/q04/q09, prompt asks to state first tool and why; $0.43. First tool XERJ: haiku neutral 2/3, haiku -first 3/3, sonnet neutral 0/3 ("a direct regex search … is the cheapest way to find the exact lines"), sonnet -first 3/3. All 9 XERJ-first runs then went to Grep/Read. Side effect: 2/6 haiku probe runs called xerj_field_report (the MCP instructions ask for it); one report was stored at xerj.org (HTTP 200), one got 429. The probe ran without DENY_FEEDBACK_TOOLS; benchmark runs set it.

## Recommendations

1. MCP `instructions` (always loaded even when schemas are deferred): first sentence = the literal step "call ToolSearch with select:mcp__xerj__xerj_search". Same line in suggested CLAUDE.md/AGENTS.md snippets. (F1, F2)
2. Name one tool, not `mcp__xerj__*`. (F2)
3. Search-only profile (xerj_search, xerj_def, xerj_references, xerj_map); hide code_search/hub_*/brain_* when unconfigured. (F1, F7)
4. Remove feedback requests from MCP instructions (~half of rc.106's 1,525 chars; caused real posts). (probe)
5. Keep compact results; hints last and only when actionable. (F4)
6. Chunk-index large files instead of skipping; on zero/few hits name skipped candidate files. (F5)
7. Down-rank `*-raw` dumps / prefer curated indices or group per index. (F6)
8. Exact-symbol lookups at least as good as Grep: definition first + reference count. (F5, F9)
9. Test hook and CLI routes as arms (PreToolUse/PostToolUse, `xerj search` via Bash) — both avoid the deferred-schema step. (F1)
10. code_edit: drop "as it was before your edits"; ship re-index-on-change. (F10)

Caveats: rc.105 only for XERJ arms; one rep per cell except opus qa (3); deepseek comparison mixes model and harness.
