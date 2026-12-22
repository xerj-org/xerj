# Search hooks for Claude Code and Gemini CLI

Opt in from the project directory (macOS/Linux):

```sh
xerj init --hooks --dry-run
xerj init --hooks                     # Claude Code: prefetch + shell guard
xerj init --hooks --mode hint         # the earlier advisory line instead
```

Success: init prints `enabled Claude Code search hooks: prefetch (UserPromptSubmit),
shell guard (PreToolUse Bash) (loopback only)`. Review the
new groups in `.claude/settings.json`, then restart Claude Code. Ordinary init does
not install them. This feature is separate from `xerj init --memory`; configure and
remove the two features in separate invocations.

## Claude Code modes

The default is `prefetch`, the same as the npm installer in packaging/npm/xerj.
`--mode` takes a comma list of `prefetch` and `compact`, or `hint` alone.
`compact` is opt-in. In round 3 of the agent-vs-grep benchmark
(`benchmarks/rc106-agent-vs-grep-2026-12/ROUND3.md`: 1,128 Claude Code runs,
blind-judged), prefetch alone was as good as or better than prefetch plus compact
on billed input against grep:

| Suite | prefetch | prefetch + compact |
|---|---|---|
| qa | −32% | −28% |
| ref_qa | −33% (36/36 correct) | −22% (30/36 correct) |
| ref_port | −7% | +3% |
| corp_qa | −15% | −19% |

corp_qa, the docs corpus, is the only suite where compact helped.

| Mode | Event | What the model sees |
|---|---|---|
| `prefetch` | UserPromptSubmit | `additionalContext`: the `xerj prefetch` block for the prompt. That is the MCP `xerj_search` reply: files ranked, at most 6000 bytes: with the file on this machine, the best-matching lines of each ranked file as `N: text`, read from disk and exact, so an agent can cite them without opening the file; otherwise the stored passages, labelled "Verify with Read". Nothing when the binary takes over 4 s, finds no hits or fails. The budget was 3 s. In round 3, never-seen prompts took 1–3 s, and on the largest corpus 3 of 10 hit 3 s and injected nothing. 4 s costs up to one more second before the first turn on a slow node. |
| `compact` | PostToolUse on Grep | A Grep result over 1500 bytes is replaced (`updatedToolOutput`) by `xerj rg --keep-top 3`, when that is at least 15% smaller. The matches are the same, read from disk and ranked, and the first three files keep every matching line. Paged calls (`offset`) are left alone. |
| `hint` | PreToolUse on Grep, Glob and the 3rd Read | One advisory line, at most once per ten matching calls (described below). |

The rule #2642 set for this hook still binds every search mode. None returns a
permission decision, none rewrites the tool call the agent chose, and none exits 2.
Prefetch adds context, and compact only re-renders a Grep result the agent already
has. Prefetch and compact act only when the loopback node's catalog records a
nonempty run for this exact folder. They run the same `xerj` binary (`xerj prefetch`,
`xerj rg`) with a hard deadline, and fail open. With prefetch, the prompt's question
goes to that loopback node as a search query, and nowhere else.

**Shell guard** (PreToolUse Bash; on unless `--no-shell-guard`; Claude Code only; it
needs no node or index). Claude Code runs a command as `bash -c "<command>"`, so
`while pgrep -f "run.sh --agent"; do sleep 30; done` finds its own shell and never
ends. A `pgrep -f`/`pkill -f` pattern that matches the command's own text inside a
`while`/`until` loop is rewritten to the bracket form (`[r]un.sh --agent`) through
`updatedInput`, with no permission decision. When that cannot be done safely, the
call is denied with a one-line reason and the PID-based alternative. This is the one
place the hook rewrites or denies anything, and only for a command that cannot work
as written. The implementation is `engine/crates/xerj-autoindex/src/shell_guard.rs`,
a port of the npm hook's guard checked against the same fixtures.

Upgrading: re-running `xerj init --hooks` over an earlier hint install replaces its
group with the new ones (the old config is version 1, and the new one, version 2,
owns one group per mode). `--mode hint --no-shell-guard` writes exactly the
version-1 hint install.

## Gemini CLI

Gemini supports `--mode hint` only (its default), and there is no shell guard for
it. Add `--host gemini` to every invocation:

```sh
xerj init --hooks --host gemini --dry-run
xerj init --hooks --host gemini
```

That writes an `AfterTool` group to `.gemini/settings.json` and keeps its private
state in `.gemini/xerj-hints/`. `--host` accepts `claude` (the default) or
`gemini`, may be given once, and requires `--hooks`. The two hosts are
independent: installing or removing one never reads or rewrites the other's
settings, backups or counters, and a project may run both at once.

Gemini differences, all host-imposed. The hint is delivered on `AfterTool`,
because `BeforeTool` has no field that reaches the model — only `AfterTool`
appends `hookSpecificOutput.additionalContext` to the tool result, wrapped in
`<hook_context>…</hook_context>`. The installed `timeout` is `2000`, since
Gemini counts milliseconds where Claude counts seconds; the HTTP budget inside
the hook is identical for both hosts. Matched tools are `grep_search`, its alias
`search_file_content`, `glob` and `read_file`. The matcher is anchored
(`^(…)$`) because Gemini applies it unanchored, which would otherwise catch MCP
tools named `mcp_<server>_grep_search`. Gemini also HTML-escapes the hint's
angle brackets, so the delivered placeholder reads `&lt;words&gt;`.

Gemini reads project settings, and therefore this hook, only in a directory it
trusts; an untrusted directory refuses to start before any hook runs. Setup is
refused outright when `hooksConfig.enabled` is `false` in the merged settings,
because the host would silently ignore the installed group.

Index this same folder under a prefix you own, using the estimate/approval
workflow in AGENTS.md. The hook only suggests searches when its configured
loopback node's catalog records a nonempty run for this exact root.
The suggestion includes the prefix and shell-quoted node URL; it does not search, index or start a node.
Subdirectories and additional directories abstain rather than guess the scope.

### `--mode hint`

On `Grep`, `Glob`, a `Bash` command that runs a search tool, or the third
`Read` in a session, the hint mode may return one line of
`PreToolUse.additionalContext`. Claude Code builds without a Grep tool search
through Bash, so the Claude hint matcher is `Grep|Glob|Read|Bash`. A Bash
command counts only when `rg`, `grep`, `egrep`, `fgrep`, `find`, `fd`, `ag`,
`ack` or `git grep` is the first command of a pipeline; `cargo test | grep
FAILED` does not count. Every other Bash call leaves the hint before it reads or
writes any file, and only the command word is read: no argument is kept, sent or
stored. It never returns a permission decision
or replacement input; the host retains its normal permission flow and tool call.
After a hint, at least ten matching tool invocations must pass before another.
Calls made while the node is offline count but do not consume a hint slot.
Counters survive hook process exits. A bounded FIFO keeps 64 session hashes;
an evicted session starts a new counter if used again. The hint blocks or
rewrites no command (the shell guard below is the one hook that may). Gemini's
shell tool is not matched. Quotas, counters and session hashes are per host: a Gemini hint
never consumes a Claude hint slot. Windows and remote nodes are unsupported in
this version.

`--url` or `XERJ_URL` at setup selects the loopback node. Only the URL is saved.
Runtime `XERJ_AUTH`, then `XERJ_API_KEY`, then origin-checked local admin-key
lookup supplies auth. No key is stored. Proxies and redirects are disabled.
An eligible invocation makes one read-only catalog search with a 100 ms connect
and 300 ms request timeout and a 256 KiB response cap; the installed command
has a two-second host timeout. Startup, key discovery and filesystem work are
outside the HTTP timeout; no laptop-wide latency claim is made.

There is no hint on a failed/partial/truncated catalog read, over 200 run
records, ambiguous latest root ownership, unsupported prefix spelling, wrong
host event/cwd, corrupt state, busy lock or offline/unauthorized node. Prefixes
are lowercase ASCII letters/digits, hyphens/underscores, at most 128 bytes.
The catalog is evidence of a prior run, not a freshness check against files or
manually deleted indices. Tool input, search patterns, transcript paths and raw
session IDs are neither stored nor sent. Only catalog metadata and runtime
authentication go to the node; local counters retain SHA-256 session hashes.

## Remove, recover, upgrade

```sh
xerj init --hooks --remove --dry-run
xerj init --hooks --remove
```

Removing the Gemini host takes the same `--host gemini` it was installed with:
`xerj init --hooks --host gemini --remove`. Everything below applies to both
hosts, reading `.gemini/settings.json`, its `AfterTool` array and
`.gemini/xerj-hints/` for Gemini.

Success: the uniquely owned group is removed; foreign groups/settings and
session memory remain. Config is disabled before settings publication; existing
backups/counters remain in private `.claude/xerj-hints/`. After removal that
folder may be deleted manually; it contains no indexed documents. Installing
again enables the hook. Re-run init after moving/upgrading the binary: the old
owned group is replaced with the new absolute, shell-quoted executable path.

Malformed settings, edited/duplicated/missing managed groups and unowned exact
matches refuse setup/removal without rewriting settings. Restore just the owned
`group` from `.claude/xerj-hints/config.json` into the PreToolUse array (once),
then retry removal. If settings were copied without config.json, manually remove
only the reviewed obsolete group before reinstalling; init never adopts it. Backups `settings-<digest>.bak` contain exact prior settings;
compare them before manually restoring to preserve intervening user edits.
A busy lock means retry when the other installer/hook finishes. Corrupt counters
can be moved aside to reset rate limits. Setup refuses symlinks and requires the
private state directory to be owned by the current user with mode 0700.

Settings/config are individually atomically replaced, not a multi-file crash
transaction. A settings publication error rolls config back; a power loss
between publications may require the manual owned-group recovery above. The
file checks defend ordinary misconfiguration/symlinks, not a hostile same-user
process racing every filesystem operation. Settings are project-controlled
executable hook configuration: enable only in a trusted workspace.

## Reproduce

```sh
python3 tools/search-hints/smoke.py --binary engine/target/release/xerj
python3 tools/search-hints/smoke.py --binary engine/target/release/xerj --authenticated
```

Both commands exercise both hosts against one private node, including their
coexistence and per-host quotas.

For the optional actual-host controlled sample, add `--claude-sample --receipt NEW.json`
(requires an already authenticated Claude Code CLI; sends the synthetic task to
your configured model). It disables host session persistence, limits each run
to four turns, and deliberately asks the agent to follow a delivered hint.

The default smoke commands use only a private node and a tiny synthetic Rust project; they do not
access existing indices. See VERIFICATION.md for executed results, a controlled
before/after sample and the explicit actual-host and platform limits.

Host schema references:
[Claude Code hooks](https://code.claude.com/docs/en/hooks#pretooluse-decision-control)
and [Gemini CLI hooks](https://geminicli.com/docs/hooks/reference/).

Implementation evidence: existing project-owned lifecycle hook configuration in
`engine/crates/xerj-autoindex/src/session_memory.rs:190` and catalog cohort
ownership in `engine/crates/xerj-autoindex/src/catalog.rs:620`. Nonblocking file
locking uses fs2 0.4.3 `src/unix.rs:38-39` (`LOCK_EX | LOCK_NB`, licensed
MIT/Apache-2.0; inspected in the local Cargo source). No peer implementation is
copied. Each host's JSON format comes from that host's official reference. The
`AfterTool`-only delivery claim was read out of the Gemini CLI 0.66.0 bundle
(`executeToolWithHooks` in `bundle/chunk-RZ3ZVTZB.js:344483-344510`, which
appends `additionalContext` to the tool result and has no equivalent on
`BeforeTool`) and then confirmed against the running host; see VERIFICATION.md.
