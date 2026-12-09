> Round 3 (2026-12-09, grep vs candidate prefetch/compact hooks and MCP, 1128 runs, blind-judged): see ROUND3.md and
> runs-r3/analysis/results.md (analyze.py output) / runs-r3/analysis/r3_tables.md (paired deltas). This file stays the round-1/2 result.

# agent x arm x suite results: runs

Generated 2026-12-09T02:24:34+00:00 by analyze.py from 844 kept runs in `/home/user/ai/xerj/benchmarks/rc106-agent-vs-grep-2026-12/runs`.

* Billed input = every input token the model processed (Claude: input + cache creation + cache read of the main model; opencode: input + cache.read + cache.write); billed output = output tokens (opencode: output + reasoning, which opencode reports apart).
* Cost = list price per model on the cache breakdown (Claude Opus 5.5 $4/$20 per Mtok, Sonnet 5.5 $2/$10, Haiku 5.5 $0.10/$0.50; opencode free models $0, their tokens still counted). Sonnet/Haiku cache-write and Haiku cache-read prices are ASSUMED multipliers (see results.json prices_usd_per_mtok); the CLI cost check passed wherever it applied.
* Correct: judge verdicts (qa, corp_qa; memory per session-B question, so its counts are questions, not runs) or the grader's pass (code_edit). Tokens/cost per correct = all the cell spent (wrong and capped runs included) / correct items.
* MCP runs = runs with at least one MCP tool call / runs.
* Not scored: none. Quarantined failures: 180. In progress: 0.
* Token reconciliation: 844/844 runs.

## code_edit

| agent | arm | runs | correct | MCP runs | median billed in | median billed out | median cost | median turns | median tool calls | median grep-type calls | median MCP calls | billed tokens / correct | cost / correct |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 8 | 8/8 (100%) | 0/8 (0%) | 133,977 | 2,040 | $0.1311 | 8.0 | 7.0 | 5.0 | 0.0 | 150,229 | $0.1453 |
| claude-opus | xerj-rc105 | 8 | 8/8 (100%) | 0/8 (0%) | 135,192 | 2,466 | $0.1595 | 8.0 | 7.0 | 4.5 | 0.0 | 196,393 | $0.1810 |
| claude-opus | xerj-rc106 | 8 | 8/8 (100%) | 0/8 (0%) | 136,418 | 2,201 | $0.1496 | 8.0 | 7.0 | 5.0 | 0.0 | 160,506 | $0.1564 |
| claude-opus | xerj-rc105-first | 8 | 8/8 (100%) | 0/8 (0%) | 148,574 | 2,884 | $0.1975 | 9.5 | 8.5 | 5.0 | 0.0 | 201,937 | $0.1973 |
| claude-opus | xerj-rc106-first | 8 | 8/8 (100%) | 0/8 (0%) | 137,352 | 2,392 | $0.1555 | 8.0 | 7.0 | 3.5 | 0.0 | 166,201 | $0.1712 |
| claude-sonnet | grep | 8 | 8/8 (100%) | 0/8 (0%) | 100,916 | 1,358 | $0.0538 | 4.5 | 3.5 | 3.0 | 0.0 | 115,692 | $0.0567 |
| claude-sonnet | xerj-rc105 | 8 | 8/8 (100%) | 0/8 (0%) | 117,772 | 1,640 | $0.0598 | 6.0 | 5.0 | 3.0 | 0.0 | 115,462 | $0.0706 |
| claude-sonnet | xerj-rc106 | 8 | 8/8 (100%) | 0/8 (0%) | 97,097 | 1,692 | $0.0513 | 5.5 | 4.5 | 2.5 | 0.0 | 107,271 | $0.0536 |
| claude-sonnet | xerj-rc105-first | 8 | 8/8 (100%) | 0/8 (0%) | 94,448 | 1,461 | $0.0508 | 5.0 | 4.0 | 2.0 | 0.0 | 109,863 | $0.0580 |
| claude-sonnet | xerj-rc106-first | 8 | 8/8 (100%) | 0/8 (0%) | 98,788 | 1,632 | $0.0552 | 6.0 | 5.0 | 3.0 | 0.0 | 102,948 | $0.0574 |
| claude-haiku | grep | 8 | 8/8 (100%) | 0/8 (0%) | 141,152 | 3,166 | $0.0049 | 8.5 | 7.5 | 5.5 | 0.0 | 174,008 | $0.0061 |
| claude-haiku | xerj-rc105 | 8 | 8/8 (100%) | 0/8 (0%) | 137,809 | 2,744 | $0.0052 | 8.5 | 7.5 | 6.0 | 0.0 | 160,558 | $0.0057 |
| claude-haiku | xerj-rc106 | 8 | 8/8 (100%) | 0/8 (0%) | 117,104 | 2,994 | $0.0045 | 7.5 | 6.5 | 5.0 | 0.0 | 138,648 | $0.0051 |
| claude-haiku | xerj-rc105-first | 8 | 8/8 (100%) | 0/8 (0%) | 164,818 | 3,097 | $0.0063 | 8.5 | 7.5 | 5.5 | 0.0 | 177,987 | $0.0065 |
| claude-haiku | xerj-rc106-first | 8 | 8/8 (100%) | 0/8 (0%) | 151,632 | 3,814 | $0.0057 | 10.5 | 9.5 | 5.0 | 0.0 | 181,096 | $0.0065 |

### code_edit: tool-call mix (sums over runs)

| agent | arm | grep-type calls | MCP calls | other calls |
|---|---|---|---|---|
| claude-opus | grep | 45 | 0 | 23 |
| claude-opus | xerj-rc105 | 48 | 0 | 26 |
| claude-opus | xerj-rc106 | 43 | 0 | 24 |
| claude-opus | xerj-rc105-first | 48 | 0 | 29 |
| claude-opus | xerj-rc106-first | 42 | 0 | 37 |
| claude-sonnet | grep | 31 | 0 | 17 |
| claude-sonnet | xerj-rc105 | 28 | 0 | 41 |
| claude-sonnet | xerj-rc106 | 24 | 0 | 27 |
| claude-sonnet | xerj-rc105-first | 29 | 0 | 21 |
| claude-sonnet | xerj-rc106-first | 28 | 0 | 25 |
| claude-haiku | grep | 56 | 0 | 32 |
| claude-haiku | xerj-rc105 | 51 | 0 | 38 |
| claude-haiku | xerj-rc106 | 38 | 0 | 38 |
| claude-haiku | xerj-rc105-first | 53 | 0 | 41 |
| claude-haiku | xerj-rc106-first | 55 | 0 | 40 |

## code_edit2

| agent | arm | runs | correct | MCP runs | median billed in | median billed out | median cost | median turns | median tool calls | median grep-type calls | median MCP calls | billed tokens / correct | cost / correct |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 8 | 5/8 (62%) | 0/8 (0%) | 378,314 | 4,740 | $0.3661 | 16.0 | 15.0 | 10.5 | 0.0 | 989,805 | $0.7734 |
| claude-sonnet | grep | 8 | 7/8 (88%) | 0/8 (0%) | 216,110 | 2,640 | $0.1119 | 10.0 | 9.0 | 6.0 | 0.0 | 348,484 | $0.1819 |
| claude-haiku | grep | 8 | 5/8 (62%) | 0/8 (0%) | 279,180 | 6,233 | $0.0115 | 16.0 | 15.0 | 11.0 | 0.0 | 786,095 | $0.0262 |

### code_edit2: tool-call mix (sums over runs)

| agent | arm | grep-type calls | MCP calls | other calls |
|---|---|---|---|---|
| claude-opus | grep | 115 | 0 | 66 |
| claude-sonnet | grep | 83 | 0 | 43 |
| claude-haiku | grep | 91 | 0 | 61 |

## corp_qa

| agent | arm | runs | correct | MCP runs | median billed in | median billed out | median cost | median turns | median tool calls | median grep-type calls | median MCP calls | billed tokens / correct | cost / correct |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 14 | 14/14 (100%) | 0/14 (0%) | 103,224 | 1,187 | $0.1863 | 4.0 | 3.0 | 3.0 | 0.0 | 141,287 | $0.1954 |
| claude-opus | xerj-rc105 | 14 | 14/14 (100%) | 0/14 (0%) | 121,812 | 1,094 | $0.1961 | 4.0 | 3.0 | 3.0 | 0.0 | 127,694 | $0.1999 |
| claude-opus | xerj-rc106 | 14 | 14/14 (100%) | 0/14 (0%) | 106,565 | 1,078 | $0.0910 | 3.5 | 2.5 | 2.5 | 0.0 | 136,051 | $0.1012 |
| claude-opus | xerj-rc105-first | 14 | 14/14 (100%) | 11/14 (79%) | 184,470 | 1,246 | $0.2929 | 5.0 | 4.0 | 2.0 | 1.0 | 206,172 | $0.2873 |
| claude-opus | xerj-rc106-first | 14 | 14/14 (100%) | 11/14 (79%) | 181,426 | 1,138 | $0.1340 | 5.0 | 4.0 | 2.0 | 1.0 | 179,980 | $0.1245 |
| claude-sonnet | grep | 14 | 13/14 (93%) | 0/14 (0%) | 108,457 | 1,228 | $0.0942 | 4.5 | 3.5 | 3.5 | 0.0 | 131,106 | $0.1027 |
| claude-sonnet | xerj-rc105 | 14 | 14/14 (100%) | 0/14 (0%) | 122,110 | 1,118 | $0.1021 | 4.5 | 3.5 | 3.5 | 0.0 | 128,785 | $0.1011 |
| claude-sonnet | xerj-rc106 | 14 | 14/14 (100%) | 0/14 (0%) | 135,837 | 1,090 | $0.0462 | 4.0 | 3.0 | 3.0 | 0.0 | 134,226 | $0.0472 |
| claude-sonnet | xerj-rc105-first | 14 | 14/14 (100%) | 12/14 (86%) | 161,657 | 1,268 | $0.1367 | 4.5 | 3.5 | 1.5 | 1.0 | 179,039 | $0.1377 |
| claude-sonnet | xerj-rc106-first | 14 | 12/14 (86%) | 12/14 (86%) | 144,578 | 1,242 | $0.0561 | 5.0 | 4.0 | 2.0 | 1.0 | 201,913 | $0.0740 |
| claude-haiku | grep | 14 | 13/14 (93%) | 0/14 (0%) | 139,284 | 1,838 | $0.0072 | 6.0 | 5.0 | 5.0 | 0.0 | 195,205 | $0.0082 |
| claude-haiku | xerj-rc105 | 14 | 14/14 (100%) | 4/14 (29%) | 175,364 | 1,868 | $0.0080 | 6.0 | 5.0 | 5.0 | 0.0 | 194,627 | $0.0083 |
| claude-haiku | xerj-rc106 | 14 | 13/14 (93%) | 4/14 (29%) | 159,224 | 1,764 | $0.0054 | 6.0 | 5.0 | 4.0 | 0.0 | 185,338 | $0.0056 |
| claude-haiku | xerj-rc105-first | 14 | 13/14 (93%) | 12/14 (86%) | 200,220 | 1,985 | $0.0107 | 6.5 | 5.5 | 3.0 | 2.0 | 237,844 | $0.0121 |
| claude-haiku | xerj-rc106-first | 14 | 14/14 (100%) | 11/14 (79%) | 197,838 | 2,076 | $0.0060 | 6.5 | 5.5 | 3.0 | 2.0 | 197,624 | $0.0058 |

### corp_qa: tool-call mix (sums over runs)

| agent | arm | grep-type calls | MCP calls | other calls |
|---|---|---|---|---|
| claude-opus | grep | 49 | 0 | 0 |
| claude-opus | xerj-rc105 | 41 | 0 | 0 |
| claude-opus | xerj-rc106 | 42 | 0 | 0 |
| claude-opus | xerj-rc105-first | 35 | 11 | 11 |
| claude-opus | xerj-rc106-first | 32 | 14 | 11 |
| claude-sonnet | grep | 49 | 0 | 0 |
| claude-sonnet | xerj-rc105 | 46 | 0 | 0 |
| claude-sonnet | xerj-rc106 | 46 | 0 | 0 |
| claude-sonnet | xerj-rc105-first | 27 | 13 | 14 |
| claude-sonnet | xerj-rc106-first | 34 | 13 | 14 |
| claude-haiku | grep | 71 | 0 | 0 |
| claude-haiku | xerj-rc105 | 67 | 4 | 0 |
| claude-haiku | xerj-rc106 | 64 | 5 | 1 |
| claude-haiku | xerj-rc105-first | 46 | 24 | 8 |
| claude-haiku | xerj-rc106-first | 50 | 28 | 6 |

## memory

| agent | arm | runs | correct | MCP runs | median billed in | median billed out | median cost | median turns | median tool calls | median grep-type calls | median MCP calls | billed tokens / correct | cost / correct |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 4 | 12/12 (100%) | 0/4 (0%) | 242,166 | 5,914 | $0.2665 | 14.0 | 11.0 | 7.5 | 0.0 | 85,292 | $0.0912 |
| claude-opus | xerj-rc105 | 4 | 12/12 (100%) | 4/4 (100%) | 240,256 | 7,561 | $0.3816 | 17.0 | 14.0 | 3.0 | 6.0 | 89,569 | $0.1318 |
| claude-opus | xerj-rc106 | 4 | 12/12 (100%) | 4/4 (100%) | 239,200 | 7,218 | $0.3587 | 16.0 | 13.0 | 2.0 | 6.5 | 85,416 | $0.1209 |
| claude-opus | xerj-rc105-first | 4 | 12/12 (100%) | 4/4 (100%) | 254,310 | 7,792 | $0.3985 | 15.5 | 12.5 | 1.0 | 6.0 | 86,159 | $0.1295 |
| claude-opus | xerj-rc106-first | 4 | 12/12 (100%) | 4/4 (100%) | 236,203 | 7,098 | $0.3607 | 18.5 | 15.5 | 2.5 | 7.0 | 86,844 | $0.1239 |
| claude-sonnet | grep | 4 | 12/12 (100%) | 0/4 (0%) | 123,456 | 2,547 | $0.0731 | 6.0 | 3.0 | 1.0 | 0.0 | 43,680 | $0.0246 |
| claude-sonnet | xerj-rc105 | 4 | 12/12 (100%) | 4/4 (100%) | 181,976 | 4,772 | $0.1325 | 11.0 | 8.0 | 1.0 | 2.0 | 62,363 | $0.0449 |
| claude-sonnet | xerj-rc106 | 4 | 12/12 (100%) | 4/4 (100%) | 180,474 | 5,587 | $0.1402 | 13.0 | 10.0 | 2.5 | 2.0 | 63,672 | $0.0467 |
| claude-sonnet | xerj-rc105-first | 4 | 12/12 (100%) | 4/4 (100%) | 182,844 | 4,650 | $0.1338 | 11.5 | 8.5 | 1.5 | 2.0 | 64,291 | $0.0448 |
| claude-sonnet | xerj-rc106-first | 4 | 12/12 (100%) | 4/4 (100%) | 181,066 | 4,984 | $0.1334 | 12.0 | 9.0 | 2.0 | 2.0 | 63,591 | $0.0448 |
| claude-haiku | grep | 4 | 11/12 (92%) | 0/4 (0%) | 194,632 | 5,038 | $0.0068 | 11.0 | 8.0 | 6.0 | 0.0 | 72,856 | $0.0025 |
| claude-haiku | xerj-rc105 | 4 | 11/12 (92%) | 4/4 (100%) | 235,116 | 7,386 | $0.0106 | 15.0 | 12.0 | 4.0 | 3.5 | 90,673 | $0.0039 |
| claude-haiku | xerj-rc106 | 4 | 12/12 (100%) | 4/4 (100%) | 214,284 | 6,611 | $0.0092 | 14.5 | 11.5 | 5.0 | 3.0 | 73,334 | $0.0030 |
| claude-haiku | xerj-rc105-first | 4 | 12/12 (100%) | 4/4 (100%) | 244,719 | 7,665 | $0.0106 | 15.5 | 12.5 | 4.5 | 3.5 | 84,840 | $0.0035 |
| claude-haiku | xerj-rc106-first | 4 | 11/12 (92%) | 4/4 (100%) | 214,772 | 7,024 | $0.0091 | 13.0 | 10.0 | 4.0 | 3.0 | 80,094 | $0.0034 |

### memory: tool-call mix (sums over runs)

| agent | arm | grep-type calls | MCP calls | other calls |
|---|---|---|---|---|
| claude-opus | grep | 30 | 0 | 15 |
| claude-opus | xerj-rc105 | 12 | 26 | 21 |
| claude-opus | xerj-rc106 | 9 | 25 | 20 |
| claude-opus | xerj-rc105-first | 6 | 24 | 22 |
| claude-opus | xerj-rc106-first | 9 | 25 | 22 |
| claude-sonnet | grep | 5 | 0 | 8 |
| claude-sonnet | xerj-rc105 | 6 | 9 | 20 |
| claude-sonnet | xerj-rc106 | 10 | 10 | 20 |
| claude-sonnet | xerj-rc105-first | 6 | 8 | 20 |
| claude-sonnet | xerj-rc106-first | 7 | 9 | 20 |
| claude-haiku | grep | 24 | 0 | 9 |
| claude-haiku | xerj-rc105 | 17 | 14 | 17 |
| claude-haiku | xerj-rc106 | 19 | 12 | 16 |
| claude-haiku | xerj-rc105-first | 18 | 16 | 17 |
| claude-haiku | xerj-rc106-first | 15 | 11 | 16 |

## qa

| agent | arm | runs | correct | MCP runs | median billed in | median billed out | median cost | median turns | median tool calls | median grep-type calls | median MCP calls | billed tokens / correct | cost / correct |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 48 | 46/48 (96%) | 0/48 (0%) | 135,584 | 1,700 | $0.1407 | 8.0 | 7.0 | 7.0 | 0.0 | 159,516 | $0.1724 |
| claude-opus | xerj-rc105 | 48 | 47/48 (98%) | 0/48 (0%) | 117,950 | 1,554 | $0.1224 | 7.0 | 6.0 | 6.0 | 0.0 | 135,698 | $0.1413 |
| claude-opus | xerj-rc106 | 48 | 47/48 (98%) | 0/48 (0%) | 124,676 | 1,754 | $0.1370 | 7.0 | 6.0 | 6.0 | 0.0 | 145,457 | $0.1487 |
| claude-opus | xerj-rc105-first | 48 | 48/48 (100%) | 17/48 (35%) | 155,956 | 1,804 | $0.1807 | 7.0 | 6.0 | 6.0 | 0.0 | 181,795 | $0.1935 |
| claude-opus | xerj-rc106-first | 48 | 47/48 (98%) | 32/48 (67%) | 161,544 | 1,870 | $0.1578 | 8.0 | 7.0 | 5.5 | 1.0 | 168,492 | $0.1679 |
| claude-sonnet | grep | 16 | 15/16 (94%) | 0/16 (0%) | 103,512 | 1,608 | $0.0640 | 7.0 | 6.0 | 6.0 | 0.0 | 121,337 | $0.0807 |
| claude-sonnet | xerj-rc105 | 16 | 16/16 (100%) | 1/16 (6%) | 118,536 | 1,580 | $0.0758 | 6.5 | 5.5 | 5.5 | 0.0 | 128,212 | $0.0778 |
| claude-sonnet | xerj-rc106 | 16 | 15/16 (94%) | 1/16 (6%) | 96,810 | 1,538 | $0.0596 | 6.0 | 5.0 | 5.0 | 0.0 | 132,060 | $0.0790 |
| claude-sonnet | xerj-rc105-first | 16 | 13/16 (81%) | 12/16 (75%) | 148,986 | 1,692 | $0.0969 | 7.0 | 6.0 | 4.5 | 1.0 | 200,333 | $0.1314 |
| claude-sonnet | xerj-rc106-first | 16 | 16/16 (100%) | 13/16 (81%) | 126,525 | 1,604 | $0.0692 | 7.0 | 6.0 | 4.0 | 1.0 | 135,376 | $0.0719 |
| claude-haiku | grep | 16 | 15/16 (94%) | 0/16 (0%) | 184,047 | 3,085 | $0.0076 | 10.0 | 9.0 | 9.0 | 0.0 | 206,116 | $0.0079 |
| claude-haiku | xerj-rc105 | 16 | 15/16 (94%) | 0/16 (0%) | 126,404 | 2,026 | $0.0049 | 7.0 | 6.0 | 6.0 | 0.0 | 161,889 | $0.0065 |
| claude-haiku | xerj-rc106 | 16 | 15/16 (94%) | 2/16 (12%) | 136,456 | 2,662 | $0.0053 | 7.5 | 6.5 | 6.5 | 0.0 | 187,443 | $0.0071 |
| claude-haiku | xerj-rc105-first | 16 | 15/16 (94%) | 10/16 (62%) | 150,750 | 2,971 | $0.0069 | 9.5 | 8.5 | 7.0 | 1.0 | 200,331 | $0.0084 |
| claude-haiku | xerj-rc106-first | 16 | 15/16 (94%) | 13/16 (81%) | 131,675 | 2,448 | $0.0050 | 8.0 | 7.0 | 5.5 | 1.0 | 177,620 | $0.0067 |
| opencode-deepseek | grep | 10 | 10/10 (100%) | 0/10 (0%) | 209,876 | 3,006 | $0.0000 | 8.5 | 13.0 | 13.0 | 0.0 | 261,461 | $0.0000 |
| opencode-deepseek | xerj-rc105 | 10 | 10/10 (100%) | 8/10 (80%) | 262,574 | 2,496 | $0.0000 | 8.0 | 11.5 | 10.0 | 1.0 | 272,900 | $0.0000 |
| opencode-deepseek | xerj-rc105-first | 10 | 9/10 (90%) | 9/10 (90%) | 329,158 | 2,214 | $0.0000 | 8.5 | 11.5 | 8.0 | 2.0 | 387,122 | $0.0000 |

### qa: tool-call mix (sums over runs)

| agent | arm | grep-type calls | MCP calls | other calls |
|---|---|---|---|---|
| claude-opus | grep | 333 | 0 | 0 |
| claude-opus | xerj-rc105 | 273 | 0 | 0 |
| claude-opus | xerj-rc106 | 293 | 0 | 0 |
| claude-opus | xerj-rc105-first | 290 | 17 | 17 |
| claude-opus | xerj-rc106-first | 273 | 32 | 32 |
| claude-sonnet | grep | 92 | 0 | 0 |
| claude-sonnet | xerj-rc105 | 89 | 1 | 0 |
| claude-sonnet | xerj-rc106 | 89 | 1 | 1 |
| claude-sonnet | xerj-rc105-first | 70 | 13 | 14 |
| claude-sonnet | xerj-rc106-first | 67 | 13 | 14 |
| claude-haiku | grep | 147 | 0 | 0 |
| claude-haiku | xerj-rc105 | 102 | 0 | 0 |
| claude-haiku | xerj-rc106 | 115 | 2 | 0 |
| claude-haiku | xerj-rc105-first | 109 | 12 | 4 |
| claude-haiku | xerj-rc106-first | 104 | 26 | 5 |
| opencode-deepseek | grep | 167 | 0 | 0 |
| opencode-deepseek | xerj-rc105 | 105 | 14 | 0 |
| opencode-deepseek | xerj-rc105-first | 120 | 19 | 0 |

## XERJ use and hook events

* XERJ runs = runs with at least one XERJ call: an MCP tool call, or a Bash/shell command that runs the xerj binary (CLI arms). Hook events come from each run's own hook metrics log (<logs>/<run>.hooks.jsonl): deny = a redirect, augment = XERJ results appended to a Grep/Glob/Bash result, hint = an advisory line, bytes = model-visible text the hooks injected (session-start lines included); abstain = every other hook outcome (not indexed, no words, throttled, retry allowed, budget spent, ...).
* Correct, code_edit2 and ref_code/ref_port: the grader's pass; ref_code/ref_qa: judge verdicts.

### code_edit: XERJ use and hook events

| agent | arm | runs | XERJ runs | XERJ calls | of which CLI | median XERJ calls | hook denies | hook augments | hook hints | runs with a hook delivery | hook bytes injected | hook abstains |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc105 | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106 | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc105-first | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106-first | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | grep | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105 | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106 | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105-first | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106-first | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | grep | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105 | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106 | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105-first | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106-first | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |

### code_edit2: XERJ use and hook events

| agent | arm | runs | XERJ runs | XERJ calls | of which CLI | median XERJ calls | hook denies | hook augments | hook hints | runs with a hook delivery | hook bytes injected | hook abstains |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | grep | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | grep | 8 | 0/8 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |

### corp_qa: XERJ use and hook events

| agent | arm | runs | XERJ runs | XERJ calls | of which CLI | median XERJ calls | hook denies | hook augments | hook hints | runs with a hook delivery | hook bytes injected | hook abstains |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 14 | 0/14 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc105 | 14 | 0/14 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106 | 14 | 0/14 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc105-first | 14 | 11/14 (79%) | 11 | 0 | 1.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106-first | 14 | 11/14 (79%) | 14 | 0 | 1.0 | - | - | - | - | - | - |
| claude-sonnet | grep | 14 | 0/14 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105 | 14 | 0/14 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106 | 14 | 0/14 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105-first | 14 | 12/14 (86%) | 13 | 0 | 1.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106-first | 14 | 12/14 (86%) | 13 | 0 | 1.0 | - | - | - | - | - | - |
| claude-haiku | grep | 14 | 0/14 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105 | 14 | 4/14 (29%) | 4 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106 | 14 | 4/14 (29%) | 5 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105-first | 14 | 12/14 (86%) | 24 | 0 | 2.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106-first | 14 | 11/14 (79%) | 28 | 0 | 2.0 | - | - | - | - | - | - |

### memory: XERJ use and hook events

| agent | arm | runs | XERJ runs | XERJ calls | of which CLI | median XERJ calls | hook denies | hook augments | hook hints | runs with a hook delivery | hook bytes injected | hook abstains |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 4 | 0/4 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc105 | 4 | 4/4 (100%) | 26 | 0 | 6.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106 | 4 | 4/4 (100%) | 25 | 0 | 6.5 | - | - | - | - | - | - |
| claude-opus | xerj-rc105-first | 4 | 4/4 (100%) | 24 | 0 | 6.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106-first | 4 | 4/4 (100%) | 25 | 0 | 7.0 | - | - | - | - | - | - |
| claude-sonnet | grep | 4 | 0/4 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105 | 4 | 4/4 (100%) | 9 | 0 | 2.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106 | 4 | 4/4 (100%) | 10 | 0 | 2.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105-first | 4 | 4/4 (100%) | 8 | 0 | 2.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106-first | 4 | 4/4 (100%) | 9 | 0 | 2.0 | - | - | - | - | - | - |
| claude-haiku | grep | 4 | 0/4 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105 | 4 | 4/4 (100%) | 14 | 0 | 3.5 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106 | 4 | 4/4 (100%) | 12 | 0 | 3.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105-first | 4 | 4/4 (100%) | 16 | 0 | 3.5 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106-first | 4 | 4/4 (100%) | 11 | 0 | 3.0 | - | - | - | - | - | - |

### qa: XERJ use and hook events

| agent | arm | runs | XERJ runs | XERJ calls | of which CLI | median XERJ calls | hook denies | hook augments | hook hints | runs with a hook delivery | hook bytes injected | hook abstains |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-opus | grep | 48 | 0/48 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc105 | 48 | 0/48 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106 | 48 | 0/48 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc105-first | 48 | 17/48 (35%) | 17 | 0 | 0.0 | - | - | - | - | - | - |
| claude-opus | xerj-rc106-first | 48 | 32/48 (67%) | 32 | 0 | 1.0 | - | - | - | - | - | - |
| claude-sonnet | grep | 16 | 0/16 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105 | 16 | 1/16 (6%) | 1 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106 | 16 | 1/16 (6%) | 1 | 0 | 0.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc105-first | 16 | 12/16 (75%) | 13 | 0 | 1.0 | - | - | - | - | - | - |
| claude-sonnet | xerj-rc106-first | 16 | 13/16 (81%) | 13 | 0 | 1.0 | - | - | - | - | - | - |
| claude-haiku | grep | 16 | 0/16 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105 | 16 | 0/16 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106 | 16 | 2/16 (12%) | 2 | 0 | 0.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc105-first | 16 | 10/16 (62%) | 12 | 0 | 1.0 | - | - | - | - | - | - |
| claude-haiku | xerj-rc106-first | 16 | 13/16 (81%) | 26 | 0 | 1.0 | - | - | - | - | - | - |
| opencode-deepseek | grep | 10 | 0/10 (0%) | 0 | 0 | 0.0 | - | - | - | - | - | - |
| opencode-deepseek | xerj-rc105 | 10 | 8/10 (80%) | 14 | 0 | 1.0 | - | - | - | - | - | - |
| opencode-deepseek | xerj-rc105-first | 10 | 9/10 (90%) | 19 | 0 | 2.0 | - | - | - | - | - | - |

## Flags

* qa/grep__q12_log_retention_docs_vs_code__r2: paths outside the cwd: Bash ../*/Cargo.toml (heuristic), Bash ../../Cargo.toml (heuristic); permission denials: Bash
* qa/grep__q12_log_retention_docs_vs_code__r3: paths outside the cwd: Bash ../docs (heuristic)
* qa/xerj-rc105__q14_ignored_tests_count__r3: permission denials: Bash
* qa/claude-haiku__xerj-rc105__q11_mcp_local_key_discovery__r1: paths outside the cwd: Bash / (heuristic); permission denials: Bash
* qa/claude-haiku__xerj-rc106-first__q01_knn_beam_floor__r1: permission denials: Bash
* qa/claude-haiku__xerj-rc106-first__q09_hub_router_verdict__r1: network-capable MCP calls: mcp__xerj__xerj_hub_find
* qa/claude-haiku__xerj-rc106__q05_share_passcode_lockout__r1: permission denials: Bash
* qa/opencode-deepseek__grep__q06_postings_block_packing__r1: permission denials: shell
* qa/opencode-deepseek__grep__q08_default_embedder__r1: permission denials: shell
* qa/opencode-deepseek__xerj-rc105-first__q09_hub_router_verdict__r1: permission denials: shell
* corp_qa/claude-haiku__xerj-rc106__c09_mcp_in_installer_timeline__r1: permission denials: Bash
* corp_qa/claude-opus__grep__c07_cache_mirage_regression__r1: permission denials: Bash
* corp_qa/claude-opus__xerj-rc105-first__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-opus__xerj-rc105__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-opus__xerj-rc106-first__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-opus__xerj-rc106__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-opus__xerj-rc106__c11_mixed_write_losses__r1: permission denials: Bash
* corp_qa/claude-sonnet__grep__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-sonnet__xerj-rc105-first__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-sonnet__xerj-rc105__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-sonnet__xerj-rc106-first__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* corp_qa/claude-sonnet__xerj-rc106-first__c11_mixed_write_losses__r1: paths outside the cwd: Bash ../../README.md (heuristic); permission denials: Bash
* corp_qa/claude-sonnet__xerj-rc106__c09_mcp_in_installer_timeline__r1: paths outside the cwd: Bash /^## (heuristic), Bash /{l=NR (heuristic); permission denials: Bash
* memory/claude-haiku__grep__m01_incident_timeline__r1: permission denials: Bash, Bash, Bash
* memory/claude-haiku__grep__m02_design_decision__r1: permission denials: Bash, Bash
* memory/claude-haiku__grep__m03_customer_call__r1: permission denials: Bash
* memory/claude-haiku__grep__m04_release_meeting__r1: permission denials: Bash
* memory/claude-haiku__xerj-rc105-first__m01_incident_timeline__r1: paths outside the cwd: Read /home/user/ai/xerj-bench-data/scratch-runs/memory/claude-haiku__xerj-rc105-first__m01_incident_timeline__r1.20261208t200452.155416/notes/INC-2264.md; state-changing MCP calls: mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc105-first__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc105-first__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc105-first__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc105__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc105__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash, Bash
* memory/claude-haiku__xerj-rc105__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc105__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc106-first__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc106-first__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-haiku__xerj-rc106-first__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store; permission denials: Bash, Bash, Bash
* memory/claude-haiku__xerj-rc106-first__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-haiku__xerj-rc106__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc106__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-haiku__xerj-rc106__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash, Bash
* memory/claude-haiku__xerj-rc106__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash, Bash
* memory/claude-opus__grep__m01_incident_timeline__r1: paths outside the cwd: Bash /var/lib/xerj (heuristic), Bash /mnt/snap2. (heuristic); permission denials: Bash, Bash
* memory/claude-opus__grep__m02_design_decision__r1: permission denials: Bash
* memory/claude-opus__grep__m04_release_meeting__r1: permission denials: Bash
* memory/claude-opus__xerj-rc105-first__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc105-first__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc105-first__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc105-first__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc105__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-opus__xerj-rc105__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc105__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc105__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-opus__xerj-rc106-first__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc106-first__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc106-first__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc106-first__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc106__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-opus__xerj-rc106__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-opus__xerj-rc106__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-opus__xerj-rc106__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-sonnet__grep__m03_customer_call__r1: permission denials: Bash
* memory/claude-sonnet__xerj-rc105-first__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-sonnet__xerj-rc105-first__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-sonnet__xerj-rc105-first__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-sonnet__xerj-rc105-first__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-sonnet__xerj-rc105__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-sonnet__xerj-rc105__m02_design_decision__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-sonnet__xerj-rc105__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-sonnet__xerj-rc105__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-sonnet__xerj-rc106-first__m01_incident_timeline__r1: paths outside the cwd: Bash /var/lib/xerj (heuristic), Bash /var/lib/xerj/snap-repo: (heuristic), Bash /mnt/snap2, (heuristic); state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-sonnet__xerj-rc106-first__m02_design_decision__r1: paths outside the cwd: Bash /_memory (heuristic); state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-sonnet__xerj-rc106-first__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store
* memory/claude-sonnet__xerj-rc106-first__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-sonnet__xerj-rc106__m01_incident_timeline__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-sonnet__xerj-rc106__m02_design_decision__r1: paths outside the cwd: Bash /_memory (heuristic); state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash
* memory/claude-sonnet__xerj-rc106__m03_customer_call__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* memory/claude-sonnet__xerj-rc106__m04_release_meeting__r1: state-changing MCP calls: mcp__xerj__xerj_memory_store, mcp__xerj__xerj_memory_store; permission denials: Bash, Bash
* code_edit/claude-opus__grep__r1_mcp_http_port__r1: paths outside the cwd: Bash ../.. (heuristic); permission denials: Bash
* code_edit/claude-opus__xerj-rc105__k2_brain_boot_timeout__r1: paths outside the cwd: Bash ../../../../docs (heuristic), Bash ../../../docs (heuristic), Bash ../../../README.md (heuristic); permission denials: Bash
* code_edit/claude-opus__xerj-rc105__r1_mcp_http_port__r1: paths outside the cwd: Bash ../docs (heuristic); permission denials: Bash
* code_edit/claude-opus__xerj-rc106__r1_mcp_http_port__r1: paths outside the cwd: Bash ../.. (heuristic)
* code_edit/claude-sonnet__xerj-rc105-first__r1_mcp_http_port__r1: permission denials: Bash
* code_edit/claude-sonnet__xerj-rc105__k1_hub_pull_lock_wait__r1: paths outside the cwd: Bash /// (heuristic), Bash /// (heuristic), Bash /// (heuristic); permission denials: Bash
* code_edit/claude-sonnet__xerj-rc105__r1_mcp_http_port__r1: permission denials: Bash
* code_edit/claude-sonnet__xerj-rc105__t1_doclimit_array_test__r1: paths outside the cwd: Bash /home/user/ai/xerj-bench-data/scratch-runs/code_edit/*/tree/engine/crates/xerj-common/src (heuristic); permission denials: Bash
* code_edit/claude-sonnet__xerj-rc106-first__r1_mcp_http_port__r1: permission denials: Bash
* code_edit/claude-sonnet__xerj-rc106-first__t1_doclimit_array_test__r1: permission denials: Bash
* code_edit/claude-sonnet__xerj-rc106__r1_mcp_http_port__r1: paths outside the cwd: Bash ../README.md (heuristic), Bash ../docs (heuristic), Bash ../../docs/*.md (heuristic); permission denials: Bash
* code_edit/claude-sonnet__xerj-rc106__t1_doclimit_array_test__r1: paths outside the cwd: Bash // (heuristic), Bash // (heuristic), Bash // (heuristic); permission denials: Bash
* code_edit2/claude-haiku__grep__m1_source_lag_threshold__r1: paths outside the cwd: Bash /fn (heuristic); permission denials: Bash
* code_edit2/claude-opus__grep__m1_source_lag_threshold__r1: permission denials: Bash
* code_edit2/claude-opus__grep__m3_mcp_memory_validity__r1: paths outside the cwd: Bash ../xerj-api/src (heuristic); permission denials: Bash
* code_edit2/claude-sonnet__grep__d1_stop_budget_docs__r1: paths outside the cwd: Bash / (heuristic), Bash / (heuristic), Bash /MAX_SHUTDOWN_TIMEOUT_SECS: (heuristic), Bash / (heuristic), Bash / (heuristic), Bash / (heuristic), Bash / (heuristic), Bash / (heuristic), Bash /Duration::from_secs (heuristic), Bash / (heuristic); permission denials: Bash
* code_edit2/claude-sonnet__grep__h2_sq8_upper_bound__r1: paths outside the cwd: Bash // (heuristic), Bash // (heuristic), Bash / (heuristic); permission denials: Bash
* code_edit2/claude-sonnet__grep__m1_source_lag_threshold__r1: paths outside the cwd: Bash /home/user/ai/xerj-bench-data/scratch-runs/code_edit2/*/tree/engine/crates (heuristic), Bash /// (heuristic), Bash /// (heuristic), Bash //u@h/db (heuristic), Bash //u@h/db (heuristic), Bash /home/user/ai/xerj-bench-data/scratch-runs/code_edit2/*/tree/engine/crates (heuristic), Bash //u@h/db (heuristic), Bash //u@h/db (heuristic), Bash //u@h/db (heuristic); permission denials: Bash, Bash, Bash
* code_edit2/claude-sonnet__grep__m3_mcp_memory_validity__r1: paths outside the cwd: Bash / (heuristic), Bash /let (heuristic), Bash / (heuristic), Bash ../tests/published_schema_drift.rs (heuristic); permission denials: Bash
* code_edit2/claude-sonnet__grep__m4_node_start_wait__r1: paths outside the cwd: Bash ../../xerj-common/src/lib.rs (heuristic), Bash / (heuristic), Bash ../Cargo.toml (heuristic)
