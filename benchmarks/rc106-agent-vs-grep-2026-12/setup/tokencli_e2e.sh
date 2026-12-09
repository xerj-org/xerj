#!/bin/bash
# One claude -p run of a token-CLI hook arm (no MCP), same flags as run.sh's claude_common.
#   tokencli_e2e.sh MODE(rewrite|prefetch|prefetch+rewrite|grep) SUITE(code|corp) QID [MODEL]
set -euo pipefail
B=/home/user/ai/xerj/benchmarks/rc106-agent-vs-grep-2026-12
mode=$1 suite=$2 qid=$3 model=${4:-haiku}
if [ "$suite" = code ]; then root=/home/user/ai/xerj-bench-data/corpus/xerj-6dc137b19; qf=$B/questions.jsonl; s=qa
else root=/home/user/ai/xerj-bench-data/corpus/corp-brain-6dc137b19; qf=$B/corp/questions_corp.jsonl; s=corp_qa; fi
out=/home/user/ai/xerj-bench-data/token-cli/e2e; mkdir -p "$out"
name="$model.$mode.$qid.$(date +%H%M%S)"
prompt="${E2E_PROMPT:-$(python3 $B/runlib.py prompt $s "$qf" "$qid" claude-$model grep main)}"
allowed="$(grep -v '^#' $B/setup/hooks/tokencli.allowlist.txt)"
cmd=(/home/user/.local/bin/claude -p --model "$model" --output-format stream-json --verbose --max-budget-usd 0.5
     --setting-sources project --strict-mcp-config --disable-slash-commands --no-session-persistence
     --permission-mode dontAsk --permission-prompts none --mcp-config $B/setup/mcp-empty.json
     --allowedTools "$allowed" --disallowedTools 'WebSearch,WebFetch,Task,Agent,Edit,Write,NotebookEdit')
if [ "$mode" != grep ]; then
  python3 $B/runlib.py hook-settings "$B/setup/hooks/$mode-$suite.settings.json" "$out/$name.settings.json" \
    "$out/$name.hooks.jsonl" "$out/$name.state" >/dev/null
  cmd+=(--settings "$out/$name.settings.json")
fi
cd "$root"
env -i HOME="$HOME" USER="$USER" PATH=/usr/local/bin:/usr/bin:/bin LANG=C.UTF-8 TERM=dumb SHELL=/bin/bash \
  DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 ENABLE_CLAUDEAI_MCP_SERVERS=false \
  CLAUDE_CODE_SKIP_PROMPT_HISTORY=1 "${cmd[@]}" -- "$prompt" > "$out/$name.jsonl" 2> "$out/$name.err" || true
echo "$out/$name.jsonl"
