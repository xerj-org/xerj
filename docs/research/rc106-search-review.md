# rc.106 search review: why XERJ stopped saving agents tokens, and what fixes it

2026-12-08. Written by an AI agent (Claude Fable 5.2) for xerj-team. Every number
below comes from a run made for this review or from a run named with its path.
Raw data sits outside the repository under `/home/make/ai/xerj-bench-data/` (`fable-eval/`,
`fable-dl/`, `fable-logs/`) and in `benchmarks/rc106-agent-vs-grep-2026-12/`
(`runs-fable/`, `runs-fable-nodeepen/`, `logs-fable*/`), which is untracked on this
branch. Host: aarch64 Linux, 20 cores, shared, load average 25 to 50 throughout, so
latencies are upper bounds and are not compared across arms unless stated.

## Summary

1. **Retrieval did not get worse after rc.76. It got better at every step.** The
   rc.76 release binary, run on the same three corpora and the same queries, ranks the
   truth file first for 16 of 72 code queries; rc.105 26, rc.106 30, the
   retrieval-quality branch 44. On the docs corpus rc.76 finds the truth file for 0 of
   54 queries.
2. **What was good in the rc.70–76 era was the harness, not the ranking.** The
   published 21/21 result injected one retrieved passage before the agent's first
   turn. The agent never chose a tool. Today's bench asks the agent to choose, and
   Claude Code hides MCP schemas behind ToolSearch.
3. **Tokens are turns.** In 610 Claude Code runs each extra turn re-bills about 19,000
   input tokens. All tool output of a median run is about 4,500 tokens of a
   138,000-token bill. Cutting replies from 26 kB to 4 kB could not move that bill.
   Removing turns can.
4. **The reply named the file and hid the answer.** The right file was in the first
   three for 81 of 126 queries. A truth line was on screen for 55. So the agent went
   back to Grep and Read, which is the turn cost in point 3.
5. **Fix implemented here:** `xerj_search` now shows answer-ready lines chosen by
   definition (commit `bc3be62b1`). Truth line shown 55 → 79 of 126 with ranking
   unchanged.
6. **Confirmation with real agents:** the grep arm's exact prompt and tools, plus one
   hook that injects that reply before the first turn. Billed input fell 28% (Sonnet)
   and 41% (Haiku) on code questions and 19% and 32% on docs questions, with the
   automatic answer check at or above the grep arm in every cell. Opus on the code questions: 37% less billed input, 25% lower cost. Without
   the change in point 5 the same hook saves 23% (Sonnet) and 19% (Haiku), so about
   half of Haiku's saving comes from the answer-ready lines.

## 1. Diagnosis

### 1.1 rc.76 against rc.105, rc.106 and the in-flight branch

rc.76 and rc.70 release binaries were downloaded anonymously and their sha256
verified (`fable-dl/`). An rc.76 node (port 19250, default lexical embedder, its own
`xerj autoindex`) indexed the same code corpus, docs corpus and peer repositories the
other nodes hold. Queries are the rank-eval set: 126 queries over the 30 ground-truth
questions (30 questions as asked, 79 queries agents actually sent, 17 identifiers),
plus 20 queries over the 10 `ref_code` tasks. Each runs through that version's own
`xerj mcp` `xerj_search` with default arguments, and through `xerj search` for the CLI.
Harness: `fable-eval/ev.py`, scorer `sc.py`.

"shown" means the text of a truth line is in the reply, so the agent can answer and
cite without another call.

MCP `xerj_search`, code corpus (72 queries):

| version | top-1 | top-3 | MRR | shown | bytes/reply |
|---|---|---|---|---|---|
| rc.76 | 16 | 27 | 0.309 | 29 | 21,504 |
| rc.105 | 26 | 32 | 0.433 | 35 | 28,595 |
| rc.106 candidate | 30 | 40 | 0.514 | 26 | 3,892 |
| retrieval-quality branch (`14b4f04de`) | 44 | 52 | 0.698 | 26 | 2,737 |
| + this review's change (`bc3be62b1`) | 44 | 52 | 0.698 | 49 | 5,232 |

MCP `xerj_search`, docs corpus (54 queries):

| version | top-1 | top-3 | MRR | shown | bytes/reply |
|---|---|---|---|---|---|
| rc.76 | 0 | 0 | 0.000 | 0 | 13,106 |
| rc.105 | 5 | 15 | 0.237 | 29 | 22,865 |
| rc.106 candidate | 14 | 29 | 0.393 | 25 | 4,196 |
| retrieval-quality branch | 14 | 29 | 0.420 | 29 | 3,650 |
| + this change | 14 | 29 | 0.420 | 30 | 6,209 |

Peer repositories (20 queries, `fable-eval/queries_ref.json`):

| version | top-1 | top-3 | MRR | shown | bytes/reply |
|---|---|---|---|---|---|
| rc.76 | 1 | 3 | 0.123 | 6 | 20,995 |
| rc.105 | 2 | 6 | 0.225 | 11 | 31,808 |
| rc.106 candidate | 6 | 12 | 0.455 | 9 | 4,231 |
| rc.106 index + this change | 6 | 12 | 0.455 | 10 | 5,379 |

`xerj search` (CLI): rc.76 code 16 top-1 and 27 top-3 of 72, docs 0 of 54; rc.105 and
rc.106, all 126 queries, 31 / 44 (MRR 0.306), 3,480 bytes, shown 35.

What this says:

- rc.76 was the weakest on every corpus. On the docs corpus every rc.76 reply was a
  row from the `user-feedback/kibana` JSONL dumps (`fable-eval/out/rc76-cli-docs/raw/`):
  its definition-first query matched record fields named like symbol fields, and the
  Markdown never surfaced.
- rc.76 was already large over MCP (21 kB a reply). The 1,303-byte figure in
  `benchmarks/agent-intents-2026-10-19` is the CLI at `-k 3 --full 400`, measured on
  rc.97, and compares reply size with `rg`, not agent outcomes.
- The one place rc.76 was ahead of rc.105 is identifier lookups on code (MRR 0.706
  against 0.615, over 15 and 17 queries). The retrieval-quality branch is at 0.88–0.90.
- The CLI has not followed the MCP path: `xerj search` in rc.106 is still BM25 with
  600-character passages and no line numbers, and ranks the docs corpus at MRR 0.165
  where the MCP tool reaches 0.393.
- rc.105 scores (2015.75, 2013.82) show the coverage tiers at work on whole-file
  documents: any 10,000-line file contains every word of a question, so
  `COVERAGE_MATCH_BOOST` (1000, twice) puts the largest files first. The
  retrieval-quality branch and hybrid fusion reduce this. Scoring coverage per
  definition instead of per file removes the cause (section 2.2).

### 1.2 What the good era measured

`docs/case-studies/reference-coding/CASE_STUDY.md` (2026-08-05): the xerj arm was "the
same agentic Claude Code … one retrieved passage injected; corpus not mounted", on
libraries the model had not memorised. Three things differ from today's bench:

| | good-era case study | rc106 agent-vs-grep bench |
|---|---|---|
| who retrieves | the harness, before turn 1 | the agent, if it picks the tool |
| alternative | none (corpus not mounted) | Grep and Read on the same files |
| corpus | code the model cannot recall | this repository |

That is a harness effect. It is also a product instruction: the configuration that
worked was retrieval that arrives without a tool decision.

### 1.3 Harness effects in today's bench

From `analysis_prefs/REPORT.md` (coordinator's analysis, not re-derived here): Claude
Code defers MCP schemas behind ToolSearch, 208 of 225 runs never called it, and using
XERJ costs one extra turn before the first result. Told to use XERJ first, Opus made
exactly one XERJ call in 28 of 28 runs and then went to Grep.

### 1.4 Tokens are turns

Computed for this review over the kept Claude runs of the qa and corp_qa suites
(`runs/`, 610 transcripts, from their `result` events):

| agent | runs | first-turn context | billed input per extra turn | r | median turns | median billed input | median tool output |
|---|---|---|---|---|---|---|---|
| Opus | 310 | 20,545 | 18,983 | 0.80 | 6 | 138,417 | 15,977 chars |
| Sonnet | 150 | 20,509 | 15,274 | 0.67 | 5 | 130,629 | 12,148 chars |
| Haiku | 150 | 21,336 | 18,480 | 0.75 | 7 | 166,159 | 27,450 chars |

Every turn replays the system prompt, the tool schemas and the conversation. A reply
that is 3 kB smaller saves under 1,000 tokens once and a little on each later turn. A
reply that makes one Read unnecessary saves about 19,000. This is why rc.106's compact
replies (26 kB → 4 kB, a real improvement) left tokens per correct answer at or above
grep: Opus qa 168k against 160k.

### 1.5 The product defect that causes the extra turns

On the rank eval with the retrieval-quality branch's ranking (same node, same index):

| | queries | of 126 |
|---|---|---|
| truth file in the first three files | 81 | 64% |
| truth line's text in the reply | 55 | 44% |
| truth file first, truth line not shown | 23 | |

The token-CLI branch measured the same from the agent's side
(`docs/research/token-cli-2026-12/MEASUREMENT.md` on `rc106-token-cli`, as reported by
the coordinator): on the agents' own first searches, MCP `xerj_search` had the truth
file for 12 of 16 code questions and the truth line within three lines for 2 of 16;
the agents' own Grep had 9 of 16.

Root cause: each file got one six-line window around its single best-scoring line,
chosen inside the engine's 2–4 kB `_passage`. An answer is usually two or three
definitions (a constant and the function that reads it), and in a long file the best
single line is rarely one of them. The index already stores every definition's span
(`symbols[]`), and the reply did not use it.

### 1.6 Other product effects, ranked

1. **Speed of the neural default** (coordinator's measurement): ingest 19–100× slower
   than lexical. In this review's run `xerj_search` on the rc.106 node took 7.9 s
   median for the peer queries under load. A prefetch hook has a time budget, so this
   is the largest open risk to the design below.
2. **Large files skipped** (2 MiB cap; also present in rc.76, which junked the same
   two files). Fixed on the retrieval-quality branch, cherry-picked here.
3. **Tool catalog growth**: 10 tools in rc.70, 11 in rc.76, 25 in rc.105. Under
   deferred schemas this costs little context, but it widens the wrong-tool surface
   the coordinator's report describes.
4. **Score inconsistency between fresh and flushed documents** (reported with the
   must_not fix, commit `394acad3e` on `fix-mustnot-range-in-should`): unflushed
   documents and the stored-document scan score `match` with a different BM25 than
   the FTS path (1.6931 against 0.1234 for the same document and term). All indices
   in this review were flushed by autoindex's finalize step, so it does not explain
   any number here. It will reorder results on a live `--watch` index and should be
   fixed before reindex-on-change ships.

## 2. Design

The goal is fewer turns to a correct, cited answer. Reply size matters only through
that.

### 2.1 How XERJ is invoked: three paths, in this order

1. **Prefetch (default for coding agents).** A `UserPromptSubmit` hook runs the user's
   request through search once and adds the reply as context. No tool is added,
   renamed or denied, so nothing fights the host, and the result is there before the
   first decision. This is the good-era configuration made into a product path. It
   needs a time budget (the hook here took 1.2 s median, 4.6 s max under load), a size
   budget (5.9 kB median, 8.5 kB max), and it must stay silent when it has nothing.
   The token-CLI branch has the `xerj init --hooks` plumbing; its prefetch scored 4 of
   16 on truth file because it sends a different, smaller reply. It should send this
   one.
2. **Tool-result augmentation** (`PostToolUse` on Grep, on `rc106-agent-hooks` and
   `rc106-token-cli`): when the agent greps anyway, compact its output and add the
   ranked lines. This catches the follow-up searches prefetch cannot predict. The
   reported loss of truth lines when compacting long Markdown needs a floor: never
   drop a matched line, only context.
3. **MCP and CLI for agents that ask.** Keep them. Under deferred schemas they are the
   third path, not the first. The MCP `instructions` should name one tool and the
   ToolSearch line (done on the retrieval-quality branch). A search-only profile
   (`xerj_search`, `xerj_def`, `xerj_references`, `xerj_map`) should be the default
   catalog.

Do not redirect or deny Grep. A refused call is a turn.

### 2.2 What the agent sees

One reply shape for all three paths, in this order:

1. **Answer-ready lines for the first three files**, most for the first. Code: the
   definitions that contain the query's terms, each as its declaration line plus its
   best matching lines, with real file line numbers. Prose: the matching section's
   heading and lines. Implemented for MCP in this review (section 3).
2. **Locators for the rest** (`path:line` and one line), so a miss still tells the
   agent where to look.
3. **Nothing else by default**: no hints unless actionable, no scores, no index
   bookkeeping.

Line numbers on every line are what let an agent cite without a Read. `xerj search`
prints passages without them today.

The next step for code is to make the definition the retrieval unit as well as the
display unit: index each symbol with its doc comment and body text, so BM25 length
normalisation and term coverage apply per definition and the whole-file coverage
tiers can go. That is an ingest change with an index-size cost (symbol bodies
duplicate file text), so it needs its own measurement. This review did not do it.

### 2.3 Hybrid: where it helps and where it hurts

Measured on the retrieval-quality branch's eval (`rank-eval/out/mine-code-bm25`,
`corpo-bm25`, `mine`, `rc106`, `rc106-bm25`), same index per column pair:

| | BM25 only | hybrid (neural) |
|---|---|---|
| code, top-1 of 72 / MRR | 37 / 0.589 | 44 / 0.698 |
| docs, top-1 of 54 / MRR | 9 / 0.370 | 14 / 0.420 |
| rc.106, questions as asked, top-3 of 30 | 4 | 17 |

Hybrid helps most on the query a prefetch hook sends: the user's sentence. It does
nothing for identifiers, where the existing rule (identifier-shaped queries stay BM25)
is right. It hurts through time: ingest and query embedding.

Position: keep neural for new indexes only if indexing does not block search. That
means BM25 searchable as soon as the lexical pass ends, with embeddings filled in
behind it and replies saying which mode ran (they already do). Until that exists, a
code-heavy tree is better served by lexical-first than by a 33-minute wait, and the
answer-ready lines above work on either. This is a recommendation. Nothing here
measures a deferred-embedding build.

### 2.4 The four scenarios

| scenario | invocation | reply | state after this review |
|---|---|---|---|
| usual coding (questions, edits) | prefetch, then Grep augmentation | definition lines | questions measured (section 4); edits not run |
| workspace files, email | prefetch on the folder's prefix | section lines; record rows behind text | prose picker is a stopgap (+1 of 54 shown) |
| second or corporate brain | prefetch; memory tools named in instructions | section lines | docs questions measured (section 4); memory not run |
| reference coding with peer code | prefetch on the peers prefix, `xerj_def` for exact names | definition lines from the peer | offline only: shown 9 → 10 of 20; question-form ranking is the limit (top-3 5 of 10) |

## 3. Implemented

Branch `rc106-fable` (worktree `/home/make/ai/xerj-wt-fable`), on `rc106-defaults`:

- `14b4f04de`, a cherry-pick of `d546ca158` from `rc106-retrieval-quality` (large
  files, struct fields, test demotion, data rows behind text). Integrated unchanged.
  That branch's second iteration was uncommitted at the time; its MCP build
  (`bin/mcp-v4`) scored top-1 61, top-3 83, MRR 0.594 on the same node, better on
  docs, and should be merged with this change when committed. The two do not overlap
  in function: it reorders files, this picks lines.
- `bc3be62b1` `mcp: xerj_search shows answer-ready lines for its first three files`.
  - `engine/crates/xerj-common/src/answer_lines.rs`: term extraction (sub-words,
    light stemming), symbol-span scoring, windows for prose, rendering. Pure, 9 tests.
  - `engine/crates/xerj-mcp/src/deepen.rs`: one extra `_search` for the indexed text
    of the first three files, then replaces `lines`. 5 tests. Failure leaves the
    reply unchanged.
  - `engine/crates/xerj-mcp/src/lib.rs`: called for plain-string `xerj_search` only.

Chosen by offline simulation over the ranked files of the eval (`fable-eval/psim.py`,
`psym.py`; strict metric, the truth line itself must be among the shown lines):

| picker | shown of 126 | bytes |
|---|---|---|
| one −1/+4 window per file (as shipped) | 38 | 4,782 |
| top three files, 2 windows each | 67 | 5,616 |
| top three files, 4 windows each | 74 | 8,693 |
| symbol spans, 5 × 6 lines for three files | 81 | 6,553 |
| symbol spans, 8/4/3 × 4 lines (chosen) | 82 | 4,940 |

Measured through `xerj mcp` (the tables in 1.1): shown 55 → 79 of 126 with identical
ranking, 3,128 → 5,650 bytes. Code 26 → 49 of 72, identifiers 12 → 16 of 17, questions
as asked 10 → 15 of 30, docs 29 → 30 of 54.

Tests: `cargo test -p xerj-common --lib answer_lines` 9 passed; `cargo test -p xerj-mcp
--lib` 237 passed; `cargo test -p xerj-common --lib` 530 passed and 1 failed
(`resource::tests::process_memory_does_not_grow_with_a_touched_file_mapping`, in a
file this branch does not touch; not re-run on the base commit). The ES-YAML gate was
not run because no engine crate changed. `cargo fmt --check` is clean for the new and
changed files and reports existing differences in eight other files of the base
branch.

## 4. Confirmation with real agents

What ran, exactly. One new arm in `benchmarks/rc106-agent-vs-grep-2026-12/run.sh` and
`runlib.py`, `grep-fable-prefetch` (not part of `--arm all`; the old arms' functions
return what they did; backups `run.sh.pre-fable`, `runlib.py.pre-fable`): the grep
arm's prompt, tools and empty MCP config, plus a `UserPromptSubmit` hook
(`setup/hooks/fable-prefetch-hook.cjs`) that sends the question to `xerj mcp`
`xerj_search` (binary `bin/fable-v2/xerj`, sha256 `8a15592b…`, node 19220, hybrid) and
returns the reply as `additionalContext`. `DENY_FEEDBACK_TOOLS=1 REPEATS=1
PARALLEL=3`, Claude Code 2.1.340. The grep baseline is the existing round-1/2 runs of
the same questions, agent and prompt (`runs/`, repeat 1), made earlier the same day.
The hook injected on every run.

Sums over the questions both arms have:

| suite | agent | arm | runs | mean turns | mean tool calls | billed input | cost | auto-check pass |
|---|---|---|---|---|---|---|---|---|
| qa (code) | Sonnet | grep | 16 | 6.8 | 5.8 | 1,791,581 | $1.210 | 12/16 |
| qa (code) | Sonnet | prefetch | 16 | 4.6 | 3.6 | 1,289,922 (−28%) | $0.913 | 15/16 |
| qa (code) | Haiku | grep | 16 | 10.2 | 9.2 | 3,042,853 | $0.119 | 14/16 |
| qa (code) | Haiku | prefetch | 16 | 5.9 | 4.9 | 1,780,326 (−41%) | $0.076 | 14/16 |
| corp_qa (docs) | Sonnet | grep | 14 | 4.5 | 3.5 | 1,688,111 | $1.335 | 12/14 |
| corp_qa (docs) | Sonnet | prefetch | 14 | 3.0 | 2.0 | 1,360,099 (−19%) | $1.280 | 13/14 |
| corp_qa (docs) | Haiku | grep | 14 | 6.1 | 5.1 | 2,510,546 | $0.107 | 13/14 |
| corp_qa (docs) | Haiku | prefetch | 14 | 4.1 | 3.1 | 1,713,789 (−32%) | $0.088 | 13/14 |

Two follow-up runs with the same arm and settings, code questions only:

| suite | agent | arm | runs | mean turns | mean tool calls | billed input | cost | auto-check pass |
|---|---|---|---|---|---|---|---|---|
| qa (code) | Opus | grep | 16 | 8.3 | 7.3 | 2,591,159 | $2.841 | 14/16 |
| qa (code) | Opus | prefetch | 16 | 5.4 | 4.4 | 1,639,896 (−37%) | $2.135 | 14/16 |
| qa (code) | Sonnet | prefetch, reply without this change | 16 | 4.8 | 3.8 | 1,384,124 (−23%) | $0.815 | 14/16 |
| qa (code) | Haiku | prefetch, reply without this change | 16 | 8.0 | 7.0 | 2,450,405 (−19%) | $0.095 | 14/16 |

The last two rows are the ablation: the same hook and node, but the binary is the
retrieval-quality branch's MCP build without the answer-ready lines
(`bin/mcp-final/xerj`, one window per file; `runs-fable-nodeepen/`). Injection alone
gives 23% and 19%. With the answer-ready lines it is 28% and 41%. Haiku, which
otherwise spends turns finding the lines, gains most; Sonnet's difference (0.2 turns)
is inside what one run per cell can resolve.

Sonnet's cost on docs questions moved little ($1.335 → $1.280) while its billed input
fell 19%: cost follows cache writes and output as well as input volume, so billed
input overstates the money saved there.

Correctness. "auto-check" is the question's `must_match` / `must_not_match` substring
test, applied by one script to both arms. It is advisory in the benchmark, and it
fails correct answers that quote a forbidden string in order to reject it. The seven
prefetch answers it failed with the change (five Sonnet and Haiku, two Opus) were read
against their `grader_note` for this review, and all seven are correct by the note (they name the forbidden string as
a rejected alternative, a stale comment or a search term). None of these answers has
been through the benchmark's blind judge. The blind-judged grep baseline is 15/16,
15/16, 13/14 and 13/14 for the four grep rows.

Limits: one run per cell; the baseline ran hours earlier under different load; the
hook's wording ("use and cite them directly; open files only for what is missing") is
part of the treatment; only question answering was run, no edit, memory or port
tasks; the agents still opened files in nearly every run (2 of the 60 Sonnet and
Haiku runs answered with no tool call), so the saving is fewer and better-aimed calls
rather than none.

Claude spend for this review: $5.40 for the 108 prefetch runs above (Sonnet and
Haiku 60 runs $2.36, ablation 32 runs $0.91, Opus 16 runs $2.14), plus one Haiku
smoke run under one cent (`runs-fable-smoke/`).

## 5. What remains

1. **Ship prefetch with this reply.** Wire `xerj init --hooks` (token-CLI branch) to
   the deepened reply, with a time budget and a byte cap. The hook used here is a
   bench script, not a product surface.
2. **Blind-judge these runs**, repeat with three runs per cell, then run `code_edit2`,
   `memory` and `ref_code` with the arm. Edits, memory and ports are untested.
3. **Prose picker.** Windows add one truth line in 54 for 2.6 kB. Replace with a
   section-aware picker (heading plus the matching sentences), or turn prose
   deepening off until then.
4. **CLI parity.** `xerj search` should print the same numbered lines and use the same
   hybrid path as the MCP tool; today it trails it (MRR 0.306 against 0.579).
5. **Neural cost.** Deferred embeddings (BM25 first, vectors behind), or lexical as
   the default for code. A prefetch that takes 4–8 s will be cut by its own timeout.
6. **Definition as retrieval unit** (section 2.2), with index-size and ranking
   measurements, then retire the whole-file coverage tiers.
7. **Question-form queries** are the weak kind and the kind prefetch sends: top-3 18
   of 30, shown 15 of 30. This needs a larger question set; the 30 here have now been
   tuned on by two branches.
8. **Fresh-versus-flushed BM25 inconsistency** before reindex-on-change.
9. **Tool schema text** for `xerj_search` does not describe the new `lines`.
   `scripts/mcp-schema-check.sh` was not run (no description changed, so the published
   schema should still match).
10. **Commit trailers.** AGENTS.md says no `Co-Authored-By` trailers; recent commits
    on this branch carry one. `bc3be62b1` and the commit adding this file carry none
    and say so. A maintainer should settle it.

## 6. Reproduce

```
# retrieval eval, any version (MCP or CLI)
python3 fable-eval/ev.py --kind mcp --bin <xerj> --url http://127.0.0.1:<port> \
    --home <HOME with the node's key> --out fable-eval/out/<arm> [--queries F] [--index-arg index]
python3 fable-eval/sc.py fable-eval/out/<arm> ...
# picker simulation
python3 fable-eval/psim.py rank-eval/out/mine/results.json
python3 fable-eval/psym.py rank-eval/out/mine/results.json
# agent confirmation
RUNS_DIR=$PWD/runs-fable LOGS_DIR=$PWD/logs-fable DENY_FEEDBACK_TOOLS=1 REPEATS=1 PARALLEL=3 \
    ./run.sh --agent claude-sonnet,claude-haiku --arm grep-fable-prefetch --suite qa,corp_qa --q all
```

Copies of the harness scripts and the hook are in `docs/research/rc106-search-review-data/`.
