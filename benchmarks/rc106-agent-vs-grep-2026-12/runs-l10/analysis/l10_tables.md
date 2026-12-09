| agent | arm | runs | correct | median billed in | mean billed in | billed in / correct | median turns | median wall s | total cost | Δ billed in [95% CI] | sign W/L (p) | Δ turns [95% CI] | Δ wall [95% CI] | Δ acc [95% CI] |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude-haiku | grep | 8 | 22/24 (92%) | 227,214 | 223,194 | 81,161 | 11.0 | 29 | $0.06 |  |  |  |  |  |
| claude-haiku | cand-memory | 8 | 23/24 (96%) | 141,303 | 149,807 | 52,107 | 8.0 | 27 | $0.06 | -33% [-44%, -21%] | 4/0 (0.12) | -31% [-41%, -26%] | -3% [-7%, +3%] | +4 pp [+0, +12] (1↑/0↓) |
| claude-sonnet | grep | 8 | 24/24 (100%) | 129,904 | 134,966 | 44,989 | 6.0 | 19 | $0.71 |  |  |  |  |  |
| claude-sonnet | cand-memory | 8 | 24/24 (100%) | 111,102 | 118,960 | 39,653 | 5.0 | 22 | $0.74 | -12% [-22%, +1%] | 3/1 (0.62) | -14% [-24%, -2%] | +10% [-2%, +19%] | +0 pp [+0, +0] (0↑/0↓) |
| all (pooled) | grep | 16 | 46/48 (96%) | 166,942 | 179,080 | 62,289 | 8.5 | 24 | $0.77 |  |  |  |  |  |
| all (pooled) | cand-memory | 16 | 47/48 (98%) | 132,102 | 134,384 | 45,748 | 6.0 | 24 | $0.80 | -25% [-35%, -13%] | 7/1 (0.07) | -25% [-34%, -15%] | +2% [-4%, +10%] | +2 pp [+0, +6] (1↑/0↓) |

Per session (pooled; sums over runs): billed input | API calls | turns
- grep D: 898,244 | 41 | 43 | tools {'Bash': 9, 'Write': 17, 'Glob': 1}
- grep A: 989,215 | 43 | 43 | tools {'Bash': 8, 'Write': 16, 'Edit': 2, 'Read': 1}
- grep B: 977,821 | 44 | 53 | tools {'Bash': 16, 'Read': 17, 'Glob': 4}
- cand-memory D: 811,317 | 37 | 43 | tools {'Bash': 8, 'Write': 17, 'Glob': 2}
- cand-memory A: 970,640 | 41 | 45 | tools {'Bash': 10, 'Write': 17, 'Edit': 2}
- cand-memory B: 368,180 | 16 | 16 | tools {}

Hook outcomes (all runs with hooks): {'PostToolUse:memory-capture': 36, 'UserPromptSubmit:memory-prefetch': 32, 'UserPromptSubmit:no-memory': 16}
UserPromptSubmit hook latency ms: median 51, p90 162, max 221 (n=48)
