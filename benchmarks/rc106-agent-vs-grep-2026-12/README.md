# Coding agents with and without XERJ, against grep (rc.105 → rc.106 candidate), 2026-12

The harness, questions, graders, hook settings, blind-judge verdicts and result tables of the
rc.106 agent study. Real coding agents answer questions and make code changes with either
grep-style tools only (`grep` arm) or with XERJ delivered in one of several ways. The agents are
Claude Code with Opus 5.5, Sonnet 5.5 and Haiku 5.5, plus opencode in rounds 1–2. They work on:
- the XERJ source tree
- a company-docs corpus
- a set of peer repositories

How the measures work:
- **Accuracy** is graded blind: an LLM judge that never sees the arm, plus executable graders for the edit tasks.
- **Tokens, turns and wall time** come from the agents' own stream-json usage records.

An AI agent (Claude Opus 5.5) ran the rounds unattended. `ROUND3.md` is its write-up of round 3.

## Layout

| Path | What |
|---|---|
| `run.sh`, `runlib.py` | Runner: one `claude -p` / `opencode run` per (agent, arm, question, repeat) |
| `analyze.py` | Ledger, blind judge queue, result tables |
| `questions.jsonl` (+ `.sha256`, `questions.verify_log.md`, `questions.blind_answers.jsonl`) | 16 code questions, frozen before any run |
| `corp/`, `code_edit/`, `code_edit2/`, `ref_code/` | Company-docs Q&A and memory scenarios; edit tasks with their graders; peer-repo Q&A and port tasks |
| `judge_*`, `runs-*/analysis/judge_*` | Rubrics, blinding keys, verdicts |
| `setup/` | Node configs, ingest logs, the hook settings each arm ran with (`setup/hooks/`), round-3 and memory-lane scripts |
| `results.md` | Rounds 1–2 |
| `ROUND3.md`, `runs-r3/analysis/r3_tables.md` | Round 3: grep against the candidate's product hooks and MCP |
| `runs-l10/analysis/l10_tables.md` | Memory hook against grep |
| `analysis_prefs/REPORT.md` | Why agents chose grep over XERJ (transcript study) |

**Not in the repository:** the raw transcripts and per-run logs (`runs*/`, `logs*/`, about 480 MB),
the corpora and the node data. They stay on the run host, so the `runs-r3/` and `logs-r3/` pointers in
`ROUND3.md` refer to that copy.

**Paths rewritten:** absolute paths in this copy were changed from the run host's home directory to
`/home/user`. `setup/frozen-qa-run.sha256` hashes the runner as it ran, before later rounds and
this rewrite. `questions.sha256` still verifies.

## Builds

| Name in the tables | Source |
|---|---|
| rc105 | release v1.0.0-rc.105 |
| rc106 | branch `rc106-defaults` |
| cand-* (round 3 and the memory lane) | branch `rc106-candidate` |

The logs name local commits. The xerj-org branches carry the same trees, pushed without
`Co-Authored-By` trailers (AGENTS.md):

| Branch | Local commit (in the logs) | xerj-org commit |
|---|---|---|
| `rc106-candidate` | `d19f9b2f4` | `14fc64dce` |
| `rc106-defaults` | `ea8bcb3f7` | `2975341e6` |

## Round 3 results: prefetch hook against grep

All three agents pooled. Source: `runs-r3/analysis/r3_tables.md`. Δ is per run, with a bootstrap 95% CI.

| Suite | grep correct | prefetch correct | Δ billed input | Δ wall |
|---|---|---|---|---|
| qa: code questions | 93/96 | 96/96 | −32% [−38, −24] | −17% [−23, −10] |
| ref_qa: peer-repo questions | 33/36 | 36/36 | −33% [−41, −17] | −19% [−29, −6] |
| corp_qa: company docs | 84/84 | 84/84 | −15% [−25, −4] | −10% [−18, −2] |
| code_edit2: hard edits | 33/48 | 31/48 | −16% [−27, −6] | −6% [−12, +1] |
| ref_port: port from peer code | 23/24 | 22/24 | −7% [−12, −2] | −1% [−9, +6] |

**Memory.** With the MCP tools named in the prompt (round 3), grep wins: 36/36 vs 35/36 correct,
billed input +35% [+24, +49]. With the memory hook instead (`runs-l10/analysis/l10_tables.md`,
Haiku and Sonnet, Opus not run):
- correct: 47/48 vs grep's 46/48
- billed input: −25% [−35, −13]
- turns: −25% [−34, −15]

**Edit tasks** show no accuracy gain. Prefetch pays where finding the right place is the work.
