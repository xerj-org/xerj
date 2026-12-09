#!/usr/bin/env bash
# round 3 block C: arm 4 (cand-mcp-named) + memory (grep vs cand-mcp-named) + opus arm 4 on qa/corp_qa
cd "$(dirname "$0")/../.."
export DENY_FEEDBACK_TOOLS=1 REF_PORT_CARGO=1 PARALLEL=4 RUNS_DIR=$PWD/runs-r3 LOGS_DIR=$PWD/logs-r3
python3 -I setup/r3/prefetch_probe.py warm setup/r3/prefetch_warm3.jsonl > /dev/null 2>&1
REPEATS=2 ./run.sh --agent claude-haiku,claude-sonnet --arm cand-mcp-named --suite qa,corp_qa,code_edit2,ref_code --q all
REPEATS=1 ./run.sh --agent claude-haiku,claude-sonnet,claude-opus --arm grep,cand-mcp-named --suite memory --q all
REPEATS=1 ./run.sh --agent claude-opus --arm cand-mcp-named --suite qa,corp_qa --q all
echo BLOCKC-END
