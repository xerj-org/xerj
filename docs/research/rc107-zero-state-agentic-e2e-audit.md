# XERJ `rc.107` Zero-State Agentic E2E Audit & Extended Testing Plan

**Date:** 2026-12-11
**Binary audited:** `/home/make/ai/xerj-wt-neon/engine/target/release/xerj` (currently reporting `xerj v1.0.0-rc.106`)
**Methodology:** 6 independent, isolated **zero-state AI coding agents** (`self` subagents with zero prior conversation context) were dropped into fresh sandboxes (`/tmp/xerj-zs-1..6`, ports `19610`–`19660`, `XERJ_DISABLE_QUERY_CACHE=1`), asked to onboard from `--help` / public docs (`landing/llms.txt`, `docs/recipes/reference-coding-agent-guide.md`), execute every core use case end-to-end, and compare **head-to-head against built-in tools** (`grep`, `jq`, `read_file`).

---

## 1. Executive Scorecard — Zero-State Agent Verdicts

| Agent | Use Case & Configuration | Verdict | Where XERJ Clearly Beat Built-in Tools | Where Built-in Tools Tied/Won or XERJ Had Bugs |
|---|---|---:|---|---|
| **A1** | Cold Unindexed Repo & TS/Rust Monorepo (CLI, Stage-0, Autoindex, Dirty PR) | **4.0 / 5** | **199×–375× smaller output** than `grep -rn` (1.1–2.2 KB vs 219–507 KB) with #1 def accuracy even **before indexing**; partial camelCase/snake_case `def`; dirty PR live overlay; `0 B` follow-up abstention | `grep` faster on unique zero-noise symbols (1.4 ms vs 26–38 ms); bugs in `def --brief` on `#[derive]`, `+1` line shift in `search`, `NOT FOUND` printed when unindexed, `xerj rg` piped-stdin trap |
| **A2** | Reference Coding & Corpus Hub (`hub.xerj.org`, `xerj corpus`, `xerj code`, MCP) | **4.0 / 5** | Sub-15 ms MCP lookups; inline Apache-2.0 vs GPL do-not-copy banner; honest no-match; 30-day staleness refusal + `--stale-ok` parity; `hub sync` 514 corpora in 680 ms | `no_corpus` vs `no_coverage` doc mismatch; uncovered `hub find` prints 5 noise repos + `ask one with xerj_hub_ask`; MCP `xerj_hub_find` text omits `pack_bytes`/`licence_class`; `:1` vs `@ line 17` header mismatch; conflicting `corpus index` `next:` lines |
| **A3** | Pure MCP Client (`xerj mcp` full 25 tools vs `--profile core` 5 tools) | **3.5 / 5** | Compact `xerj_search` **38× smaller** than `grep -rn` on noisy repo (2.1 KB vs 81 KB) & saves a turn; `lang="rs"` == `lang="rust"` byte-identical; `--profile core` cuts schema **-73.9%** (52.1 KB → 13.6 KB); best-in-class stopped-node errors | `--profile core` undocumented in `--help` and **does not reject non-core `tools/call`**; `xerj_references` drowned by alphabetical `.log` files on page 1; `+1` `loc` shift on `#[derive]` struct in compact `xerj_search` |
| **A4** | Corp Brain & Second Brain (`/_graph`, neural `auto`, Markdown Vault, Supersession) | **3.5 / 5** | `0.36 s` autoindex + graph; **0 false `pathcite` edges** on `../README.md` / `AGENTS.md`; `reddit_raw.jsonl` pushed to #9 (vs 100% noise in literal `grep`); Turn-1 `linked:` discovers `retention-v2.md` with zero query overlap | **HIGH BUG:** Markdown file with a `\| col \|` decision table (`retention-v2.md`) misclassified as `txt-lines` (`bulk` band, `text` field, skipped by graph detectors) → `retention-v1.md` outranked `retention-v2.md`; `/_graph/.../ego` returns opaque hex IDs without `path`/`title` |
| **A5** | Agentic Memory (`/_memory`, `xerj memory`, `xerj prefetch --memory`, `xerj init --hooks`) | **3.0 / 5** | At 50+ notes: bounded ~1.1 KB recall (6× smaller than full `MEMORY.md`), **0 B** unrelated abstention, flat ~24–32 ms latency, clean HTTP 200 upsert & forget | At 12 notes (< 2 KB), flat `MEMORY.md` + `grep` (1.1 ms) is simpler; **BUG:** `xerj memory list` prints 0 B without `--json`; **BUG:** `UserPromptSubmit` hook silently outputs 0 B in subdirs (`proj/sub/`); CLI hybrid recency reranking overrides #1 semantic hit on 50 notes; `prefetch --memory` omits timestamps |
| **A6** | Ops JSONL Logs + Incident Runbooks + Multilingual CJK RAG | **3.5 / 5** | Cross-format ranked search surfaces runbook #1 + 3 JSONL error lines in 1 call; `1.3 ms` HTTP + native `terms` aggs; exact `hits.total == sum(_index)`; 100% CJK recall | **BUG:** Templated JSONL `msg` inferred as `keyword` + synthesized `text` 87% null (missing on all 5 ERROR rows) → ES `match` returns 0 hits; **BUG:** `xerj search` prints 0 snippet lines for pure-CJK compound `"信用取引委託保証金"` |

---

## 2. Prioritized Defect Register (Zero Missed Issues)

### P0 — Blocking Correctness & First-Run Bugs (Must Fix Before `rc.107` Release)

| ID | Area | Exact Bug Observed by Zero-State Agents | Impact |
|---|---|---|---|
| **P0-1** | Autoindex Sniffer / Second Brain (A4) | `.md` files containing a Markdown decision table (`\| col \| ... \|`) are misclassified as `txt-lines` (`bulk` band, `text` field instead of `body`), skipped by all graph detectors, and outranked by superseded `v1` docs. | Breaks flagship Corp/Second Brain supersession on real policy/ADR docs. |
| **P0-2** | `xerj search` Unindexed Guard (A1) | On an unindexed prefix, stderr says `no index matches` while stdout prints `NOT FOUND: "<sym>" ... matched any indexed document`. | Agent reading stdout falsely concludes a real symbol does not exist. |
| **P0-3** | JSONL Log Typing & `text` Field (A6) | Repeated/templated JSONL `msg` fields are inferred as `keyword` (breaking ES `match`), AND the synthesized `text` field was 87% null (absent on all 5 ERROR rows). | Standard ES `match` on `msg` or `text` silently returns 0 hits on production logs. |
| **P0-4** | `xerj memory list` Formatter (A5) | `xerj memory list <ns>` prints **0 bytes** (`exit=0`) without `--json`, even when 12 memories exist (`--json` returns all 12). | First command a memory user runs appears broken/empty. |
| **P0-5** | Native Hooks in Subdirectories (A5) | `UserPromptSubmit` hook installed by `xerj init --hooks --mode prefetch,memory` silently outputs **0 B** when invoked from `proj/sub/` (even with `--project <root>`). | Breaks every monorepo / subdirectory agent session. |
| **P0-6** | Rust `#[derive]` Attribute Line/Signature (A1, A3) | (a) `xerj def --brief --kind struct Foo` prints `struct #[derive(Debug, Clone)]` instead of `pub struct Foo`; (b) compact `xerj search` / `xerj_search` shifts `loc` and snippet lines by `+1` on attributed structs. | Wrong line citations & useless `--brief` output on Rust codebases. |
| **P0-7** | MCP `--profile core` Enforcement & Help (A3) | `--profile core` only filters `tools/list`; `tools/call` still executes all 25 non-core tools (`xerj_status`, `xerj_map`, `xerj_brain_overview`). Also completely missing from `xerj mcp --help`. | Profile contract is broken and undiscoverable. |
| **P0-8** | `xerj rg` Piped-Stdin Trap (A1) | `xerj rg PATTERN` without `.` reads empty piped stdin and exits `1` (0 B) whenever invoked from a non-TTY agent subprocess. | Agents naturally run `xerj rg foo` without `.` and think `xerj rg` found nothing. |

### P1 — Retrieval Precision, Safety & Contract Polish

| ID | Area | Exact Issue Observed |
|---|---|---|
| **P1-1** | `xerj_references` Noise Ranking (A3) | Sorts alphabetically by path, so `logs/gateway.log:1..48` fills page 1 (50 slots) and hides all `src/*.rs` callers on page 2+. Rank source code ahead of `.log`/prose/data. |
| **P1-2** | CJK Compound Snippets (A6) | `xerj search` prints 0 snippet lines for pure-CJK compound `"信用取引委託保証金"` (returns only `legal/margin_rules_jp.md:1`, 87 B), forcing an extra file read. |
| **P1-3** | Memory Recall Recency & Abstention (A5) | (a) CLI `xerj memory recall` recency reranking overrides true #1 semantic hits on 50 notes and returns non-monotonic `score` fields; (b) CLI `memory recall` never abstains (returns 3 unrelated notes after `forget`); (c) `xerj prefetch --memory` omits save timestamps despite `--help` promising them. |
| **P1-4** | Reference Coding & Hub Hygiene (A2) | (a) `no_corpus` vs `no_coverage` mismatch in `reference-coding-agent-guide.md`; (b) uncovered `xerj hub find` text mode dumps 5 noise repos + `ask one with xerj_hub_ask` instead of pointing to `xerj autoindex`; (c) MCP `xerj_hub_find` `content[].text` omits `pack_bytes` & `licence_class`; (d) `xerj code` header cites `:1` when snippet is `@ line 17`; (e) `xerj corpus index` prints conflicting `next: xerj search --prefix xc-...` ahead of `xerj code ...`. |
| **P1-5** | Second Brain `/ego` Readability (A4) | `GET /_graph/{brain}/ego?path=...` returns opaque 32-char hex IDs without `path`/`title` (unlike `/overview`), and `supersedes` edge direction is `old -> new` (`superseded_by`). |
| **P1-6** | Dirty-Overlay `xerj search` Contradiction (A1) | Stderr prints `none matched; retry with a different spelling` right before stdout prints the live dirty-working-tree match. |

### P2 — Onboarding, `--help` & `xerj.org` (`landing/llms.txt`) Alignment

| ID | Area | Exact Gap Observed |
|---|---|---|
| **P2-1** | `xerj --help` Discoverability (A1, A5) | Top-level `xerj --help` hides daily commands (`search`, `def`, `refs`, `rg`, `prefetch`). |
| **P2-2** | `landing/llms.txt` & `autoindex map` Drift (A4, A6, Audit) | Both still state `"default embedding mode is lexical, not neural"` even on rc.106+ auto-neural nodes; `llms.txt` lacks `--profile core`, `xerj memory recall/list/forget`, `xerj init --hooks --mode prefetch,memory`, and `NOT FOUND` abstention. |
| **P2-3** | CLI Flag Consistency (A5) | `xerj memory` uses positional `<ns>` + `--api-key`, whereas `xerj prefetch` uses `--memory <NS>` + `--auth` (and `--memory --ns zsmem` silently treats `--ns` as the namespace name!). `xerj init --help` omits `memory` from `--mode`. |
| **P2-4** | Version String (A1–A6) | Release binary still reports `v1.0.0-rc.106` (needs bump to `v1.0.0-rc.107` at release cut). |

---

## 3. Extended E2E Zero-State Testing Plan (`scripts/bench/neon-suite/` → 13 Categories, ~85+ Checks)

To guarantee **we never repeat a regression where XERJ's gain is unclear or built-in tools beat XERJ**, we will extend `scripts/bench/neon-suite/` with deterministic cold regression checks for **every single P0 & P1 defect** above, plus a dedicated **Category 13 (`e2e_onboarding_and_parity`)**:

1. **Extend existing categories with the exact zero-state traps:**
   - **`cat2_rg_rerank`:** Add non-TTY piped-stdin `xerj rg PATTERN` (without `.`) regression check (**P0-8**).
   - **`cat3_coding_ast`:** Assert `xerj def --brief --kind struct` prints `pub struct ResponseCacheConfig` (not `#[derive(...)]`) AND compact `xerj search` / `xerj_search` reports exact line `4`/`5` (not `+1` shifted) (**P0-6**). Add `xerj_references` code-above-`.log` ranking check (**P1-1**).
   - **`cat4_multiturn_abstention`:** Assert unindexed `xerj search` NEVER prints `NOT FOUND` on stdout (**P0-2**), and dirty-overlay `xerj search` NEVER prints `none matched` on stderr (**P1-6**).
   - **`cat5_corp_brain` & `cat6_second_brain`:** Index a `.md` policy containing a Markdown decision table (`| Data Tier | ... |`) and assert `ax_format == "txt-prose"`, `body` populated, `supersedes` edge extracted, `v2` ranks `#1` above `v1` in default hybrid `xerj search` (**P0-1**), AND `/_graph/{brain}/ego?path=` returns readable `path`/`title` on neighbors (**P1-5**).
   - **`cat7_memory_mcp`:** Assert `xerj memory list <ns>` (no `--json`) prints non-empty human-readable rows (**P0-4**); assert `UserPromptSubmit` hook works from `proj/sub/` (**P0-5**); assert `--profile core` rejects non-core `tools/call` AND is documented in `xerj mcp --help` (**P0-7**); assert 50-note CLI `xerj memory recall` hits semantic paraphrases with monotonic `score` and abstains after `forget`, and `xerj prefetch --memory` prints timestamps (**P1-3**).
   - **`cat11_jsonl_logs_and_rag`:** Assert templated JSONL logs support ES `match` on `msg` (or non-null `text` across 100% of rows, **P0-3**) AND `xerj search "信用取引委託保証金"` prints non-empty numbered snippet lines (**P1-2**).
   - **`cat12_reference_coding`:** Assert `no_corpus` consistent with docs, uncovered `xerj hub find` points to `xerj autoindex` (no `ask one with xerj_hub_ask` noise), MCP `xerj_hub_find` text includes `pack_bytes` & `licence_class`, `xerj code` header line matches `@ line N`, and `xerj corpus index` prints only `xerj code` as `next:` (**P1-4**).
2. **Add Category 13 (`cat13_e2e_onboarding_and_parity.py`) — Aligned with `xerj.org/llms.txt`:**
   - **Fresh install & `--help` contract:** `xerj --help` lists `search`, `def`, `refs`, `rg`, `prefetch`, `memory`, `init`, `corpus`, `code`, `hub`, `ask`; `xerj mcp --help` documents `--profile core`; `xerj init --help` documents `--mode prefetch,memory`; non-TTY without `XERJ_DISABLE_FEEDBACK` never hangs.
   - **Honest vs-built-in-tools gain gates:** Assert XERJ beats raw `grep -rn` by `>= 10×` on output bytes on noisy monorepo + noisy vault while achieving `#1` definition/canonical accuracy, AND assert `xerj mcp --profile core` stays `< 15 KB` with strict tool enforcement.
   - **End-to-end `xerj init` + `xerj ask` smoke:** Verify `xerj init` writes `.mcp.json` + skills cleanly and `xerj ask --help` matches `landing/llms.txt`.

---

## 4. Recommended Execution Order

1. **Wave A (P0 fixes — all 8 blocking bugs):** Fix P0-1 through P0-8 in Rust (`xerj-autoindex`, `xerj-mcp`, `xerj-common`, `xerj-api`), add unit tests for each, and add all P0 checks to `neon-suite`.
2. **Wave B (P1 polish — all 6 precision/safety/contract bugs):** Fix P1-1 through P1-6 and add all P1 checks to `neon-suite`.
3. **Wave C (P2 onboarding + `landing/llms.txt` + Category 13 + re-run zero-state swarm):** Align `--help` and `landing/llms.txt`, add `cat13_e2e_onboarding_and_parity.py`, re-run the full cold suite (`100%`), ES-YAML (`0 failed`), MCP schema check, and re-run the 6 zero-state agents to confirm **>= 4.5 / 5** across every single use case before cutting `rc.107`.
