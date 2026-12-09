# xerj (npm): Claude Code hooks for a local XERJ index

This package installs Claude Code hooks that point a coding agent at a XERJ index of
the folder it is working in. The engine itself is the `xerj` binary
(`curl -fsSL https://xerj.org/get | sh`); this package only offers `hooks`. It
requires Node 18 or later and has no runtime dependencies. It is unpublished
(`"private": true`).

```sh
npx xerj hooks install --mode augment --dry-run   # print the settings it would write
npx xerj hooks install --mode augment             # or hint | redirect
npx xerj hooks status
npx xerj hooks uninstall
```

Options: `--url` (loopback node only; default `$XERJ_URL` or `http://127.0.0.1:9200`),
`--prefix` (pin one; by default the prefix comes from the catalog),
`--scope project|user`, `--mcp NAME|none` (by default it is detected from
`.mcp.json`), `--max-redirects N` (default 2), `--no-session-start`, `--node PATH`,
`--xerj-bin PATH`, `--node-hint`.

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

## What the hook will never do

- It fails open. Any error, a node that does not answer within 150 ms connect /
  300 ms catalog / 700 ms search, a non-loopback URL, malformed input or an
  unindexed root prints nothing and exits 0. A 1.5 s watchdog bounds the whole
  process.
- It never emits `allow` or `updatedInput`, so it cannot widen permissions.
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
