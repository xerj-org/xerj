# Agent gate: does this release save real agents tokens?

A release ships only when this gate shows an **improvement** over the previous
release. rc.105 is why: its compact output was a flag nobody passed, so real
agents never used XERJ and saved nothing (0 of 48 runs used it; −3% billed
input against grep, interval −13% to +11%). A byte count of XERJ's own output
did not show that. Only real agents, set up the way a user sets them up, did.

`agent_gate.py` gives real agents the 16 code questions of the rc.106 study
about a pinned snapshot of this repository, in one project copy per arm:

- `grep`: the agent's own file and search tools.
- each release: the same tools plus only what that release's `xerj autoindex`
  and `xerj init` write. No extra flags and no extra prompt text, so whatever
  is not a default does not count.

```bash
cd scripts/bench/agent-gate
G=/path/with/20GB/gate
python3 agent_gate.py setup  --dir $G --arm rc107=/path/rc107/xerj --arm rc108=/path/rc108/xerj
python3 agent_gate.py run    --dir $G --reps 2 --agents claude:haiku,claude:sonnet,claude:opus
python3 agent_gate.py run    --dir $G --reps 2 --agents agy:gemini-4-neon-medium,opencode:opencode/deepseek-v4.1-flash-free
python3 agent_gate.py judge  --dir $G --batches 4   # then grade judge/batch*.jsonl blind
python3 agent_gate.py report --dir $G --join --new rc108 --prev rc107
```

## Pass rules (`report` exits 1 when one fails)

1. Billed input against grep is lower and the whole 95% interval is below zero.
2. Billed input is lower than the previous release's.
3. No agent tool (Claude Code, agy, OpenCode) uses more than it did on the previous release.
4. Every answer is graded blind, and the share correct is within 2 points of
   grep's and the previous release's. Fewer tokens with worse answers is a loss.
5. At least 2 repeats of every cell.

Billed input is fresh input, cache writes and cache reads together: what the
whole conversation is charged for. Most of it is the number of calls, because
each call sends the conversation again. A page that leaves something out costs
more than it saves when the agent has to ask again.

## Rules for a fair run

- Run the previous release through the same round. Do not reuse old numbers:
  models and agent tools change.
- Let both nodes finish embedding first (`GET /ax-code/_xerj_vectors`).
- Single runs differ by up to 2×. Quote the interval, never one run.
- Tune on the held-out retrieval sets, not on these 16 questions.
- The runs are billed or counted against the account each tool is signed in to
  (about $9 list price per round of 48 Claude Code runs in December 2026).
