# xerj (npm): Claude Code hooks for a local XERJ index

This package installs Claude Code hooks that point a coding agent at a XERJ index of
the folder it is working in. The engine itself is the `xerj` binary
(`curl -fsSL https://xerj.org/get | sh`); this package only offers `hooks`. It
requires Node 18 or later and has no runtime dependencies. It is unpublished
(`"private": true`).

```sh
npx xerj hooks install --dry-run                  # print the settings it would write
npx xerj hooks install                            # default: prefetch (hint without a xerj binary)
npx xerj hooks install --mode augment             # or hint | redirect | prefetch | compact | rewrite | memory (the last four combine)
npx xerj hooks install --mode prefetch,memory --memory-dir notes   # plus agent memory with no tool call
npx xerj hooks status
npx xerj hooks uninstall
```

Options: `--url` (loopback node only; default `$XERJ_URL` or `http://127.0.0.1:9200`),
`--prefix` (pin one; by default the prefix comes from the catalog),
`--scope project|user`, `--mcp NAME|none` (by default it is detected from
`.mcp.json`), `--max-redirects N` (default 2), `--no-session-start`, `--node PATH`,
`--xerj-bin PATH`, `--node-hint`, `--prefetch-bytes N` (default 9700),
`--prefetch-ms MS` (default 4000), `--no-shell-guard`, `--memory-dir DIR` (default
`notes`, relative to the session folder), `--memory-ns NS` (default `mem-` + 16 hex
of sha256 of the memory dir's real path).

**Default.** With a `xerj` binary on `PATH` (or `--xerj-bin`), install picks
`prefetch`: the ranked `xerj_search` reply goes in front of the first turn. No
search mode denies or rewrites anything. `compact` is opt-in
(`--mode prefetch,compact`). In round 3 of the agent-vs-grep benchmark
(1,128 Claude Code runs, blind-judged), prefetch alone was as good as or better
than prefetch plus compact on every suite but one. The billed-input change
against grep was:

| Suite | prefetch | prefetch + compact |
|---|---|---|
| qa | −32% | −28% |
| ref_qa | −33%, 36/36 correct | −22%, 30/36 correct |
| ref_port | −7% | +3% |
| corp_qa | −15% | −19% |

corp_qa is the only suite where compact helped. `--prefetch-ms` defaults to 4000.
Never-seen prompts took 1 to 3 s there, and on the largest corpus 3 of 10 hit
the earlier 3000 ms budget and injected nothing. The cost is up to a second more
wait before the first turn when the node is slow. It still fails open. Without the
binary the default is `hint`. Every mode also installs the shell guard below.

## Shell guard (every mode, on by default)

Claude Code runs a Bash command as `bash -c "<the whole command>"`. A wait loop
like

```sh
while pgrep -f "run.sh --agent claude-opus" >/dev/null; do sleep 30; done
```

therefore finds its own shell, whose argv contains the pattern, and never ends.
`pkill -f PAT; …` kills its own shell before the rest runs. On 2026-12-09 one
session's agents sent 25 such loops and 21 shells were found still sleeping, for
up to 14 hours.

The guard is a PreToolUse `Bash` hook that needs no node, binary or index. It
compiles each `pgrep -f` / `pkill -f` pattern as the extended regex pgrep uses and
tests it against the command's own text.

- **Rewrite.** A self-matching pattern inside a `while`/`until` loop is rewritten
  to the bracket form, `"[r]un.sh --agent claude-opus"`. That matches the same
  processes but not this command. It goes through `updatedInput` with no
  permission decision, so your allow rules still judge it.
- **Deny.** When brackets cannot help (the pattern text also appears elsewhere in
  the command, or the loop sits inside another quoted script), the call is denied
  with a one-line reason and the PID-based alternative:
  `P=$(pgrep -of '[x]yz'); while kill -0 $P 2>/dev/null; do sleep 10; done`.
- **Rewrite only, never deny.** A one-shot `pkill -f`, and a `$(pgrep -f …)` that
  feeds `tail --pid` or `kill -0`.
- **Untouched.** Everything else: bracket patterns, `while kill -0 $P`, a one-shot
  `pgrep -af foo | wc -l`, `$VAR` patterns, and heredoc text.

`--no-shell-guard` leaves Bash alone (the hook flag is `--shell-guard off`). The
test fixtures are the real commands from that session
(`test/fixtures/shell-guard-2026-12-09.json`). `xerj init --hooks` installs the
same guard, ported to Rust and checked against the same fixtures.

## Modes

Every mode does nothing unless the node's `autoindex-catalog` records a nonempty
latest run, under one root, whose root is the session `cwd` or an ancestor of it.
Two prefixes on the same root count as ambiguous, and the hook stays silent unless
`--prefix` is given. Each mode also adds one SessionStart line naming the exact tool.

| Mode | Event | What the model sees |
|---|---|---|
| `hint` | PreToolUse on Grep, Glob, and the 3rd Read | One advisory line, at most once per 10 calls. It never makes a permission decision. With a `xerj` binary and project scope, install delegates to `xerj init --hooks` (the engine's implementation, `engine/crates/xerj-autoindex/src/search_hints.rs`). Otherwise it uses the Node mirror of the same rule. |
| `augment` | PostToolUse on Grep, Glob, and Bash commands that run `rg`/`grep` | `XERJ results (index P, lexical) for "words":` followed by up to 5 `path:line snippet` rows, capped at 1200 bytes. A Glob with no word in it (`**/*.rs`) is skipped. |
| `redirect` | PreToolUse on Grep, Glob | `deny`, with a reason naming one exact tool call. That is an MCP tool plus the ToolSearch line that loads it, or the `xerj search` / `xerj def` command line. The same call made again passes, and so does every call after N denials in a session. A Grep inside one file, or outside the indexed root, is never denied, and Read is never blocked. |
| `rewrite` | PreToolUse on Bash; PostToolUse on Grep | Bash `rg …` / `grep …` (alone, in a `&&`/`;` chain, or piped only into `head`) becomes `<xerj> rg …` through `updatedInput`, with no permission decision, so your allow rules judge the rewritten command (allow `Bash(/abs/path/xerj:*)`). Same matches, read from disk; ranked, printed once per file, every match shown up to 8000 chars. A Grep-tool result over `--budget` (1500) chars is replaced by the compact rendering (`updatedToolOutput`) when that is at least 15% smaller; paged calls (`offset`) are left alone. With a xerj that has `rg --code` (after rc.107) both also get up to 6000 bytes of the code around the best matches, and a Grep result of any size is replaced; `| head -N` then becomes `--lines N`, so it does not cut that code. `--grep deny` denies Grep with the equivalent command instead; `--grep off` leaves it. |
| `prefetch` | UserPromptSubmit | `additionalContext`: the `xerj prefetch` page for the prompt, at most `--prefetch-bytes` (9700) bytes; Claude Code puts at most 10,000 characters of a hook's text in the conversation. With the files on this machine, the page is the lines of the files that answer the prompt as `N: text`, read from disk and exact, so an agent can cite them without opening the file; otherwise the stored passages, labelled "Verify with Read". If the binary does not answer within `--prefetch-ms` (4000), nothing is injected. In the rc.106 search review (docs/research/rc106-search-review.md), injecting this reply cut billed input 19–41% against the grep arm (60 runs, Sonnet and Haiku). |
| `compact` | PostToolUse on Grep | A Grep result over 1500 chars is replaced by `xerj rg --keep-top 3` when that is at least 15% smaller, or at any size with the code around the best matches (see `rewrite`). The matches are the same, read from disk and ranked, and none is left out up to 8000 chars. Past that, the first three files keep every matching line, so only their context lines and the later files are trimmed. |
| `memory` | PostToolUse on Write, Edit, MultiEdit; UserPromptSubmit | Capture: a file the agent writes under `--memory-dir` is stored in the node's `/_memory/{ns}` namespace (one memory per file, upserted on every edit, `metadata.path` and `saved_at`); the hook prints nothing. Recall: `additionalContext` is the `xerj prefetch --memory NS` block for the prompt, the saved memories that match it, verbatim under their source and save time, best first, at most `--prefetch-bytes`; a memory over the budget is cut to its numbered lines that share words with the prompt. The label says when every saved memory is shown. Needs no `xerj autoindex` run. Files written any other way (Bash redirection, another editor) are not captured, and deleting a file does not delete its memory. |

## What the hook will never do

- It fails open. Any error, a node that does not answer within 150 ms connect /
  300 ms catalog / 700 ms search, a non-loopback URL, malformed input or an
  unindexed root prints nothing and exits 0. A 1.5 s watchdog bounds the whole
  process. Modes that run the xerj binary get at least 4.5 s. Both `prefetch`
  and `memory` extend this to `--prefetch-ms` + 1.5 s when longer. Combined,
  they share `--prefetch-bytes`: the saved memories take at most 2500 of it.
- It never emits `allow`, so it cannot widen permissions. Only `rewrite` and the
  shell guard emit `updatedInput`, and the host's permission rules still apply to
  the result. Only `redirect`, `--grep deny` and the shell guard (for a wait loop
  that cannot end) emit `deny`.
- It sends the search words only to the loopback node. Local state
  (`$XDG_STATE_HOME/xerj-hooks`, or `XERJ_HOOKS_STATE`) keeps truncated SHA-256
  hashes of session ids and patterns, for at most 64 sessions.
- `XERJ_HOOKS_LOG=<file>` appends one JSON line per call: the session hash, event,
  tool, outcome, ms, and the bytes of model-visible text. It never writes the pattern.

## Install behaviour

Hooks are recognised as ours by `/xerj-hooks/hook.cjs` in the command.

- **Install** removes our earlier entries before adding new ones, so running it
  again changes nothing and switching mode never duplicates. Foreign hooks are
  never touched, even inside a shared group.
- **Settings file.** Malformed JSON, a non-object `hooks` and symlinked settings
  are refused, and the file is left as it was. The previous bytes are saved to
  `settings.json.xerj-bak-<UTC>` before every real change. The write is atomic.
- **Hook script.** It is copied to `.claude/xerj-hooks/hook.cjs`, and the command
  uses the absolute Node path, because hooks may run without `node` on `PATH`.

## Tests

```sh
npm test                                     # unit: fake node over http, the installer on temp dirs
XERJ_IT_URL=http://127.0.0.1:19206 npm test  # plus a real node (XERJ_IT_CODE / XERJ_IT_CORP corpus roots)
```
