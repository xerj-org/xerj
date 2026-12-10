# Research: token-efficient search/output tools for AI coding agents

Compiled 2026-12-08. Every claim below was read on the cited page or in the cited source
file on that date. Repos were shallow-cloned at HEAD (RTK at commit `15bbde24`, 2026-12-06).
"Claimed" means the vendor says it without a reproducible harness I could see; "measured"
means the source presents it as a measurement (still vendor-run unless noted). Anything
I could not verify is marked **UNVERIFIED**.

---

## 1. RTK — Rust Token Killer (github.com/rtk-ai/rtk)

**Core technique.** A CLI proxy (`rtk <cmd>`) that runs the real command and filters its
output (grouping, truncation, dedup, failure-only), plus agent hooks that rewrite shell
commands to `rtk ...` transparently. README: "when it runs `git status`, RTK runs `rtk git
status` and the agent reads a 3-line summary instead of 40 lines."
Promises (README): "**Never worse.** RTK never prints more than the command did." and
"**Nothing hidden.** Output that is cut says where the full version is, and `rtk bypass`
runs any command unfiltered". Built-in `Read`/`Grep`/`Glob` tools "pass through untouched
out of the box". Source: https://github.com/rtk-ai/rtk (README.md)

**Claude Code hook — how it emits the rewrite.** `hooks/claude/rtk-rewrite.sh`
(https://github.com/rtk-ai/rtk/blob/master/hooks/claude/rtk-rewrite.sh) is a thin shell
delegate: it reads stdin, takes `.tool_input.command` with jq, calls
`rtk rewrite -- "$CMD"`, and maps the exit code (0 = rewrite + allow rule matched,
1 = no equivalent / pass through, 2 = deny rule matched / pass through, 3 = ask or no rule
→ rewrite but let Claude Code prompt). Emission, verbatim:

```bash
if [ "$EXIT_CODE" -eq 3 ]; then
  # Ask: rewrite the command, omit permissionDecision so Claude Code prompts.
  jq -c --arg cmd "$REWRITTEN" \
    '.tool_input.command = $cmd | {
      "hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "updatedInput": .tool_input
      }
    }' <<<"$INPUT"
else
  # Allow: rewrite the command and auto-allow.
  jq -c --arg cmd "$REWRITTEN" \
    '.tool_input.command = $cmd | {
      "hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow",
        "permissionDecisionReason": "RTK auto-rewrite",
        "updatedInput": .tool_input
      }
    }' <<<"$INPUT"
fi
```

Note it copies the **whole** `tool_input` and only replaces `command` (matches the doc rule
that `updatedInput` replaces the entire input object, §12). The Rust equivalent
`pre_tool_use_rewrite_output` in `src/hooks/hook_cmd.rs` does the same
(`obj.insert("command", rewritten)` on a clone of `tool_input`). A security comment in
`src/hooks/rewrite_cmd.rs` says: "CRITICAL: PermissionVerdict::Default MUST map to exit 3
(ask), NOT exit 0. If Default were mapped to exit 0, any command without an explicit
permission rule would be auto-allowed — bypassing Claude Code's least-privilege default.
See: https://github.com/rtk-ai/rtk/issues/1155". I.e. RTK only emits `allow` when the
user's own allow rules would have allowed the original command; otherwise it rewrites
without a decision (or with `"ask"` + a review reason in the Rust hook path).

Rewrite rules live in `src/discover/rules.rs`: `^grep\s+` → `rtk grep`, `^rg\s+` →
`rtk rg` (both `savings_pct: 75.0`), `^(cat|head|tail)\s+` → `rtk read` (default
`savings_pct: 60.0`), `rtk ls` 65.0, `rtk find` 70.0, `rtk tree` 70.0. These
`savings_pct` values are static estimates used by `rtk discover`, not measurements.

**grep/rg compaction** (`src/cmds/system/search.rs`, `src/core/config.rs`, `src/lib.rs`):
- Runs the real grep/rg with `-0/--null` and parses `file\0line[:-]content`.
- Limits (config.rs `LimitsConfig::default`): `grep_max_results: 200`,
  `grep_max_per_file: 25`. CLI (lib.rs): `#[arg(long, default_value = "80")] max_len`
  ("Max line length"), `#[arg(long, default_value = "200")] max`.
- `clean_line` truncates long lines around the match: window starts at
  `char_pos.saturating_sub(max_len / 3)`, adds `...` on the cut sides.
- `compact_path`: paths longer than 50 chars with >3 components become
  `first/.../parent/file`.
- Per-file overflow line: `"  +{} more in {} {}\n"` with a recovery hint; skipped files:
  `"+{} more files{}\n"`. Hint in SQLite mode: `"[+{} hidden: rtk recall {}]"`.
- Only when capping actually shrank output does it switch to a grouped form with header
  `"{} matches in {} files:\n\n"`; otherwise it prints the faithful baseline
  (`file:line:content`), and it picks whichever is shorter ("so RTK never exceeds the real
  command").

**find** (`src/cmds/system/find_cmd.rs`, `src/core/truncate.rs`): default cap
`CAP_INVENTORY = 50` (also `CAP_ERRORS = 20`, `CAP_WARNINGS = 10`, `CAP_LIST = 20`).
Output: header `"{}F {}D:\n"`, then one line per directory `"{dir}/ {file file ...}"`
(dirs over 50 chars shown as `...` + last 47), `"+{} more"`, then an extension summary
`ext: .rs(12) .toml(2)` (top 5).

**ls** (`src/cmds/system/ls.rs`): "Filters directory listings into a compact tree format";
display cap `CAP_INVENTORY` (50); noise dirs (`node_modules`, `.git`, `target`, ...) in
`constants.rs::NOISE_DIRS`.

**cat/read** (`src/cmds/system/read.rs`, `src/core/filter.rs`): `FilterLevel` = `none |
minimal | aggressive`, plus `--max-lines`, `--head-lines`, `--tail-lines` windows.
`head <file>` → `rtk read --head-lines 10` (docs/guide/resources/what-rtk-covers.md).

**Savings claims.**
- Current README (claimed): "up to 90% less command output"; "every filter has to cut at
  least 20% to ship"; token counts "estimated as `bytes / 4`".
  https://github.com/rtk-ai/rtk
- Older README at tag v0.25.0, table "Token Savings (30-min Claude Code Session)"
  (claimed, "Estimates based on medium-sized TypeScript/Rust projects"):
  `ls`/`tree` 2,000→400 (-80%); `cat`/`read` 40,000→12,000 (-70%); `grep`/`rg`
  16,000→3,200 (-80%); total ~118,000→~23,900 (-80%).
  https://raw.githubusercontent.com/rtk-ai/rtk/v0.25.0/README.md
- Same old README, an example `rtk gain` "3 days session" printout (presented as real
  output, single user): overall 83.0% saved, but **`rtk grep` 26.5% avg** (15 calls) and
  **`rtk ls` 37.2%** (23 calls) — far below the -80% estimate. Useful as a reality check:
  grep compaction saves much less than test/git compaction.

---

## 2. mgrep (github.com/mixedbread-ai/mgrep)

**Technique.** Semantic (embedding) search CLI backed by the hosted Mixedbread Search
service; a background `mgrep watch` syncs files to a remote store (defaults: 1 MB/file,
1,000 files per sync). `-m` max results (env `MGREP_MAX_COUNT` default `10`), `-c/--content`
show content, `-a/--answer` LLM-synthesized answer. Claude Code plugin uses only
`SessionStart`/`SessionEnd` hooks to start/stop the watcher (plugins/mgrep/hooks/hook.json)
— no command rewriting.

**Output format** (src/commands/search.ts, `formatChunk`): one line per chunk, path +
line range + score; content only with `-c`:

```
`.${path}:${start_line}-${end_line} (${(score*100).toFixed(2)}% match)`
```
e.g. `./src/foo.ts:12-40 (87.21% match)`.

**Savings.** Claimed (vendor benchmark): "Reduces the token usage of your agent by 2x
while maintaining superior performance"; "In our 50-task benchmark, `mgrep`+Claude Code
used ~2x fewer tokens than grep-based workflows at similar or better judged quality."
"Win Rate (%) was calculated by using an LLM as a judge." No public harness seen.
https://github.com/mixedbread-ai/mgrep

---

## 3. ck (github.com/BeaconBay/ck)

**Technique.** Local semantic + lexical grep. `--sem` (embeddings), `--lex`/default regex,
`--hybrid` "using Reciprocal Rank Fusion". Tree-sitter-aware chunking; default model
`bge-small` "400-token chunks"; chunk-level incremental index ("80-90% cache hit rate for
typical code changes" — claimed). "Drop-in grep Compatibility ... Same flags, same
behavior, same output format" (`-n -A -B -l -L -R`). `--full-section` returns whole
functions. `--scores`, `--threshold`, `--topk`. MCP server tools `semantic_search`,
`regex_search`, `hybrid_search` with `page_size`, `top_k` ("default: 100 for MCP"),
`snippet_length` (example 200), cursor pagination.

**Output format.** Default = grep format. `--jsonl` "one JSON object per line
(recommended for agents)"; `--no-snippet` "Metadata only". JSONL field names
**UNVERIFIED** (not shown in README).

**Savings.** No token-savings number found. https://github.com/BeaconBay/ck

---

## 4. probe (github.com/buger/probe)

**Technique.** No index; ripgrep-speed scan + tree-sitter to return "complete AST blocks"
(whole functions/classes) instead of line fragments; Elasticsearch-style boolean query
syntax; BM25 default ranking (`--reranker bm25|tfidf|hybrid|hybrid2`, optional BERT
rerank). Token budgeting: `--max-tokens`, `--max-bytes`, `--max-results`; `--session <id>`
for pagination with "automatic deduplication" of already-returned blocks; `--dry-run`
"Output only file:line references". README argues "AI agents don't need embedding search"
because the LLM expands the query itself.

**Output format** (docs/probe-cli/search.md). Default `--format outline`:

```
src/auth/login.ts
├─ login (function) [15-42]
│  Handles user authentication with email/password
└─ validateCredentials (function) [44-58]
   Validates user credentials against database
```
JSON: `{"results":[{"file":..., "lines":{"start":15,"end":42}, "code":..., "score":0.892}],
"metadata":{"query":..., "total_matches":15, "returned":2}}`.

**Savings.** No numeric claim; README table says "Token awareness: Yes (`--max-tokens`,
session dedup)". https://github.com/buger/probe ,
https://github.com/buger/probe/blob/main/docs/probe-cli/search.md

---

## 5. ast-grep (ast-grep.github.io)

**Technique.** Structural search/rewrite with tree-sitter patterns
(`ast-grep --lang rust -p '<pattern>'`).

**Output format.** `--heading auto|always|never` (default `auto`: "Print heading for
terminal tty but not for piped output"; without heading "ast-grep will print the file
path before each match as prefix"). `-A/-B/-C` default 0. `--json[=pretty|stream|compact]`
(stream = one object per line). Match object: `text, range, file, lines, replacement?,
metaVariables?`. https://ast-grep.github.io/reference/cli/run.html ,
https://ast-grep.github.io/guide/tools/json.html

**AI usage.** Prompting page recommends an AGENTS.md line to default to ast-grep and
"Avoid using text-only search tools unless a plain-text search is explicitly requested";
experimental MCP server. **No token-savings claims.**
https://ast-grep.github.io/advanced/prompting.html
(RTK also ships `rtk ast-grep`: "Grouped by file, capped overflow; `--json` passes
through" — what-rtk-covers.md.)

---

## 6. codanna (github.com/bartolli/codanna)

**Technique.** Local index (`.codanna/`) of symbols + call graph + local embedding model
(~150 MB). Headline MCP/CLI call `semantic_search_with_context` "returns N semantic
matches, and for each match the symbol identity, signature, docstring, callees, callers,
and recursive impact analysis — five MCP tools fused into one query". Every result carries
`file:line` and a reusable `symbol_id`, plus a "Guidance:" next-step hint.

**Output format** (README sample, abridged verbatim):
```
1. extract_calls_recursive - Method at src/parsing/cpp/parser.rs:1002-1047 [symbol_id:1477]
   Similarity Score: 0.833
   ...
   extract_calls_recursive calls 3 function(s):
     -> Method function_name_at_def at src/parsing/cpp/parser.rs:377 [symbol_id:1451] (called at src/parsing/cpp/parser.rs:1008)
   2 function(s) call extract_calls_recursive:
     <- Method find_calls at src/parsing/cpp/parser.rs:885 [symbol_id:1467]
Guidance: Found one match with full context. ...
```

**Numbers.** Performance only (stated as measured, linked benchmarks page): "warm-server
lookups under 10 ms (0.3 ms exact, ~3 ms semantic)". **No token-savings number.**
https://github.com/bartolli/codanna

---

## 7. Serena (github.com/oraios/serena)

**Technique.** LSP-backed symbolic tools exposed over MCP (src/serena/tools/symbol_tools.py).
- `get_symbols_overview(relative_path, depth=-1, max_answer_chars=-1)` — "should be the
  first tool to call when you want to understand a new file"; returns "a JSON object
  containing symbols grouped by kind in a compact format".
- `find_symbol(name_path_pattern, depth=0, relative_path="", include_body=False,
  include_info=False, include_kinds, exclude_kinds, substring_matching=False,
  max_matches=-1, max_answer_chars=-1)` — name paths like `MyClass/my_method`, overload
  index `[i]`; `include_body` "Use judiciously"; `max_matches` "If exceeded, a shortened
  result is returned which allows refining the search".
- `find_referencing_symbols(name_path, relative_path, ...)` — "metadata about the
  referencing symbols as well as a short code snippet around the reference"
  (lsp_api.py uses `context_lines_before=1, context_lines_after=1`).

**Limits.** `default_max_tool_answer_chars: int = 150_000` (src/serena/config/serena_config.py).
`TextOutputUtils.limit_length` (src/serena/util/text_utils.py): if over the cap, tries a
list of progressively shorter renderings, prefixed by
`"The answer is too long ({n_chars} characters). You can adjust your query or raise the
max_answer_chars parameter."`; if none fit, returns only that message (no partial content).

**Savings.** Claimed, unquantified: "Serena's symbolic editing tools are less error-prone
and much more token-efficient than typical alternatives." (README).
https://github.com/oraios/serena

---

## 8. Aider repo-map

**Technique.** Tree-sitter tags (defs/refs) per file (`aider/repomap.py` imports
`tree_sitter`, `grep_ast`), a file graph where an edge referencer→definer is weighted by
`sqrt(num_refs)` × multipliers (×10 if identifier mentioned in chat; ×10 if
snake/kebab/camel and len ≥ 8; ×0.1 if starts with `_`; ×0.1 if defined in >5 files; ×50
if referencer is a chat file), ranked with `nx.pagerank(G, weight="weight",
personalization=...)`. Then a binary search over how many ranked tags to render so the
tree fits the budget (`ok_err = 0.15`, i.e. within 15%). Rendered lines are cut at 100
chars (`line[:100]`). Docs: "graph ranking algorithm, computed on a graph where each source
file is a node and edges connect files which have dependencies."

**Budget.** Docs: "`--map-tokens` switch, which defaults to 1k tokens" (class default
`map_tokens=1024`); "does expand the repo map significantly at times, especially when no
files have been added to the chat". CLI `--map-multiplier-no-files` "default: 2" (the
`RepoMap` class default is `map_mul_no_files=8`; the CLI value overrides it).

**Output format** (docs sample, verbatim excerpt):
```
aider/coders/base_coder.py:
⋮...
│class Coder:
│    abs_fnames = None
⋮...
│    def run(self, with_message=None):
⋮...
```
**Savings.** No numeric claim. https://aider.chat/docs/repomap.html ,
https://github.com/Aider-AI/aider/blob/main/aider/repomap.py

---

## 9. zoekt and livegrep

**zoekt** (github.com/sourcegraph/zoekt). Positional trigram index (doc/design.md: "We
build an index of ngrams (n=3), where we store the offset of each ngram's occurrence";
regex handled by extracting literal strings). Ranking signals listed in design.md: atoms
matched, closeness, word-boundary match quality, file update time, filename length,
comment/string, "symbol ranking: it the match a symbol definition?" (ctags); optional
BM25 via `UseBM25Scoring` ("each match in a file is treated as a term"). Results are
**grouped per file**: `FileMatch{FileName, Repository, Language, LineMatches |
ChunkMatches, Score}` (api.go); `ChunkMatch` = "a set of non-overlapping matches within a
contiguous range of lines", with `Content`, `Ranges`, `SymbolInfo`, `Score`,
`BestLineMatch`. Display caps `MaxDocDisplayCount` (files), `MaxMatchDisplayCount`
("after collating and sorting"), search caps `ShardMaxMatchCount`, `TotalMaxMatchCount`;
`NumContextLines`. CLI output (cmd/zoekt/main.go): `fmt.Printf("%s%s:%d:%s%s\n", repo,
FileName, LineNumber, line, debug)` — grep-style, files in score order.

**livegrep** (github.com/livegrep/livegrep). Regex search over a prebuilt in-memory /
mmapped index, RE2 regex; index ~3-5× text size (README). Result JSON
(server/api/types.go): **per line, not grouped** — `Result{tree, version, path, lno,
context_before[], context_after[], bounds[2], line}` plus separate `file_results` for
path matches; query proto has `max_matches`, `filename_only`, `context_lines`. Index
data structure (suffix array) **UNVERIFIED** — not stated on the README.

---

## 10. Sourcegraph Cody / Amp

**Cody** (blog "How Cody understands your codebase",
https://sourcegraph.com/blog/how-cody-understands-your-codebase): moved off embeddings
("We previously used an embedding model (text-embedding-ada-002 from OpenAI)"; reasons:
code sent to a third party, vector DB grows with codebase, ">100,000 repositories is
complex and resource-intensive") to Sourcegraph search: "Cody incorporates an adapted form
of the BM25 ranking function"; multiple context providers, then "creates a global ranking"
and "takes the first N snippets returned (N being a function of the length of each
snippet)". No token or recall numbers in the post. Local keyword search "extracting
stemmed keywords and removing stop words" per a Sourcegraph whitepaper (seen only as a
search-result summary — **UNVERIFIED** directly).

**Amp.** Only verified item: "The Librarian ... a subagent built for searching remote
codebases ... all public code on GitHub as well as your private GitHub repositories"
(https://ampcode.com/news/librarian). Amp's local search tool design and output format:
**UNVERIFIED** (manual page did not describe it).

---

## 11. Claude Code's built-in Grep tool

Source: https://code.claude.com/docs/en/tools-reference (Grep tool behavior, Glob, Bash
output limits).
- "Grep is built on ripgrep and uses ripgrep's regex syntax, not POSIX grep."
- Output modes: "`files_with_matches`: file paths only, no line content. This is the
  default." / "`content`: matching lines with file and line number." / "`count`: match
  count per file, followed by a total across all matching files. The total covers every
  match even when the tool's `head_limit` or `offset` parameters truncate the listed
  per-file entries." Also `glob`, `type`, `multiline: true`; respects `.gitignore`.
- **Important for XERJ:** "On macOS, Linux, and WSL, Claude Code leaves Glob and Grep out
  of the default tool set, and Claude searches with `find` and `grep` through the Bash
  tool instead. In Claude's shell those two commands run embedded versions of `bfs` and
  `ugrep`, and the searches reach your hooks and permission rules as `Bash` calls."
  → a Bash PreToolUse hook sees every default-config search on Linux/macOS.
- Glob: "Results are sorted by modification time and capped at 100 files."
- Bash output: valid results "Inline up to roughly 30,000 characters by default. Past
  that, the path of a file saved to the session directory ... plus a preview of up to 2,000
  characters." `BASH_MAX_OUTPUT_LENGTH` default 30,000, ceiling 150,000;
  `bashOutputMaxChars` up to 128,000. Exit 1 counts as valid for `grep`, `rg`, `find`, etc.
- `cat/grep/rg` on one file with no pipes counts as a read for the read-before-edit check.
- **UNVERIFIED on this page:** `head_limit` default value, and `-n` / `-A/-B/-C`
  parameters (not described in the current docs text).

---

## 12. Claude Code hooks: PreToolUse / PostToolUse schema (precise)

Source: https://code.claude.com/docs/en/hooks (fetched as hooks.md, 2026-12-08).

**PreToolUse input** for Bash: `"tool_name": "Bash", "tool_input": {"command": "npm test",
"description": "Run test suite", "timeout": 120000, "run_in_background": false}`.

**PreToolUse decision control** — fields inside `hookSpecificOutput` (verbatim table):
- `permissionDecision`: "`"allow"` skips the permission prompt, except for actions no mode
  auto-approves and reads from network paths. ... `"deny"` prevents the tool call. `"ask"`
  prompts the user to confirm. `"defer"` ends the turn so the tool can be resumed later,
  and requires non-interactive mode with the `-p` flag. Deny and ask rules are still
  evaluated regardless of what the hook returns"
- `permissionDecisionReason`: "For `"ask"`, shown to the user in the permission prompt.
  ... For `"deny"`, shown to Claude. For `"allow"` and `"defer"`, written to the debug log
  only"
- `updatedInput`: "Modifies the tool's input parameters before execution. Replaces the
  entire input object, so include unchanged fields alongside modified ones. Claude Code
  evaluates permission rules and a Bash command's auto-background eligibility against the
  input your hook returns, not the input Claude sent. Combine with `"allow"` to
  auto-approve, or `"ask"` to show the modified input to the user. For `"defer"`, ignored.
  With no `permissionDecision`, auto mode can deny the changed call"
- `additionalContext`: "String added to Claude's context alongside the tool result."
- "When multiple PreToolUse hooks return different decisions, precedence is `deny` >
  `defer` > `ask` > `allow`."
- Example (verbatim):
```json
{
  "hookSpecificOutput": {
    "hookEventName": "PreToolUse",
    "permissionDecision": "allow",
    "permissionDecisionReason": "My reason here",
    "updatedInput": { "field_to_modify": "new value" },
    "additionalContext": "Current environment: production. Proceed with caution."
  }
}
```
- Top-level `decision`/`reason` are deprecated for PreToolUse ("`"approve"` and `"block"`
  map to `"allow"` and `"deny"`").

**Does `updatedInput` work for Bash?** Yes: "`PreToolUse`: `updatedInput` directly under
`hookSpecificOutput` replaces a tool's arguments before it runs", and the auto-mode
section says "a `command` hook in settings or a plugin's hooks file can change Bash,
PowerShell, Monitor, Edit, Write, and NotebookEdit calls without this denial." **Does it
require `"allow"`?** No, not for PreToolUse — it may be paired with `"allow"`, `"ask"`, or
nothing (ignored only with `"defer"`). Caveat in auto mode: "When your hook returns
`updatedInput` with no `permissionDecision` in auto mode, Claude Code can deny the changed
call" with text "a hook changed this call's input after auto mode reviewed it"; if Claude
repeats the changed input, "Any `updatedInput` it returns is dropped". (Contrast:
`PermissionRequest`'s `updatedInput` is "For `"allow"` only"; `AskUserQuestion`/
`ExitPlanMode` "need `updatedInput` paired with `"allow"`".)
**Monitor:** a hook with a `Bash` matcher also runs on Monitor shell commands, "but its
`allow` and `updatedInput` have no effect on them"; use a matcher like `Bash|Monitor`.
**Exit codes:** exit 2 on PreToolUse "Blocks the tool call" (stderr = denial reason);
"Exit code other than 0 or 2 ... To return a JSON decision, exit 0".

**PostToolUse decision control** (verbatim table):
- `decision`: "`"block"` adds the `reason` next to the tool result. Claude still sees the
  original output; to replace it, use `updatedToolOutput`"
- `reason`, `additionalContext`, `classifierContext` (auto-mode classifier note,
  v2.1.236+, capped 2,000 chars, discarded for `Read`/`Grep`/`Glob`)
- `updatedToolOutput`: "Replaces the tool's output with the provided value before it is
  sent to Claude. The value must match the tool's output shape."
- `updatedMCPToolOutput`: "Replaces the output for MCP tools only. Prefer
  `updatedToolOutput`, which also works for built-in tools"
- Bash example (verbatim): `{"hookSpecificOutput": {"hookEventName": "PostToolUse",
  "additionalContext": "...", "updatedToolOutput": {"stdout": "[redacted]", "stderr": "",
  "interrupted": false, "isImage": false}}}`
- Warnings: "`updatedToolOutput` only changes what Claude sees. The tool has already run";
  "If your replacement value doesn't match a built-in tool's output shape, Claude can get
  what the tool returned instead of your replacement." Exit 2 on PostToolUse: "Shows
  stderr to Claude; the tool already ran". A `Bash`-matcher PostToolUse hook doesn't run
  for Monitor.

---

## Summary table

| Technique | Tool | Measured / claimed saving (source) | Applicability to XERJ (`xerj rg`, `xerj find/def/refs`, PreToolUse hook) |
|---|---|---|---|
| PreToolUse hook rewrites Bash command via `updatedInput` (whole `tool_input` copied, `command` replaced); `allow` only when user's own rules allow, else no decision / `ask` | RTK | n/a (mechanism) — hooks.md + rtk-rewrite.sh | **Direct template** for the `rg/grep → xerj rg` hook. Copy the permission discipline (issue #1155): never emit `allow` for a command the user's rules wouldn't allow. Use `Bash|Monitor` matcher if Monitor matters. |
| grep output: keep `file:line:content`, per-file cap 25, total 200, line cut 80 chars centred on match, path shortening >50 chars, `+N more in file` + recovery hint; emit compact form only if shorter than raw | RTK `rtk grep/rg` | Claimed -80% (v0.25.0 README est.); example `rtk gain` shows **26.5%** for grep, 37.2% for ls (old README); rule estimate 75% (rules.rs) | High. Same grep-compatible shape keeps agents' parsers working; "never larger than raw" and "say where the rest is" are cheap invariants. XERJ can do better because the index can rank files (RTK sorts alphabetically). Expect real grep savings nearer 25-40% than 80% unless results are ranked/deduped. |
| find/ls: group files by directory on one line, `NF ND:` header, cap 50, extension histogram | RTK `rtk find/ls` | Claimed -80% ls (est.); rule est. find 70%, ls 65% | Medium for `xerj find`: dir-grouped one-liners compress well. |
| Remote semantic search, one line per chunk `path:start-end (NN.NN% match)`, content opt-in | mgrep | Claimed ~2x fewer tokens, own 50-task benchmark, LLM judge (mgrep README) | Format idea: location-only by default, content behind a flag. XERJ has local hybrid search; no remote upload needed. |
| Local hybrid (BM25 regex + embeddings, RRF), grep-compatible flags/output, JSONL, `--full-section` | ck | None found | Closest analogue to `xerj rg` + semantic mode; confirms grep-flag compatibility as a design goal. |
| AST-block results, BM25, `--max-tokens` budget, session dedup, outline format | probe | None numeric ("Token awareness: Yes") | High: a token budget flag and session dedup (don't re-send blocks already shown) map cleanly onto XERJ's index. |
| Structural pattern search; `--heading never` path-prefix lines; JSON stream | ast-grep | None | Low for output; relevant only if XERJ adds structural queries. |
| Symbol + callers/callees + impact in one call, `file:line [symbol_id]`, "Guidance:" hint | codanna | Latency only (0.3 ms exact, ~3 ms semantic — stated measured) | High for `xerj def/refs`: stable ids + next-step hint line; but keep one line per hit by default. |
| LSP symbol tools, name paths, `max_matches` → shortened listing, 150,000-char cap with progressive shortening | Serena | Claimed "much more token-efficient", no number | Medium: the progressive-shortening fallback (full → shorter → message) is a good pattern for over-budget results. |
| Tree-sitter tags + weighted PageRank, binary search to fit `--map-tokens` (default 1k) within 15%, 100-char line cut | Aider repo-map | None numeric | High for an overview/`map` command: rank by reference graph and fit a token budget rather than truncating. |
| Positional trigrams; per-file `FileMatch` with ranked `ChunkMatches`; symbol-definition boost; display caps after sorting | zoekt | None | High: rank files then cap (rather than first-N); boost definition lines; CLI stays grep-style `file:line:text`. |
| Regex over mmapped index; per-line results with context arrays | livegrep | None | Low: ungrouped per-line JSON is the less token-efficient shape. |
| BM25 search over Sourcegraph, global rank across providers, take first N by snippet length | Cody | None (blog gives no numbers) | Validates lexical BM25 + snippet-length budgeting; embeddings were dropped for scale/privacy. |
| Built-in Grep: `files_with_matches` default, `content`, `count`; Linux/macOS default sessions use Bash `grep`/`find` (embedded ugrep/bfs) | Claude Code | n/a | Critical: on Linux/macOS the agent's searches arrive as **Bash** calls, so the PreToolUse Bash hook covers them; default output mode suggests `xerj rg` should make `-l`-style output cheap. Bash output >~30,000 chars goes to a file + 2,000-char preview. |
| PostToolUse `updatedToolOutput` replaces built-in tool output (Bash shape `{stdout, stderr, interrupted, isImage}`) | Claude Code hooks | n/a | Alternative/complement: compact real `rg` output after the fact without changing the command (tool still ran at full cost; only context shrinks). |

Not verified / not found: per-tool independent token measurements (none of the tools
publish a reproducible harness I could see); ck JSONL field names; livegrep index
structure; Amp local search design; Claude Code Grep `head_limit` default.
