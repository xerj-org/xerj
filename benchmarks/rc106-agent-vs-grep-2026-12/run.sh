#!/usr/bin/env bash
# run.sh -- agent-vs-grep benchmark runner: AGENT x ARM x SUITE.
#
#   ./run.sh --agent <list|all> --arm <list|all> --suite <list|all> --q <ids|all>
#   ./run.sh <arm|all|a,b> <qid|all|q1,q2>     legacy form = --agent claude-opus --suite qa
#   ./run.sh --print-commands                  append the exact command lines for every
#                                              agent x arm x suite to setup/command_lines.txt
#                                              (dated section) and print them
#   ./run.sh --print-prompts                   print one example prompt per suite x new arm
#
# Agents (all = the five, in this order):
#   claude-opus | claude-sonnet | claude-haiku   Claude Code headless: claude -p --model opus|sonnet|haiku,
#                    --max-budget-usd 2 | 1 | 0.5 per run (one claude binary, pinned per RUNS_DIR)
#   opencode-deepseek (alias: opencode)           opencode run --standalone --format json,
#                    model $OC_MODEL_DEEPSEEK (default opencode/deepseek-v4.1-flash-free)
#   opencode-nemotron                             model $OC_MODEL_NEMOTRON (default opencode/nemotron-3.5-super-vl-free)
# Arms (all = the eleven below; base = the first five; new = the six added 2026-12-08):
#   grep        file/search tools only (no MCP server)
#   xerj-rc105  the same tools + every tool of the MCP server "xerj" (setup/mcp-rc105.json)
#   xerj-rc106  the same tools + every tool of the MCP server "xerj" (setup/mcp-rc106.json)
#   xerj-rc105-first, xerj-rc106-first   same tools and MCP config as xerj-rc105/-rc106; the
#               prompt's XERJ paragraph says to search with the XERJ tools and read/confirm with
#               the file tools (the neutral arms keep the pre-registered wording; memory: the
#               scenario's xerj texts for both)
#   xerj-rc106-named     MCP rc106; the XERJ paragraph names xerj_search/xerj_def and the ToolSearch
#               line that loads them (Claude Code defers MCP tool schemas); opencode: names
#               xerj_xerj_search/xerj_xerj_def (no ToolSearch there)
#   xerj-rc106-hint | xerj-rc106-augment | xerj-rc106-redirect   MCP rc106 with the neutral paragraph
#               of xerj-rc106, plus the XERJ Claude Code hooks of that mode (claude --settings, a
#               per-run copy of setup/hooks/<mode>-<code|corp>.settings.json; Claude agents only)
#   xerj-rc106-cli       no MCP server (setup/mcp-empty.json); Bash(<XERJ_CLI>:*) allowed; the
#               paragraph gives the `xerj search` / `xerj def` command lines
#   xerj-rc106-cli-redirect  the CLI arm plus setup/hooks/redirect-<code|corp>-cli.settings.json
#   grep-fable-prefetch  (added 2026-12-08, not in "all") the grep arm exactly (same prompt, same
#               tools, no MCP server) plus one UserPromptSubmit hook
#               (setup/hooks/fable-prefetch-<code|corp>.settings.json -> fable-prefetch-hook.cjs) that
#               runs the question through `xerj mcp` xerj_search once and injects the reply as
#               additionalContext
#   Round 3 (added 2026-12-09, not in "all"; `--arm r3` = grep,cand-prefetch,cand-prefetch-compact):
#   cand-prefetch          the grep arm exactly (prompt, tools, no MCP) plus the PRODUCT hook
#               (packaging/npm/xerj lib/hook.cjs of rc106-candidate, pinned in setup/hooks/r3/, sha256 in
#               setup/hooks/r3/PINNED.sha256) in mode prefetch: UserPromptSubmit runs `xerj prefetch`
#               (candidate binary, node $CAND_URL) and injects the block as additionalContext
#               (setup/hooks/cand-prefetch-<code|corp>.settings.json, written by the package's own
#               `hooks install --dry-run --no-session-start`)
#   cand-prefetch-compact  the same plus mode compact (PostToolUse Grep -> `xerj rg --keep-top 3`)
#   cand-mcp-named         MCP server of the candidate (setup/mcp-cand.json), the xerj-rc106-named
#               prompt paragraph, plus the prefetch,compact hooks (cand-named-<code|corp>.settings.json)
#   Round-3 hook arms in edit suites wrap the hook in setup/hooks/r3/hookcwd-r3.cjs (timeout 5.5 s,
#   Grep path kept on the live scratch tree) instead of hookcwd.cjs. With DENY_FEEDBACK_TOOLS=1 their
#   hook commands also get XERJ_DISABLE_FEEDBACK=true. memory: cand-prefetch* are not run (the notes
#   dir is not indexed, the product hook abstains, so the arm equals grep); cand-mcp-named runs memory
#   (its hooks abstain there; the MCP memory tools are the treatment).
#   Lane 10 (added 2026-12-09, memory suite only):
#   cand-memory            the grep arm exactly (prompt byte for byte, tools, no MCP) plus the product
#               hook of branch rc106-memory (pinned in setup/hooks/l10/, sha256 in setup/hooks/l10/PINNED.sha256)
#               in mode prefetch,compact,memory --memory-dir . (cwd = the notes dir): PostToolUse
#               Write/Edit/MultiEdit stores each note file in /_memory/<ns of the notes dir> on node $L10_URL,
#               UserPromptSubmit injects `xerj prefetch --memory <ns>` (setup/hooks/cand-memory.settings.json,
#               written by that branch's `hooks install --dry-run --no-session-start`)
#   REF_PORT_CARGO=1 (default 0): ref_port records of EVERY arm get Bash(cargo test|build|check:*)
#   allowed, ~/.cargo/bin on the child PATH, a Read deny on the benchmark dir (graders, hidden
#   tests, references) and REF_PORT_RULES_CARGO in place of REF_PORT_RULES (runlib.py). 0 = as before.
#   Hook settings per suite: qa, code_edit, code_edit2, ref_code -> *-code* (ref_code: --prefix
#   replaced by the record's prefix); corp_qa -> *-corp*. Each run gets its own copy
#   (<logs>/<run>.settings.json) whose hook metrics go to <logs>/<run>.hooks.jsonl and whose
#   hook state is a per-run scratch dir; edit suites wrap the hook in hookcwd.cjs, which maps
#   the scratch tree to the indexed master (else the hook abstains: no catalog root covers it).
#   Skipped combinations (printed, not run): hook arms x opencode agents (hooks are Claude
#   Code only); CLI and hook arms x memory (the notes dir is not indexed, so hooks abstain,
#   and the CLI has no memory surface); xerj-rc106-named x opencode x memory (identical to
#   xerj-rc106 there).
#   (opencode arms get a per-run opencode config translated from the same setup/mcp-*.json)
# Suites (all = qa corp_qa memory code_edit, plus code_edit2 and ref_code when their files exist):
#   qa         $QUESTIONS (default ./questions.jsonl); cwd = the code corpus (read-only)
#   corp_qa    $CORP_QUESTIONS (default ./corp/questions_corp.jsonl); cwd = the corp-brain corpus
#              (read-only); xerj arms: same node, prompt names the index prefix `corp`
#   memory     $MEMORY_SCENARIOS (default ./corp/memory_scenarios.jsonl); per scenario up to three
#              sequential processes in one fresh notes dir (= cwd, writable by both arms):
#              distractor session A (if the scenario has one), session A, session B. xerj arms
#              get the namespace <run id>-<scenario namespace>, fresh per run
#   code_edit  $CODE_EDIT_TASKS (default ./code_edit/tasks.jsonl; plant/grader paths relative to BENCH); per run the code corpus is
#              copied to $SCRATCH_ROOT/code_edit/<run>.<ts>/tree, the task's plant applied with
#              patch -p1, Edit/Write allowed; afterwards the grader runs on the tree and its JSON
#              is kept as <run>.grade.json, plus <run>.diff (diff -ruN vs the master corpus) and
#              <run>.agent.diff (vs the planted tree before the run); the copy is then deleted.
#              The xerj index is the pre-run master index.
#   code_edit2 $CODE_EDIT2_TASKS (default ./code_edit2/tasks.jsonl): same schema and handling as code_edit
#   ref_code   $REF_CODE_TASKS (default ./ref_code/tasks.jsonl). Per record `kind`: ref_qa = judged
#              like qa, cwd = the record's `workspace` (read-only, fingerprinted); ref_port = graded
#              like code_edit on a per-run scratch copy of `workspace` (diffs vs the workspace).
#              Optional: prefix (XERJ index prefix, default ref), context, add_dirs (claude
#              --add-dir / opencode external_directory), index_root (hook cwd for ref_port),
#              allowed_paths, plant. Schema: runlib.py, comment above REF_RULES.
#
# Output (resumable: a non-empty transcript is skipped):
#   agent claude-opus, suite qa:  RUNS_DIR/<arm>__<qid>__r<rep>.jsonl, LOGS_DIR/<same>.*  (the
#                                 original layout, so earlier runs resume)
#   everything else:              RUNS_DIR/<suite>/<agent>__<arm>__<qid>__r<rep>.jsonl,
#                                 LOGS_DIR/<suite>/<same>.{err,prompt.txt,meta.json}
#   memory: <run>.jsonl is session B; <run>.sessA.jsonl and <run>.sessD.jsonl (distractor) sit
#           next to it; the notes dir is archived to LOGS_DIR/memory/<run>.notes.tar.gz
#   opencode: the per-run config is kept as LOGS_DIR/.../<run>.opencode.json
#
# Environment:
#   REPEATS=3  PARALLEL=3  RUN_TIMEOUT=1800 (s, then SIGINT, SIGKILL 60 s later)
#   GRADER_TIMEOUT=3600 (code_edit grader: python3 -s <grader> <tree>, runner's own env, cargo on PATH)
#   RUNS_DIR=./runs  LOGS_DIR=./logs  SCRATCH_ROOT=/home/user/ai/xerj-bench-data/scratch-runs
#   QUESTIONS CORP_QUESTIONS MEMORY_SCENARIOS CODE_EDIT_TASKS   suite files (read at run time; each
#              must match its sha256 lock: FILE.sha256, or a sha256sum line in a *.sha256 of its
#              directory; ALLOW_UNLOCKED=1 skips that for throwaway runs)
#   CLAUDE_BIN  default: pinned in RUNS_DIR/.claude_pin, else `command -v claude` resolved
#   OPENCODE_BIN=/home/user/.opencode/bin/opencode (pinned with its version in RUNS_DIR/.opencode_pin)
#   OC_MAX_STEPS=80    opencode agent step cap (opencode has no dollar budget; free models)
#   OC_CODEMODE=0      1 = expose MCP tools through opencode Code Mode (its default) instead of directly
#   DENY_FEEDBACK_TOOLS=0  1 = deny xerj_field_report and xerj_corpus_feedback (they send data to
#                      xerj.org / hub.xerj.org) for every agent and every MCP arm, and on the
#                      CLI arms the `xerj feedback` / `xerj hub feedback` commands (claude:
#                      --disallowedTools Bash patterns; opencode: a shell deny rule); default:
#                      product as shipped
#   XERJ_CLI=/home/user/ai/xerj-bench-data/bin/rc106/xerj  XERJ_CLI_URL=http://127.0.0.1:19206  (CLI arms)
#   HOOK_NODE=/home/user/ai/xerj-bench-data/node/current/bin/node (must be the node the settings name)
#   DRY_RUN=1          print the job order and skip/run decisions, start nothing
#
# Order: per repeat r, suite, and i-th question, the agent x arm combinations are rotated
# by (i + r - 1), so every combination takes every slot. A transcript lands in RUNS_DIR only
# on a real outcome with the arm's tool surface (claude: from the init event; opencode: exit 0,
# a final step_finish, no error event; the xerj MCP connection of opencode arms is checked once
# per invocation by a preflight that starts an isolated opencode server with the run config);
# anything else goes to <dir>/failed/ and is retried on the next invocation.
# Nothing here summarises a run: analyze.py works from the raw transcripts.
set -uo pipefail

BENCH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CORPUS=/home/user/ai/xerj-bench-data/corpus/xerj-6dc137b19
CORP_CORPUS=/home/user/ai/xerj-bench-data/corpus/corp-brain-6dc137b19
REPEATS="${REPEATS:-3}"
PARALLEL="${PARALLEL:-3}"
QUESTIONS="$(realpath -m "${QUESTIONS:-$BENCH/questions.jsonl}")"
CORP_QUESTIONS="$(realpath -m "${CORP_QUESTIONS:-$BENCH/corp/questions_corp.jsonl}")"
MEMORY_SCENARIOS="$(realpath -m "${MEMORY_SCENARIOS:-$BENCH/corp/memory_scenarios.jsonl}")"
CODE_EDIT_TASKS="$(realpath -m "${CODE_EDIT_TASKS:-$BENCH/code_edit/tasks.jsonl}")"
CODE_EDIT2_TASKS="$(realpath -m "${CODE_EDIT2_TASKS:-$BENCH/code_edit2/tasks.jsonl}")"
REF_CODE_TASKS="$(realpath -m "${REF_CODE_TASKS:-$BENCH/ref_code/tasks.jsonl}")"
RUNS_DIR="$(realpath -m "${RUNS_DIR:-$BENCH/runs}")"
LOGS_DIR="$(realpath -m "${LOGS_DIR:-$BENCH/logs}")"
SCRATCH_ROOT="$(realpath -m "${SCRATCH_ROOT:-/home/user/ai/xerj-bench-data/scratch-runs}")"
RUN_TIMEOUT="${RUN_TIMEOUT:-1800}"
GRADER_TIMEOUT="${GRADER_TIMEOUT:-3600}"   # graders may run cargo (runner env, not env -i)
DRY_RUN="${DRY_RUN:-0}"
OPENCODE_BIN="${OPENCODE_BIN:-/home/user/.opencode/bin/opencode}"
OC_MODEL_DEEPSEEK="${OC_MODEL_DEEPSEEK:-opencode/deepseek-v4.1-flash-free}"
OC_MODEL_NEMOTRON="${OC_MODEL_NEMOTRON:-opencode/nemotron-3.5-super-vl-free}"
OC_RG="${OC_RG:-$HOME/.cache/opencode/bin/rg}"
export OC_MAX_STEPS="${OC_MAX_STEPS:-80}" OC_CODEMODE="${OC_CODEMODE:-0}"
# 1 = deny the two MCP tools that send data off the machine (xerj_field_report POSTs to
# xerj.org or opens a GitHub PR; xerj_corpus_feedback POSTs to hub.xerj.org). Default 0:
# the product as shipped (analyze.py flags every such call).
export DENY_FEEDBACK_TOOLS="${DENY_FEEDBACK_TOOLS:-0}"
export XERJ_CLI="${XERJ_CLI:-/home/user/ai/xerj-bench-data/bin/rc106/xerj}"
export XERJ_CLI_URL="${XERJ_CLI_URL:-http://127.0.0.1:19206}"
HOOK_NODE="${HOOK_NODE:-/home/user/ai/xerj-bench-data/node/current/bin/node}"
CAND_URL="${CAND_URL:-http://127.0.0.1:19260}"   # round-3 candidate node (cand-* arms)
export REF_PORT_CARGO="${REF_PORT_CARGO:-0}"
R3_ARMS=(cand-prefetch cand-prefetch-compact cand-mcp-named)
L10_ARMS=(cand-memory)   # lane 10: memory suite only
L10_URL="${L10_URL:-http://127.0.0.1:19500}"
R3_ADAPTER="$BENCH/setup/hooks/r3/hookcwd-r3.cjs"
HOOKS_DIR="$BENCH/setup/hooks"
HOOK_ADAPTER="$BENCH/hookcwd.cjs"
LIB=(python3 -I "$BENCH/runlib.py")
ALL_AGENTS=(claude-opus claude-sonnet claude-haiku opencode-deepseek opencode-nemotron)
BASE_ARMS=(grep xerj-rc105 xerj-rc106 xerj-rc105-first xerj-rc106-first)
NEW_ARMS=(xerj-rc106-named xerj-rc106-hint xerj-rc106-augment xerj-rc106-redirect xerj-rc106-cli xerj-rc106-cli-redirect)
ALL_ARMS=("${BASE_ARMS[@]}" "${NEW_ARMS[@]}")
is_r3 () { has "$1" "${R3_ARMS[@]}"; }
is_l10 () { has "$1" "${L10_ARMS[@]}"; }
ALL_SUITES=(qa corp_qa memory code_edit code_edit2 ref_code)
DEFAULT_SUITES=(qa corp_qa memory code_edit)   # `--suite all` adds code_edit2/ref_code when present

GREP_TOOLS='Grep,Glob,Read,Bash(rg:*),Bash(grep:*),Bash(sed:*),Bash(find:*),Bash(wc:*),Bash(head:*),Bash(tail:*),Bash(cat:*),Bash(ls:*)'
# "mcp__xerj" allows every tool of the server named "xerj" (Claude Code permission
# docs: `mcp__puppeteer` matches any tool provided by the puppeteer server).
XERJ_TOOLS="$GREP_TOOLS,mcp__xerj"
# CLI arms: the binary by absolute path (it is not on the runner PATH, so Bash(xerj:*) would
# never match). The feedback subcommands are denied when DENY_FEEDBACK_TOOLS=1 (deny rules
# win over allow rules). Prefix forms only: a wildcard such as `xerj *feedback*` would also
# deny `xerj search 'feedback ...'`. Not caught: a global flag before the subcommand.
CLI_TOOLS="$GREP_TOOLS,Bash($XERJ_CLI:*)"
CLI_FEEDBACK_DENY="Bash($XERJ_CLI feedback:*),Bash($XERJ_CLI hub feedback:*)"
# "Task" is the subagent tool's former name; the current name is "Agent". Both are
# listed so subagents stay off whichever name this Claude Code version uses.
DISALLOWED='WebSearch,WebFetch,Task,Agent,Edit,Write,NotebookEdit'
DISALLOWED_EDIT='WebSearch,WebFetch,Task,Agent,NotebookEdit'   # code_edit, memory: Edit/Write allowed

# Claude flags shared by every arm. Isolation from this machine's personal setup:
#   --setting-sources project   no user settings (model, defaultMode bypassPermissions,
#                               enabled plugins); the corpora have no project/local
#                               settings, CLAUDE.md or .mcp.json
#   --strict-mcp-config         only the servers in --mcp-config
#   --disable-slash-commands    no skills or commands (user and claude.ai-synced skills)
#   --no-session-persistence    no session files written under ~/.claude/projects
#   --permission-mode dontAsk   anything not pre-approved by --allowedTools is denied,
#                               whatever defaultMode a settings file carries
#   --permission-prompts none   nobody answers prompts in an unattended run; removes
#                               tools that wait on a person (AskUserQuestion)
# (--bare would also skip hooks/CLAUDE.md/memory, but it never reads OAuth
#  credentials, and this machine authenticates with a claude.ai login.)
claude_common () {   # agent -> COMMON array
  local model budget
  case "$1" in
    claude-opus)   model=opus;   budget=2 ;;
    claude-sonnet) model=sonnet; budget=1 ;;
    claude-haiku)  model=haiku;  budget=0.5 ;;
  esac
  COMMON=(-p --model "$model" --output-format stream-json --verbose --max-budget-usd "$budget"
          --setting-sources project --strict-mcp-config --disable-slash-commands
          --no-session-persistence --permission-mode dontAsk --permission-prompts none)
}

# Child environment: built from scratch (env -i) so nothing leaks in from the
# shell or agent session that launches the runner (CLAUDECODE, CLAUDE_CODE_*,
# CLAUDE_EFFORT, CLAUDE_CODE_EFFORT_LEVEL, XERJ_*, ...).
child_env () {
  CHILD_ENV=(
    "HOME=$HOME" "USER=${USER:-$(id -un)}" "LOGNAME=${LOGNAME:-${USER:-$(id -un)}}"
    "PATH=/usr/local/bin:/usr/bin:/bin" "LANG=${LANG:-C.UTF-8}" "TERM=dumb" "SHELL=/bin/bash"
    "DISABLE_AUTOUPDATER=1"              # keep one Claude Code version for the whole matrix
    "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1"  # no auto-memory load or write
    "ENABLE_CLAUDEAI_MCP_SERVERS=false"  # no claude.ai connectors from the account
    "CLAUDE_CODE_SKIP_PROMPT_HISTORY=1"  # no prompt history written
  )
  PROXY_ENV=()
  local v
  for v in HTTPS_PROXY https_proxy HTTP_PROXY http_proxy NO_PROXY no_proxy ALL_PROXY all_proxy \
           SSL_CERT_FILE SSL_CERT_DIR NODE_EXTRA_CA_CERTS; do
    [ -n "${!v:-}" ] && PROXY_ENV+=("$v=${!v}")
  done
  CHILD_ENV+=("${PROXY_ENV[@]}")
}

# opencode child environment: a per-run HOME and XDG tree (config, data = its session
# database, state, cache) so neither the user's opencode config/auth/sessions nor
# ~/.claude are read, and nothing is written outside the run dir (except /tmp/opencode).
#   --standalone                     private server; without it `opencode run` attaches to the
#                                    user's background service (and its config)
#   OPENCODE_CONFIG                  the per-run config file (permissions, MCP, steps)
#   OPENCODE_DISABLE_PROJECT_CONFIG  no opencode.json / AGENTS.md from the cwd or its parents
#                                    (verified: an AGENTS.md codeword in the cwd is not seen)
#   OPENCODE_DISABLE_CLAUDE_CODE     no ~/.claude/CLAUDE.md, no Claude Code skills
#   OPENCODE_DISABLE_AUTOUPDATE, OPENCODE_DISABLE_FILEWATCHER
oc_env () {   # ocdir -> OC_ENV array
  local d="$1"
  OC_ENV=("HOME=$d/home" "USER=${USER:-$(id -un)}" "LOGNAME=${LOGNAME:-${USER:-$(id -un)}}"
          "PATH=/usr/local/bin:/usr/bin:/bin" "LANG=${LANG:-C.UTF-8}" "TERM=dumb" "SHELL=/bin/bash"
          "XDG_CONFIG_HOME=$d/cfg" "XDG_DATA_HOME=$d/data" "XDG_STATE_HOME=$d/state" "XDG_CACHE_HOME=$d/cache"
          "OPENCODE_CONFIG=$d/opencode.json" "OPENCODE_DISABLE_PROJECT_CONFIG=1" "OPENCODE_DISABLE_CLAUDE_CODE=1"
          "OPENCODE_DISABLE_AUTOUPDATE=1" "OPENCODE_DISABLE_FILEWATCHER=1" "${PROXY_ENV[@]}")
}

ADD_DIRS=(); HOOK_META=(); RI_ADD=(); PERM_SUITE=""; HOOK_PREFIX=""; HOOK_MAP_TO=""; HOOK_SETTINGS=""; HOOK_STATE=""; HOOK_TEMPLATE=""
die () { echo "run.sh: ERROR: $*" >&2; exit 2; }
is_oc () { [[ "$1" == opencode-* ]]; }
has () { local x="$1"; shift; local e; for e in "$@"; do [ "$e" = "$x" ] && return 0; done; return 1; }

oc_model () { case "$1" in opencode-deepseek) echo "$OC_MODEL_DEEPSEEK" ;; opencode-nemotron) echo "$OC_MODEL_NEMOTRON" ;; esac; }

arm_config () {   # arm -> path of its MCP config
  case "$1" in
    grep|xerj-rc106-cli|xerj-rc106-cli-redirect|grep-fable-prefetch|cand-prefetch|cand-prefetch-compact|cand-memory) echo "$BENCH/setup/mcp-empty.json" ;;
    cand-mcp-named) echo "$BENCH/setup/mcp-cand.json" ;;
    xerj-rc105|xerj-rc105-first) echo "$BENCH/setup/mcp-rc105.json" ;;
    xerj-rc106|xerj-rc106-first|xerj-rc106-named|xerj-rc106-hint|xerj-rc106-augment|xerj-rc106-redirect)
      echo "$BENCH/setup/mcp-rc106.json" ;;
    *) return 1 ;;
  esac
}
arm_mcp () { case "$1" in grep|xerj-rc106-cli|xerj-rc106-cli-redirect|grep-fable-prefetch|cand-prefetch|cand-prefetch-compact|cand-memory) return 1 ;; *) return 0 ;; esac; }
arm_cli () { case "$1" in xerj-rc106-cli|xerj-rc106-cli-redirect) return 0 ;; *) return 1 ;; esac; }
arm_hook_mode () {   # arm -> hint|augment|redirect, or nothing
  case "$1" in xerj-rc106-hint) echo hint ;; xerj-rc106-augment) echo augment ;;
               xerj-rc106-redirect|xerj-rc106-cli-redirect) echo redirect ;;
               grep-fable-prefetch) echo fable-prefetch ;;
               cand-prefetch) echo cand-prefetch ;; cand-prefetch-compact) echo cand-prefetch-compact ;;
               cand-mcp-named) echo cand-named ;; cand-memory) echo cand-memory ;; esac
}
hook_template () {   # arm suite -> setup/hooks settings file of this arm for this suite
  local mode kind
  mode="$(arm_hook_mode "$1")"; [ -n "$mode" ] || return 1
  is_l10 "$1" && { echo "$HOOKS_DIR/$mode.settings.json"; return 0; }   # lane 10: one template (memory suite only)
  case "$2" in corp_qa) kind=corp ;; *) kind=code ;; esac
  is_r3 "$1" && [ "$2" = memory ] && kind=corp   # round 3: memory -> corp (the hook abstains there anyway)
  echo "$HOOKS_DIR/$mode-$kind$(arm_cli "$1" && echo -cli).settings.json"
}
combo_skip () {   # agent arm suite -> reason on stdout if this combination is not run
  if [ -n "$(arm_hook_mode "$2")" ] && is_oc "$1"; then echo "hooks are Claude Code only"; return; fi
  if is_l10 "$2"; then [ "$3" = memory ] || echo "lane-10 arm: memory suite only"; return; fi
  if [ "$3" = memory ] && [ "$2" = cand-mcp-named ]; then return; fi   # round 3: runs memory (MCP memory tools)
  if [ "$3" = memory ] && is_r3 "$2"; then
    echo "memory: the notes dir is not indexed, the product hook abstains (not-indexed), so the arm equals grep"; return; fi
  if [ "$3" = memory ] && { arm_cli "$2" || [ -n "$(arm_hook_mode "$2")" ]; }; then
    echo "memory: the notes dir is not indexed (hooks abstain) and the CLI has no memory surface"; return; fi
  if [ "$3" = memory ] && [ "$2" = xerj-rc106-named ] && is_oc "$1"; then
    echo "identical to xerj-rc106 for opencode on memory (no ToolSearch)"; return; fi
}

arm_tools () {
  if [ "$1" = grep ] || [ "$1" = grep-fable-prefetch ] || [ "$1" = cand-prefetch ] || [ "$1" = cand-prefetch-compact ] || is_l10 "$1"; then echo "$GREP_TOOLS"; elif arm_cli "$1"; then echo "$CLI_TOOLS"; else echo "$XERJ_TOOLS"; fi
}

suite_file () {
  case "$1" in qa) echo "$QUESTIONS" ;; corp_qa) echo "$CORP_QUESTIONS" ;;
               memory) echo "$MEMORY_SCENARIOS" ;; code_edit) echo "$CODE_EDIT_TASKS" ;;
               code_edit2) echo "$CODE_EDIT2_TASKS" ;; ref_code) echo "$REF_CODE_TASKS" ;; esac
}
suite_corpus () { case "$1" in corp_qa) echo "$CORP_CORPUS" ;; *) echo "$CORPUS" ;; esac; }
fp_file () { case "$1" in corp_qa) echo "$BENCH/setup/corpus-corp.fingerprint" ;; *) echo "$BENCH/setup/corpus.fingerprint" ;; esac; }

run_name () {   # agent arm qid rep suite
  if [ "$1" = claude-opus ] && [ "$5" = qa ]; then echo "${2}__${3}__r${4}"; else echo "${1}__${2}__${3}__r${4}"; fi
}
run_sub () { if [ "$1" = claude-opus ] && [ "$2" = qa ]; then echo ""; else echo "/$2"; fi; }   # agent suite

preflight_arm () {   # fail before any agent call if an arm cannot run
  local arm="$1" cfg
  cfg="$(arm_config "$arm")" || die "unknown arm '$arm' (arms: ${ALL_ARMS[*]}, or all)"
  [ -f "$cfg" ] || die "arm $arm: MCP config $cfg is missing. Write it before running this arm (expected shape: {\"mcpServers\":{\"xerj\":{\"command\":\"/abs/path/xerj\",\"args\":[\"mcp\"],\"env\":{\"XERJ_URL\":\"http://127.0.0.1:<es-port>\",\"XERJ_NO_AUTOSTART\":\"1\"}}}})."
  local usesmcp=mcp; arm_mcp "$arm" || usesmcp=nomcp
  python3 -I - "$arm" "$cfg" "$usesmcp" <<'PY' || exit 2
import json, os, subprocess, sys, urllib.request
arm, cfg = sys.argv[1], sys.argv[2]
def bad(msg):
    print(f"run.sh: ERROR: arm {arm}: {cfg}: {msg}", file=sys.stderr); sys.exit(2)
try:
    servers = json.load(open(cfg))["mcpServers"]
except Exception as e:
    bad(f"not a valid MCP config ({e})")
if sys.argv[3] == "nomcp":   # grep and the CLI arms
    if servers:
        bad(f"the {arm} arm must have an EMPTY server list")
    sys.exit(0)
if list(servers) != ["xerj"]:
    bad(f"expected exactly one server named 'xerj' (the allow rule is mcp__xerj), got {list(servers)}")
s = servers["xerj"]
cmd = s.get("command", "")
if not (os.path.isabs(cmd) and os.access(cmd, os.X_OK)):
    bad(f"command {cmd!r} is not an absolute path to an executable")
if s.get("args") != ["mcp"]:
    bad(f"args must be [\"mcp\"], got {s.get('args')}")
env = s.get("env", {})
if env.get("XERJ_NO_AUTOSTART") != "1":
    bad("env.XERJ_NO_AUTOSTART must be \"1\" (the MCP server must never start a node)")
if "XERJ_DISABLE_FEEDBACK" in env:
    bad("env.XERJ_DISABLE_FEEDBACK is set; the benchmark measures the product as shipped")
url = env.get("XERJ_URL")
if not url:
    bad("env.XERJ_URL is missing")
try:
    req = urllib.request.Request(url.rstrip("/") + "/")
    if env.get("XERJ_AUTH"):
        req.add_header("Authorization", env["XERJ_AUTH"])
    with urllib.request.urlopen(req, timeout=5) as r:
        r.read()
except Exception as e:
    bad(f"node at XERJ_URL={url} does not answer ({e}); start it first")
try:
    v = subprocess.run([cmd, "--version"], capture_output=True, text=True, timeout=20).stdout.strip()
except Exception as e:
    v = f"? ({e})"
print(f"preflight: arm {arm}: server xerj -> {cmd} ({v}), node {url} answers", file=sys.stderr)
PY
  if arm_cli "$arm"; then
    [ -x "$XERJ_CLI" ] || die "arm $arm: XERJ_CLI=$XERJ_CLI is not executable"
    curl -sf -o /dev/null --max-time 5 "$XERJ_CLI_URL/" || die "arm $arm: node at XERJ_CLI_URL=$XERJ_CLI_URL does not answer; start it first"
    echo "preflight: arm $arm: CLI $XERJ_CLI ($("$XERJ_CLI" --version 2>/dev/null)), node $XERJ_CLI_URL answers" >&2
  fi
  if [ -n "$(arm_hook_mode "$arm")" ]; then
    local t sfx
    [ -x "$HOOK_NODE" ] || die "arm $arm: HOOK_NODE=$HOOK_NODE is not executable"
    [ -f "$HOOKS_DIR/hook.cjs" ] || die "arm $arm: $HOOKS_DIR/hook.cjs is missing"
    [ -f "$HOOK_ADAPTER" ] || die "arm $arm: hook cwd adapter $HOOK_ADAPTER is missing"
    for sfx in qa corp_qa; do
      t="$(hook_template "$arm" "$sfx")"
      [ -f "$t" ] || die "arm $arm: hook settings $t are missing (setup/hooks/gen.py writes them)"
      grep -qF "$HOOK_NODE" "$t" || die "arm $arm: $t does not run hooks with HOOK_NODE=$HOOK_NODE"
      "${LIB[@]}" hook-settings "$t" /dev/null /dev/null /dev/null || die "arm $arm: $t has an unexpected shape"
    done
    if is_r3 "$arm"; then
      [ -f "$R3_ADAPTER" ] || die "arm $arm: round-3 hook cwd adapter $R3_ADAPTER is missing"
      [ -f "$HOOKS_DIR/r3/xerj-hooks/hook.cjs" ] || die "arm $arm: pinned product hook $HOOKS_DIR/r3/xerj-hooks/hook.cjs is missing"
      (cd "$HOOKS_DIR" && sha256sum --quiet -c <(grep -E '  (r3/|cand-)' r3/PINNED.sha256)) || die "arm $arm: pinned hook files differ from setup/hooks/r3/PINNED.sha256"
      curl -sf -o /dev/null --max-time 5 "$CAND_URL/" || die "arm $arm: candidate node $CAND_URL does not answer"
    fi
    if is_l10 "$arm"; then
      [ -f "$HOOKS_DIR/l10/xerj-hooks/hook.cjs" ] || die "arm $arm: pinned lane-10 hook $HOOKS_DIR/l10/xerj-hooks/hook.cjs is missing"
      (cd "$HOOKS_DIR" && sha256sum --quiet -c <(grep -E '  (l10/|cand-memory)' l10/PINNED.sha256)) || die "arm $arm: pinned hook files differ from setup/hooks/l10/PINNED.sha256"
      curl -sf -o /dev/null --max-time 5 "$L10_URL/" || die "arm $arm: lane-10 node $L10_URL does not answer"
    fi
    echo "preflight: arm $arm: hooks $(arm_hook_mode "$arm") ($(hook_template "$arm" qa), $(hook_template "$arm" corp_qa)), node $HOOK_NODE" >&2
  fi
}

preflight_corp_index () {   # arm [prefix]: the node must hold non-empty <prefix>-* indices (default corp)
  local arm="$1"
  [ "$arm" = grep ] && return 0
  local purl="$XERJ_CLI_URL"; is_r3 "$arm" && purl="$CAND_URL"   # round 3: the hooks query the candidate node
  python3 -I - "$arm" "$(arm_config "$arm")" "${2:-corp}" "$purl" <<'PY' || exit 2
import json, sys, urllib.request
arm, cfg, pfx = sys.argv[1], sys.argv[2], sys.argv[3]
servers = json.load(open(cfg))["mcpServers"]
env = servers["xerj"].get("env", {}) if servers else {"XERJ_URL": sys.argv[4]}   # CLI arms
url = env["XERJ_URL"].rstrip("/") + f"/_cat/indices/{pfx}-*?format=json&h=index,docs.count"
req = urllib.request.Request(url)
if env.get("XERJ_AUTH"):
    req.add_header("Authorization", env["XERJ_AUTH"])
try:
    rows = json.load(urllib.request.urlopen(req, timeout=10))
except Exception as e:
    sys.exit(f"run.sh: ERROR: arm {arm}: cannot list {pfx}-* indices ({e}); index the corpus with --prefix {pfx} first")
docs = sum(int(r.get("docs.count") or 0) for r in rows)
if not rows or docs == 0:
    sys.exit(f"run.sh: ERROR: arm {arm}: node has no non-empty {pfx}-* index ({len(rows)} indices, {docs} docs); "
             f"run `xerj autoindex <corpus> --prefix {pfx}` against it first")
print(f"preflight: arm {arm}: {len(rows)} {pfx}-* indices, {docs} docs", file=sys.stderr)
PY
}

oc_prepare_dir () {   # ocdir arm suite [extra readable dirs...]: per-run HOME/XDG tree + config
  local d="$1" arm="$2" suite="$3"; shift 3
  mkdir -p "$d/home" "$d/cfg" "$d/data" "$d/state" "$d/cache/opencode/bin"
  # opencode downloads ripgrep into its cache on first use; seed it so no run downloads
  [ -x "$OC_RG" ] && cp "$OC_RG" "$d/cache/opencode/bin/rg"
  "${LIB[@]}" oc-config "$(arm_config "$arm")" "$suite" "$d" "$d/opencode.json" "$arm" "$@" || return 1
  oc_env "$d"
}

oc_reap () {   # kill anything still running with this run's XDG tree (opencode server, MCP child)
  local d="$1" p
  for p in /proc/[0-9]*; do
    grep -qzx "XDG_DATA_HOME=$d/data" "$p/environ" 2>/dev/null && kill -9 "${p#/proc/}" 2>/dev/null
  done
  return 0
}

preflight_oc_agent () {   # agent: the model must be listed by an isolated opencode
  local agent="$1" d m
  m="$(oc_model "$agent")"
  d="$(mktemp -d "$SCRATCH_ROOT/opencode/preflight.XXXXXX")"
  oc_prepare_dir "$d" grep qa || die "opencode config generation failed"
  if ! (cd "$d" && timeout 120 env -i "${OC_ENV[@]}" "$OPENCODE_BIN" models --standalone 2>&1) | grep -qx "$m"; then
    oc_reap "$d"; rm -rf "$d"; die "agent $agent: model $m is not listed by an isolated \`opencode models --standalone\`"
  fi
  oc_reap "$d"; rm -rf "$d"
  echo "preflight: agent $agent: $OPENCODE_BIN ($OPENCODE_VERSION) lists $m" >&2
}

preflight_oc_mcp () {   # arm: start an isolated opencode server with the run config, open a
                        # session, require the xerj server to report connected
  local arm="$1" d port pw out i
  arm_mcp "$arm" || return 0                  # grep, CLI arms: no MCP server
  [ -n "$(arm_hook_mode "$arm")" ] && return 0  # hook arms never run on opencode
  d="$(mktemp -d "$SCRATCH_ROOT/opencode/preflight.XXXXXX")"
  oc_prepare_dir "$d" "$arm" qa || die "opencode config generation failed"
  port=$(( 40000 + RANDOM % 20000 )); pw="pf$RANDOM$RANDOM"
  (cd "$d" && exec env -i "${OC_ENV[@]}" "OPENCODE_SERVER_PASSWORD=$pw" timeout 90 "$OPENCODE_BIN" serve \
      --hostname 127.0.0.1 --port "$port" > "$d/serve.log" 2>&1) &
  disown $! 2>/dev/null   # killed by oc_reap below; no job-control "Killed" notice
  out=""
  for i in $(seq 1 60); do
    sleep 1
    curl -sf -u "opencode:$pw" -X POST -H 'content-type: application/json' -d '{}' \
         "http://127.0.0.1:$port/api/session?directory=$d" > /dev/null 2>&1 || continue
    out="$(curl -sf -u "opencode:$pw" "http://127.0.0.1:$port/api/mcp?directory=$d")"
    echo "$out" | grep -q '"name":"xerj","status":{"status":"connected"' && break
  done
  mkdir -p "$LOGS_DIR"
  printf '%s\n' "${out:-<no answer>}" > "$LOGS_DIR/preflight-opencode-mcp-$arm.json"
  oc_reap "$d"; sleep 1; rm -rf "$d"
  echo "$out" | grep -q '"name":"xerj","status":{"status":"connected"' || \
    die "arm $arm: opencode did not connect the xerj MCP server (GET /api/mcp: ${out:-no answer})"
  echo "preflight: arm $arm: opencode reports MCP server xerj connected ($LOGS_DIR/preflight-opencode-mcp-$arm.json)" >&2
}

ref_info () {   # ref_code file qid -> RI_KIND RI_MODE RI_DIR RI_PEERS RI_PREFIX RI_ADD[]
  local line out
  out="$("${LIB[@]}" ref-info "$1" "$2")" || return 1
  RI_KIND=""; RI_MODE=""; RI_DIR=""; RI_PEERS=""; RI_PREFIX=""; RI_ADD=()
  while IFS= read -r line; do
    case "$line" in
      kind=*) RI_KIND="${line#kind=}" ;; mode=*) RI_MODE="${line#mode=}" ;; dir=*) RI_DIR="${line#dir=}" ;;
      peers=*) RI_PEERS="${line#peers=}" ;; prefix=*) RI_PREFIX="${line#prefix=}" ;; add_dir=*) RI_ADD+=("${line#add_dir=}") ;;
    esac
  done <<< "$out"
}

resolve_rel () {   # path suite-file: absolute as is; else relative to BENCH, else to the suite file's dir
  if [[ "$1" = /* ]]; then echo "$1"
  elif [ -e "$BENCH/$1" ]; then echo "$BENCH/$1"
  else echo "$(dirname "$2")/$1"; fi
}

corpus_fingerprint () {
  (cd "$1" && find . -type f -printf '%P\t%s\t%T@\n' | LC_ALL=C sort | sha256sum | cut -d' ' -f1)
}

is_edit_suite () { case "$1" in code_edit|code_edit2|memory|ref_port) return 0 ;; *) return 1 ;; esac; }

# Globals set per run by run_one/exec_agent (each run_one is its own background subshell):
#   PERM_SUITE    the suite, or for ref_code its record kind (ref_qa | ref_port): Edit/Write rules
#   HOOK_SETTINGS per-run claude --settings file (hook arms), else empty
#   ADD_DIRS      extra readable dirs (ref_code add_dirs): claude --add-dir, opencode external_directory
build_cmd () {   # agent arm suite name ocdir -> CMD (argv) and ENVV (env -i list)
  local agent="$1" arm="$2" suite="$3" name="$4" ocdir="$5" pfile="$6" allowed dis d
  local ps="${PERM_SUITE:-$3}"
  if is_oc "$agent"; then
    oc_env "$ocdir"; ENVV=("${OC_ENV[@]}")
    CMD=("$OPENCODE_BIN" run --standalone --format json --model "$(oc_model "$agent")"
         --title "$name" --archived "$(cat "$pfile")")
  else
    claude_common "$agent"; ENVV=("${CHILD_ENV[@]}")
    allowed="$(arm_tools "$arm")"; dis="$DISALLOWED"
    if is_edit_suite "$ps"; then allowed="$allowed,Edit,Write"; dis="$DISALLOWED_EDIT"; fi
    [ "$DENY_FEEDBACK_TOOLS" = 1 ] && arm_mcp "$arm" && dis="$dis,mcp__xerj__xerj_field_report,mcp__xerj__xerj_corpus_feedback"
    [ "$DENY_FEEDBACK_TOOLS" = 1 ] && arm_cli "$arm" && dis="$dis,$CLI_FEEDBACK_DENY"
    if [ "$ps" = ref_port ] && [ "$REF_PORT_CARGO" = 1 ]; then   # round 3, every arm alike
      allowed="$allowed,Bash(cargo test:*),Bash(cargo build:*),Bash(cargo check:*)"
      dis="$dis,Read(/$BENCH/**)"
      ENVV=("${ENVV[@]/#PATH=*/PATH=$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin}")
      # per-run CARGO_HOME (offline, empty registry) and target dir outside the tree: the scaffold
      # (no dependencies) builds; a peer project cannot resolve, so cargo run inside the read-only
      # peers dir fails before it writes Cargo.lock or target/ there (2026-12-09 incident)
      [ -n "${CARGO_SCRATCH:-}" ] && ENVV+=("CARGO_HOME=$CARGO_SCRATCH/home" "RUSTUP_HOME=$HOME/.rustup"
                                           "CARGO_TARGET_DIR=$CARGO_SCRATCH/target")
    fi
    CMD=("$CLAUDE_BIN" "${COMMON[@]}"
         --mcp-config "$(arm_config "$arm")"
         --allowedTools "$allowed"
         --disallowedTools "$dis")
    # new arms/suites only, appended so the argv of the base arms stays as it was
    [ -n "${HOOK_SETTINGS:-}" ] && CMD+=(--settings "$HOOK_SETTINGS")
    for d in "${ADD_DIRS[@]}"; do CMD+=(--add-dir "$d"); done
  fi
}

hook_prepare () {   # agent arm suite name tag err cwd -> HOOK_SETTINGS, HOOK_STATE (claude hook arms)
  local agent="$1" arm="$2" suite="$3" name="$4" tag="$5" err="$6" cwd="$7" t
  HOOK_SETTINGS=""; HOOK_STATE=""; HOOK_META=()
  is_oc "$agent" && return 0
  t="$(hook_template "$arm" "$suite")" || return 0
  local log="${err%.err}.hooks.jsonl" opts=()
  HOOK_SETTINGS="${err%.err}.settings.json"
  HOOK_STATE="$SCRATCH_ROOT/hookstate/$name$tag.$(date +%Y%m%dT%H%M%S).$$"
  mkdir -p "$HOOK_STATE"; : > "$log"     # a retried run starts a fresh metrics log
  [ -n "${HOOK_PREFIX:-}" ] && opts+=(--prefix "$HOOK_PREFIX")
  local adapter="$HOOK_ADAPTER"; is_r3 "$arm" && adapter="$R3_ADAPTER"
  [ -n "${HOOK_MAP_TO:-}" ] && opts+=(--cwd-map "$cwd" "$HOOK_MAP_TO" "$adapter")
  is_r3 "$arm" && [ "$DENY_FEEDBACK_TOOLS" = 1 ] && opts+=(--env XERJ_DISABLE_FEEDBACK=true)
  is_l10 "$arm" && [ "$DENY_FEEDBACK_TOOLS" = 1 ] && opts+=(--env XERJ_DISABLE_FEEDBACK=true)
  "${LIB[@]}" hook-settings "$t" "$HOOK_SETTINGS" "$log" "$HOOK_STATE" "${opts[@]}" || return 1
  HOOK_TEMPLATE="$t"
  HOOK_META=("hook_settings=$HOOK_SETTINGS" "hook_settings_template=$t" "hooks_log=$log"
             "hook_prefix=${HOOK_PREFIX:-}" "hook_cwd_map_to=${HOOK_MAP_TO:-}")
}

exec_agent () {   # agent arm suite name cwd pfile out err tag -> RC, VERDICT, OCCFG(kept copy)
  local agent="$1" arm="$2" suite="$3" name="$4" cwd="$5" pfile="$6" out="$7" err="$8" tag="$9" ocdir=""
  if is_oc "$agent"; then
    ocdir="$SCRATCH_ROOT/opencode/$suite/$name$tag.$(date +%Y%m%dT%H%M%S).$$"
    oc_prepare_dir "$ocdir" "$arm" "${PERM_SUITE:-$suite}" "${ADD_DIRS[@]}" || { RC=99; VERDICT="fail oc-config"; return; }
    cp "$ocdir/opencode.json" "${err%.err}.opencode.json"
  fi
  hook_prepare "$agent" "$arm" "$suite" "$name" "$tag" "$err" "$cwd" || { RC=99; VERDICT="fail hook-settings"; return; }
  build_cmd "$agent" "$arm" "$suite" "$name" "$ocdir" "$pfile"
  if is_oc "$agent"; then
    ( cd "$cwd" && timeout --signal=INT --kill-after=60 "$RUN_TIMEOUT" \
        env -i "${ENVV[@]}" "${CMD[@]}" < /dev/null ) > "$out" 2> "$err"
    RC=$?
    oc_reap "$ocdir"
    # session totals as opencode stored them (tokens incl. any hidden title/summary call);
    # a local API read of the run's own database, no model call
    local sid
    sid="$(grep -o '"sessionID":"ses_[A-Za-z0-9]*"' "$out" | head -1 | cut -d'"' -f4)"
    if [ -n "$sid" ]; then
      ( cd "$cwd" && timeout 90 env -i "${ENVV[@]}" "$OPENCODE_BIN" api --standalone GET "/api/session/$sid" < /dev/null ) \
        > "${err%.err}.oc_session.json" 2>> "$err"
      oc_reap "$ocdir"
    fi
    rm -rf "$ocdir"
  else
    ( cd "$cwd" && timeout --signal=INT --kill-after=60 "$RUN_TIMEOUT" \
        env -i "${ENVV[@]}" "${CMD[@]}" < "$pfile" ) > "$out" 2> "$err"
    RC=$?
    [ -n "${HOOK_STATE:-}" ] && rm -rf "$HOOK_STATE"
  fi
  VERDICT="$("${LIB[@]}" classify "$agent" "$arm" "$out" "$RC")"
}

quarantine () {   # file dir
  mkdir -p "$2/failed"; mv -f "$1" "$2/failed/$(basename "${1%.jsonl}").$(date +%Y%m%dT%H%M%S).jsonl"
}

write_meta () {   # meta-path, then key=value pairs ..., then -- argv
  "${LIB[@]}" meta "$@"
}

agent_ver () { if is_oc "$1"; then echo "opencode $OPENCODE_VERSION"; else echo "$CLAUDE_VERSION"; fi; }
agent_bin () { if is_oc "$1"; then echo "$OPENCODE_BIN"; else echo "$CLAUDE_BIN"; fi; }

ws_fp_file () { echo "$RUNS_DIR/.fingerprints/$(printf '%s' "$1" | sha256sum | cut -c1-16).fingerprint"; }

check_corpus () {   # suite name [dir] -> returns 3 and marks the runs dir if a read-only corpus changed
  local c fp
  c="${3:-$(suite_corpus "$1")}"
  [ "$1" = memory ] && return 0
  if [ -n "${3:-}" ]; then fp="$(cat "$(ws_fp_file "$3")")"; else fp="$(cat "$(fp_file "$1")")"; fi
  if [ "$(corpus_fingerprint "$c")" != "$fp" ]; then
    echo "$2 ($c)" >> "$RUNS_DIR/.corpus_modified"
    echo "run.sh: ERROR: the corpus $c changed during $2; no further runs start. Restore it and remove $RUNS_DIR/.corpus_modified." >&2
    return 3
  fi
  return 0
}

run_one () {
  local agent="$1" arm="$2" suite="$3" qid="$4" rep="$5"
  local name sub rdir ldir out tmp err meta pfile t0 t1 sfile
  name="$(run_name "$agent" "$arm" "$qid" "$rep" "$suite")"; sub="$(run_sub "$agent" "$suite")"
  rdir="$RUNS_DIR$sub"; ldir="$LOGS_DIR$sub"; sfile="$(suite_file "$suite")"
  out="$rdir/$name.jsonl"; tmp="$rdir/.partial/$name.jsonl"
  err="$ldir/$name.err"; meta="$ldir/$name.meta.json"; pfile="$ldir/$name.prompt.txt"
  mkdir -p "$rdir/.partial" "$ldir"
  if [ -s "$out" ]; then echo "skip (exists) $name [$suite]"; return 0; fi
  if [ -e "$RUNS_DIR/.corpus_modified" ]; then echo "not starting $name: corpus modified" >&2; return 3; fi
  local kind="" ws="" ckdir=""
  PERM_SUITE="$suite"; HOOK_PREFIX=""; HOOK_MAP_TO=""; ADD_DIRS=()
  local peers=""
  if [ "$suite" = ref_code ]; then
    ref_info "$sfile" "$qid" || { echo "ref-info failed for $name" >&2; echo fail > "$STATUS_DIR/$name.$suite"; return 1; }
    kind="$RI_KIND"; PERM_SUITE="$kind"; ws="$RI_DIR"; ckdir="$ws"; peers="$RI_PEERS"
    HOOK_PREFIX="$RI_PREFIX"; ADD_DIRS=("${RI_ADD[@]}")
  fi
  local common_meta=("agent=$agent" "suite=$suite" "arm=$arm" "qid=$qid" "rep=$rep"
                     "suite_file=$sfile" "suite_file_sha256=$SUITE_SHA_FOR_META"
                     "agent_bin=$(agent_bin "$agent")" "agent_version=$(agent_ver "$agent")"
                     "mcp_config=$(arm_config "$arm")")
  common_meta+=("deny_feedback_tools=$DENY_FEEDBACK_TOOLS")
  is_oc "$agent" && common_meta+=("model=$(oc_model "$agent")" "oc_max_steps=$OC_MAX_STEPS" "oc_codemode=$OC_CODEMODE"
                                  "oc_config=$ldir/$name.opencode.json")
  is_oc "$agent" || common_meta+=("claude_bin=$CLAUDE_BIN" "claude_version=$CLAUDE_VERSION")
  # new arms/suites only (the meta of base-arm runs keeps its keys)
  if has "$arm" "${NEW_ARMS[@]}"; then
    common_meta+=("arm_mcp=$(arm_mcp "$arm" && echo yes || echo no)" "arm_hooks=$(arm_hook_mode "$arm")")
    arm_cli "$arm" && common_meta+=("xerj_cli=$XERJ_CLI" "xerj_cli_url=$XERJ_CLI_URL")
  fi
  [ -n "$kind" ] && common_meta+=("ref_kind=$kind" "workspace=$ws" "peers_dir=$peers" "index_prefix=$HOOK_PREFIX")
  is_r3 "$arm" && common_meta+=("arm_mcp=$(arm_mcp "$arm" && echo yes || echo no)" "arm_hooks=$(arm_hook_mode "$arm")" "cand_url=$CAND_URL")
  is_l10 "$arm" && common_meta+=("arm_mcp=no" "arm_hooks=$(arm_hook_mode "$arm")" "l10_url=$L10_URL")
  [ "$kind" = ref_port ] && [ "$REF_PORT_CARGO" = 1 ] && common_meta+=("ref_port_cargo=1")
  [ "${#ADD_DIRS[@]}" -gt 0 ] && common_meta+=("add_dirs_json=$(printf '%s\n' "${ADD_DIRS[@]}" | python3 -I -c 'import json,sys; print(json.dumps(sys.stdin.read().split("\n")[:-1]))')")
  local st=0

  local case_key="$suite"
  [ "$suite" = ref_code ] && case_key="$kind"
  case "$case_key" in
  qa|corp_qa|ref_qa)
    local cwd; cwd="$(suite_corpus "$suite")"
    [ "$case_key" = ref_qa ] && cwd="$ws"
    "${LIB[@]}" prompt "$suite" "$sfile" "$qid" "$agent" "$arm" main > "$pfile" || { echo "prompt failed for $name" >&2; echo fail > "$STATUS_DIR/$name.$suite"; return 1; }
    t0="$(date -Is)"; echo "start $name [$suite]  ($t0)"
    exec_agent "$agent" "$arm" "$suite" "$name" "$cwd" "$pfile" "$tmp" "$err" ""
    t1="$(date -Is)"
    write_meta "$meta" "${common_meta[@]}" "started=$t0" "ended=$t1" "exit_code=$RC" "runner_verdict=$VERDICT" \
        "cwd=$cwd" "prompt_file=$pfile" "${HOOK_META[@]}" -- "${CMD[@]}"
    ;;
  code_edit|code_edit2|ref_port)
    local base work tree plant grader pf gf master="$CORPUS"
    [ "$case_key" = ref_port ] && master="$ws"
    HOOK_MAP_TO="$master"
    [ "$case_key" = ref_port ] && [ -n "$peers" ] && HOOK_MAP_TO="$peers"   # the indexed peer corpus
    work="$SCRATCH_ROOT/$suite/$name.$(date +%Y%m%dT%H%M%S).$$"; base="$work/base"; tree="$work/tree"
    plant="$("${LIB[@]}" task-field "$sfile" "$qid" plant)"; grader="$("${LIB[@]}" task-field "$sfile" "$qid" grader)"
    pf=""; [ -n "$plant" ] && pf="$(resolve_rel "$plant" "$sfile")"
    gf="$(resolve_rel "$grader" "$sfile")"
    mkdir -p "$work" && cp -a "$master" "$base" || { echo "copy failed for $name" >&2; rm -rf "$work"; echo fail > "$STATUS_DIR/$name.$suite"; return 1; }
    if [ -n "$pf" ] && ! patch -p1 -s -d "$base" -i "$pf" > "$ldir/$name.plant.log" 2>&1; then
      echo "plant $pf does not apply for $name (see $ldir/$name.plant.log)" >&2; rm -rf "$work"; echo fail > "$STATUS_DIR/$name.$suite"; return 1
    fi
    cp -a "$base" "$tree"
    CARGO_SCRATCH=""
    if [ "$case_key" = ref_port ] && [ "$REF_PORT_CARGO" = 1 ]; then
      CARGO_SCRATCH="$work/cargo"; mkdir -p "$CARGO_SCRATCH/home"
      printf '[net]\noffline = true\n' > "$CARGO_SCRATCH/home/config.toml"
    fi
    "${LIB[@]}" prompt "$suite" "$sfile" "$qid" "$agent" "$arm" main > "$pfile" || { rm -rf "$work"; echo fail > "$STATUS_DIR/$name.$suite"; return 1; }
    t0="$(date -Is)"; echo "start $name [$suite]  ($t0)  tree=$tree"
    exec_agent "$agent" "$arm" "$suite" "$name" "$tree" "$pfile" "$tmp" "$err" ""
    t1="$(date -Is)"
    local grc=""
    if [[ "$VERDICT" == keep* ]]; then
      (cd "$work" && diff -ruN "$master" "$tree") > "$rdir/.partial/$name.diff" 2>/dev/null
      (cd "$work" && diff -ruN "$base" "$tree") > "$rdir/.partial/$name.agent.diff" 2>/dev/null
      (cd "$work" && timeout "$GRADER_TIMEOUT" python3 -s "$gf" "$tree") > "$rdir/.partial/$name.grade.json" 2> "$ldir/$name.grader.err"
      grc=$?
    fi
    write_meta "$meta" "${common_meta[@]}" "started=$t0" "ended=$t1" "exit_code=$RC" "runner_verdict=$VERDICT" \
        "cwd=$tree" "prompt_file=$pfile" "plant_file=$pf" "grader_file=$gf" "grader_exit_code=$grc" \
        "master_corpus=$master" "${HOOK_META[@]}" -- "${CMD[@]}"
    rm -rf "$work"
    if [[ "$VERDICT" == keep* ]]; then
      mv -f "$rdir/.partial/$name.diff" "$rdir/$name.diff"; mv -f "$rdir/.partial/$name.agent.diff" "$rdir/$name.agent.diff"
      mv -f "$rdir/.partial/$name.grade.json" "$rdir/$name.grade.json"
    fi
    ;;
  memory)
    local work notes ns rid tD tA rcD="" rcA="" vD="" vA="" phases=""
    rid="$(echo "$name.$(date +%Y%m%dT%H%M%S)" | tr 'A-Z' 'a-z' | sed 's/[^a-z0-9-]\{1,\}/-/g')"
    ns="$rid-$(python3 -I -c 'import json,sys
for l in open(sys.argv[1]):
    d=json.loads(l) if l.strip() else None
    if d and d.get("id",d.get("qid"))==sys.argv[2]: print(d["namespace"])' "$sfile" "$qid")"
    work="$SCRATCH_ROOT/memory/$name.$(date +%Y%m%dT%H%M%S).$$"; notes="$work/notes"; mkdir -p "$notes"
    tD="$rdir/.partial/$name.sessD.jsonl"; tA="$rdir/.partial/$name.sessA.jsonl"
    t0="$(date -Is)"; echo "start $name [$suite]  ($t0)  notes=$notes ns=$ns"
    VERDICT="keep"
    if [ "$("${LIB[@]}" has-distractor "$sfile" "$qid")" = yes ]; then
      phases="D "
      "${LIB[@]}" prompt memory "$sfile" "$qid" "$agent" "$arm" D "$ns|$notes" > "$ldir/$name.sessD.prompt.txt"
      exec_agent "$agent" "$arm" "$suite" "$name" "$notes" "$ldir/$name.sessD.prompt.txt" "$tD" "$ldir/$name.sessD.err" ".D"
      rcD=$RC; vD="$VERDICT"; CMD_D=("${CMD[@]}")
    fi
    if [[ "$VERDICT" == keep* ]]; then
      phases+="A "
      "${LIB[@]}" prompt memory "$sfile" "$qid" "$agent" "$arm" A "$ns|$notes" > "$ldir/$name.sessA.prompt.txt"
      exec_agent "$agent" "$arm" "$suite" "$name" "$notes" "$ldir/$name.sessA.prompt.txt" "$tA" "$ldir/$name.sessA.err" ".A"
      rcA=$RC; vA="$VERDICT"
    fi
    if [[ "$VERDICT" == keep* ]]; then
      phases+="B"
      "${LIB[@]}" prompt memory "$sfile" "$qid" "$agent" "$arm" B "$ns|$notes" > "$pfile"
      exec_agent "$agent" "$arm" "$suite" "$name" "$notes" "$pfile" "$tmp" "$err" ".B"
    else
      : > "$tmp"; RC=""; VERDICT="fail earlier-session-${vD:+D:$vD,}${vA:+A:$vA}"
    fi
    t1="$(date -Is)"
    tar -C "$work" -czf "$ldir/$name.notes.tar.gz" notes 2>/dev/null
    write_meta "$meta" "${common_meta[@]}" "started=$t0" "ended=$t1" "exit_code=$RC" "runner_verdict=$VERDICT" \
        "phases=$phases" "exit_code_D=$rcD" "verdict_D=$vD" "exit_code_A=$rcA" "verdict_A=$vA" \
        "memory_namespace=$ns" "notes_dir=$notes" "cwd=$notes" "prompt_file=$pfile" \
        "prompt_file_A=$ldir/$name.sessA.prompt.txt" -- "${CMD[@]}"
    rm -rf "$work"
    if [[ "$VERDICT" == keep* ]]; then
      [ -s "$tD" ] && mv -f "$tD" "$rdir/$name.sessD.jsonl"
      mv -f "$tA" "$rdir/$name.sessA.jsonl"
    else
      [ -s "$tD" ] && quarantine "$tD" "$rdir"
      [ -s "$tA" ] && quarantine "$tA" "$rdir"
    fi
    ;;
  esac

  case "$VERDICT" in
    keep*) mv -f "$tmp" "$out"; echo "done  $name [$suite]  exit=$RC  $VERDICT" ;;
    *)     if [ -s "$tmp" ]; then quarantine "$tmp" "$rdir"; else rm -f "$tmp"; fi
           echo "FAIL  $name [$suite]  exit=$RC  $VERDICT  (kept under $rdir/failed/, stderr in $err; rerun to retry)" >&2 ;;
  esac
  check_corpus "$suite" "$name" "$ckdir" || { echo fail > "$STATUS_DIR/$name.$suite"; return 3; }
  if [ -n "$peers" ] && [ "$peers" != "$ckdir" ]; then   # ref_port: the peers dir is readable (and Edit is allowed)
    check_corpus "$suite" "$name" "$peers" || { echo fail > "$STATUS_DIR/$name.$suite"; return 3; }
  fi
  case "$VERDICT" in keep*) echo keep > "$STATUS_DIR/$name.$suite"; return 0 ;; *) echo fail > "$STATUS_DIR/$name.$suite"; return 1 ;; esac
}

print_commands () {
  CLAUDE_BIN="${CLAUDE_BIN:-$(readlink -f "$(command -v claude)")}"
  OPENCODE_VERSION="$("$OPENCODE_BIN" --version 2>/dev/null)"
  child_env
  local agent arm suite cwd tf
  tf="$(mktemp)"
  {
  echo
  echo "################################################################################"
  echo "# AGENT x ARM x SUITE command lines (./run.sh --print-commands, $(date -Is))."
  echo "# claude binary: $CLAUDE_BIN ($("$CLAUDE_BIN" --version 2>/dev/null)); opencode: $OPENCODE_BIN ($OPENCODE_VERSION)"
  echo "# Every run is wrapped in: timeout --signal=INT --kill-after=60 \$RUN_TIMEOUT (default $RUN_TIMEOUT s);"
  echo "# stdout -> <runs>/.partial/<run>.jsonl (moved into place only on a real outcome), stderr -> <logs>/<run>.err."
  echo "# claude: prompt on stdin. opencode: prompt as the last argument, stdin </dev/null, per-run dir"
  echo "#   <OCDIR> = $SCRATCH_ROOT/opencode/<suite>/<run>[.D|.A|.B].<ts>.<pid> (deleted after the run;"
  echo "#   its opencode.json is kept as <logs>/<run>.opencode.json; leftover processes with its XDG_DATA_HOME are killed)."
  echo "# cwd: qa = $CORPUS; corp_qa = $CORP_CORPUS;"
  echo "#      code_edit = $SCRATCH_ROOT/code_edit/<run>.<ts>.<pid>/tree (cp -a of the code corpus + plant);"
  echo "#      memory = $SCRATCH_ROOT/memory/<run>.<ts>.<pid>/notes (empty; shared by sessions D, A, B);"
  echo "#      code_edit2 = $SCRATCH_ROOT/code_edit2/<run>.<ts>.<pid>/tree; ref_code = the record's workspace (ref_qa)"
  echo "#      or $SCRATCH_ROOT/ref_code/<run>.<ts>.<pid>/tree (ref_port: cp -a of the workspace; Edit,Write allowed"
  echo "#      as in code_edit; record add_dirs -> claude --add-dir <dir> / opencode external_directory)."
  echo "# Hook arms (claude only): --settings <logs>/<run>.settings.json = runlib.py hook-settings of"
  echo "#   $HOOKS_DIR/<mode>-<code|corp>[-cli].settings.json: each hook command becomes"
  echo "#   XERJ_HOOKS_LOG=<logs>/<run>.hooks.jsonl XERJ_HOOKS_STATE=$SCRATCH_ROOT/hookstate/<run>.<ts>.<pid> $HOOK_NODE"
  echo "#   [$HOOK_ADAPTER <scratch tree> <indexed master>   (code_edit, code_edit2, ref_port)] $HOOKS_DIR/hook.cjs <args>"
  echo "#   (ref_code: --prefix <record prefix>)."
  echo "# Proxy/CA variables are appended to the env only when set in the caller's environment."
  local why
  for suite in "${ALL_SUITES[@]}"; do
    case "$suite" in qa) cwd="$CORPUS" ;; corp_qa) cwd="$CORP_CORPUS" ;; code_edit|code_edit2) cwd="<scratch tree>" ;;
                     memory) cwd="<notes dir>" ;; ref_code) cwd="<workspace (ref_qa) | scratch tree (ref_port)>" ;; esac
    for agent in "${ALL_AGENTS[@]}"; do
      for arm in "${ALL_ARMS[@]}"; do
        why="$(combo_skip "$agent" "$arm" "$suite")"
        if [ -n "$why" ]; then
          has "$arm" "${NEW_ARMS[@]}" && { echo; echo "## suite=$suite agent=$agent arm=$arm  -> not run: $why"; }
          continue
        fi
        echo
        echo "## suite=$suite agent=$agent arm=$arm  -> RUNS_DIR$(run_sub "$agent" "$suite")/$(run_name "$agent" "$arm" "<qid>" "<rep>" "$suite").jsonl"
        HOOK_SETTINGS=""; PERM_SUITE="$suite"; [ "$suite" = ref_code ] && PERM_SUITE=ref_qa
        if ! is_oc "$agent" && [ -n "$(arm_hook_mode "$arm")" ]; then
          HOOK_SETTINGS="<logs>/<run>.settings.json"
          echo "#   settings template: $(hook_template "$arm" "$suite")"
        fi
        if is_oc "$agent"; then
          printf '%s' '<prompt>' > "$tf"
          build_cmd "$agent" "$arm" "$suite" "<run>" "<OCDIR>" "$tf"
        else
          build_cmd "$agent" "$arm" "$suite" "<run>" "" "$tf"
        fi
        printf 'cd %q && env -i' "$cwd"; printf ' %q' "${ENVV[@]}"; printf ' \\\n  '
        if is_oc "$agent"; then printf '%q ' "${CMD[@]:0:${#CMD[@]}-1}"; printf '"<prompt>" < /dev/null\n'
        else printf '%q ' "${CMD[@]}"; printf '< <prompt file>\n'; fi
      done
    done
  done
  echo
  echo "## opencode per-run config (<OCDIR>/opencode.json), generated by runlib.py oc-config"
  local d="/OCDIR"
  for suite in qa code_edit; do
    for arm in grep xerj-rc105 xerj-rc106-cli; do
      echo "### suite $suite$( [ $suite = qa ] && echo ' (corp_qa, ref_qa identical)' || echo ' (memory, code_edit2, ref_port identical)'), arm $arm$( [ $arm = xerj-rc105 ] && echo ' (xerj-rc106, -named: same with setup/mcp-rc106.json)')"
      "${LIB[@]}" oc-config "$(arm_config "$arm")" "$suite" "$d" /dev/stdout "$arm"
    done
  done
  echo
  echo "## prompts: runlib.py holds the texts (qa: RULES / XERJ_NOTE, byte-identical to the 2026-12-08 runner;"
  echo "## corp_qa: CORP_RULES / CORP_XERJ_NOTE; code_edit: EDIT_RULES / EDIT_XERJ_NOTE; memory: the scenario's own"
  echo "## save_instructions_* / session_b_preamble_* with {NOTES_DIR} and the per-run namespace substituted)."
  echo "## The tool-name glob in the XERJ notes is mcp__xerj__* for claude agents and xerj_* for opencode agents."
  echo "## New arms: xerj-rc106-named -> named_note(); hook arms -> the neutral note of xerj-rc106;"
  echo "## CLI arms -> cli_note(); memory x named (claude) adds MEM_NAMED_NOTE; ref_code: REF_RULES /"
  echo "## REF_PORT_RULES / REF_XERJ_NOTE / REF_FIRST_NOTE. Example prompts: ./run.sh --print-prompts."
  } | tee -a "$BENCH/setup/command_lines.txt"
  rm -f "$tf"
}

print_prompts () {   # one example prompt per suite x new arm (first record), claude and opencode
  local suite sfile q agent arm
  for suite in "${ALL_SUITES[@]}"; do
    sfile="$(suite_file "$suite")"; [ -f "$sfile" ] || { echo "### $suite: $sfile does not exist yet"; continue; }
    q="$("${LIB[@]}" ids "$suite" "$sfile" 2>&1)" || { echo "### $suite: invalid $sfile: $q"; continue; }
    q="${q%% *}"
    for agent in claude-opus opencode-deepseek; do
      for arm in "${NEW_ARMS[@]}"; do
        [ -n "$(combo_skip "$agent" "$arm" "$suite")" ] && continue
        echo "################ suite=$suite agent=$agent arm=$arm qid=$q$( [ "$suite" = memory ] && echo ' phase=B')"
        if [ "$suite" = memory ]; then "${LIB[@]}" prompt "$suite" "$sfile" "$q" "$agent" "$arm" B "<ns>|<notes dir>"
        else "${LIB[@]}" prompt "$suite" "$sfile" "$q" "$agent" "$arm" main; fi
        echo; echo
      done
    done
  done
}

main () {
  if [ "${1:-}" = "--print-commands" ]; then print_commands; echo "(appended to $BENCH/setup/command_lines.txt)" >&2; exit 0; fi
  if [ "${1:-}" = "--print-prompts" ]; then print_prompts; exit 0; fi
  local agent_arg="claude-opus" arm_arg="" suite_arg="qa" qid_arg="" a q arm agent suite
  if [ $# -eq 2 ] && [[ "$1" != --* ]]; then
    arm_arg="$1"; qid_arg="$2"
  else
    while [ $# -gt 0 ]; do
      case "$1" in
        --agent) agent_arg="${2:-}"; shift 2 ;;
        --arm) arm_arg="${2:-}"; shift 2 ;;
        --suite) suite_arg="${2:-}"; shift 2 ;;
        --q) qid_arg="${2:-}"; shift 2 ;;
        *) sed -n '2,/^set -uo/p' "$0" | grep '^#' | sed 's/^# \{0,1\}//'; exit 2 ;;
      esac
    done
  fi
  [ -n "$arm_arg" ] && [ -n "$qid_arg" ] || { sed -n '2,/^set -uo/p' "$0" | grep '^#' | sed 's/^# \{0,1\}//'; exit 2; }
  [[ "$REPEATS" =~ ^[1-9][0-9]*$ ]] || die "REPEATS must be a positive integer"
  [[ "$PARALLEL" =~ ^[1-9][0-9]*$ ]] || die "PARALLEL must be a positive integer"

  local -a AGENTS ARMS SUITES
  if [ "$agent_arg" = all ]; then AGENTS=("${ALL_AGENTS[@]}"); else IFS=, read -r -a AGENTS <<< "$agent_arg"; fi
  for ((a = 0; a < ${#AGENTS[@]}; a++)); do
    [ "${AGENTS[$a]}" = opencode ] && AGENTS[$a]=opencode-deepseek
    has "${AGENTS[$a]}" "${ALL_AGENTS[@]}" || die "unknown agent '${AGENTS[$a]}' (agents: ${ALL_AGENTS[*]}, opencode, or all)"
  done
  case "$arm_arg" in
    all) ARMS=("${ALL_ARMS[@]}") ;; base) ARMS=("${BASE_ARMS[@]}") ;; new) ARMS=("${NEW_ARMS[@]}") ;;
    r3) ARMS=(grep cand-prefetch cand-prefetch-compact) ;;
    *) IFS=, read -r -a ARMS <<< "$arm_arg" ;;
  esac
  if [ "$suite_arg" = all ]; then
    SUITES=("${DEFAULT_SUITES[@]}")
    for suite in code_edit2 ref_code; do
      if [ -f "$(suite_file "$suite")" ]; then SUITES+=("$suite")
      else echo "note: --suite all: $suite skipped ($(suite_file "$suite") does not exist yet)" >&2; fi
    done
  else IFS=, read -r -a SUITES <<< "$suite_arg"; fi
  for suite in "${SUITES[@]}"; do has "$suite" "${ALL_SUITES[@]}" || die "unknown suite '$suite' (suites: ${ALL_SUITES[*]}, or all)"; done
  for arm in "${ARMS[@]}"; do preflight_arm "$arm"; done
  local any_claude=0 any_oc=0
  for agent in "${AGENTS[@]}"; do if is_oc "$agent"; then any_oc=1; else any_claude=1; fi; done

  # suite files: present, sha256-locked, valid; per-suite question ids
  declare -A QSEL SUITE_SHA
  local sfile ids
  REF_WS=()
  for suite in "${SUITES[@]}"; do
    sfile="$(suite_file "$suite")"
    [ -f "$sfile" ] || die "suite $suite: file $sfile not found (it is read at run time)"
    if [ "${ALLOW_UNLOCKED:-0}" = 1 ]; then SUITE_SHA[$suite]="$(sha256sum "$sfile" | cut -d' ' -f1)"
    else SUITE_SHA[$suite]="$("${LIB[@]}" sha256-check "$sfile" | cut -d' ' -f1)" || die "suite $suite: sha256 lock check failed (see above)"; fi
    ids="$("${LIB[@]}" ids "$suite" "$sfile")" || die "suite $suite: invalid file $sfile"
    [ -n "$ids" ] || die "suite $suite: no records in $sfile"
    if [ "$qid_arg" = all ]; then QSEL[$suite]="$ids"; else
      local sel="" n=0
      IFS=, read -r -a qq <<< "$qid_arg"
      for q in "${qq[@]}"; do [[ " $ids " == *" $q "* ]] && { sel+="$q "; n=$((n + 1)); }; done
      [ "${#SUITES[@]}" -eq 1 ] && [ "$n" -ne "${#qq[@]}" ] && die "a question id in '$qid_arg' is not in $sfile"
      QSEL[$suite]="${sel% }"
    fi
    [ -d "$(suite_corpus "$suite")" ] || die "corpus $(suite_corpus "$suite") not found"
    if [ "$suite" = corp_qa ]; then for arm in "${ARMS[@]}"; do preflight_corp_index "$arm"; done; fi
    if [ "$suite" = ref_code ]; then
      local k w pfx gr pl ad prefixes=""
      for q in ${QSEL[$suite]}; do
        ref_info "$sfile" "$q" || die "ref_code $q: bad workspace"
        k="$RI_KIND"; w="$RI_DIR"; pfx="$RI_PREFIX"
        [ -d "$w" ] || die "ref_code $q: workspace dir $w not found"
        [ -z "$RI_PEERS" ] || [ -d "$RI_PEERS" ] || die "ref_code $q: peers_dir $RI_PEERS not found"
        for ad in "${RI_ADD[@]}"; do [ -d "$ad" ] || die "ref_code $q: add_dir $ad not found"; done
        has "$w" "${REF_WS[@]}" || REF_WS+=("$w")
        [ -n "$RI_PEERS" ] && { has "$RI_PEERS" "${REF_WS[@]}" || REF_WS+=("$RI_PEERS"); }
        [[ " $prefixes " == *" $pfx "* ]] || prefixes+="$pfx "
        if [ "$k" = ref_port ]; then
          gr="$(resolve_rel "$("${LIB[@]}" task-field "$sfile" "$q" grader)" "$sfile")"
          [ -f "$gr" ] || die "ref_code $q: grader $gr not found"
          pl="$("${LIB[@]}" task-field "$sfile" "$q" plant)"
          if [ -n "$pl" ]; then
            pl="$(resolve_rel "$pl" "$sfile")"
            patch -p1 --dry-run -s -d "$w" -i "$pl" > /dev/null 2>&1 || die "ref_code $q: plant $pl does not apply to $w"
          fi
        fi
      done
      for pfx in $prefixes; do for arm in "${ARMS[@]}"; do preflight_corp_index "$arm" "$pfx"; done; done
    fi
    if [ "$suite" = code_edit ] || [ "$suite" = code_edit2 ]; then
      for q in ${QSEL[$suite]}; do
        local plant grader pf gf
        plant="$("${LIB[@]}" task-field "$sfile" "$q" plant)"; grader="$("${LIB[@]}" task-field "$sfile" "$q" grader)"
        gf="$(resolve_rel "$grader" "$sfile")"
        [ -f "$gf" ] || die "$suite $q: grader $gf not found"
        if [ -n "$plant" ]; then
          pf="$(resolve_rel "$plant" "$sfile")"
          [ -f "$pf" ] || die "$suite $q: plant $pf not found"
          patch -p1 --dry-run -s -d "$CORPUS" -i "$pf" > /dev/null 2>&1 || die "$suite $q: plant $pf does not apply to $CORPUS (patch -p1 --dry-run)"
        fi
      done
    fi
  done
  local total=0; for suite in "${SUITES[@]}"; do set -- ${QSEL[$suite]}; total=$((total + $#)); done
  [ "$total" -gt 0 ] || die "no question id of '$qid_arg' is in the selected suites"

  mkdir -p "$RUNS_DIR/.partial" "$LOGS_DIR" "$SCRATCH_ROOT/opencode"
  exec 9> "$RUNS_DIR/.lock"
  flock -n 9 || die "another run.sh is already using $RUNS_DIR"
  [ -e "$RUNS_DIR/.corpus_modified" ] && die "$RUNS_DIR/.corpus_modified exists: the corpus changed during an earlier run"
  local w cfp
  for w in "${REF_WS[@]}"; do   # ref_code workspaces: read-only, fingerprinted like the corpora
    mkdir -p "$RUNS_DIR/.fingerprints"
    cfp="$(corpus_fingerprint "$w")"
    if [ -f "$(ws_fp_file "$w")" ]; then
      [ "$(cat "$(ws_fp_file "$w")")" = "$cfp" ] || die "fingerprint of the ref_code workspace $w differs from $(ws_fp_file "$w"): it was modified"
    else echo "$cfp" > "$(ws_fp_file "$w")"; fi
  done
  for suite in "${SUITES[@]}"; do
    [ "$suite" = memory ] || [ "$suite" = ref_code ] && continue
    local fpfile cfp
    fpfile="$(fp_file "$suite")"; cfp="$(corpus_fingerprint "$(suite_corpus "$suite")")"
    if [ -f "$fpfile" ]; then
      [ "$(cat "$fpfile")" = "$cfp" ] || die "corpus fingerprint of $(suite_corpus "$suite") differs from $fpfile: the read-only corpus was modified"
    else
      echo "$cfp" > "$fpfile"
    fi
  done

  CLAUDE_VERSION=""; OPENCODE_VERSION=""
  if [ "$any_claude" = 1 ]; then
    # One Claude Code binary per runs dir: pinned on first use, reused on resume.
    local pin="$RUNS_DIR/.claude_pin"
    if [ -n "${CLAUDE_BIN:-}" ]; then
      [ -f "$pin" ] && [ "$(cat "$pin")" != "$CLAUDE_BIN" ] && [ "${ALLOW_CLAUDE_CHANGE:-0}" != 1 ] && \
        die "CLAUDE_BIN=$CLAUDE_BIN differs from the binary pinned in $pin ($(cat "$pin")); set ALLOW_CLAUDE_CHANGE=1 to mix versions"
    elif [ -f "$pin" ]; then
      CLAUDE_BIN="$(cat "$pin")"
    else
      CLAUDE_BIN="$(readlink -f "$(command -v claude)")" || die "claude not found on PATH"
    fi
    [ -x "$CLAUDE_BIN" ] || die "claude binary $CLAUDE_BIN is not executable (an update may have removed it; set CLAUDE_BIN)"
    [ -f "$pin" ] || [ "$DRY_RUN" = 1 ] || echo "$CLAUDE_BIN" > "$pin"
    CLAUDE_VERSION="$("$CLAUDE_BIN" --version 2>/dev/null)"
  fi
  CLAUDE_BIN="${CLAUDE_BIN:-}"
  child_env
  if [ "$any_oc" = 1 ]; then
    [ -x "$OPENCODE_BIN" ] || die "opencode binary $OPENCODE_BIN is not executable"
    OPENCODE_VERSION="$("$OPENCODE_BIN" --version 2>/dev/null)"
    local opin="$RUNS_DIR/.opencode_pin"
    if [ -f "$opin" ] && [ "$(cat "$opin")" != "$OPENCODE_BIN $OPENCODE_VERSION" ] && [ "${ALLOW_OPENCODE_CHANGE:-0}" != 1 ]; then
      die "opencode $OPENCODE_BIN ($OPENCODE_VERSION) differs from the pin in $opin ($(cat "$opin")); set ALLOW_OPENCODE_CHANGE=1 to mix versions"
    fi
    [ -f "$opin" ] || [ "$DRY_RUN" = 1 ] || echo "$OPENCODE_BIN $OPENCODE_VERSION" > "$opin"
    if [ "$DRY_RUN" != 1 ]; then
      for agent in "${AGENTS[@]}"; do is_oc "$agent" && preflight_oc_agent "$agent"; done
      for arm in "${ARMS[@]}"; do preflight_oc_mcp "$arm"; done
    fi
  fi
  echo "agents: ${AGENTS[*]}; arms: ${ARMS[*]}; suites: ${SUITES[*]}; repeats=$REPEATS parallel=$PARALLEL; runs=$RUNS_DIR"
  [ "$any_claude" = 1 ] && echo "claude: $CLAUDE_BIN ($CLAUDE_VERSION)"
  [ "$any_oc" = 1 ] && echo "opencode: $OPENCODE_BIN ($OPENCODE_VERSION); steps cap $OC_MAX_STEPS; codemode $OC_CODEMODE"

  # Job list: rotate the agent x arm combination order per suite, question and repeat.
  # Combinations combo_skip names are left out of that suite's rotation (printed once).
  local -a COMBOS=() JOBS=() QS
  local r i k n why
  for ((r = 1; r <= REPEATS; r++)); do
    for suite in "${SUITES[@]}"; do
      COMBOS=()
      for agent in "${AGENTS[@]}"; do for arm in "${ARMS[@]}"; do
        why="$(combo_skip "$agent" "$arm" "$suite")"
        if [ -n "$why" ]; then [ "$r" = 1 ] && echo "skip (not run) $agent x $arm x $suite: $why"
        else COMBOS+=("$agent $arm"); fi
      done; done
      n=${#COMBOS[@]}
      read -r -a QS <<< "${QSEL[$suite]}"
      for ((i = 0; i < ${#QS[@]}; i++)); do
        for ((k = 0; k < n; k++)); do
          JOBS+=("${COMBOS[$(( (k + i + r - 1) % n ))]} $suite ${QS[$i]} $r")
        done
      done
    done
  done
  echo "jobs: ${#JOBS[@]}"

  local job fails
  if [ "$DRY_RUN" = 1 ]; then
    for job in "${JOBS[@]}"; do
      set -- $job
      local f="$RUNS_DIR$(run_sub "$1" "$3")/$(run_name "$1" "$2" "$4" "$5" "$3").jsonl"
      if [ -s "$f" ]; then echo "would skip $job"; else echo "would run  $job  -> $f"; fi
    done
    exit 0
  fi
  STATUS_DIR="$(mktemp -d "$RUNS_DIR/.status.XXXXXX")"
  for job in "${JOBS[@]}"; do
    [ -e "$RUNS_DIR/.corpus_modified" ] && break
    while [ "$(jobs -rp | wc -l)" -ge "$PARALLEL" ]; do wait -n || true; done
    set -- $job
    SUITE_SHA_FOR_META="${SUITE_SHA[$3]}" run_one "$1" "$2" "$3" "$4" "$5" &
  done
  wait
  fails="$(grep -lx fail "$STATUS_DIR"/* 2>/dev/null | wc -l)"
  rm -rf "$STATUS_DIR"
  [ -e "$RUNS_DIR/.corpus_modified" ] && die "stopped: corpus modified (see $RUNS_DIR/.corpus_modified)"
  if [ "$fails" -gt 0 ]; then
    echo "finished with $fails failed run(s); rerun the same command to retry them" >&2; exit 1
  fi
  echo "finished: all requested runs present in $RUNS_DIR"
}

main "$@"
