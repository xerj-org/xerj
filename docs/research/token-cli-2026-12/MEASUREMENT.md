# Token-CLI measurement (2026-12-08/09)

What an agent reads from one search, by method, offline (no LLM). Harness:
`scripts/token-cli/measure.py`; raw outputs of every row are saved under
`/home/make/ai/xerj-bench-data/token-cli/measure/` (`q/<qid>/<method>.txt`,
`sample/NN_*.txt`, `results.json`). Bytes are UTF-8 bytes; "≈tokens" is
bytes/4, an approximation and not a tokenizer count.

Setup: corpora `xerj-6dc137b19` (prefix `ax`) and `corp-brain-6dc137b19`
(prefix `corp`) on the rc.106 candidate node `127.0.0.1:19206` (embed mode
neural). `c`/`d` use the rc.106 candidate binary as shipped; `e` uses the
`rc106-token-cli` build. rg is Claude Code 2.1.340's bundled ripgrep 14.1.1
and grep is its embedded ugrep with the same defaults the Claude Code shell
function passes (`token-cli/shim/`), because that is what the agents ran.

## Methods

| id | what |
|---|---|
| a_raw | the agent's own first two search calls of the grep arm, re-run: a Bash command as written, or the `rg -n` equivalent of a Grep-tool call (no head_limit) |
| b_grep_tool | the same calls' **recorded** tool results from the transcript (what the model actually read; Grep's head_limit applied) |
| c_search_cli | `xerj search --prefix P "<question>"` (rc.106) |
| d_mcp_search | MCP `xerj_search {query, prefix}` (rc.106 compact replies) |
| e_xerj_rg | the same two calls as `xerj rg` (Grep-tool input mapped by the hook's `grepArgs`, Bash commands by its `rewriteBash`) |
| e_find | `xerj find --prefix P "<question>"` |
| e_prefetch | the UserPromptSubmit `prefetch` hook block for the benchmark prompt (`--cap 1400 --k 6`) |

Truth: `truth_file` cited anywhere in the output ("truth file"), and a cited
`path:line` within ±3 lines of a `truth_lines` entry ("truth line ±3").
For a/b/e_xerj_rg each call is scored on its own and the two are OR-ed.

## Ground-truth questions (16 code, 14 docs)

| suite | method | n | median bytes | mean bytes | ≈tokens (mean/4) | truth file | truth line ±3 | median s |
|---|---|---|---|---|---|---|---|---|
| code | a_raw | 16 | 7419 | 12084 | 3021 | 12/16 | 10/16 | 0.04 |
| code | b_grep_tool | 16 | 7033 | 6791 | 1698 | 12/16 | 9/16 | 0.00 |
| code | c_search_cli | 16 | 3770 | 3666 | 916 | 4/16 | 2/16 | 0.80 |
| code | d_mcp_search | 16 | 4702 | 4855 | 1214 | 12/16 | 2/16 | 0.79 |
| code | e_find | 16 | 1050 | 1045 | 261 | 7/16 | 2/16 | 0.91 |
| code | e_prefetch | 16 | 838 | 824 | 206 | 4/16 | 2/16 | 1.00 |
| code | e_xerj_rg | 16 | 1903 | 1812 | 453 | 11/16 | 7/16 | 0.37 |
| corp | a_raw | 14 | 321785 | 374358 | 93590 | 14/14 | 9/14 | 0.06 |
| corp | b_grep_tool | 14 | 10270 | 10581 | 2645 | 10/14 | 6/14 | 0.00 |
| corp | c_search_cli | 14 | 3837 | 3849 | 962 | 1/14 | 0/14 | 0.18 |
| corp | d_mcp_search | 14 | 3788 | 3745 | 936 | 10/14 | 5/14 | 0.08 |
| corp | e_find | 14 | 524 | 543 | 136 | 2/14 | 0/14 | 0.44 |
| corp | e_prefetch | 14 | 511 | 473 | 118 | 2/14 | 0/14 | 0.45 |
| corp | e_xerj_rg | 14 | 2565 | 2087 | 522 | 11/14 | 2/14 | 0.39 |

Reading it:

- `xerj rg` on the agent's own calls: mean bytes −73% (code) and −80% (corp)
  against the recorded Grep output, truth file kept (11/16 vs 12/16, 11/14 vs
  10/14), but truth **line** coverage drops: code 7/16 vs 9/16, corp 2/14 vs
  6/14. The per-file cap hides the exact line in long Markdown files
  (CHANGELOG.md hits for c09/c14, report files for c03/c12); the agent gets
  the file and the "+N more"/`--budget` line, and must ask again or Read.
- `find` and `prefetch` are small (≈120-260 tokens) but rarely contain the
  truth line (code 2/16, corp 0/14). Their ranking is the `xerj search`
  ranking; improving it is the retrieval-quality work, not this change.
- `prefetch` hook latency (median, includes Node start and two `xerj`
  processes): 1.00 s code, 0.45 s corp on a loaded host.

## 40 real agent calls (seeded sample, seed 7)

37 Grep-tool calls + 3 Bash `rg/grep` commands, one per transcript.

| subset | recorded Grep output (b) | xerj rg (e) | change |
|---|---|---|---|
| 37 Grep-tool calls, total bytes | 121,755 | 37,487 | −69% |
| 24 of them over 1,500 B | 116,370 | 32,671 | −72% |
| median per call | 2,274 | 1,311 | −42% |
| calls where e < b / e > b | | | 31 / 6 |

The 6 calls where e > b had small recorded results (31-1,405 B) that the
compact header/footer lines make slightly larger; the hook's PostToolUse
compaction only replaces a Grep result over the budget and at least 15%
smaller. The 3 Bash commands total 148,143 → 146,930 B: one is
`ls -laR && grep -ril …` whose 143 KB is `ls`, which the rewrite leaves alone.
Median wall time per call: `xerj rg` 0.20 s vs rg 0.03 s (process start of a
140 MB binary plus the optional index round-trip; `--no-index` skips it).

## Correctness: match-set parity

`scripts/token-cli/rg_parity.py`: 64 cases (34 hand-written flag cases incl.
14 `grep` cases, 30 distinct Grep-tool patterns mined from the transcripts),
`xerj rg|grep --raw` vs ripgrep 14.1.1 / GNU grep on the code corpus:
**64 equal, 0 superset-only, 0 missing** (`parity.json`). Normalisations:
`./` prefixes, and GNU `grep -c` zero-count lines (xerj lists matching files
only).

## End-to-end (claude -p --model haiku, Claude Code 2.1.340)

8 launches, 7 model runs (one launch failed on an argv bug before any model
call). Hook outcomes across them (`e2e/*.hooks.jsonl`):

| event / outcome | n | model-visible bytes | original bytes | median ms |
|---|---|---|---|---|
| PostToolUse Grep → grep-compact (updatedToolOutput) | 14 | 22,497 | 113,867 | 215 |
| PostToolUse Grep → left as is (small or <15% saving) | 5 | 0 | | |
| PreToolUse Bash → rewrite (updatedInput) | 1 | 0 | | 9 |
| UserPromptSubmit → prefetch | 4 | 3,351 | | 755 |
| SessionStart line | 5 | 1,788 | | 13 |

`updatedToolOutput` on the built-in Grep tool is honoured: the transcript's
tool_result sizes equal the compact bytes (e.g. 30,515 B → 1,916 B).
`updatedInput` on Bash is honoured: `rg -n …` ran as `xerj rg`. All 7 model
runs answered correctly (must_match) and cited the truth file. One run per
question is not a token comparison; it shows the mechanism works. Haiku never
chose Bash `rg` on its own in these runs (the Grep tool was always used), so
in practice the Grep compaction path is the one that saves tokens.
