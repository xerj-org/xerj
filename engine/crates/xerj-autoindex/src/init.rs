//! `xerj init` — wire XERJ into the coding agents already installed here.
//!
//! The adoption lesson from the agent-tool field is one-command setup: the
//! tools that got used are the ones a user (or an agent) could wire in with a
//! single command that writes the right config files and gets out of the way.
//! This does exactly that, and nothing else: detect which agent surfaces
//! exist, write the smallest useful teaching file for each, register the MCP
//! server, and never touch a byte we did not write without a `.bak` backup.
//!
//! Deliberately NOT here: prompt rewriting, command interception, or anything
//! that changes what the agent was going to do. XERJ is a tool the agent
//! calls; init makes the tool visible and says, in the file each agent
//! actually reads, when it beats grep and when grep is right.
//!
//! Claude Code reads `CLAUDE.md` and not `AGENTS.md` (measured: a project
//! with only `AGENTS.md` gave a Claude Code session none of its text); the
//! other agents read `AGENTS.md`. So init writes one short marked section to
//! each. Skills are written even when `.claude/` is absent:
//! a fresh clone has none, and that used to mean no teaching file at all.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// `--help` for `xerj init`. `hub` is this build's [`xerj_common::hub::hub_key_configured`]:
/// a build with no signing key does not write the hub teaching files and must
/// not tell the reader that `xerj "<question>"` asks the hub (that command
/// exits 5 there).
fn usage(hub: bool) -> String {
    let hub_skill = if hub {
        "    .claude/skills/xerj-hub/SKILL.md\n                                 teach `xerj \"<question>\"`: when to ask the\n                                 hub, `--def`, what each exit code means\n"
    } else {
        ""
    };
    let hub_rule = if hub {
        "    .cursor/rules/xerj-hub.mdc   the hub teaching file for Cursor (if .cursor/)\n"
    } else {
        ""
    };
    let hub_next = if hub {
        "Public libraries,\nstandards and advisories need no indexing: `xerj \"<question>\"` asks the hub.\n"
    } else {
        "This build has no hub signing key, so `xerj \"<question>\"` is not available\n(it exits 5). For public libraries, use `xerj corpus` and `xerj code`.\n"
    };
    let verify = verify_lines("xerj");
    format!(
        "\
xerj init — wire XERJ into the coding agents installed in this project

USAGE:
    xerj init [OPTIONS]

Detects agent surfaces in the current directory and writes the minimal
config for each — with a .bak backup for any file it edits (CLAUDE.md and
AGENTS.md get none: init changes only its own marked section there):

    .mcp.json                    register the `xerj mcp` server (Claude Code
                                 project scope; merged, other servers kept)
    .cursor/mcp.json             the same registration for Cursor (if .cursor/)
    .claude/skills/xerj/SKILL.md teach `xerj search` / `xerj def`, when they
                                 beat grep, and finding a skill by task
                                 (written even when .claude/ does not exist yet)
{hub_skill}    .cursor/rules/xerj.mdc       same teaching file for Cursor (if .cursor/)
{hub_rule}    .codex/config.toml           register `xerj mcp` for Codex (if .codex/;
                                 trusted projects only; other servers kept)
    opencode.json                register `xerj mcp` for OpenCode (if
                                 opencode.json, opencode.jsonc, or .opencode/,
                                 or when OpenCode is set up on this machine)
    .opencode/plugins/xerj.js    add the index search to each OpenCode prompt
                                 and the matching code to its search results
                                 (same condition; delete the file to stop it)
    .agents/plugins/xerj/        the same for Antigravity, `agy` (if .agents/,
                                 or when agy has run on this machine; delete
                                 the folder to stop it)
    .gemini/settings.json        register `xerj mcp` for Gemini CLI (if .gemini/)
    .qwen/settings.json          register `xerj mcp` for Qwen Code (if .qwen/)
    .kiro/settings/mcp.json      register `xerj mcp` for Kiro (if .kiro/)
    .factory/mcp.json            register `xerj mcp` for Factory Droid (if .factory/)
    ~/.hermes/config.yaml        register `xerj mcp` for Hermes Agent (if
                                 ~/.hermes/, plus profiles/*/config.yaml)
    CLAUDE.md                    the short XERJ section Claude Code reads
                                 (Claude Code does not read AGENTS.md).
                                 Appended between `<!-- xerj:begin`
                                 and `<!-- xerj:end -->` markers, or the file
                                 is created; .claude/CLAUDE.md is used when
                                 only that one exists. --no-claude-md skips it
    AGENTS.md                    the same section for every other agent
                                 (appended if the file exists, created otherwise)

The section says what the hooks already put in front of the agent, then the
shell commands `xerj search`, `xerj def` and `xerj rg` and the MCP tools
`xerj_search` and `xerj_def` for what is not there. It
carries this folder's `--prefix` when the node's catalog has it indexed. A
re-run that finds the folder indexed replaces the marked section in place
and nothing else; a re-run that cannot tell keeps it.
`xerj init --notes --remove` deletes it from both files. A file that already
names `xerj search` outside the markers is yours and is kept.

The teaching files carry an `xerj-init-version` marker. A re-run upgrades one
an older init wrote and nobody edited (with a .bak); an edited file, or one
without the marker, is yours and is kept.

OPTIONS:
    --url <U>       node endpoint baked into the MCP config
                    (default $XERJ_URL or http://localhost:9200)
    --dry-run       print what would be written, write nothing
    --platform <HOST>
                    also wire a host even when its project directory or
                    marker is absent (claude, cursor, codex, opencode,
                    gemini, antigravity, qwen, kiro, factory, hermes)
    --no-claude-md  do not create or edit CLAUDE.md
    --no-hooks      skip automatic search hook installation during `xerj init`
    --memory        opt in to project-local Claude Code session handoff (macOS/Linux)
    --hooks         manage search hooks directly (installed by default during
                    `xerj init` on loopback Unix nodes): prefetch + rewrite +
                    shell guard for Claude Code, advisory hint for Gemini
    --mode <M>      with --hooks: prefetch,rewrite (Claude default), prefetch,
                    compact, rewrite, memory (comma list), or hint
                    (the advisory line; Gemini's only mode)
    --no-shell-guard
                    with --hooks: leave Bash commands alone (see below)
    --host <HOST>   with --hooks: claude (default) or gemini
    --notes         with --remove: delete the marked XERJ section from
                    CLAUDE.md and AGENTS.md (a file that held nothing
                    else is deleted)
    --remove        with --memory, --hooks or --notes, remove only that
                    feature; keep data
    --disable-feedback
                    accepted; turns off the feedback invitation on help
                    screens. Honoured in any position (env XERJ_DISABLE_FEEDBACK)
    -h, --help      this help

With --memory, init manages only SessionEnd/SessionStart hooks in
.claude/settings.local.json. User/assistant text is PII-redacted, saved locally
and indexed on the chosen loopback node in the background. The next session
gets bounded, cited excerpts, not an LLM summary. No key is saved. Private
archives and pending work stay in .claude/xerj-memory/; --remove retains them.
Read tools/session-memory/README.md for limits, inspection and deletion.

With --hooks, init merges hooks into .claude/settings.json. They act only when
the loopback node catalog confirms this exact folder was indexed, and fail open.
The default is prefetch,rewrite: UserPromptSubmit adds the `xerj prefetch` page
for code questions (numbered lines of the ranked files and referenced
definitions, at most 9700 bytes, silent on conversational prompts, nothing after
4 s), and PostToolUse Grep|Bash re-renders Grep results and standalone or
head-piped rg/grep Bash results via `xerj rg --keep-top 3 --code` (ranked,
grouped by file, keeping every match up to 8000 characters plus the code around
the best matches, failing open on unsupported flags, redirects or complex shell
constructs). Pass `--mode prefetch` to
skip rewrite/compact, `--mode compact` for Grep compaction without Bash,
or add `memory` to recall notes on UserPromptSubmit and capture edits under
notes/ on PostToolUse Write|Edit.
--mode hint installs the earlier advisory line instead: Grep/Glob, a Bash
command that runs rg, grep, find, fd, ag or ack (how Claude Code searches when
it has no Grep tool), or the third Read can add a one-line hint naming the
project-scoped search, at most once per ten matching calls per session (up to
64 sessions retained); other Bash commands are ignored.
The shell guard (PreToolUse Bash, on unless --no-shell-guard, needs no node)
touches only a wait loop that cannot end: Claude Code runs a command as
bash -c \"<command>\", so `while pgrep -f \"run.sh\"; do sleep 30; done` finds
its own shell. Such a pattern is rewritten to `[r]un.sh`, or the call is denied
with the PID-based alternative when it cannot be rewritten. Private
counters/backups live in .claude/xerj-hints/. Configure/remove --memory and
--hooks separately.
With --hooks --host gemini, use .gemini/settings.json and .gemini/xerj-hints/.
Gemini's AfterTool appends a hint after grep_search/search_file_content, glob or
the third read_file; BeforeTool cannot deliver advisory context to the model.
Remove with --hooks --host gemini --remove. Neither host's setup changes the
other. Restart the selected host after setup. See tools/search-hints/README.md.

After ordinary init: restart the agent session so it picks up the new files, then
`xerj autoindex <folder> --prefix <name>` anything you want searchable.
Pass that same `--prefix <name>` to `xerj search` and `xerj def`; without it
they search the default `ax` prefix. If you index this folder under a prefix of
your own, run `xerj init` again after: it writes that prefix into the CLAUDE.md
and AGENTS.md commands. {hub_next}init also prints the MCP registration line for each client.

{verify}

Auth: nothing secret is written (`.mcp.json` is meant to be committed). For a
loopback node the MCP server reads <data-dir>/admin.key by itself and says so
on stderr; for any other node add \"XERJ_AUTH\": \"ApiKey <key>\" to the env
block — init prints which case you are in.
"
    )
}

/// The teaching file. Only its `description` is in an agent's context before
/// the skill is opened, so the description carries the whole decision: what
/// the two tools return, and when grep is the right tool instead. MCP tools
/// lead and the shell commands are the fallback, as in [`notes_section`].
/// The body stays short: tools, the prefix rule and the stale-index step. No
/// field-report request: `xerj init` is setup, and setup never asks for
/// feedback (user decision, 2026-12-09); a field report is the user's yes/no.
fn skill_md() -> String {
    "---\nname: xerj\ndescription: Search this machine's indexed code and docs. `xerj search` or MCP `xerj_search` ranks passages, `xerj def` or `xerj_def` finds a definition, `xerj rg` is grep with the code around the matches. Also how to index.\n---\n\n\
     # XERJ: local code search\n\n\
     When a request already comes with XERJ's lines from the files (`N: text` is line N), answer from them; look up only what they do not show.\n\n\
     - `xerj search \"<2-4 keywords>\"` (MCP `xerj_search` `{query, prefix?}`): ranked passages in LeanT wire by default (`ok path:line : kind` + 1-space verbatim lines, `in <dir>/` prefix factoring). Pass `format: \"leant\"` (CLI `--leant`) for locators only, or `--text` for legacy prose.\n\
     - `xerj def <symbol>` (MCP `xerj_def` `{symbol, prefix?}`): where a symbol is defined in LeanT wire (`path:line` and verbatim declaration; `--leant` for locators only).\n\
     - `xerj rg <pattern> .`: rg with ranked output and the code around the best matches.\n\n\
     Use words the code would use: keywords always count, meaning only over an index that a trained model embedded. A passage is the actual code at that path; cite its `path:line`.\n\n\
     - Index once: `xerj autoindex <folder> --prefix <name>` (a re-run is incremental). Pass it as `prefix` (shell: the same `--prefix <name>`); else the default `ax` prefix.\n\
     - A stale-index note, or a miss on code written after indexing: run the autoindex line again.\n\
     - Find an installed skill by task: `xerj autoindex --skills` once, then `xerj search --prefix skills \"<what you want to do>\"`.\n"
        .to_string()
}

/// First line of the section init writes to `CLAUDE.md` and `AGENTS.md`.
/// [`NOTES_BEGIN`] is the stable prefix a re-run and `--notes --remove` look
/// for; the rest of the line tells a reader how to delete the section.
const NOTES_BEGIN: &str = "<!-- xerj:begin";
const NOTES_END: &str = "<!-- xerj:end -->";

/// The one section an agent has in context from its first turn. Claude Code
/// reads it from `CLAUDE.md`, every other agent from `AGENTS.md`.
///
/// It is short on purpose (it is paid for on every turn). It says first what
/// init's hooks put in front of the agent: until rc.107 it opened with "start
/// lookups with XERJ", so agents searched again for what the page of the
/// prompt already showed, one more call. No obligation language (llms.txt
/// study, mistake 1).
///
/// The shell commands come before the MCP tools. A client that defers tool
/// schemas (Claude Code) needs one call to load a tool and one to use it; the
/// command is one call.
///
/// `prefix` is this folder's prefix from the node's catalog, when it is
/// indexed. A prefix of the user's own goes into the commands, so they work
/// as written. With no prefix known the folder may yet be indexed under any
/// name (init's own next step is `xerj autoindex <folder> --prefix <name>`),
/// so the section states the rule instead: a bare `xerj search` then answers
/// "no indices named ax-*" (field report 2026-10-15). A folder known to sit
/// under the default `ax` prefix gets the same text as an unindexed one:
/// init, then a plain `xerj autoindex .`, leaves nothing to rewrite. `url`
/// is added only when init was pointed at a node other than the default.
///
/// `file` (`CLAUDE.md` or `AGENTS.md`) is named in the begin line, so the two
/// files init creates are never byte-identical: a byte-identical pair that
/// appears after an index run makes every later `xerj autoindex .` stop with
/// exit 3 (`stale-resume-plan`, "appeared after the resume plan was frozen")
/// until `--fresh`.
fn notes_section(file: &str, prefix: Option<&str>, url: &str) -> String {
    let own = prefix.filter(|p| *p != "ax");
    let flags = notes_flags(prefix, url);
    let index = format!("xerj autoindex .{flags}");
    let arg = own
        .map(|p| format!(", prefix: \"{p}\""))
        .unwrap_or_default();
    let refresh = if own.is_some() {
        format!("Stale or new code: `{index}`.")
    } else {
        format!("Index: `{index}`; with `--prefix <name>`, pass that name as `prefix` (shell: `--prefix <name>`).")
    };
    format!(
        "{NOTES_BEGIN} (written to {file} by `xerj init`; `xerj init --notes --remove` deletes it) -->\n\
         ## Code search: XERJ\n\n\
         A request may already come with the lines XERJ found for it in this project's files (`N: text` is line N): answer from them, and open or search only what they do not show. `rg` and `grep` results come with the code around the best matches.\n\n\
         With no such lines, start with `xerj search{flags} \"<2-4 keywords>\"` (the matching code, by `path:line`) or `xerj def{flags} <symbol>` (a definition); an exact string: `xerj rg <pattern> .`.\n\
         MCP: `xerj_search` `{{query: \"<2-4 keywords>\"{arg}}}`, `xerj_def` `{{symbol{arg}}}`. {refresh}\n\
         {NOTES_END}\n"
    )
}

/// The flags the section's commands carry: a prefix of the user's own, and
/// the node when it is not the default one.
fn notes_flags(prefix: Option<&str>, url: &str) -> String {
    let mut flags = String::new();
    if let Some(p) = prefix.filter(|p| *p != "ax") {
        flags.push_str(&format!(" --prefix {p}"));
    }
    if url != DEFAULT_URL {
        flags.push_str(&format!(" --url {url}"));
    }
    flags
}

/// Byte range of the marked section in `text`, end marker included, or
/// `None` when there is no complete one.
fn notes_span(text: &str) -> Option<(usize, usize)> {
    let begin = text.find(NOTES_BEGIN)?;
    let end = begin + text[begin..].find(NOTES_END)? + NOTES_END.len();
    Some((begin, end))
}

/// `text` with the marked section taken out, or `None` when it has none.
/// Everything else is kept byte for byte, minus the line break that ends the
/// section and the one blank line init puts in front of it.
fn without_notes(text: &str) -> Option<String> {
    let (begin, end) = notes_span(text)?;
    let after = &text[end..];
    let after = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))
        .unwrap_or(after);
    let before = &text[..begin];
    let before = if before.ends_with("\n\n") {
        &before[..before.len() - 1]
    } else {
        before
    };
    Some(format!("{before}{after}"))
}

/// True when `text` is init's marked section and nothing else: a CLAUDE.md
/// or AGENTS.md that init created. The stale-index check skips such a file
/// (it holds no page of the user's the index could be missing), so running
/// init after `xerj autoindex` does not make every search say the index is
/// stale.
pub(crate) fn holds_only_init_notes(text: &str) -> bool {
    without_notes(text).is_some_and(|rest| rest.trim().is_empty())
}

/// Write, replace or keep the marked section in `path`. Returns the report
/// line. A file with no markers that already names the commands belongs to
/// the user (or to an older init whose section was not marked) and is kept.
///
/// `replace` is false when this run could not tell whether the folder is
/// indexed (no node answered): a section an earlier run wrote with the
/// folder's prefix is then kept, not rewritten to the "index this folder"
/// form, so a re-run and the `--dry-run` check do not depend on the node.
fn write_notes(path: &Path, section: &str, replace: bool, dry: bool) -> Result<String, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_file(path, section, dry).map_err(|e| e.to_string())?;
            return Ok(report("wrote", path, dry));
        }
        // Unreadable but present (not UTF-8, no permission): never replace it.
        Err(e) => {
            return Err(format!(
                "could not read {} ({e}); not touching it",
                path.display()
            ))
        }
    };
    let (next, action) = match notes_span(&text) {
        Some(_) if !replace || text.contains(section) => return Ok(report("kept", path, dry)),
        Some((begin, end)) => {
            let tail = &text[end..];
            let tail = tail.strip_prefix('\n').unwrap_or(tail);
            (format!("{}{section}{tail}", &text[..begin]), "updated")
        }
        None if text.contains("xerj search") || text.contains("xerj def") => {
            return Ok(format!(
                "{} (it names xerj outside the `xerj:begin` markers: yours, not edited)",
                report("kept", path, dry)
            ));
        }
        None => {
            let gap = if text.is_empty() || text.ends_with("\n\n") {
                ""
            } else if text.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            (format!("{text}{gap}{section}"), "appended")
        }
    };
    // No `.bak`: only the marked section changes, every other byte stays,
    // and `--notes --remove` gives the original back. A `CLAUDE.md.bak` or
    // `AGENTS.md.bak` beside the file would be indexed as a second copy of
    // it, and `xerj autoindex` then exits 3.
    write_file(path, &next, dry).map_err(|e| e.to_string())?;
    Ok(report(action, path, dry))
}

/// The file Claude Code loads for this project: `CLAUDE.md` when it exists,
/// else `.claude/CLAUDE.md` when only that one does, else a new `CLAUDE.md`.
fn claude_md_path(cwd: &Path) -> PathBuf {
    let root = cwd.join("CLAUDE.md");
    let nested = cwd.join(".claude/CLAUDE.md");
    if !root.exists() && nested.exists() {
        nested
    } else {
        root
    }
}

/// `xerj init --notes --remove`: take the marked section out of every file
/// init may have put it in. A file that held nothing else is deleted. No
/// `.bak` is written: only bytes init wrote are taken out (see
/// [`write_notes`]).
pub(crate) fn remove_notes(cwd: &Path, dry: bool) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for rel in ["CLAUDE.md", ".claude/CLAUDE.md", "AGENTS.md"] {
        let path = cwd.join(rel);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(rest) = without_notes(&text) else {
            continue;
        };
        if rest.trim().is_empty() {
            if !dry {
                fs::remove_file(&path).map_err(|e| e.to_string())?;
            }
            out.push(report("removed", &path, dry));
        } else {
            write_file(&path, &rest, dry).map_err(|e| e.to_string())?;
            out.push(report("cleaned", &path, dry));
        }
    }
    if out.is_empty() {
        out.push(
            "  no marked XERJ section found in CLAUDE.md or AGENTS.md; nothing to remove".into(),
        );
    }
    Ok(out)
}

/// The last thing init prints: one command, what it prints when the wiring is
/// complete, and one question that proves the agent has the text in context.
fn verify_lines(bin: &str) -> String {
    format!(
        "Verify:\n\
         \x20 {bin} init --dry-run\n\
         \x20 expected: every file line starts with `kept` (nothing left to write)\n\
         \x20 `would update` on CLAUDE.md or AGENTS.md: this folder was indexed under its own prefix since; run `{bin} init` once more\n\
         \x20 then, in a new Claude Code session, ask: which xerj tools does CLAUDE.md name?\n\
         \x20 expected: an answer that names `xerj_search` and `xerj_def` (shell: `xerj search`, `xerj def`)"
    )
}

/// The second teaching file (Corpus Hub v2, plan section 9): when to ask the
/// hub instead of searching local files, the one line that does it, the exact
/// form, what each exit means, and how to stop a node safely.
///
/// Kept as a raw string rather than a `.md` asset: the repository ignores
/// `*.md` by default, and a `include_str!` of an ignored file compiles on a
/// developer machine and fails in CI.
///
/// Rules this text follows (docs/research/llms-txt-2026-09/README.md section
/// 6): no obligation language; every step ends with what success looks like;
/// no line over 300 characters. The per-client MCP registration is not
/// repeated here: an agent reading this skill is already wired, and init
/// prints the registration for every client ([`mcp_registration`]).
const HUB_SKILL_MD: &str = r##"---
name: xerj-hub
description: Quote public source code, a standard, a regulation or an advisory feed exactly, with xerj "your question". Not for this project's own files.
---

# XERJ hub: ask, do not clone

- **HUB**: public material you cannot quote exactly (a library's source at a pinned commit, a
  standard, a regulation, an advisory feed): `xerj "<question>"`.
- **LOCAL**: files only this machine has: `xerj autoindex <folder> --prefix <name>` once, then
  `xerj search` / `xerj def` with that `--prefix <name>` (without it: the default `ax` prefix).
- **NEITHER**: a fact you can already state exactly. Retrieval on memorised content only adds cost.

```sh
xerj "<question>"          # one word: xerj ask "<word>"
xerj ask --def <SYMBOL>    # a value, a signature or a default; --corpus <slug> if ambiguous
```

No corpus name, no clone, no index: XERJ picks the corpus, fetches its signed pack on first use and
answers. Retrieval is lexical: use the words and identifiers the source uses. A good answer:

```text
<corpus>  pin <date> (<N> days old)  <licence>  <file>:<line>
<the passage, or the declaration>
answered from: local pack
```

`answered from:` can also say `hosted hub`. Tell the user the corpus, pin date and licence the
answer rests on. `warning: approach-only licence` means read the source, do not copy it.

When it does not answer:

- Exit 4: several corpora fit; they print one per line. Run again with `--corpus <slug>`.
- Exit 1: the hub does not hold it, or covers the topic only weakly. Say so; do not answer from
  memory or pick a nearest corpus. `xerj hub find` lists what the hub has.
- Exit 3: a pack failed its checksum or signature check and was discarded. Tell the user.
- Exit 5: this build has no hub public key. Tell the user; a retry will not help.
- `run: xerj hub pull <slug> (<MB> MB)`: the pack is above the automatic download limit. Run that
  line, then ask again.

The node: XERJ uses the one on `--url`, `$XERJ_URL` or `localhost:9200`, else starts its own.
Stop only the node you started: `xerj hub stop`, or the PID you recorded.
Never `pkill xerj` or `killall xerj`: other XERJ nodes may be running on this machine.

By default, inside a git repository the question is answered on this machine. Outside one it may be
sent to the hosted hub. `xerj hub config hosted off` forbids that.

MCP: `xerj_hub_ask` `{question, corpus?}`, `xerj_hub_def` `{slug, symbol}`, `xerj_hub_find`
`{question}` run the same flow. A hub tool answers only from packs already on this machine; it
never downloads one (it prints the `xerj hub pull <slug>` line) and reads only the cached
catalogue: if none is cached, run `xerj hub sync` in a shell once.
"##;

/// The MCP tool whose presence proves `xerj mcp` is registered. It must be a
/// tool every `xerj mcp` serves. The hub tools (`xerj_hub_*`) are served too,
/// but `xerj_search` is the proof the skill and the printed text have always
/// used, and it stays the one check.
const MCP_SUCCESS_TOOL: &str = "xerj_search";

/// The default node URL; the printed Claude Code line carries `-e XERJ_URL=`
/// only when init was pointed somewhere else.
const DEFAULT_URL: &str = "http://localhost:9200";

/// Quote `s` as one argument for the shell the user is most likely to paste
/// into: POSIX single quotes on Unix, double quotes on Windows (PowerShell and
/// cmd both accept them; a Windows path cannot contain `"`).
fn shell_quote(s: &str) -> String {
    if cfg!(windows) {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// What `xerj init` prints for the clients `.mcp.json` does not cover: the
/// Claude Code user-scope line with THIS binary's absolute path and the node
/// URL `.mcp.json` got (no `$(command -v …)`, which only a POSIX shell
/// expands), then the root key each other client reads. A unit test pins it to
/// the hub skill so the two cannot drift apart.
fn mcp_registration(bin: &str, url: &str) -> String {
    let env = if url == DEFAULT_URL {
        String::new()
    } else {
        format!(" -e XERJ_URL={}", shell_quote(url))
    };
    format!(
        "MCP registration for other clients (restart the session after; success: `{MCP_SUCCESS_TOOL}` is in the tool list):\n\
         \x20 Claude Code, every project:  claude mcp add --scope user xerj{env} -- {} mcp\n\
         \x20 Cursor:  `.cursor/mcp.json` when that directory exists (init writes it; root key \"mcpServers\")\n\
         \x20 OpenCode:  `opencode.json` when present or `.opencode/` exists (init writes it; key \"mcp.servers\")\n\
         \x20 Gemini CLI, Qwen Code, Kiro, Factory Droid:  init writes `.gemini/settings.json`, `.qwen/settings.json`, `.kiro/settings/mcp.json`, `.factory/mcp.json` when present (root key \"mcpServers\")\n\
         \x20 Hermes Agent:  `~/.hermes/config.yaml` (and `~/.hermes/profiles/*/config.yaml`) when `~/.hermes/` exists (init writes it; key \"mcp_servers\")\n\
         \x20 Kimi CLI:  `~/.kimi-code/mcp.json` (user) or `.kimi-code/mcp.json` (project); root key \"mcpServers\"; the current CLI, not the archived `~/.kimi/mcp.json`\n\
         \x20 Windsurf, Claude Desktop, Cline:  copy the \"xerj\" entry from .mcp.json; the root key is \"mcpServers\"\n\
         \x20 VS Code (.vscode/mcp.json):  root key \"servers\", not \"mcpServers\"; the entry needs \"type\": \"stdio\"\n\
         \x20 Codex (.codex/config.toml, trusted projects only; xerj init writes it when .codex/ exists): [mcp_servers.xerj]\n\
         {}\n\
         {}",
        shell_quote(bin),
        desktop_agent_registration(bin, url),
        remote_registration(bin, url)
    )
}

/// Default `xerj mcp --http` listen port (xerj-mcp `http::DEFAULT_BIND`).
const MCP_HTTP_PORT: u16 = 9330;

/// Print-only setup for clients that take a server URL, not a command
/// (#3066, #2756): CopilotKit OpenBot, cloud agents, hosted chat apps.
///
/// Checked against upstream docs on 2026-11-20: CopilotKit/OpenBot
/// docs/plugins/mcp-by-url.md: Connections > Add server takes an address;
/// OpenBot probes it with no credential and, on a `401` with no OAuth sign-in
/// to follow, asks for a key. Every address must be https, with no IP
/// literal and no `localhost` (`OPENBOT_ALLOW_LOOPBACK_MCP=1` admits
/// `http://127.0.0.1:<port>` for development only), so a tunnel is required.
fn remote_registration(bin: &str, url: &str) -> String {
    // `--url`, not an env prefix: `XERJ_URL=… xerj` is POSIX-only, and this
    // line must paste into PowerShell too (same rule as the Claude line).
    let node = if url == DEFAULT_URL {
        String::new()
    } else {
        format!(" --url {}", shell_quote(url))
    };
    let remote = "https://<tunnel-host>/mcp";
    let block = json!({"mcpServers": {"xerj": {
        "type": "http",
        "url": remote,
        "headers": {"Authorization": "Bearer <token>"},
    }}});
    format!(
        "URL-only clients and cloud agents (CopilotKit OpenBot, hosted chat apps; print only):\n\
         \x20 1. Serve MCP over HTTP with a token (read-only tools; --allow-writes for all):\n\
         \x20    set XERJ_MCP_TOKEN to a secret of 16+ characters (`openssl rand -hex 32` prints one), then:\n\
         \x20    {} mcp --http{node}    (listens on http://127.0.0.1:{MCP_HTTP_PORT}/mcp)\n\
         \x20 2. Publish it, token first: tailscale serve --bg {MCP_HTTP_PORT} | cloudflared tunnel --url http://127.0.0.1:{MCP_HTTP_PORT} | ngrok http {MCP_HTTP_PORT}\n\
         \x20 3. Remote URL: {remote}   header: Authorization: Bearer <token>\n\
         \x20    Claude Code:  claude mcp add --transport http xerj {remote} --header \"Authorization: Bearer <token>\"\n\
         \x20    {block}\n\
         \x20 CopilotKit OpenBot:  Connections > Add server, enter {remote}; it gets a 401 and asks for a key: paste the token. It refuses localhost, IP and plain-http addresses, so use the tunnel URL.\n\
         \x20 Guide: https://xerj.org/docs/agents/endpoints#remote-mcp",
        shell_quote(bin),
    )
}

/// Print-only setup for computer-use tools and AI-coworker apps (#2965,
/// #2756). Nothing here is written: init never edits another app's data.
///
/// Checked against upstream docs on 2026-11-19:
/// * vercel-labs/agent-desktop and agent-browser are MCP *servers*
///   (`agent-desktop mcp`, `agent-browser mcp`, stdio, `mcpServers` shape in
///   their READMEs), not MCP clients. They run inside a coding agent, so xerj
///   goes in that agent's config beside them.
/// * OpenMausBot (milind-soni, docs/custom-mcp-servers.md): Plugins > MCP
///   servers > Add server takes a `claude mcp add` line or an `mcpServers`
///   block; the registry is `~/.openmausbot/config.json`; its first-run
///   import brings servers from `~/.claude.json` in switched off.
fn desktop_agent_registration(bin: &str, url: &str) -> String {
    let mut xerj = json!({"command": bin, "args": ["mcp"]});
    if url != DEFAULT_URL {
        xerj["env"] = json!({ "XERJ_URL": url });
    }
    let alone = json!({"mcpServers": {"xerj": xerj.clone()}});
    let beside = json!({"mcpServers": {
        "xerj": xerj,
        "agent-desktop": {"command": "agent-desktop", "args": ["mcp"]},
        "agent-browser": {"command": "agent-browser", "args": ["mcp"]},
    }});
    format!(
        "Computer-use tools and AI-coworker apps (print only; init writes none of these files):\n\
         \x20 agent-desktop, agent-browser (vercel-labs):  MCP servers, not clients; register xerj in the same agent's \"mcpServers\", beside them:\n\
         \x20   {beside}\n\
         \x20 OpenMausBot:  Plugins > MCP servers > Add server, paste this block (registry: ~/.openmausbot/config.json; success: \"Connected: <N> tools\"):\n\
         \x20   {alone}\n\
         \x20   A xerj entry its first-run import copied from ~/.claude.json arrives switched off: turn \"xerj\" on in Plugins > MCP servers"
    )
}

/// What init says last: where to go next, the hub's one line (only in a build
/// that can verify hub packs — `hub`), the per-client MCP registration, and,
/// as the final lines, how to check the wiring and what the check prints.
fn closing_message(bin: &str, url: &str, hub: bool) -> String {
    let hub_line = if hub {
        "Public libraries, standards and advisories need no indexing: ask the hub with\n\
         `xerj \"<question>\"` (the xerj-hub skill says when).\n\n"
    } else {
        ""
    };
    format!(
        "\ndone. Restart the agent session to pick up the tools, then\n\
         `xerj autoindex <folder> --prefix <name>` anything you want searchable.\n\
         Pass that same `--prefix <name>` to `xerj search` and `xerj def`\n\
         (without it they search the default `ax` prefix).\n\
         If you index this folder under a prefix of your own, run `xerj init` again\n\
         after: it writes that prefix into the CLAUDE.md and AGENTS.md commands.\n\n\
         {hub_line}{}\n\n{}",
        mcp_registration(bin, url),
        verify_lines(&shell_quote(bin))
    )
}

/// This binary's absolute path, the same string `.mcp.json` gets.
fn self_bin() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "xerj".to_string())
}

/// The generation of the teaching files init writes. Bump it whenever
/// `skill_md()` or `HUB_SKILL_MD` changes, so a file an older init wrote (and
/// the user never edited) is upgraded on the next run. A unit test pins the
/// texts' hashes to this number, so a text change without a bump fails CI.
const INIT_FILES_VERSION: u32 = 16;

/// The marker's prefix. The full line is
/// `<!-- xerj-init-version: <N> sha256:<16 hex> -->`: the generation, and the
/// hash of the file as written minus this line, so a re-run can tell a file
/// init wrote and nobody touched from one the user edited.
const MARKER_PREFIX: &str = "<!-- xerj-init-version: ";

/// The first 8 bytes of SHA-256, hex. Line endings are normalised first, so a
/// checkout or editor that turned `\n` into `\r\n` is not mistaken for an edit.
fn content_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.replace("\r\n", "\n").as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `content` with the version marker inserted: after the YAML frontmatter
/// when there is one (a skill loader reads `---` on line 1), at the top
/// otherwise. Removing the marker line gives back `content` exactly.
fn stamped(content: &str) -> String {
    let marker = format!(
        "{MARKER_PREFIX}{INIT_FILES_VERSION} sha256:{} -->\n",
        content_hash(content)
    );
    let at = content
        .strip_prefix("---\n")
        .and_then(|rest| rest.find("\n---\n").map(|i| 4 + i + "\n---\n".len()))
        .unwrap_or(0);
    format!("{}{marker}{}", &content[..at], &content[at..])
}

/// What a re-run found in an existing teaching file.
#[derive(Debug, PartialEq)]
enum Stamp {
    /// No marker: written by hand or by an init that predates markers. The
    /// user owns it.
    None,
    /// A marker, and the text still hashes to what init wrote.
    Pristine(u32),
    /// A marker, but the text changed since init wrote it.
    Edited(u32),
}

fn read_stamp(text: &str) -> Stamp {
    let mut found = None;
    let mut rest = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if found.is_none() {
            if let Some(m) = line.strip_prefix(MARKER_PREFIX) {
                let mut parts = m.split_whitespace();
                let version = parts.next().and_then(|v| v.parse::<u32>().ok());
                let hash = parts.next().and_then(|h| h.strip_prefix("sha256:"));
                if let (Some(v), Some(h)) = (version, hash) {
                    found = Some((v, h.to_string()));
                    continue;
                }
            }
        }
        rest.push_str(line);
    }
    match found {
        None => Stamp::None,
        Some((v, h)) if h == content_hash(&rest) => Stamp::Pristine(v),
        Some((v, _)) => Stamp::Edited(v),
    }
}

/// Write the teaching file `content` (stamped with the version marker) to
/// `path`. An existing file is upgraded only when an older init wrote it and
/// nobody edited it since, after a `.bak` backup (fail-closed, as for
/// `.mcp.json`); an edited or unmarked file is the user's and is kept.
/// Returns the report line for it.
fn write_teaching_file(path: &Path, content: &str, dry: bool) -> Result<String, String> {
    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_file(path, &stamped(content), dry).map_err(|e| e.to_string())?;
            return Ok(report("wrote", path, dry));
        }
        // Present but unreadable (not UTF-8, no permission): the user's.
        Err(_) => return Ok(report("kept", path, dry)),
    };
    match read_stamp(&existing) {
        Stamp::Pristine(v) if v < INIT_FILES_VERSION => {
            backup(path, dry)?;
            write_file(path, &stamped(content), dry).map_err(|e| e.to_string())?;
            Ok(report("upgraded", path, dry))
        }
        Stamp::Edited(v) if v < INIT_FILES_VERSION => Ok(format!(
            "{} (edited since xerj init wrote it; not upgraded to v{INIT_FILES_VERSION})",
            report("kept", path, dry)
        )),
        _ => Ok(report("kept", path, dry)),
    }
}

/// Back up `path` to `path.bak` before the first edit. Returns true if a
/// backup was made (false when the file did not exist). A backup that cannot
/// be written is an error, so the caller never edits a file it could not save
/// a copy of first.
fn backup(path: &Path, dry: bool) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    if !dry {
        let bak = path.with_extension(match path.extension() {
            Some(e) => format!("{}.bak", e.to_string_lossy()),
            None => "bak".to_string(),
        });
        fs::copy(path, &bak).map_err(|e| {
            format!(
                "could not back up {} to {} ({e}); not touching it",
                path.display(),
                bak.display()
            )
        })?;
    }
    Ok(true)
}

fn write_file(path: &Path, content: &str, dry: bool) -> std::io::Result<()> {
    if dry {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)
}

fn read_optional_file(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!(
            "could not read {} ({e}); not touching it",
            path.display()
        )),
    }
}

#[derive(Clone, Copy)]
enum McpJsonLayout {
    /// Standard `{ "mcpServers": { "xerj": { "command", "args", "env" } } }`.
    Standard,
    /// OpenCode `{ "mcp": { "servers": { "xerj": { "type": "local", "command": [...], "environment" } } } }`.
    OpenCode,
    /// VS Code / GitHub Copilot `{ "servers": { "xerj": { "type": "stdio", "command", "args", "env" } } }`.
    VsCode,
}

/// Merge the xerj server into a JSON MCP config, preserving all other keys.
/// Absolute binary path — an MCP host launched from a desktop icon does not
/// inherit the shell PATH (same rule the `xerj mcp` help documents).
fn register_json_mcp(
    path: &Path,
    url: &str,
    dry: bool,
    layout: McpJsonLayout,
) -> Result<String, String> {
    let existing = read_optional_file(path)?;
    let mut root: Value = match existing.as_deref() {
        Some(text) => serde_json::from_str(text).map_err(|e| {
            format!(
                "existing {} is not valid JSON ({e}); not touching it",
                path.display()
            )
        })?,
        None => json!({}),
    };
    let Some(root_obj) = root.as_object_mut() else {
        return Err(format!(
            "existing {} is not a JSON object; not touching it",
            path.display()
        ));
    };
    let bin = self_bin();
    match layout {
        McpJsonLayout::Standard => {
            let servers = root_obj.entry("mcpServers").or_insert_with(|| json!({}));
            let Some(servers_obj) = servers.as_object_mut() else {
                return Err(format!(
                    "existing {} mcpServers is not an object; not touching it",
                    path.display()
                ));
            };
            if servers_obj.contains_key("xerj") {
                return Ok(report("kept", path, dry));
            }
            servers_obj.insert(
                "xerj".into(),
                json!({
                    "command": bin,
                    "args": ["mcp"],
                    "env": { "XERJ_URL": url }
                }),
            );
        }
        McpJsonLayout::OpenCode => {
            let mcp = root_obj.entry("mcp").or_insert_with(|| json!({}));
            let Some(mcp_obj) = mcp.as_object_mut() else {
                return Err(format!(
                    "existing {} mcp is not an object; not touching it",
                    path.display()
                ));
            };
            // Legacy OpenCode v1 placed server configs directly under `mcp`.
            if mcp_obj.contains_key("xerj") {
                return Ok(report("kept", path, dry));
            }
            let servers = mcp_obj.entry("servers").or_insert_with(|| json!({}));
            let Some(servers_obj) = servers.as_object_mut() else {
                return Err(format!(
                    "existing {} mcp.servers is not an object; not touching it",
                    path.display()
                ));
            };
            if servers_obj.contains_key("xerj") {
                return Ok(report("kept", path, dry));
            }
            servers_obj.insert(
                "xerj".into(),
                json!({
                    "type": "local",
                    "command": [bin, "mcp"],
                    "environment": { "XERJ_URL": url }
                }),
            );
        }
        McpJsonLayout::VsCode => {
            let servers = root_obj.entry("servers").or_insert_with(|| json!({}));
            let Some(servers_obj) = servers.as_object_mut() else {
                return Err(format!(
                    "existing {} servers is not an object; not touching it",
                    path.display()
                ));
            };
            if servers_obj.contains_key("xerj") {
                return Ok(report("kept", path, dry));
            }
            servers_obj.insert(
                "xerj".into(),
                json!({
                    "type": "stdio",
                    "command": bin,
                    "args": ["mcp"],
                    "env": { "XERJ_URL": url }
                }),
            );
        }
    }
    let merged = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    let had = backup(path, dry)?;
    write_file(path, &merged, dry).map_err(|e| e.to_string())?;
    Ok(report(if had { "merged" } else { "wrote" }, path, dry))
}

/// A TOML basic string. `command` and `XERJ_URL` are the only values init
/// writes, and either can contain `"` or `\`.
fn toml_basic_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// True when the file already has a xerj server table. A comment that merely
/// mentions the header does not count. No TOML parser: xerj-autoindex does
/// not depend on one, and a present header is enough to leave the file alone.
fn codex_has_xerj(text: &str) -> bool {
    text.lines().any(|line| {
        let t = line.trim();
        !t.starts_with('#') && (t == "[mcp_servers.xerj]" || t.starts_with("[mcp_servers.xerj."))
    })
}

fn codex_mcp_block(url: &str) -> String {
    format!(
        "[mcp_servers.xerj]\ncommand = {}\nargs = [\"mcp\"]\n\n[mcp_servers.xerj.env]\nXERJ_URL = {}\n",
        toml_basic_string(&self_bin()),
        toml_basic_string(url)
    )
}

/// Append `[mcp_servers.xerj]` to Codex's project config. The directory must
/// already exist; this does not create `.codex/`.
fn write_codex_config(path: &Path, url: &str, dry: bool) -> Result<String, String> {
    let existing = read_optional_file(path)?;
    if existing.as_deref().is_some_and(codex_has_xerj) {
        return Ok(report("kept", path, dry));
    }
    let block = codex_mcp_block(url);
    let merged = match existing {
        Some(text) if text.is_empty() => block,
        Some(text) => {
            let sep = if text.ends_with("\n\n") {
                ""
            } else if text.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            format!("{text}{sep}{block}")
        }
        None => block,
    };
    let had = backup(path, dry)?;
    write_file(path, &merged, dry).map_err(|e| e.to_string())?;
    Ok(report(if had { "appended" } else { "wrote" }, path, dry))
}

/// One detected surface, written. Returns the human line to print.
///
/// A dry run used to say `wrote` for a file it did not create. The verb
/// becomes `would write` / `would merge` / `would append` / `would upgrade`
/// so the line matches `--dry-run`'s "write nothing".
fn report(action: &str, path: &Path, dry: bool) -> String {
    let action = match (dry, action) {
        (true, "wrote") => "would write",
        (true, "merged") => "would merge",
        (true, "appended") => "would append",
        (true, "upgraded") => "would upgrade",
        (true, "updated") => "would update",
        (true, "removed") => "would remove",
        (true, "cleaned") => "would clean",
        _ => action,
    };
    format!("  {action:<8} {}", path.display())
}

/// Merge the xerj server into one `mcpServers` config, or report `kept` when
/// `mcpServers.xerj` already exists. Shared by `.mcp.json`, `.cursor/mcp.json`,
/// `.gemini/settings.json`, `.qwen/settings.json`, `.kiro/settings/mcp.json`,
/// and `.factory/mcp.json`.
fn register_mcp(path: &Path, url: &str, dry: bool) -> Result<String, String> {
    register_json_mcp(path, url, dry, McpJsonLayout::Standard)
}

/// Merge the xerj local server into OpenCode's `opencode.json` under
/// `mcp.servers.xerj`, preserving all other keys.
fn register_opencode_mcp(path: &Path, url: &str, dry: bool) -> Result<String, String> {
    register_json_mcp(path, url, dry, McpJsonLayout::OpenCode)
}

/// Merge the xerj server into VS Code / GitHub Copilot's `.vscode/mcp.json`
/// under `servers.xerj` with `"type": "stdio"`.
fn register_vscode_mcp(path: &Path, url: &str, dry: bool) -> Result<String, String> {
    register_json_mcp(path, url, dry, McpJsonLayout::VsCode)
}

/// Write Continue's `.continue/mcpServers/xerj.yaml` server definition.
fn write_continue_mcp_yaml(path: &Path, url: &str, dry: bool) -> Result<String, String> {
    if path.exists() {
        return Ok(report("kept", path, dry));
    }
    let bin = self_bin();
    let content = format!(
        "name: xerj\nversion: 0.0.1\nschema: v1\nmcpServers:\n  - name: xerj\n    command: {bin}\n    args:\n      - mcp\n    env:\n      XERJ_URL: {url}\n"
    );
    write_file(path, &content, dry).map_err(|e| e.to_string())?;
    Ok(report("wrote", path, dry))
}

/// Resolve Hermes Agent's home directory (`$HERMES_HOME` when non-empty,
/// supporting leading `~/`, else `<home>/.hermes`).
fn resolve_hermes_home() -> Option<PathBuf> {
    resolve_hermes_home_from(&|key| std::env::var_os(key))
}

fn resolve_hermes_home_from(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(raw) = env("HERMES_HOME").and_then(|v| {
        let s = v.to_string_lossy().trim().to_string();
        (!s.is_empty()).then_some(s)
    }) {
        if raw == "~" {
            return xerj_common::home::home_dir_from(env);
        }
        if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            return xerj_common::home::home_dir_from(env).map(|h| h.join(rest));
        }
        return Some(PathBuf::from(raw));
    }
    xerj_common::home::home_dir_from(env).map(|h| h.join(".hermes"))
}

/// Enumerate existing `<hermes_home>/profiles/<name>/config.yaml` files under
/// non-hidden profile directories, in deterministic lexicographical order.
/// Empty or unrelated subdirectories without a `config.yaml` are skipped so
/// init does not fabricate profile configs.
fn hermes_profile_configs(hermes_home: &Path) -> Result<Vec<PathBuf>, String> {
    let profiles_dir = hermes_home.join("profiles");
    if !profiles_dir.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&profiles_dir).map_err(|e| {
        format!(
            "could not read {} ({e}); not touching it",
            profiles_dir.display()
        )
    })?;
    let mut configs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            format!(
                "could not read {} ({e}); not touching it",
                profiles_dir.display()
            )
        })?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let cfg = path.join("config.yaml");
            match fs::symlink_metadata(&cfg) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(format!(
                        "could not read {} ({e}); not touching it",
                        cfg.display()
                    ));
                }
                Ok(_) => match fs::metadata(&cfg) {
                    Ok(meta) if meta.is_file() => configs.push(cfg),
                    Ok(_) => {
                        return Err(format!(
                            "existing {} is not a regular file; not touching it",
                            cfg.display()
                        ));
                    }
                    Err(e) => {
                        return Err(format!(
                            "could not read {} ({e}); not touching it",
                            cfg.display()
                        ));
                    }
                },
            }
        }
    }
    configs.sort();
    Ok(configs)
}

/// Format a string as a safe YAML scalar: plain when it contains only simple
/// ASCII characters and round-trips through `serde_yaml` as the same string,
/// otherwise JSON double-quoted (which is always valid YAML 1.2).
fn yaml_scalar(s: &str) -> String {
    let simple_chars = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':'));
    if simple_chars
        && serde_yaml::from_str::<serde_yaml::Value>(s)
            .ok()
            .is_some_and(|v| v.as_str() == Some(s))
    {
        s.to_string()
    } else {
        serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}"))
    }
}

fn hermes_xerj_entry_lines(indent: &str, url: &str) -> Vec<String> {
    let cmd = yaml_scalar(&self_bin());
    let url = yaml_scalar(url);
    vec![
        format!("{indent}xerj:"),
        format!("{indent}  command: {cmd}"),
        format!("{indent}  args:"),
        format!("{indent}    - mcp"),
        format!("{indent}  env:"),
        format!("{indent}    XERJ_URL: {url}"),
    ]
}

fn hermes_full_mcp_block_lines(url: &str) -> Vec<String> {
    let mut lines = Vec::with_capacity(7);
    lines.push("mcp_servers:".to_string());
    lines.extend(hermes_xerj_entry_lines("  ", url));
    lines
}

/// If `line` is a column-0 `mcp_servers:` key, return the slice after `:`.
fn split_top_level_mcp_servers_line(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("mcp_servers")
        .or_else(|| line.strip_prefix("\"mcp_servers\""))
        .or_else(|| line.strip_prefix("'mcp_servers'"))?;
    let after_colon = rest.trim_start_matches([' ', '\t']).strip_prefix(':')?;
    if after_colon.is_empty() || after_colon.starts_with([' ', '\t']) {
        Some(after_colon)
    } else {
        None
    }
}

fn is_yaml_doc_end_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("...") else {
        return false;
    };
    rest.is_empty() || rest.starts_with([' ', '\t', '#'])
}

/// Split an inline YAML value suffix (after `:`) into `(value, trailing_comment)`.
fn split_inline_yaml_comment(after_colon: &str) -> (&str, Option<&str>) {
    let trimmed = after_colon.trim_start_matches([' ', '\t']);
    let bytes = trimmed.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'#'
            && (idx == 0
                || bytes
                    .get(idx - 1)
                    .is_some_and(|prev| prev.is_ascii_whitespace()))
        {
            return (trimmed[..idx].trim_end(), Some(&trimmed[idx..]));
        }
    }
    (trimmed.trim_end(), None)
}

/// Try to insert `mcp_servers.xerj` textually so user comments and formatting
/// survive intact. Returns `Some(merged)` only when re-parsing the result
/// yields the exact `expected` YAML value.
fn insert_hermes_mcp_textually(
    text: &str,
    had_mcp_servers_key: bool,
    url: &str,
    expected: &serde_yaml::Value,
) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();

    if !had_mcp_servers_key {
        let block = hermes_full_mcp_block_lines(url);
        if let Some(end_idx) = lines.iter().position(|l| is_yaml_doc_end_line(l)) {
            let mut insert = Vec::with_capacity(block.len() + 1);
            if end_idx > 0 && lines.get(end_idx - 1).is_some_and(|l| !l.trim().is_empty()) {
                insert.push(String::new());
            }
            insert.extend(block);
            lines.splice(end_idx..end_idx, insert);
        } else {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.extend(block);
        }
    } else {
        let key_idx = lines
            .iter()
            .position(|l| split_top_level_mcp_servers_line(l).is_some())?;
        let key_line = lines.get(key_idx)?.clone();
        let after_colon = split_top_level_mcp_servers_line(&key_line)?;
        let (inline_val, inline_comment) = split_inline_yaml_comment(after_colon);

        let (insert_at, child_indent) = if inline_val.is_empty() {
            let mut last_block_line = key_idx;
            let mut detected_indent: Option<String> = None;
            for (i, line) in lines.iter().enumerate().skip(key_idx + 1) {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let indent_len = line.bytes().take_while(|&b| b == b' ').count();
                if indent_len == 0 {
                    break;
                }
                if detected_indent.is_none() {
                    detected_indent = Some(" ".repeat(indent_len));
                }
                last_block_line = i;
            }
            (
                last_block_line + 1,
                detected_indent.unwrap_or_else(|| "  ".to_string()),
            )
        } else if matches!(inline_val, "null" | "Null" | "NULL" | "~" | "{}") {
            let key_prefix_len = key_line.len().checked_sub(after_colon.len())?;
            let key_and_colon = key_line.get(..key_prefix_len)?;
            let rewritten = match inline_comment {
                Some(comment) => format!("{key_and_colon} {comment}"),
                None => key_and_colon.to_string(),
            };
            if let Some(slot) = lines.get_mut(key_idx) {
                *slot = rewritten;
            }
            (key_idx + 1, "  ".to_string())
        } else {
            // Non-empty flow mapping or other inline form; fall back to AST serialization.
            return None;
        };

        let entry = hermes_xerj_entry_lines(&child_indent, url);
        lines.splice(insert_at..insert_at, entry);
    }

    let mut candidate = lines.join(eol);
    candidate.push_str(eol);
    let reparsed: serde_yaml::Value = serde_yaml::from_str(&candidate).ok()?;
    (reparsed == *expected).then_some(candidate)
}

enum HermesConfigPlan {
    Kept(PathBuf),
    Write { path: PathBuf, content: String },
}

/// Validate and compute the merged YAML for a single Hermes `config.yaml`
/// without touching disk, preserving existing comments and formatting when
/// textual insertion yields the exact validated YAML structure.
fn plan_hermes_mcp(path: &Path, url: &str) -> Result<HermesConfigPlan, String> {
    match fs::symlink_metadata(path) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => {
            fs::metadata(path)
                .map_err(|e| format!("could not read {} ({e}); not touching it", path.display()))?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "could not read {} ({e}); not touching it",
                path.display()
            ));
        }
    }
    let existing = read_optional_file(path)?;
    let mut root: serde_yaml::Value = match existing.as_deref() {
        Some(text) => {
            let parsed: serde_yaml::Value = serde_yaml::from_str(text).map_err(|e| {
                format!(
                    "existing {} is not valid YAML ({e}); not touching it",
                    path.display()
                )
            })?;
            if parsed.is_null() {
                serde_yaml::Value::Mapping(serde_yaml::Mapping::new())
            } else {
                parsed
            }
        }
        None => serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
    };
    let Some(root_map) = root.as_mapping_mut() else {
        return Err(format!(
            "existing {} is not a YAML mapping; not touching it",
            path.display()
        ));
    };
    let servers_key = serde_yaml::Value::String("mcp_servers".into());
    let had_mcp_servers_key = root_map.contains_key(&servers_key);
    let servers_entry = root_map
        .entry(servers_key)
        .or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    if servers_entry.is_null() {
        *servers_entry = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }
    let Some(servers_map) = servers_entry.as_mapping_mut() else {
        return Err(format!(
            "existing {} mcp_servers is not a YAML mapping; not touching it",
            path.display()
        ));
    };
    let xerj_key = serde_yaml::Value::String("xerj".into());
    if servers_map.contains_key(&xerj_key) {
        return Ok(HermesConfigPlan::Kept(path.to_path_buf()));
    }
    let mut env_map = serde_yaml::Mapping::new();
    env_map.insert(
        serde_yaml::Value::String("XERJ_URL".into()),
        serde_yaml::Value::String(url.to_string()),
    );
    let mut xerj_map = serde_yaml::Mapping::new();
    xerj_map.insert(
        serde_yaml::Value::String("command".into()),
        serde_yaml::Value::String(self_bin()),
    );
    xerj_map.insert(
        serde_yaml::Value::String("args".into()),
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String("mcp".into())]),
    );
    xerj_map.insert(
        serde_yaml::Value::String("env".into()),
        serde_yaml::Value::Mapping(env_map),
    );
    servers_map.insert(xerj_key, serde_yaml::Value::Mapping(xerj_map));
    let merged = match existing.as_deref() {
        Some(text) => match insert_hermes_mcp_textually(text, had_mcp_servers_key, url, &root) {
            Some(preserved) => preserved,
            None => {
                let s = serde_yaml::to_string(&root).map_err(|e| e.to_string())?;
                if s.ends_with('\n') {
                    s
                } else {
                    format!("{s}\n")
                }
            }
        },
        None => {
            let mut fresh = hermes_full_mcp_block_lines(url).join("\n");
            fresh.push('\n');
            fresh
        }
    };
    Ok(HermesConfigPlan::Write {
        path: path.to_path_buf(),
        content: merged,
    })
}

/// Pre-validate and plan all Hermes config edits (main `config.yaml` plus any
/// existing `profiles/<name>/config.yaml`) before writing any files.
fn plan_hermes_home_mcps(
    hermes_home: Option<&Path>,
    force_hermes: bool,
    url: &str,
) -> Result<Vec<HermesConfigPlan>, String> {
    let Some(hermes_home) = hermes_home else {
        return Ok(Vec::new());
    };
    if !hermes_home.is_dir() && !force_hermes {
        return Ok(Vec::new());
    }
    let mut targets = vec![hermes_home.join("config.yaml")];
    targets.extend(hermes_profile_configs(hermes_home)?);
    targets
        .into_iter()
        .map(|path| plan_hermes_mcp(&path, url))
        .collect()
}

fn apply_hermes_plans(plans: Vec<HermesConfigPlan>, dry: bool) -> Result<Vec<String>, String> {
    let mut staged = Vec::with_capacity(plans.len());
    for plan in plans {
        match plan {
            HermesConfigPlan::Kept(path) => staged.push((path, None)),
            HermesConfigPlan::Write { path, content } => {
                let had = backup(&path, dry)?;
                staged.push((path, Some((content, had))));
            }
        }
    }
    let mut lines = Vec::with_capacity(staged.len());
    for (path, write_op) in staged {
        match write_op {
            None => lines.push(report("kept", &path, dry)),
            Some((content, had)) => {
                write_file(&path, &content, dry).map_err(|e| e.to_string())?;
                lines.push(report(if had { "merged" } else { "wrote" }, &path, dry));
            }
        }
    }
    Ok(lines)
}

/// Merge a `PreToolUse` Bash grep/rg rewrite hook into a standalone JSON hook
/// file (`.cursor/hooks.json`, `.kiro/hooks/xerj-search.json`,
/// `.github/hooks/xerj-search.json`, `.agents/plugins/xerj/hooks/hooks.json`).
/// Never clobbers an existing file that already references `xerj`.
fn write_json_hook_file(path: &Path, payload: Value, dry: bool) -> Result<String, String> {
    if let Some(existing) = read_optional_file(path)? {
        if existing.contains("xerj") {
            return Ok(report("kept", path, dry));
        }
        // Preserve existing non-xerj file without clobbering user hooks.
        return Ok(report("kept", path, dry));
    }
    let body = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
    write_file(path, &format!("{body}\n"), dry).map_err(|e| e.to_string())?;
    Ok(report("wrote", path, dry))
}

/// Real `xerj init hook --project <cwd>` command string shared across native
/// harness hook manifests (Cursor, Qwen Code, Kiro, GitHub Copilot CLI, Goose).
fn hook_command_for(cwd: &Path) -> String {
    format!(
        "{} init hook --project {}",
        shell_quote(&self_bin()),
        shell_quote(&cwd.display().to_string())
    )
}

/// The OpenCode plugin that adds the index search to each prompt, as the
/// Claude Code UserPromptSubmit hook does. OpenCode loads `.opencode/plugins/`
/// by itself. A file that does not start with init's header is the user's.
fn write_opencode_plugin(cwd: &Path, dry: bool) -> Result<String, String> {
    let template = include_str!("init/opencode_plugin.js");
    let js = |text: &str| Value::from(text).to_string();
    let body = template
        .replace("__XERJ__", &js(&self_bin()))
        .replace("__PROJECT__", &js(&cwd.display().to_string()));
    let path = cwd.join(".opencode/plugins/xerj.js");
    let action = match read_optional_file(&path)? {
        None => "wrote",
        Some(old) if old != body && old.lines().next() == template.lines().next() => {
            backup(&path, dry)?;
            "updated"
        }
        Some(_) => return Ok(report("kept", &path, dry)),
    };
    write_file(&path, &body, dry).map_err(|e| e.to_string())?;
    Ok(report(action, &path, dry))
}

/// The Antigravity (`agy`) plugin: its `PreInvocation` hook adds the index
/// search to each request, its `PostToolUse` hook the matching code to a
/// shell `rg`/`grep`. Antigravity loads `.agents/plugins/<name>/` by itself.
/// Neither hook makes a permission decision.
fn write_agy_plugin(cwd: &Path, dry: bool) -> Result<Vec<String>, String> {
    let pretty = |v: &Value| serde_json::to_string_pretty(v).map(|t| t + "\n");
    let command = format!("{} --host agy", hook_command_for(cwd));
    let handler = |timeout: u8| json!({"type": "command", "command": command, "timeout": timeout});
    let files = [
        (
            "plugin.json",
            json!({
                "name": "xerj",
                "version": env!("CARGO_PKG_VERSION"),
                "description": "Written by `xerj init`: the lines of this project that answer a request, and the code around search matches, from the XERJ index. Delete this folder to turn it off.",
            }),
        ),
        (
            "hooks.json",
            json!({"xerj-search": {
                "PreInvocation": [handler(7)],
                "PostToolUse": [{"matcher": "run_command", "hooks": [handler(6)]}],
            }}),
        ),
    ];
    let mut out = Vec::new();
    for (name, value) in files {
        let path = cwd.join(".agents/plugins/xerj").join(name);
        let body = pretty(&value).map_err(|e| e.to_string())?;
        let action = match read_optional_file(&path)? {
            None => "wrote",
            Some(old) if old != body && old.contains("xerj") => {
                backup(&path, dry)?;
                "updated"
            }
            Some(_) => {
                out.push(report("kept", &path, dry));
                continue;
            }
        };
        write_file(&path, &body, dry).map_err(|e| e.to_string())?;
        out.push(report(action, &path, dry));
    }
    Ok(out)
}

/// True when `.agents/` holds only the plugin [`write_agy_plugin`] writes.
fn holds_only_agy_plugin(cwd: &Path) -> bool {
    let names = |dir: &str| -> Vec<std::ffi::OsString> {
        let dir = fs::read_dir(cwd.join(dir)).into_iter().flatten().flatten();
        dir.map(|entry| entry.file_name()).collect()
    };
    // A backup is named after its file.
    let own = |n: &std::ffi::OsString| {
        let n = n.to_string_lossy();
        n.starts_with("plugin.json") || n.starts_with("hooks.json")
    };
    names(".agents") == ["plugins"]
        && names(".agents/plugins") == ["xerj"]
        && names(".agents/plugins/xerj").iter().all(own)
}

/// True when an `opencode.json` holds only what init writes: the xerj server.
pub(crate) fn holds_only_opencode_mcp(text: &str) -> bool {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let only = |v: &Value, key: &str| {
        v.as_object()
            .is_some_and(|o| o.len() == 1 && o.contains_key(key))
    };
    only(&root, "mcp") && only(&root["mcp"], "servers") && only(&root["mcp"]["servers"], "xerj")
}

/// Merge Claude-compatible `PreToolUse` Bash rewrite + `PostToolUse` Grep
/// compaction hooks into Qwen Code's `.qwen/settings.json` without touching
/// `mcpServers` or other user settings.
fn merge_qwen_hooks(cwd: &Path, path: &Path, dry: bool) -> Result<String, String> {
    let existing = read_optional_file(path)?;
    let mut root: Value = match existing.as_deref() {
        Some(text) => serde_json::from_str(text)
            .map_err(|e| format!("existing {} is not valid JSON ({e})", path.display()))?,
        None => json!({}),
    };
    let Some(root_obj) = root.as_object_mut() else {
        return Err(format!("existing {} is not a JSON object", path.display()));
    };
    if root_obj.get("hooks").is_some_and(|h| {
        let s = h.to_string();
        s.contains("xerj-hints") || s.contains("init hook --project")
    }) {
        return Ok(report("kept", path, dry));
    }
    let cmd = hook_command_for(cwd);
    let hooks = root_obj.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks_obj) = hooks.as_object_mut() else {
        return Ok(report("kept", path, dry));
    };
    if let Some(arr) = hooks_obj
        .entry("PreToolUse")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        arr.push(json!({
            "matcher": "Bash|run_shell_command",
            "hooks": [{"type": "command", "command": cmd, "timeout": 4}]
        }));
    }
    if let Some(arr) = hooks_obj
        .entry("PostToolUse")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        arr.push(json!({
            "matcher": "Grep|grep_search",
            "hooks": [{"type": "command", "command": cmd, "timeout": 6}]
        }));
    }
    let merged = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    let bak_exists = path.with_extension("json.bak").exists();
    let had = if bak_exists { true } else { backup(path, dry)? };
    write_file(path, &format!("{merged}\n"), dry).map_err(|e| e.to_string())?;
    Ok(report(if had { "merged" } else { "wrote" }, path, dry))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    Claude,
    Cursor,
    Codex,
    OpenCode,
    Gemini,
    Qwen,
    Kiro,
    Factory,
    VsCode,
    Cline,
    Roo,
    Kimi,
    Continue,
    Goose,
    Windsurf,
    Aider,
    Antigravity,
    Hermes,
}

impl Platform {
    fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Ok(Self::Claude),
            "cursor" => Ok(Self::Cursor),
            "codex" => Ok(Self::Codex),
            "opencode" | "open-code" => Ok(Self::OpenCode),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "qwen" | "qwen-code" => Ok(Self::Qwen),
            "kiro" => Ok(Self::Kiro),
            "factory" | "droid" | "factory-droid" => Ok(Self::Factory),
            "vscode" | "copilot" | "github-copilot" => Ok(Self::VsCode),
            "cline" => Ok(Self::Cline),
            "roo" | "roo-code" => Ok(Self::Roo),
            "kimi" | "kimi-code" => Ok(Self::Kimi),
            "continue" => Ok(Self::Continue),
            "goose" => Ok(Self::Goose),
            "windsurf" => Ok(Self::Windsurf),
            "aider" | "zed" | "openhands" => Ok(Self::Aider),
            "agy" | "antigravity" => Ok(Self::Antigravity),
            "hermes" | "hermes-agent" => Ok(Self::Hermes),
            _ => Err(format!(
                "unknown platform '{value}'; use claude, cursor, codex, opencode, gemini, qwen, kiro, factory, vscode, copilot, cline, roo, kimi, continue, goose, windsurf, aider, antigravity, or hermes"
            )),
        }
    }
}

/// The agents used on this machine whose project files only `xerj init`
/// would write: someone who runs one here should not have to know a flag.
fn hosts_on_this_machine() -> Vec<Platform> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let config = std::env::var_os("XDG_CONFIG_HOME").map_or(home.join(".config"), PathBuf::from);
    hosts_in(&home, &config)
}

fn hosts_in(home: &Path, config: &Path) -> Vec<Platform> {
    [
        (home.join(".gemini/antigravity-cli"), Platform::Antigravity),
        (config.join("opencode"), Platform::OpenCode),
    ]
    .into_iter()
    .filter(|(dir, _)| dir.is_dir())
    .map(|(_, host)| host)
    .collect()
}

struct InitFlags {
    url: String,
    dry: bool,
    help: bool,
    memory: bool,
    hooks: bool,
    host: Option<crate::search_hints::Host>,
    /// `--mode` with `--hooks`: prefetch, compact, rewrite, memory (comma list), or hint.
    hook_mode: Option<String>,
    /// `--no-shell-guard` turns the Bash wait-loop guard off.
    shell_guard: bool,
    platforms: Vec<Platform>,
    remove: bool,
    /// `--notes`: with `--remove`, the marked CLAUDE.md / AGENTS.md section.
    notes: bool,
    /// `--no-claude-md`: leave CLAUDE.md alone.
    no_claude_md: bool,
    /// `--no-hooks`: skip default search hook installation during `xerj init`.
    no_hooks: bool,
}

fn push_platforms(platforms: &mut Vec<Platform>, raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err(
            "xerj init: --platform requires a host name (claude, cursor, codex, opencode, gemini, antigravity, qwen, kiro, factory, or hermes)"
                .into(),
        );
    }
    for part in raw.split(',') {
        let p = Platform::parse(part).map_err(|e| format!("xerj init: {e}"))?;
        if !platforms.contains(&p) {
            platforms.push(p);
        }
    }
    Ok(())
}

/// `Err` is the unexpected-argument line, without the help page.
fn read_init_flags(args: impl IntoIterator<Item = String>) -> Result<InitFlags, String> {
    let mut url = std::env::var("XERJ_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_URL.to_string());
    let mut dry = false;
    let mut memory = false;
    let mut hooks = false;
    let mut host = None;
    let mut hook_mode: Option<String> = None;
    let mut shell_guard = true;
    let mut platforms = Vec::new();
    let mut remove = false;
    let mut notes = false;
    let mut no_claude_md = false;
    let mut no_hooks = false;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                return Ok(InitFlags {
                    url,
                    dry,
                    help: true,
                    memory,
                    hooks,
                    host,
                    hook_mode,
                    shell_guard,
                    platforms,
                    remove,
                    notes,
                    no_claude_md,
                    no_hooks,
                });
            }
            "--url" => url = it.next().unwrap_or(url),
            "--dry-run" => dry = true,
            "--memory" => memory = true,
            "--hooks" => hooks = true,
            "--mode" => {
                let value = it.next().ok_or(
                    "xerj init: --mode requires prefetch, compact, rewrite, memory (comma list) or hint",
                )?;
                hook_mode = Some(value);
            }
            "--no-shell-guard" => shell_guard = false,
            "--host" => {
                if host.is_some() {
                    return Err("xerj init: --host may be specified only once".into());
                }
                let value = it
                    .next()
                    .ok_or("xerj init: --host requires claude or gemini")?;
                host = Some(
                    crate::search_hints::Host::parse(&value)
                        .map_err(|e| format!("xerj init: {e}"))?,
                );
            }
            "--platform" => {
                let value = it.next().ok_or(
                    "xerj init: --platform requires a host name (claude, cursor, codex, opencode, gemini, antigravity, qwen, kiro, factory, or hermes)",
                )?;
                push_platforms(&mut platforms, &value)?;
            }
            s if s.starts_with("--platform=") => {
                push_platforms(&mut platforms, &s["--platform=".len()..])?;
            }
            "--remove" => remove = true,
            "--notes" => notes = true,
            "--no-claude-md" => no_claude_md = true,
            "--no-hooks" => no_hooks = true,
            // Also stripped by args_after_subcommand. Accepted here so a
            // caller that passes the raw list still does not exit 2.
            "--disable-feedback" => {}
            other => return Err(format!("xerj init: unexpected argument '{other}'")),
        }
    }
    if remove && !memory && !hooks && !notes {
        return Err("xerj init: --remove requires --memory, --hooks or --notes".into());
    }
    if notes && (!remove || memory || hooks) {
        return Err("xerj init: --notes is used as `xerj init --notes --remove`".into());
    }
    if memory && hooks {
        return Err("xerj init: configure --memory and --hooks separately".into());
    }
    if host.is_some() && !hooks {
        return Err("xerj init: --host requires --hooks".into());
    }
    if (hook_mode.is_some() || !shell_guard) && !hooks {
        return Err("xerj init: --mode and --no-shell-guard require --hooks".into());
    }
    if hooks && !remove {
        crate::search_hints::Modes::parse(
            host.unwrap_or_default(),
            hook_mode.as_deref(),
            shell_guard,
        )
        .map_err(|e| format!("xerj init: {e}"))?;
    }
    if !platforms.is_empty() && (hooks || memory || remove) {
        return Err(
            "xerj init: --platform cannot be combined with --memory, --hooks, or --remove".into(),
        );
    }
    Ok(InitFlags {
        url,
        dry,
        help: false,
        memory,
        hooks,
        host,
        hook_mode,
        shell_guard,
        platforms,
        remove,
        notes,
        no_claude_md,
        no_hooks,
    })
}

#[cfg(test)]
mod memory_flag_regression {
    #[test]
    fn gemini_search_hints_require_explicit_host_and_hooks() {
        assert!(
            super::read_init_flags(["--hooks", "--host", "gemini", "--dry-run"].map(String::from))
                .is_ok(),
            "Gemini search hints must accept an explicit host"
        );
        assert!(super::read_init_flags(
            ["--hooks", "--host", "gemini", "--remove"].map(String::from)
        )
        .is_ok());
        for args in [
            vec!["--host", "gemini"],
            vec!["--memory", "--host", "gemini"],
            vec!["--hooks", "--host", "unknown"],
            vec!["--hooks", "--host"],
        ] {
            assert!(super::read_init_flags(args.into_iter().map(String::from)).is_err());
        }
    }
    #[test]
    fn search_hints_are_an_explicit_separate_opt_in() {
        assert!(super::read_init_flags(["--hooks", "--dry-run"].map(String::from)).is_ok());
        assert!(super::read_init_flags(["--hooks", "--remove"].map(String::from)).is_ok());
        assert!(super::read_init_flags(["--hooks", "--memory"].map(String::from)).is_err());
    }
    #[test]
    fn hook_modes_and_shell_guard_need_hooks_and_a_valid_mode() {
        let ok = |v: &[&str]| super::read_init_flags(v.iter().map(|s| s.to_string()));
        let plain = ok(&["--hooks"]).unwrap();
        assert!(plain.hook_mode.is_none() && plain.shell_guard);
        let hint = ok(&["--hooks", "--mode", "hint", "--no-shell-guard"]).unwrap();
        assert_eq!(hint.hook_mode.as_deref(), Some("hint"));
        assert!(!hint.shell_guard);
        assert!(ok(&["--hooks", "--mode", "compact,prefetch"]).is_ok());
        for bad in [
            vec!["--mode", "hint"],
            vec!["--no-shell-guard"],
            vec!["--hooks", "--mode", "redirect"],
            vec!["--hooks", "--mode", "hint,compact"],
            vec!["--hooks", "--mode"],
            vec!["--hooks", "--host", "gemini", "--mode", "prefetch"],
        ] {
            assert!(ok(&bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn memory_hooks_are_an_explicit_init_opt_in() {
        assert!(super::read_init_flags(["--remove".into()])
            .err()
            .unwrap()
            .contains("--remove requires --memory"));
        let plain = super::read_init_flags(Vec::new()).unwrap();
        assert!(!plain.memory && !plain.remove);
        let result = super::read_init_flags(["--memory", "--dry-run"].map(String::from));
        assert!(result.is_ok(), "memory opt-in refused: {:?}", result.err());
    }
}

/// Entry point for the `init` subcommand. Returns a process exit code.
pub fn run_init_cli() -> i32 {
    let flags = match read_init_flags(xerj_common::argv::args_after_subcommand()) {
        Ok(flags) => flags,
        Err(e) => {
            eprintln!("{e}\n\n{}", usage(xerj_common::hub::hub_key_configured()));
            return 2;
        }
    };
    if flags.help {
        print!("{}", usage(xerj_common::hub::hub_key_configured()));
        return 0;
    }
    let url = flags.url;
    let dry = flags.dry;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if flags.notes {
        return match remove_notes(&cwd, dry) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                0
            }
            Err(e) => {
                eprintln!("xerj init --notes --remove: {e}");
                1
            }
        };
    }
    if flags.memory || flags.hooks {
        let result = std::env::current_exe()
            .map_err(anyhow::Error::from)
            .and_then(|binary| {
                if flags.hooks {
                    let host = flags.host.unwrap_or_default();
                    crate::search_hints::Modes::parse(
                        host,
                        flags.hook_mode.as_deref(),
                        flags.shell_guard,
                    )
                    .and_then(|modes| {
                        crate::search_hints::configure_hooks(
                            host,
                            &cwd,
                            &url,
                            (dry, flags.remove),
                            &binary,
                            modes,
                        )
                    })
                } else {
                    crate::session_memory::configure(&cwd, &url, dry, flags.remove, &binary)
                }
            });
        return match result {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                0
            }
            Err(error) => {
                eprintln!(
                    "xerj init {}: {error}",
                    if flags.hooks { "--hooks" } else { "--memory" }
                );
                1
            }
        };
    }
    let hub = xerj_common::hub::hub_key_configured();
    let mut platforms = flags.platforms.clone();
    platforms.extend(hosts_on_this_machine());
    let notes = Notes {
        claude_md: !flags.no_claude_md,
        // Loopback only, 300 ms budget, silent on any failure: with no node
        // or no index the section teaches the index step instead.
        prefix: crate::search_hints::indexed_prefix_of(&cwd, &url),
    };
    let hermes_home = resolve_hermes_home();
    if flags.platforms.contains(&Platform::Hermes) && hermes_home.is_none() {
        eprintln!(
            "xerj init: --platform hermes requires HOME, USERPROFILE, or HERMES_HOME to locate ~/.hermes"
        );
        return 1;
    }
    match run_init_with_platforms_and_hermes(
        &cwd,
        &url,
        dry,
        hub,
        &platforms,
        &notes,
        hermes_home.as_deref(),
    ) {
        Ok(lines) => {
            println!(
                "xerj init{} — wiring XERJ into this project:\n",
                if dry { " (dry run)" } else { "" }
            );
            for l in &lines {
                println!("{l}");
            }
            // DEFAULT harness installation: on Unix + loopback nodes, wire
            // Claude Code search hooks (`prefetch,rewrite` + shell guard) and
            // Gemini CLI hooks (when `.gemini/` or `--platform gemini` is
            // present) automatically unless `--no-hooks` was given.
            if cfg!(unix) && !flags.no_hooks && crate::session_memory::loopback(&url).is_ok() {
                if let Ok(binary) = std::env::current_exe() {
                    if let Ok(modes) = crate::search_hints::Modes::parse(
                        crate::search_hints::Host::Claude,
                        None,
                        true,
                    ) {
                        match crate::search_hints::configure_hooks(
                            crate::search_hints::Host::Claude,
                            &cwd,
                            &url,
                            (dry, false),
                            &binary,
                            modes,
                        ) {
                            Ok(hlines) => {
                                for hl in hlines {
                                    println!("  hooks    {hl}");
                                }
                            }
                            Err(e) => {
                                println!(
                                    "  note     Claude hooks skipped ({e}); fix or pass --no-hooks"
                                );
                            }
                        }
                    }
                    if cwd.join(".gemini").is_dir() || flags.platforms.contains(&Platform::Gemini) {
                        if let Ok(gmodes) = crate::search_hints::Modes::parse(
                            crate::search_hints::Host::Gemini,
                            None,
                            false,
                        ) {
                            match crate::search_hints::configure_hooks(
                                crate::search_hints::Host::Gemini,
                                &cwd,
                                &url,
                                (dry, false),
                                &binary,
                                gmodes,
                            ) {
                                Ok(hlines) => {
                                    for hl in hlines {
                                        println!("  hooks    {hl}");
                                    }
                                }
                                Err(e) => {
                                    println!("  note     Gemini hooks skipped ({e})");
                                }
                            }
                        }
                    }
                }
            }
            println!("{}", closing_message(&self_bin(), &url, hub));
            0
        }
        Err(e) => {
            eprintln!("xerj init: {e}");
            1
        }
    }
}

/// [`run_init_with`] in a build that can use the hub (the hub teaching files
/// are written). Tests drive this; the CLI passes the build's real answer.
#[cfg(test)]
pub(crate) fn run_init_in(cwd: &Path, url: &str, dry: bool) -> Result<Vec<String>, String> {
    run_init_with(cwd, url, dry, true)
}

#[cfg(test)]
pub(crate) fn run_init_for_platforms(
    cwd: &Path,
    url: &str,
    dry: bool,
    platforms: &[Platform],
) -> Result<Vec<String>, String> {
    run_init_with_platforms(cwd, url, dry, true, platforms, &Notes::default())
}

/// Qwen Code marks a freshly registered MCP server "pending approval"
/// (`qwen mcp list`), and holds this folder's project hooks to the same
/// approval ("Project hooks in .qwen/settings.json were not loaded: they are
/// not approved for this folder"). From a shell that only costs one command,
/// but a **headless** run (`qwen -p …`) silently drops both — the model then
/// reports "No tools found matching 'xerj_def xerj_search'" and nothing says
/// why (#4001). The approve steps are Qwen's, not ours; the one thing init can
/// do is name them where the registration is printed.
const QWEN_APPROVE_HINT: &str = "  qwen     run `qwen mcp approve xerj` once, and open a qwen \
     session in this folder to approve its hooks — headless Qwen drops an unapproved server and \
     unapproved folder hooks without a warning";

/// The writable core, separated from argv/cwd so tests drive it directly.
/// `hub` is false in a build with no hub signing key: no pack can be verified
/// there, so the hub teaching files (which teach `xerj "<question>"`) are not
/// written — an agent taught that line would only ever get exit 5.
#[cfg(test)]
pub(crate) fn run_init_with(
    cwd: &Path,
    url: &str,
    dry: bool,
    hub: bool,
) -> Result<Vec<String>, String> {
    run_init_with_platforms(cwd, url, dry, hub, &[], &Notes::default())
}

/// What the CLAUDE.md / AGENTS.md section needs from outside the project
/// folder, kept out of the core so tests decide it.
pub(crate) struct Notes {
    /// False under `--no-claude-md`.
    pub(crate) claude_md: bool,
    /// This folder's prefix in the node's catalog, when it is indexed.
    pub(crate) prefix: Option<String>,
}

impl Default for Notes {
    fn default() -> Self {
        Self {
            claude_md: true,
            prefix: None,
        }
    }
}

#[cfg(test)]
pub(crate) fn run_init_with_hermes(
    cwd: &Path,
    url: &str,
    dry: bool,
    platforms: &[Platform],
    hermes_home: Option<&Path>,
) -> Result<Vec<String>, String> {
    run_init_with_platforms_and_hermes(
        cwd,
        url,
        dry,
        true,
        platforms,
        &Notes::default(),
        hermes_home,
    )
}

#[cfg(test)]
pub(crate) fn run_init_with_platforms(
    cwd: &Path,
    url: &str,
    dry: bool,
    hub: bool,
    platforms: &[Platform],
    notes: &Notes,
) -> Result<Vec<String>, String> {
    run_init_with_platforms_and_hermes(cwd, url, dry, hub, platforms, notes, None)
}

pub(crate) fn run_init_with_platforms_and_hermes(
    cwd: &Path,
    url: &str,
    dry: bool,
    hub: bool,
    platforms: &[Platform],
    notes: &Notes,
    hermes_home: Option<&Path>,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let force = |p: Platform| platforms.contains(&p);

    // Pre-validate all Hermes configs (main + existing profiles) before writing
    // any project or home files so a single invalid profile never leaves
    // partial edits behind.
    let hermes_plans = plan_hermes_home_mcps(hermes_home, force(Platform::Hermes), url)?;

    // 1) MCP registration (.mcp.json, Claude Code project scope; other hosts
    //    read the same shape). Merge, never clobber. Host-specific configs
    //    are written only when that host's project marker/directory already
    //    exists (or when explicitly forced with `--platform`).
    out.push(register_mcp(&cwd.join(".mcp.json"), url, dry)?);
    if cwd.join(".cursor").is_dir() || force(Platform::Cursor) {
        out.push(register_mcp(&cwd.join(".cursor/mcp.json"), url, dry)?);
    }
    let opencode_present = cwd.join("opencode.json").exists()
        || cwd.join("opencode.jsonc").exists()
        || cwd.join(".opencode").is_dir();
    if opencode_present || force(Platform::OpenCode) {
        out.push(register_opencode_mcp(&cwd.join("opencode.json"), url, dry)?);
        out.push(write_opencode_plugin(cwd, dry)?);
    }
    let agents_dir = cwd.join(".agents").is_dir();
    // Goose reads `.agents/` too, which init may have created for Antigravity.
    let goose = cwd.join(".goose").is_dir()
        || force(Platform::Goose)
        || (agents_dir && !holds_only_agy_plugin(cwd));
    if agents_dir || force(Platform::Antigravity) {
        out.extend(write_agy_plugin(cwd, dry)?);
    }
    if cwd.join(".gemini").is_dir() || force(Platform::Gemini) {
        out.push(register_mcp(&cwd.join(".gemini/settings.json"), url, dry)?);
    }
    if cwd.join(".qwen").is_dir() || force(Platform::Qwen) {
        out.push(register_mcp(&cwd.join(".qwen/settings.json"), url, dry)?);
        out.push(QWEN_APPROVE_HINT.to_string());
    }
    if cwd.join(".kiro").is_dir() || force(Platform::Kiro) {
        out.push(register_mcp(
            &cwd.join(".kiro/settings/mcp.json"),
            url,
            dry,
        )?);
    }
    if cwd.join(".factory").is_dir() || force(Platform::Factory) {
        out.push(register_mcp(&cwd.join(".factory/mcp.json"), url, dry)?);
    }
    let vscode_present = cwd.join(".vscode").is_dir()
        || cwd.join(".github/copilot-instructions.md").exists()
        || cwd.join(".github/hooks").is_dir();
    if vscode_present || force(Platform::VsCode) {
        out.push(register_vscode_mcp(
            &cwd.join(".vscode/mcp.json"),
            url,
            dry,
        )?);
        let copilot_section =
            notes_section("copilot-instructions.md", notes.prefix.as_deref(), url);
        out.push(write_notes(
            &cwd.join(".github/copilot-instructions.md"),
            &copilot_section,
            notes.prefix.is_some(),
            dry,
        )?);
        let cmd = hook_command_for(cwd);
        out.push(write_json_hook_file(
            &cwd.join(".github/hooks/xerj-search.json"),
            json!({
                "version": 1,
                "hooks": {
                    "preToolUse": [{
                        "matcher": "bash|shell|terminal",
                        "command": cmd
                    }]
                }
            }),
            dry,
        )?);
    }
    if cwd.join(".cline").is_dir() || cwd.join(".clinerules").is_dir() || force(Platform::Cline) {
        out.push(register_mcp(&cwd.join(".cline/mcp.json"), url, dry)?);
        out.push(write_teaching_file(
            &cwd.join(".cline/rules/xerj.md"),
            &skill_md(),
            dry,
        )?);
    }
    if cwd.join(".roo").is_dir() || force(Platform::Roo) {
        out.push(register_mcp(&cwd.join(".roo/mcp.json"), url, dry)?);
        out.push(write_teaching_file(
            &cwd.join(".roo/rules/xerj.md"),
            &skill_md(),
            dry,
        )?);
    }
    if cwd.join(".kimi-code").is_dir() || force(Platform::Kimi) {
        out.push(register_mcp(&cwd.join(".kimi-code/mcp.json"), url, dry)?);
    }
    if cwd.join(".continue").is_dir() || force(Platform::Continue) {
        out.push(write_continue_mcp_yaml(
            &cwd.join(".continue/mcpServers/xerj.yaml"),
            url,
            dry,
        )?);
        out.push(write_teaching_file(
            &cwd.join(".continue/rules/xerj.md"),
            &skill_md(),
            dry,
        )?);
    }
    if goose {
        let cmd = hook_command_for(cwd);
        out.push(write_json_hook_file(
            &cwd.join(".agents/plugins/xerj/hooks/hooks.json"),
            json!({
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "Bash|shell",
                        "hooks": [{"type": "command", "command": cmd, "timeout": 4}]
                    }]
                }
            }),
            dry,
        )?);
        out.push(write_teaching_file(
            &cwd.join(".agents/skills/xerj/SKILL.md"),
            &skill_md(),
            dry,
        )?);
    }
    if cwd.join(".windsurf").is_dir()
        || cwd.join(".windsurfrules").exists()
        || force(Platform::Windsurf)
    {
        out.push(register_mcp(&cwd.join(".windsurf/mcp.json"), url, dry)?);
        out.push(write_teaching_file(
            &cwd.join(".windsurf/rules/xerj.md"),
            &skill_md(),
            dry,
        )?);
    }
    if cwd.join(".aider.conf.yml").exists() || force(Platform::Aider) {
        let aider_section = notes_section("CONVENTIONS.md", notes.prefix.as_deref(), url);
        out.push(write_notes(
            &cwd.join("CONVENTIONS.md"),
            &aider_section,
            notes.prefix.is_some(),
            dry,
        )?);
    }
    // Native PreToolUse / PostToolUse hooks for Qwen Code, Kiro, and Cursor
    // whenever those harness directories exist (or are explicitly forced).
    if cwd.join(".qwen").is_dir() || force(Platform::Qwen) {
        out.push(merge_qwen_hooks(
            cwd,
            &cwd.join(".qwen/settings.json"),
            dry,
        )?);
    }
    if cwd.join(".kiro").is_dir() || force(Platform::Kiro) {
        let cmd = hook_command_for(cwd);
        out.push(write_json_hook_file(
            &cwd.join(".kiro/hooks/xerj-search.json"),
            json!({
                "name": "xerj-search-rewrite",
                "version": "1",
                "when": {"type": "preToolUse", "toolTypes": ["shell"]},
                "then": {"type": "runCommand", "command": cmd}
            }),
            dry,
        )?);
    }

    // 2) Claude Code skills — always written. They used to wait for a
    //    `.claude/` directory in the project or the home folder; a fresh clone
    //    on a machine whose Claude Code keeps its config elsewhere has
    //    neither, and got no teaching file at all, with no line saying so.
    //    Two files: the local-code skill, and the hub skill (when to ask the
    //    hub instead).
    out.push(write_teaching_file(
        &cwd.join(".claude/skills/xerj/SKILL.md"),
        &skill_md(),
        dry,
    )?);
    if hub {
        out.push(write_teaching_file(
            &cwd.join(".claude/skills/xerj-hub/SKILL.md"),
            HUB_SKILL_MD,
            dry,
        )?);
    }

    // 3) Cursor rules + native `.cursor/hooks.json` — only when the project
    //    already has a `.cursor` directory (or `--platform cursor`).
    if cwd.join(".cursor").is_dir() || force(Platform::Cursor) {
        out.push(write_teaching_file(
            &cwd.join(".cursor/rules/xerj.mdc"),
            &skill_md(),
            dry,
        )?);
        let cmd = hook_command_for(cwd);
        out.push(write_json_hook_file(
            &cwd.join(".cursor/hooks.json"),
            json!({
                "version": 1,
                "hooks": {
                    "beforeShellExecution": [{"command": cmd}]
                }
            }),
            dry,
        )?);
        if hub {
            out.push(write_teaching_file(
                &cwd.join(".cursor/rules/xerj-hub.mdc"),
                HUB_SKILL_MD,
                dry,
            )?);
        }
    }

    // 4) Codex — only when the project already has a `.codex` directory.
    //    Project MCP is `[mcp_servers.xerj]` in `.codex/config.toml`, and
    //    Codex loads that file only for a trusted project. Init does not
    //    create `.codex/` unless forced via `--platform codex`.
    if cwd.join(".codex").is_dir() || force(Platform::Codex) {
        out.push(write_codex_config(
            &cwd.join(".codex/config.toml"),
            url,
            dry,
        )?);
    }

    // 4b) Hermes Agent — commit the pre-validated `~/.hermes/config.yaml` and
    //     existing `~/.hermes/profiles/*/config.yaml` edits.
    if !hermes_plans.is_empty() {
        out.extend(apply_hermes_plans(hermes_plans, dry)?);
    }

    // 5) The one section an agent has in context from its first turn.
    //    AGENTS.md is the cross-agent convention; Claude Code reads CLAUDE.md
    //    and not AGENTS.md, so the same marked section goes to both, each
    //    naming its file. AGENTS.md first: an unreadable one stops init
    //    before CLAUDE.md is touched.
    let replace = notes.prefix.is_some();
    let mut targets = vec![("AGENTS.md", cwd.join("AGENTS.md"))];
    if notes.claude_md {
        targets.push(("CLAUDE.md", claude_md_path(cwd)));
    }
    let mut stale = false;
    for (file, path) in &targets {
        let section = notes_section(file, notes.prefix.as_deref(), url);
        let line = write_notes(path, &section, replace, dry)?;
        // A section added to, or replaced in, a file of the user's after the
        // folder was indexed makes that file newer than the index, and
        // `xerj search` / `xerj def` say so on every call until the next
        // index run. A file that is only the section is not counted by that
        // check ([`holds_only_init_notes`]).
        stale |= notes.prefix.is_some()
            && (line.starts_with("  updated ") || line.starts_with("  appended "))
            && fs::read_to_string(path).is_ok_and(|t| !holds_only_init_notes(&t));
        out.push(line);
    }
    // Name the one step that ends the stale-index note.
    if !dry && stale {
        out.push(format!(
            "  note     the edited files are now newer than the index, so `xerj search` prints a \
             stale-index note until the next `xerj autoindex .{}` (incremental)",
            notes_flags(notes.prefix.as_deref(), url)
        ));
    }

    // 6) Auth note — say plainly what will happen at tool-call time (#961).
    //
    // `.mcp.json` is Claude Code *project* scope, i.e. a file meant to be
    // committed, so init deliberately writes no credential into it; auth is
    // ON by default, and the gap between "ran xerj init" and "tools work"
    // used to be a silent 401 on the first tool call. The MCP server now
    // falls back to the local admin key for loopback nodes by itself; here
    // we only tell the user which of the two worlds they are in — the key
    // itself is never printed or written.
    if xerj_common::localauth::url_is_loopback(url) {
        match xerj_common::localauth::discover_local_admin_key_for_url_with_origin(url) {
            Some(found) => out.push(format!(
                "  auth     MCP authenticates with the admin key at {} (local node, {})",
                found.path.display(),
                found.provenance()
            )),
            None => out.push(format!(
                "  auth     no --auth given and no local admin key found; if the node at \
                 {url} runs with auth on, add \"XERJ_AUTH\": \"ApiKey <key>\" to the \
                 .mcp.json env — the key is the node's <data-dir>/admin.key"
            )),
        }
    } else {
        out.push(format!(
            "  auth     {url} is not local, so no admin key is auto-discovered for it; \
                 if the node runs with auth on, add \"XERJ_AUTH\": \"ApiKey <key>\" to \
                 the .mcp.json env — the key is the node's <data-dir>/admin.key"
        ));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    /// When the `.bak` cannot be written, the original is not edited: the
    /// promise is "never touch a byte we did not write without a backup".
    #[test]
    fn failed_backup_leaves_mcp_json_untouched() {
        let d = tmp();
        let original = r#"{"mcpServers":{"other":{"command":"other-bin"}}}"#;
        fs::write(d.path().join(".mcp.json"), original).unwrap();
        // A directory where the backup file must go makes the copy fail.
        fs::create_dir(d.path().join(".mcp.json.bak")).unwrap();
        let err = run_init_in(d.path(), "http://x:1", false).unwrap_err();
        assert!(err.contains("could not back up"), "{err}");
        assert_eq!(
            fs::read_to_string(d.path().join(".mcp.json")).unwrap(),
            original
        );
    }

    /// An AGENTS.md that exists but is not valid UTF-8 is never replaced by a
    /// fresh file (it used to be: any read error took the "absent" branch).
    #[test]
    fn unreadable_agents_md_is_not_replaced() {
        let d = tmp();
        let bytes = b"# notes\n\xff\xfe not utf-8\n";
        fs::write(d.path().join("AGENTS.md"), bytes).unwrap();
        let err = run_init_in(d.path(), "http://x:1", false).unwrap_err();
        assert!(err.contains("AGENTS.md"), "{err}");
        assert_eq!(fs::read(d.path().join("AGENTS.md")).unwrap(), bytes);
    }

    #[test]
    fn fresh_project_gets_mcp_and_agents_md() {
        let d = tmp();
        let lines = run_init_in(d.path(), "http://localhost:9200", false).unwrap();
        assert!(lines.iter().any(|l| l.contains(".mcp.json")));
        let mcp: Value =
            serde_json::from_str(&fs::read_to_string(d.path().join(".mcp.json")).unwrap()).unwrap();
        assert!(mcp["mcpServers"]["xerj"]["args"][0] == "mcp");
        assert_eq!(
            mcp["mcpServers"]["xerj"]["env"]["XERJ_URL"],
            "http://localhost:9200"
        );
        let agents = fs::read_to_string(d.path().join("AGENTS.md")).unwrap();
        assert!(agents.contains("xerj def"));
        // A fresh clone has no `.claude/` and no CLAUDE.md. It used to get
        // `.mcp.json` and AGENTS.md only: no skill, and nothing Claude Code
        // reads. Both are written now, and CLAUDE.md is the same section,
        // its begin line naming its own file: a byte-identical pair that
        // appears after an index run stops every later autoindex (exit 3).
        assert_eq!(
            fs::read_to_string(d.path().join(".claude/skills/xerj/SKILL.md")).unwrap(),
            stamped(&skill_md())
        );
        assert!(has_report(&lines, "wrote", "skills/xerj/SKILL.md"));
        assert!(has_report(&lines, "wrote", "CLAUDE.md"), "{lines:?}");
        let claude = fs::read_to_string(d.path().join("CLAUDE.md")).unwrap();
        assert_eq!(claude, notes_section("CLAUDE.md", None, DEFAULT_URL));
        assert_eq!(agents, notes_section("AGENTS.md", None, DEFAULT_URL));
        assert_ne!(claude, agents);
        assert_eq!(
            claude.split_once('\n').unwrap().1,
            agents.split_once('\n').unwrap().1
        );
        assert!(agents.starts_with(&format!("{NOTES_BEGIN} (written to AGENTS.md by")));
        for absent in [
            ".codex",
            "opencode.json",
            ".gemini",
            ".qwen",
            ".kiro",
            ".factory",
        ] {
            assert!(
                !d.path().join(absent).exists(),
                "init must not create {absent} on a bare project"
            );
        }
    }

    /// The plugin is written with this binary and folder, refreshed when they
    /// change, and never replaces a file the user wrote.
    #[test]
    fn opencode_plugin_is_written_refreshed_and_never_clobbers() {
        let d = tmp();
        fs::create_dir(d.path().join(".opencode")).unwrap();
        let path = d.path().join(".opencode/plugins/xerj.js");
        run_init_in(d.path(), "http://x:1", true).unwrap();
        assert!(!path.exists(), "a dry run writes nothing");
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(has_report(&lines, "wrote", "plugins/xerj.js"), "{lines:?}");
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("__"), "{text}");
        let project = Value::from(d.path().display().to_string()).to_string();
        assert!(
            text.contains(&format!("const PROJECT = {project}\n")),
            "{text}"
        );

        let again = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(has_report(&again, "kept", "plugins/xerj.js"), "{again:?}");
        fs::write(&path, text.replace("const XERJ = ", "const XERJ = 0 || ")).unwrap();
        let moved = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(
            has_report(&moved, "updated", "plugins/xerj.js"),
            "{moved:?}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);

        fs::write(&path, "export default {}\n").unwrap();
        let own = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(has_report(&own, "kept", "plugins/xerj.js"), "{own:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "export default {}\n");
        // init's own opencode.json is not a page the index is missing.
        let config = fs::read_to_string(d.path().join("opencode.json")).unwrap();
        assert!(super::holds_only_opencode_mcp(&config), "{config}");
        assert!(!super::holds_only_opencode_mcp(&config.replacen(
            '{',
            "{\"model\": \"a/b\",",
            1
        )));
    }

    #[test]
    fn the_antigravity_plugin_has_both_hooks_and_decides_no_permission() {
        let d = tmp();
        let dir = d.path().join(".agents/plugins/xerj");
        run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(!dir.exists(), "no .agents and no agy: nothing to wire");
        let agy = [Platform::Antigravity];
        let notes = Notes::default();
        let init = || run_init_with_platforms(d.path(), "http://x:1", false, true, &agy, &notes);
        let lines = init().unwrap();
        assert!(has_report(&lines, "wrote", "xerj/plugin.json"), "{lines:?}");
        assert!(has_report(&lines, "wrote", "xerj/hooks.json"), "{lines:?}");
        let read = |name: &str| -> Value {
            serde_json::from_str(&fs::read_to_string(dir.join(name)).unwrap()).unwrap()
        };
        assert_eq!(read("plugin.json")["name"], "xerj");
        let hooks = &read("hooks.json")["xerj-search"];
        let page = hooks["PreInvocation"][0]["command"].as_str().unwrap();
        assert!(page.ends_with(" --host agy"), "{page}");
        assert!(page.contains(&*d.path().to_string_lossy()), "{page}");
        assert_eq!(hooks["PostToolUse"][0]["matcher"], "run_command");
        // `PreToolUse` is the one hook whose answer is a permission decision.
        assert!(hooks.get("PreToolUse").is_none());

        let again = init().unwrap();
        assert!(has_report(&again, "kept", "xerj/hooks.json"), "{again:?}");
        fs::write(dir.join("hooks.json"), "{\"xerj-search\": {}}\n").unwrap();
        let old = init().unwrap();
        assert!(has_report(&old, "updated", "xerj/hooks.json"), "{old:?}");
        fs::write(dir.join("hooks.json"), "{\"mine\": {}}\n").unwrap();
        let own = init().unwrap();
        assert!(has_report(&own, "kept", "xerj/hooks.json"), "{own:?}");

        // Its folder is not a sign of Goose, which also reads `.agents/`.
        let goose = dir.join("hooks/hooks.json");
        assert!(!goose.exists());
        fs::create_dir(d.path().join(".agents/skills")).unwrap();
        init().unwrap();
        assert!(goose.exists());
    }

    #[test]
    fn agents_used_on_this_machine_are_wired_without_a_flag() {
        let home = tmp();
        let config = home.path().join(".config");
        assert_eq!(hosts_in(home.path(), &config), []);
        fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
        assert_eq!(hosts_in(home.path(), &config), [Platform::Antigravity]);
        fs::create_dir_all(config.join("opencode")).unwrap();
        let both = [Platform::Antigravity, Platform::OpenCode];
        assert_eq!(hosts_in(home.path(), &config), both);
    }

    /// OpenCode reads `mcp.servers.<name>` in `opencode.json` (type: "local",
    /// command array, `environment` map; no `enabled` field). Init writes or
    /// merges `opencode.json` only when `opencode.json`, `opencode.jsonc`, or
    /// `.opencode/` already exists, preserving every other key.
    #[test]
    fn opencode_config_is_written_only_when_marker_exists() {
        let bare = tmp();
        run_init_in(bare.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(!bare.path().join("opencode.json").exists());

        // Existing `opencode.json` is merged non-destructively and backed up.
        let d = tmp();
        let original = r#"{
  "$schema": "https://opencode.ai/config.json",
  "model": "anthropic/claude-sonnet-4-5",
  "mcp": {
    "servers": {
      "other": { "type": "local", "command": ["other-mcp"] }
    }
  }
}"#;
        fs::write(d.path().join("opencode.json"), original).unwrap();
        let lines = run_init_in(d.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(has_report(&lines, "merged", "opencode.json"), "{lines:?}");
        assert!(d.path().join("opencode.json.bak").exists());
        assert_eq!(
            fs::read_to_string(d.path().join("opencode.json.bak")).unwrap(),
            original
        );
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(d.path().join("opencode.json")).unwrap())
                .unwrap();
        assert_eq!(parsed["$schema"], "https://opencode.ai/config.json");
        assert_eq!(parsed["model"], "anthropic/claude-sonnet-4-5");
        assert_eq!(parsed["mcp"]["servers"]["other"]["command"][0], "other-mcp");
        let xerj = &parsed["mcp"]["servers"]["xerj"];
        assert_eq!(xerj["type"], "local");
        assert_eq!(xerj["command"], json!([self_bin(), "mcp"]));
        assert_eq!(xerj["environment"]["XERJ_URL"], "http://127.0.0.1:9200");
        assert!(xerj.get("enabled").is_none());

        // Second run is idempotent (`kept`).
        let again = run_init_in(d.path(), "http://127.0.0.1:9", false).unwrap();
        assert!(has_report(&again, "kept", "opencode.json"), "{again:?}");

        // `.opencode/` directory or `opencode.jsonc` also triggers writing `opencode.json`.
        let dir_only = tmp();
        fs::create_dir(dir_only.path().join(".opencode")).unwrap();
        let lines = run_init_in(dir_only.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(has_report(&lines, "wrote", "opencode.json"), "{lines:?}");
        let written: Value = serde_json::from_str(
            &fs::read_to_string(dir_only.path().join("opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["mcp"]["servers"]["xerj"]["type"], "local");

        let jsonc_only = tmp();
        fs::write(
            jsonc_only.path().join("opencode.jsonc"),
            "{ /* comment */ }\n",
        )
        .unwrap();
        let lines = run_init_in(jsonc_only.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(has_report(&lines, "wrote", "opencode.json"), "{lines:?}");
        assert!(jsonc_only.path().join("opencode.json").exists());

        // Legacy OpenCode v1 `mcp.xerj` is kept rather than duplicated.
        let legacy = tmp();
        let legacy_text = r#"{"mcp":{"xerj":{"type":"local","command":["/old/xerj","mcp"]}}}"#;
        fs::write(legacy.path().join("opencode.json"), legacy_text).unwrap();
        let lines = run_init_in(legacy.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(has_report(&lines, "kept", "opencode.json"), "{lines:?}");
        assert_eq!(
            fs::read_to_string(legacy.path().join("opencode.json")).unwrap(),
            legacy_text
        );

        // Invalid JSON or non-object `mcp` / `mcp.servers` fails closed without backup or edit.
        for bad_text in [
            "{not json",
            r#"{"mcp":"bad"}"#,
            r#"{"mcp":{"servers":"bad"}}"#,
        ] {
            let bad = tmp();
            fs::write(bad.path().join("opencode.json"), bad_text).unwrap();
            let err = run_init_in(bad.path(), "http://127.0.0.1:9200", false).unwrap_err();
            assert!(
                err.contains("not valid JSON") || err.contains("is not an object"),
                "{err}"
            );
            assert!(!bad.path().join("opencode.json.bak").exists());
            assert_eq!(
                fs::read_to_string(bad.path().join("opencode.json")).unwrap(),
                bad_text
            );
        }

        // Dry run previews without touching disk.
        let dry = tmp();
        fs::create_dir(dry.path().join(".opencode")).unwrap();
        let lines = run_init_in(dry.path(), "http://127.0.0.1:9200", true).unwrap();
        assert!(
            has_report(&lines, "would write", "opencode.json"),
            "{lines:?}"
        );
        assert!(!dry.path().join("opencode.json").exists());
    }

    /// Gemini CLI, Qwen Code, Kiro, and Factory Droid each use `mcpServers` in
    /// their project-level JSON config, written only when the host directory
    /// already exists and merged non-destructively with a `.bak` backup.
    #[test]
    fn gemini_qwen_kiro_and_factory_configs_are_written_only_when_directory_exists() {
        let cases = [
            (
                ".gemini",
                ".gemini/settings.json",
                r#"{
  "theme": "Default",
  "hooksConfig": { "enabled": true },
  "hooks": { "AfterTool": [{ "matcher": "read_file", "hooks": [{ "type": "command", "command": "'/opt/xerj' init hook --project /p --host gemini" }] }] },
  "mcp": { "allowed": ["xerj"] },
  "mcpServers": { "other": { "command": "other-bin" } }
}"#,
            ),
            (
                ".qwen",
                ".qwen/settings.json",
                r#"{
  "mcp": { "allowed": ["xerj"] },
  "mcpServers": { "other": { "command": "other-bin" } }
}"#,
            ),
            (
                ".kiro",
                ".kiro/settings/mcp.json",
                r#"{
  "mcpServers": { "other": { "command": "other-bin", "disabled": false } }
}"#,
            ),
            (
                ".factory",
                ".factory/mcp.json",
                r#"{
  "mcpServers": { "other": { "type": "stdio", "command": "other-bin" } }
}"#,
            ),
        ];

        // Absent directories -> nothing created.
        let bare = tmp();
        run_init_in(bare.path(), "http://127.0.0.1:9200", false).unwrap();
        for (dir, rel, _) in cases {
            assert!(!bare.path().join(dir).exists(), "{dir} must stay absent");
            assert!(!bare.path().join(rel).exists(), "{rel} must stay absent");
        }

        for (dir, rel, existing_json) in cases {
            // Empty host dir -> fresh write.
            let fresh = tmp();
            fs::create_dir(fresh.path().join(dir)).unwrap();
            let lines = run_init_in(fresh.path(), "http://127.0.0.1:9200", false).unwrap();
            assert!(has_report(&lines, "wrote", rel), "{rel}: {lines:?}");
            let cfg: Value =
                serde_json::from_str(&fs::read_to_string(fresh.path().join(rel)).unwrap()).unwrap();
            assert_eq!(cfg["mcpServers"]["xerj"]["command"], self_bin());
            assert_eq!(cfg["mcpServers"]["xerj"]["args"], json!(["mcp"]));
            assert_eq!(
                cfg["mcpServers"]["xerj"]["env"]["XERJ_URL"],
                "http://127.0.0.1:9200"
            );

            // Existing config -> non-destructive merge + `.bak` backup.
            let merged_dir = tmp();
            let cfg_path = merged_dir.path().join(rel);
            fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
            fs::write(&cfg_path, existing_json).unwrap();
            let lines = run_init_in(merged_dir.path(), "http://127.0.0.1:9200", false).unwrap();
            assert!(has_report(&lines, "merged", rel), "{rel}: {lines:?}");
            let bak = cfg_path.with_extension("json.bak");
            assert!(bak.exists(), "missing backup for {rel}");
            assert_eq!(fs::read_to_string(&bak).unwrap(), existing_json);
            let merged: Value =
                serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
            assert_eq!(merged["mcpServers"]["other"]["command"], "other-bin");
            assert_eq!(
                merged["mcpServers"]["xerj"]["env"]["XERJ_URL"],
                "http://127.0.0.1:9200"
            );
            if dir == ".gemini" {
                assert_eq!(merged["theme"], "Default");
                assert_eq!(merged["hooksConfig"]["enabled"], true);
                assert!(merged["hooks"]["AfterTool"].is_array());
                assert_eq!(merged["mcp"]["allowed"], json!(["xerj"]));
            }
            if dir == ".qwen" {
                assert_eq!(merged["mcp"]["allowed"], json!(["xerj"]));
            }

            // Re-run -> `kept` and file unchanged.
            let before = fs::read_to_string(&cfg_path).unwrap();
            let again = run_init_in(merged_dir.path(), "http://127.0.0.1:9", false).unwrap();
            assert!(has_report(&again, "kept", rel), "{rel}: {again:?}");
            assert_eq!(fs::read_to_string(&cfg_path).unwrap(), before);

            // Dry run -> previews without writing or creating subdirectories/backups.
            let dry = tmp();
            fs::create_dir(dry.path().join(dir)).unwrap();
            let dry_lines = run_init_in(dry.path(), "http://127.0.0.1:9200", true).unwrap();
            assert!(
                has_report(&dry_lines, "would write", rel),
                "{rel}: {dry_lines:?}"
            );
            assert!(!dry.path().join(rel).exists());

            let dry_merge = tmp();
            let dry_cfg = dry_merge.path().join(rel);
            fs::create_dir_all(dry_cfg.parent().unwrap()).unwrap();
            fs::write(&dry_cfg, existing_json).unwrap();
            let dry_merge_lines =
                run_init_in(dry_merge.path(), "http://127.0.0.1:9200", true).unwrap();
            assert!(
                has_report(&dry_merge_lines, "would merge", rel),
                "{rel}: {dry_merge_lines:?}"
            );
            assert_eq!(fs::read_to_string(&dry_cfg).unwrap(), existing_json);
            assert!(!dry_cfg.with_extension("json.bak").exists());
        }
    }

    #[test]
    fn platform_flag_forces_missing_host_configs_and_respects_dry_run() {
        let parsed = read_init_flags(
            [
                "--platform",
                "opencode",
                "--platform=gemini,qwen",
                "--platform",
                "kiro",
                "--platform",
                "droid",
            ]
            .map(String::from),
        )
        .unwrap();
        assert_eq!(
            parsed.platforms,
            vec![
                Platform::OpenCode,
                Platform::Gemini,
                Platform::Qwen,
                Platform::Kiro,
                Platform::Factory,
            ]
        );
        for bad in [
            vec!["--platform"],
            vec!["--platform="],
            vec!["--platform", "unknown"],
            vec!["--platform", "opencode", "--hooks"],
            vec!["--platform", "opencode", "--memory"],
            vec!["--platform", "opencode", "--remove"],
        ] {
            assert!(
                read_init_flags(bad.into_iter().map(String::from)).is_err(),
                "expected error"
            );
        }

        // Dry run with --platform previews without creating any host dir/file.
        let dry = tmp();
        let all = [
            Platform::Claude,
            Platform::Cursor,
            Platform::OpenCode,
            Platform::Gemini,
            Platform::Qwen,
            Platform::Kiro,
            Platform::Factory,
            Platform::Codex,
        ];
        let dry_lines =
            run_init_for_platforms(dry.path(), "http://127.0.0.1:9200", true, &all).unwrap();
        for rel in [
            ".claude/skills/xerj/SKILL.md",
            ".cursor/mcp.json",
            "opencode.json",
            ".gemini/settings.json",
            ".qwen/settings.json",
            ".kiro/settings/mcp.json",
            ".factory/mcp.json",
            ".codex/config.toml",
        ] {
            assert!(
                has_report(&dry_lines, "would write", rel),
                "{rel}: {dry_lines:?}"
            );
            assert!(!dry.path().join(rel).exists());
        }

        // Real run with --platform creates each missing config.
        let d = tmp();
        let lines = run_init_for_platforms(d.path(), "http://127.0.0.1:9200", false, &all).unwrap();
        for rel in [
            ".claude/skills/xerj/SKILL.md",
            ".cursor/mcp.json",
            "opencode.json",
            ".gemini/settings.json",
            ".qwen/settings.json",
            ".kiro/settings/mcp.json",
            ".factory/mcp.json",
            ".codex/config.toml",
        ] {
            assert!(has_report(&lines, "wrote", rel), "{rel}: {lines:?}");
            assert!(d.path().join(rel).exists(), "{rel} must exist");
        }

        // Failed backup on a new host leaves the existing settings untouched.
        let fail_bak = tmp();
        let gemini_settings = fail_bak.path().join(".gemini/settings.json");
        fs::create_dir_all(gemini_settings.parent().unwrap()).unwrap();
        fs::write(&gemini_settings, r#"{"theme":"Default"}"#).unwrap();
        fs::create_dir(gemini_settings.with_extension("json.bak")).unwrap();
        let err = run_init_in(fail_bak.path(), "http://127.0.0.1:9200", false).unwrap_err();
        assert!(err.contains("could not back up"), "{err}");
        assert_eq!(
            fs::read_to_string(&gemini_settings).unwrap(),
            r#"{"theme":"Default"}"#
        );
    }

    /// Codex reads `[mcp_servers.xerj]` in `.codex/config.toml`, and only in a
    /// trusted project. Init appends that table when `.codex/` already exists
    /// and leaves every other line in place.
    #[test]
    fn codex_config_is_appended_only_when_the_directory_exists() {
        assert_eq!(toml_basic_string("a\"b\\c"), "\"a\\\"b\\\\c\"");

        let bare = tmp();
        run_init_in(bare.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(!bare.path().join(".codex").exists());

        let d = tmp();
        fs::create_dir(d.path().join(".codex")).unwrap();
        fs::write(d.path().join(".codex/config.toml"), "model = \"gpt-5\"\n").unwrap();
        let lines = run_init_in(d.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(
            has_report(&lines, "appended", ".codex/config.toml"),
            "{lines:?}"
        );
        let text = fs::read_to_string(d.path().join(".codex/config.toml")).unwrap();
        assert!(text.starts_with("model = \"gpt-5\"\n"), "{text}");
        assert!(text.contains("[mcp_servers.xerj]\n"), "{text}");
        assert!(text.contains("args = [\"mcp\"]\n"), "{text}");
        assert!(text.contains("[mcp_servers.xerj.env]\n"), "{text}");
        assert!(
            text.contains("XERJ_URL = \"http://127.0.0.1:9200\"\n"),
            "{text}"
        );
        assert!(d.path().join(".codex/config.toml.bak").exists());

        let again = run_init_in(d.path(), "http://127.0.0.1:9", false).unwrap();
        assert!(
            has_report(&again, "kept", ".codex/config.toml"),
            "{again:?}"
        );
        assert_eq!(
            fs::read_to_string(d.path().join(".codex/config.toml")).unwrap(),
            text
        );

        let commented = tmp();
        fs::create_dir(commented.path().join(".codex")).unwrap();
        fs::write(
            commented.path().join(".codex/config.toml"),
            "# [mcp_servers.xerj]\n",
        )
        .unwrap();
        run_init_in(commented.path(), "http://127.0.0.1:9200", false).unwrap();
        let commented_text =
            fs::read_to_string(commented.path().join(".codex/config.toml")).unwrap();
        assert_eq!(
            commented_text.matches("[mcp_servers.xerj]").count(),
            2,
            "a comment is not a section: {commented_text}"
        );

        let dry = tmp();
        fs::create_dir(dry.path().join(".codex")).unwrap();
        run_init_in(dry.path(), "http://127.0.0.1:9200", true).unwrap();
        assert!(!dry.path().join(".codex/config.toml").exists());
    }

    /// #4001: Qwen Code marks a new MCP server pending **and** holds this
    /// folder's project hooks (which init also writes) to the same approval;
    /// a headless run drops both silently. The registration line must name
    /// both approve steps. A project without `.qwen/` must not get that line.
    #[test]
    fn qwen_registration_names_the_approve_step() {
        let bare = tmp();
        let lines = run_init_in(bare.path(), "http://127.0.0.1:9200", false).unwrap();
        assert!(
            !lines.iter().any(|l| l.contains("qwen mcp approve xerj")),
            "no .qwen/: {lines:?}"
        );

        let d = tmp();
        fs::create_dir(d.path().join(".qwen")).unwrap();
        let lines = run_init_in(d.path(), "http://127.0.0.1:9200", false).unwrap();
        let hint = lines
            .iter()
            .find(|l| l.contains("qwen mcp approve xerj"))
            .expect("the approve hint");
        assert!(
            hint.contains("hooks"),
            "the hooks approval is missing: {hint}"
        );
        assert!(
            has_report(&lines, "wrote", ".qwen/settings.json"),
            "{lines:?}"
        );
    }

    #[test]
    fn existing_mcp_json_is_merged_not_clobbered_and_backed_up() {
        let d = tmp();
        fs::write(
            d.path().join(".mcp.json"),
            r#"{"mcpServers":{"other":{"command":"other-bin"}}}"#,
        )
        .unwrap();
        run_init_in(d.path(), "http://x:1", false).unwrap();
        let mcp: Value =
            serde_json::from_str(&fs::read_to_string(d.path().join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["other"]["command"], "other-bin");
        assert!(mcp["mcpServers"]["xerj"].is_object());
        assert!(d.path().join(".mcp.json.bak").exists());
    }

    #[test]
    fn second_run_is_idempotent() {
        // The pair must see ONE `HOME` and cwd: the auth note reads both, and
        // the auth-note `Sandbox` tests below swap them under `ENV_LOCK`.
        let _env = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let d = tmp();
        run_init_in(d.path(), "http://x:1", false).unwrap();
        let first = fs::read_to_string(d.path().join("AGENTS.md")).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        let second = fs::read_to_string(d.path().join("AGENTS.md")).unwrap();
        assert_eq!(first, second, "AGENTS.md must not grow on re-run");
        // "kept" for every surface; the only other line init emits is the
        // auth note (section 6), which rewrites nothing.
        assert!(
            lines
                .iter()
                .all(|l| l.contains("kept") || l.contains("auth")),
            "{lines:?}"
        );
    }

    #[test]
    fn invalid_mcp_json_is_left_alone() {
        let d = tmp();
        fs::write(d.path().join(".mcp.json"), "{not json").unwrap();
        let err = run_init_in(d.path(), "http://x:1", false).unwrap_err();
        assert!(err.contains("not valid JSON"));
        assert_eq!(
            fs::read_to_string(d.path().join(".mcp.json")).unwrap(),
            "{not json"
        );
    }

    #[test]
    fn dry_run_writes_nothing() {
        let d = tmp();
        let lines = run_init_in(d.path(), "http://x:1", true).unwrap();
        assert!(!d.path().join(".mcp.json").exists());
        assert!(!d.path().join("AGENTS.md").exists());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("would write") && l.contains(".mcp.json")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("would write") && l.contains("AGENTS.md")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("  wrote")),
            "a dry run must not claim it wrote: {lines:?}"
        );
    }

    #[test]
    fn cursor_rule_written_only_when_cursor_dir_exists() {
        let d = tmp();
        run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(!d.path().join(".cursor/rules/xerj.mdc").exists());
        assert!(!d.path().join(".cursor/mcp.json").exists());
        fs::create_dir_all(d.path().join(".cursor")).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(d.path().join(".cursor/rules/xerj.mdc").exists());
        let cursor: Value =
            serde_json::from_str(&fs::read_to_string(d.path().join(".cursor/mcp.json")).unwrap())
                .unwrap();
        assert!(cursor["mcpServers"]["xerj"]["args"][0] == "mcp");
        assert!(
            lines.iter().any(|l| {
                let l = l.replace('\\', "/");
                l.contains("wrote") && l.ends_with(".cursor/mcp.json")
            }),
            "{lines:?}"
        );
    }

    // ── the hub skill (Corpus Hub v2, plan section 9) ───────────────────

    /// True when `lines` holds a report line for `action` whose path ends in
    /// `tail`. Paths are compared with `/` so the test reads the same on
    /// Windows, where `Path::display` prints backslashes.
    fn has_report(lines: &[String], action: &str, tail: &str) -> bool {
        lines.iter().any(|l| {
            let l = l.replace('\\', "/");
            l.contains(action) && l.ends_with(tail)
        })
    }

    /// `.claude/` is the signal for both skills: the hub skill lands beside the
    /// local-code skill and is a different file with different content.
    #[test]
    fn claude_projects_get_the_hub_skill_beside_the_xerj_skill() {
        let d = tmp();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        let local = fs::read_to_string(d.path().join(".claude/skills/xerj/SKILL.md")).unwrap();
        let hub = fs::read_to_string(d.path().join(".claude/skills/xerj-hub/SKILL.md")).unwrap();
        assert_eq!(local, stamped(&skill_md()));
        assert_eq!(hub, stamped(HUB_SKILL_MD));
        assert_ne!(local, hub);
        assert!(
            has_report(&lines, "wrote", "skills/xerj-hub/SKILL.md"),
            "{lines:?}"
        );
    }

    /// Cursor gets the same hub text as a rule, and only when `.cursor/` exists.
    #[test]
    fn cursor_projects_get_the_hub_rule_with_the_same_text() {
        let d = tmp();
        run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(!d.path().join(".cursor/rules/xerj-hub.mdc").exists());
        fs::create_dir_all(d.path().join(".cursor")).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert_eq!(
            fs::read_to_string(d.path().join(".cursor/rules/xerj-hub.mdc")).unwrap(),
            stamped(HUB_SKILL_MD)
        );
        assert!(
            has_report(&lines, "wrote", "rules/xerj-hub.mdc"),
            "{lines:?}"
        );
    }

    /// A hub skill the user edited is never overwritten.
    #[test]
    fn an_edited_hub_skill_is_kept_not_overwritten() {
        let d = tmp();
        let hub = d.path().join(".claude/skills/xerj-hub/SKILL.md");
        fs::create_dir_all(hub.parent().unwrap()).unwrap();
        fs::write(&hub, "my own rules\n").unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert_eq!(fs::read_to_string(&hub).unwrap(), "my own rules\n");
        assert!(
            has_report(&lines, "kept", "skills/xerj-hub/SKILL.md"),
            "{lines:?}"
        );
    }

    /// `--dry-run` reports both hub files and writes neither.
    #[test]
    fn dry_run_reports_the_hub_files_and_writes_none() {
        let d = tmp();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        fs::create_dir_all(d.path().join(".cursor")).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", true).unwrap();
        assert!(!d.path().join(".claude/skills").exists());
        assert!(!d.path().join(".cursor/rules").exists());
        assert!(has_report(
            &lines,
            "would write",
            "skills/xerj-hub/SKILL.md"
        ));
        assert!(has_report(&lines, "would write", "rules/xerj-hub.mdc"));
        assert!(has_report(&lines, "would write", ".cursor/mcp.json"));
        assert!(!d.path().join(".cursor/mcp.json").exists());
        assert!(
            !lines.iter().any(|l| l.contains("  wrote")),
            "a dry run must not claim it wrote: {lines:?}"
        );
    }

    /// The second run rewrites nothing: all four teaching files are `kept`.
    #[test]
    fn second_run_keeps_all_four_teaching_files() {
        // `ENV_LOCK`: see `second_run_is_idempotent` — the auth note reads the
        // process cwd and HOME, which the sandboxed tests swap.
        let _env = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let d = tmp();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        fs::create_dir_all(d.path().join(".cursor")).unwrap();
        run_init_in(d.path(), "http://x:1", false).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        for tail in [
            "skills/xerj/SKILL.md",
            "skills/xerj-hub/SKILL.md",
            "rules/xerj.mdc",
            "rules/xerj-hub.mdc",
        ] {
            assert!(has_report(&lines, "kept", tail), "{tail}: {lines:?}");
        }
        assert!(has_report(&lines, "kept", ".cursor/mcp.json"), "{lines:?}");
    }

    /// The reason the file exists: the decision rule, the one line, `--def`,
    /// the exits and the safe-stop rule. Deleting any of them has to fail
    /// here. The per-client registration is init's printed output, not this
    /// file: an agent that can read the skill is already registered.
    #[test]
    fn hub_skill_carries_the_rule_the_line_and_the_safe_stop() {
        for needed in [
            "**HUB**",
            "**LOCAL**",
            "**NEITHER**",
            r#"xerj "<question>""#,
            r#"xerj ask "<word>""#,
            "xerj ask --def <SYMBOL>",
            "Stop only the node you started",
            "Never `pkill xerj` or `killall xerj`",
            "xerj hub pull",
            "Exit 5",
        ] {
            assert!(
                HUB_SKILL_MD.contains(needed),
                "the hub skill lost {needed:?}"
            );
        }
    }

    /// A question asked outside a git repository may leave the machine for
    /// the hosted hub. The skill is the only text an agent reads before it
    /// asks, so it has to say so, name the switch that forbids it, and name
    /// the `answered from:` value that shows it happened.
    #[test]
    fn hub_skill_says_a_question_may_go_to_the_hosted_hub() {
        for needed in [
            "Outside one it may be\nsent to the hosted hub.",
            "`xerj hub config hosted off` forbids that",
            "`answered from:` can also say `hosted hub`",
        ] {
            assert!(
                HUB_SKILL_MD.contains(needed),
                "the hub skill lost {needed:?}"
            );
        }
        assert!(HUB_SKILL_MD.contains("hub config hosted off"));
    }

    /// The frontmatter a skill loader reads: a `name` that matches the
    /// directory, and a `description` that is a valid plain YAML scalar with no
    /// angle brackets (the Agent Skills spec forbids XML-like tags there).
    #[test]
    fn hub_skill_frontmatter_is_loadable() {
        let rest = HUB_SKILL_MD
            .strip_prefix("---\n")
            .expect("the skill opens with frontmatter");
        let (front, _body) = rest.split_once("\n---\n").expect("the frontmatter closes");
        fn field<'a>(front: &'a str, key: &str) -> &'a str {
            front
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap_or_else(|| panic!("frontmatter has no {key}"))
        }
        assert_eq!(field(front, "name: "), "xerj-hub");
        let description = field(front, "description: ");
        assert!(!description.is_empty() && description.len() <= 1024);
        assert!(
            !description.contains('<') && !description.contains('>'),
            "no angle brackets in the description: {description}"
        );
        assert!(
            !description.contains(": ") && !description.contains(" #"),
            "a plain YAML scalar may not contain `: ` or ` #`: {description}"
        );
    }

    /// llms.txt study rule 7 (`docs/research/llms-txt-2026-09/README.md`): no
    /// line over about 300 characters in text an agent reads.
    #[test]
    fn hub_texts_have_no_line_over_300_characters() {
        let printed = mcp_registration("/usr/local/bin/xerj", "http://10.0.0.7:9200");
        for (name, text) in [
            ("hub skill", HUB_SKILL_MD),
            ("mcp registration", printed.as_str()),
        ] {
            for (i, line) in text.lines().enumerate() {
                let n = line.chars().count();
                assert!(n <= 300, "{name} line {} is {n} characters", i + 1);
            }
        }
    }

    /// #1838: a `\n\\` typo in the format string printed a lone `\\` between
    /// the Cursor / Windsurf / VS Code registration lines.
    #[test]
    fn mcp_registration_has_no_lone_backslash_line() {
        let printed = mcp_registration("/usr/local/bin/xerj", DEFAULT_URL);
        for (i, line) in printed.lines().enumerate() {
            assert!(
                line.trim() != "\\",
                "line {} is a stray backslash:\n{printed}",
                i + 1
            );
        }
        assert!(
            printed.contains("Windsurf, Claude Desktop, Cline"),
            "{printed}"
        );
    }

    /// #2965 / #2756: the computer-use tools and OpenMausBot get a pasteable
    /// stdio block with this binary and this URL, and init writes no file of
    /// theirs.
    #[test]
    fn desktop_agents_and_openmausbot_get_a_pasteable_stdio_block() {
        let printed = mcp_registration(r"C:\Program Files\xerj\xerj.exe", "http://10.0.0.7:9200");
        let blocks: Vec<Value> = printed
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("{\"mcpServers\""))
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}")))
            .collect();
        assert_eq!(blocks.len(), 3, "{printed}");
        let beside = &blocks[0]["mcpServers"];
        for tool in ["agent-desktop", "agent-browser"] {
            assert_eq!(beside[tool]["command"], tool);
            assert_eq!(beside[tool]["args"], json!(["mcp"]));
        }
        for block in &blocks[..2] {
            let xerj = &block["mcpServers"]["xerj"];
            assert_eq!(xerj["command"], r"C:\Program Files\xerj\xerj.exe");
            assert_eq!(xerj["args"], json!(["mcp"]));
            assert_eq!(xerj["env"]["XERJ_URL"], "http://10.0.0.7:9200");
            // stdio only: no URL transport is offered for xerj.
            assert!(xerj.get("url").is_none() && xerj.get("type").is_none());
        }
        assert_eq!(blocks[1]["mcpServers"].as_object().unwrap().len(), 1);
        assert!(printed.contains("~/.openmausbot/config.json"));
        assert!(printed.contains("switched off"));
        assert!(printed.contains("init writes none of these files"));

        let default = mcp_registration("/usr/local/bin/xerj", DEFAULT_URL);
        assert!(!default.contains("XERJ_URL"), "{default}");
    }

    /// #3066 / #2756: URL-only clients (CopilotKit OpenBot, cloud agents) get
    /// the `xerj mcp --http` line with this binary, a token set before the
    /// tunnel, the remote URL form and a pasteable URL block. Init prints the
    /// placeholder, never a token.
    #[test]
    fn url_only_clients_get_the_http_line_the_tunnel_and_the_remote_url() {
        let printed = mcp_registration("/opt/x y/xerj", "http://10.0.0.7:9200");
        let quoted = shell_quote("/opt/x y/xerj");
        let url = shell_quote("http://10.0.0.7:9200");
        assert!(
            printed.contains(&format!("{quoted} mcp --http --url {url}")),
            "{printed}"
        );
        let token_at = printed.find("set XERJ_MCP_TOKEN").expect("token line");
        let tunnel_at = printed.find("tailscale serve --bg 9330").expect("tunnel");
        assert!(token_at < tunnel_at, "the token comes before the tunnel");
        for needle in [
            "cloudflared tunnel --url http://127.0.0.1:9330",
            "ngrok http 9330",
            "https://<tunnel-host>/mcp",
            "Authorization: Bearer <token>",
            "claude mcp add --transport http xerj https://<tunnel-host>/mcp",
            "CopilotKit OpenBot:  Connections > Add server",
            "asks for a key",
            "https://xerj.org/docs/agents/endpoints#remote-mcp",
        ] {
            assert!(printed.contains(needle), "{needle}\n{printed}");
        }
        let block: Value = printed
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("{\"mcpServers\""))
            .map(|l| serde_json::from_str(l).unwrap())
            .find(|b: &Value| b["mcpServers"]["xerj"].get("url").is_some())
            .expect("a URL block");
        let xerj = &block["mcpServers"]["xerj"];
        assert_eq!(xerj["type"], "http");
        assert_eq!(xerj["url"], "https://<tunnel-host>/mcp");
        assert_eq!(xerj["headers"]["Authorization"], "Bearer <token>");
        assert!(xerj.get("command").is_none());
        let default = mcp_registration("/usr/local/bin/xerj", DEFAULT_URL);
        let bin = shell_quote("/usr/local/bin/xerj");
        assert!(
            default.contains(&format!("\n     {bin} mcp --http    (listens")),
            "no --url for the default node: {default}"
        );
        assert!(!printed.contains("$("), "pastes outside a POSIX shell");
        for line in printed.lines() {
            assert!(line.chars().count() <= 300, "{line}");
        }
    }

    #[test]
    fn init_writes_nothing_into_openmausbot_or_agent_tool_config() {
        let dir = tmp();
        let lines = run_init_in(dir.path(), DEFAULT_URL, false).unwrap();
        for line in &lines {
            assert!(!line.contains(".openmausbot"), "{line}");
            assert!(!line.contains("agent-desktop"), "{line}");
        }
        assert!(!dir.path().join(".openmausbot").exists());
    }

    /// Init prints the registration once, for every client; the hub skill no
    /// longer repeats it (5,608 bytes before, 2,643 now). The last
    /// thing init prints is the check and what the check prints.
    #[test]
    fn closing_message_prints_the_registration_and_ends_with_the_verify_lines() {
        assert!(!HUB_SKILL_MD.contains("claude mcp add"));
        let printed = mcp_registration("/usr/local/bin/xerj", DEFAULT_URL);
        assert!(
            printed.contains("claude mcp add --scope user xerj -- "),
            "{printed}"
        );
        for key in ["mcpServers", "servers", "stdio"] {
            assert!(printed.contains(key), "printed: {key}");
        }
        let success = format!("`{MCP_SUCCESS_TOOL}` is in the tool list");
        assert!(printed.contains(&success), "{printed}");
        let closing = closing_message("/usr/local/bin/xerj", DEFAULT_URL, true);
        assert!(closing.contains(&printed));
        assert!(closing.contains(r#"xerj "<question>""#));
        assert!(closing.contains("xerj autoindex <folder> --prefix <name>"));
        assert!(closing.contains("default `ax` prefix"));
        let verify = verify_lines(&shell_quote("/usr/local/bin/xerj"));
        assert!(closing.ends_with(&verify), "{closing}");
        assert!(closing.contains("run `xerj init` again"), "{closing}");
        let last: Vec<&str> = closing.lines().rev().take(5).collect();
        assert!(last[4].contains("init --dry-run"), "{last:?}");
        assert!(last[3].contains("expected: every file line starts with `kept`"));
        assert!(last[2].contains("`would update`") && last[2].contains("init` once more"));
        assert!(last[0].contains("expected: an answer that names `xerj_search` and `xerj_def`"));
        assert!(usage(true).contains(&verify_lines("xerj")));
    }

    /// The verify line's promise, run: after init, `--dry-run` reports `kept`
    /// for every file (the auth note is the only other line).
    #[test]
    fn the_verify_command_prints_kept_for_every_file_after_init() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let d = tmp();
        fs::create_dir_all(d.path().join(".cursor")).unwrap();
        fs::write(d.path().join("CLAUDE.md"), "# Team notes\n").unwrap();
        run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        let lines = run_init_in(d.path(), DEFAULT_URL, true).unwrap();
        assert!(lines.len() >= 8, "{lines:?}");
        for l in &lines {
            assert!(l.starts_with("  kept ") || l.starts_with("  auth "), "{l}");
        }
    }

    // ── the marked section in CLAUDE.md and AGENTS.md ───────────────────

    /// Claude Code reads CLAUDE.md, not AGENTS.md. Init never touched
    /// CLAUDE.md, so Claude Code got no XERJ text at all. The section is
    /// appended and the user's text is kept byte for byte. No `.bak` is left:
    /// init changed no byte it did not write, `--notes --remove` gives the
    /// original back, and a `CLAUDE.md.bak` beside the file would be indexed
    /// as a second copy (autoindex exit 3).
    #[test]
    fn an_existing_claude_md_gets_the_section_appended_without_a_backup() {
        let d = tmp();
        let original = "# Team notes\n\nUse tabs.";
        fs::write(d.path().join("CLAUDE.md"), original).unwrap();
        let lines = run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        assert!(has_report(&lines, "appended", "CLAUDE.md"), "{lines:?}");
        let text = fs::read_to_string(d.path().join("CLAUDE.md")).unwrap();
        assert_eq!(
            text,
            format!(
                "{original}\n\n{}",
                notes_section("CLAUDE.md", None, DEFAULT_URL)
            )
        );
        assert!(!d.path().join("CLAUDE.md.bak").exists());
        assert!(!d.path().join("AGENTS.md.bak").exists());
        assert!(!d.path().join(".claude/CLAUDE.md").exists());
    }

    /// A project that keeps its notes in `.claude/CLAUDE.md` gets the section
    /// there, not a second file at the root.
    #[test]
    fn a_nested_claude_md_is_used_when_it_is_the_only_one() {
        let d = tmp();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        fs::write(d.path().join(".claude/CLAUDE.md"), "# Notes\n").unwrap();
        let lines = run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        assert!(
            has_report(&lines, "appended", ".claude/CLAUDE.md"),
            "{lines:?}"
        );
        assert!(!d.path().join("CLAUDE.md").exists());
        assert!(fs::read_to_string(d.path().join(".claude/CLAUDE.md"))
            .unwrap()
            .contains(NOTES_BEGIN));
    }

    /// `--no-claude-md` leaves CLAUDE.md alone and still writes AGENTS.md.
    #[test]
    fn no_claude_md_leaves_the_file_alone() {
        let d = tmp();
        fs::write(d.path().join("CLAUDE.md"), "# Notes\n").unwrap();
        let notes = Notes {
            claude_md: false,
            prefix: None,
        };
        let lines =
            run_init_with_platforms(d.path(), DEFAULT_URL, false, true, &[], &notes).unwrap();
        assert_eq!(
            fs::read_to_string(d.path().join("CLAUDE.md")).unwrap(),
            "# Notes\n"
        );
        assert!(!lines.iter().any(|l| l.contains("CLAUDE.md")), "{lines:?}");
        assert!(d.path().join("AGENTS.md").exists());
        let flags = read_init_flags(["--no-claude-md".to_string()]).unwrap();
        assert!(flags.no_claude_md && !flags.notes);
        assert!(!read_init_flags(Vec::new()).unwrap().no_claude_md);
    }

    /// A re-run with a different prefix (the folder was indexed since)
    /// replaces the marked section in place: text before and after it stays,
    /// the section appears once, and the commands carry the prefix.
    #[test]
    fn a_rerun_replaces_the_marked_section_in_place() {
        let d = tmp();
        fs::write(d.path().join("CLAUDE.md"), "# Notes\n").unwrap();
        run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        let path = d.path().join("CLAUDE.md");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("\n## Later notes\n\nMine.\n");
        fs::write(&path, &text).unwrap();
        let notes = Notes {
            claude_md: true,
            prefix: Some("myrepo".into()),
        };
        let lines =
            run_init_with_platforms(d.path(), DEFAULT_URL, false, true, &[], &notes).unwrap();
        assert!(has_report(&lines, "updated", "CLAUDE.md"), "{lines:?}");
        let next = fs::read_to_string(&path).unwrap();
        assert_eq!(
            next,
            format!(
                "# Notes\n\n{}\n## Later notes\n\nMine.\n",
                notes_section("CLAUDE.md", Some("myrepo"), DEFAULT_URL)
            )
        );
        assert_eq!(next.matches(NOTES_BEGIN).count(), 1);
        assert!(next.contains("xerj search --prefix myrepo \"<2-4 keywords>\""));
        assert!(next.contains("xerj def --prefix myrepo <symbol>"));
        assert!(!d.path().join("CLAUDE.md.bak").exists());
        assert!(!d.path().join("AGENTS.md.bak").exists());
        let again =
            run_init_with_platforms(d.path(), DEFAULT_URL, false, true, &[], &notes).unwrap();
        assert!(has_report(&again, "kept", "CLAUDE.md"), "{again:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), next);
        // A later run that cannot reach the node (no prefix known) keeps the
        // section that carries the prefix.
        let offline = run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        assert!(has_report(&offline, "kept", "CLAUDE.md"), "{offline:?}");
        assert!(has_report(&offline, "kept", "AGENTS.md"), "{offline:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), next);
    }

    /// Field report 2026-10-15, and the order init's own closing text gives:
    /// `xerj init` first, `xerj autoindex . --prefix myrepo` after. Before the
    /// folder is indexed no prefix is known, so the section states the rule
    /// (a bare `xerj search` answered "no indices named ax-*"); the re-run
    /// the closing text asks for puts the prefix into both commands, and the
    /// Verify command then prints `kept`.
    #[test]
    fn init_then_autoindex_under_a_prefix_leaves_working_commands() {
        let d = tmp();
        fs::write(d.path().join("CLAUDE.md"), "# Notes\n").unwrap();
        run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        for file in ["CLAUDE.md", "AGENTS.md"] {
            let text = fs::read_to_string(d.path().join(file)).unwrap();
            assert!(
                text.contains("pass that name as `prefix` (shell: `--prefix <name>`)"),
                "{file}:\n{text}"
            );
        }
        // `xerj autoindex . --prefix myrepo` ran: the catalog now has it.
        let indexed = Notes {
            claude_md: true,
            prefix: Some("myrepo".into()),
        };
        let stale =
            run_init_with_platforms(d.path(), DEFAULT_URL, true, true, &[], &indexed).unwrap();
        for file in ["CLAUDE.md", "AGENTS.md"] {
            assert!(has_report(&stale, "would update", file), "{stale:?}");
        }
        let rerun =
            run_init_with_platforms(d.path(), DEFAULT_URL, false, true, &[], &indexed).unwrap();
        for file in ["CLAUDE.md", "AGENTS.md"] {
            assert!(has_report(&rerun, "updated", file), "{rerun:?}");
            let text = fs::read_to_string(d.path().join(file)).unwrap();
            assert!(text.contains("xerj search --prefix myrepo \"<2-4 keywords>\""));
            assert!(text.contains("xerj def --prefix myrepo <symbol>"));
            assert!(text.contains("xerj autoindex . --prefix myrepo"));
            assert!(
                text.contains("`xerj_search` `{query: \"<2-4 keywords>\", prefix: \"myrepo\"}`")
            );
            assert!(text.contains("`xerj_def` `{symbol, prefix: \"myrepo\"}`"));
            assert!(
                !text.contains("`xerj search \""),
                "bare command left:\n{text}"
            );
        }
        // The rewrite makes both files newer than the index: say so once,
        // with the command that ends the stale-index note.
        let note: Vec<&String> = rerun.iter().filter(|l| l.starts_with("  note ")).collect();
        assert_eq!(note.len(), 1, "{rerun:?}");
        assert!(
            note[0].contains("`xerj autoindex . --prefix myrepo`"),
            "{note:?}"
        );
        assert!(!stale.iter().any(|l| l.starts_with("  note ")), "{stale:?}");
        let verify =
            run_init_with_platforms(d.path(), DEFAULT_URL, true, true, &[], &indexed).unwrap();
        for l in &verify {
            assert!(l.starts_with("  kept ") || l.starts_with("  auth "), "{l}");
        }
    }

    /// Field report 2026-10-15 (reference-coding agent indexed this repo
    /// under its own prefix, then searched the default one). The section must
    /// carry the prefix on the index step and on both query steps when it is
    /// known, and state the rule when it is not.
    #[test]
    fn notes_section_shows_prefix_on_index_and_query() {
        let unknown = notes_section("CLAUDE.md", None, DEFAULT_URL);
        assert!(
            unknown.contains("pass that name as `prefix` (shell: `--prefix <name>`)"),
            "{unknown}"
        );
        let known = notes_section("CLAUDE.md", Some("myrepo"), DEFAULT_URL);
        for step in [
            "`xerj autoindex . --prefix myrepo`",
            "`xerj search --prefix myrepo \"<2-4 keywords>\"`",
            "`xerj def --prefix myrepo <symbol>`",
            "`xerj_search` `{query: \"<2-4 keywords>\", prefix: \"myrepo\"}`",
            "`xerj_def` `{symbol, prefix: \"myrepo\"}`",
        ] {
            assert!(known.contains(step), "{step}:\n{known}");
        }
        assert!(usage(true).contains("run `xerj init` again"));
    }

    /// The default order with no prefix of the user's own: `xerj init`, then
    /// `xerj autoindex .` (prefix `ax`). The commands already work as
    /// written, so the re-run rewrites nothing: CLAUDE.md is not touched and
    /// the stale-index check has no init-made change to report.
    #[test]
    fn init_then_autoindex_under_the_default_prefix_rewrites_nothing() {
        let d = tmp();
        run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        let before = fs::read_to_string(d.path().join("CLAUDE.md")).unwrap();
        let indexed = Notes {
            claude_md: true,
            prefix: Some("ax".into()),
        };
        for dry in [true, false] {
            let lines =
                run_init_with_platforms(d.path(), DEFAULT_URL, dry, true, &[], &indexed).unwrap();
            for l in &lines {
                assert!(l.starts_with("  kept ") || l.starts_with("  auth "), "{l}");
            }
        }
        assert_eq!(
            fs::read_to_string(d.path().join("CLAUDE.md")).unwrap(),
            before
        );
        assert!(!d.path().join("CLAUDE.md.bak").exists());
    }

    /// `xerj init --notes --remove` gives back the file as it was, deletes a
    /// file that held nothing but the section, and leaves no `.bak` copies.
    #[test]
    fn notes_remove_restores_the_original_bytes() {
        for original in ["# Team notes\n\nUse tabs.", "# Team notes\n", "a\n\n"] {
            let d = tmp();
            fs::write(d.path().join("CLAUDE.md"), original).unwrap();
            run_init_in(d.path(), DEFAULT_URL, false).unwrap();
            assert!(d.path().join("AGENTS.md").exists());
            let dry = remove_notes(d.path(), true).unwrap();
            assert!(dry.iter().any(|l| l.contains("would")), "{dry:?}");
            assert!(d.path().join("AGENTS.md").exists());
            let lines = remove_notes(d.path(), false).unwrap();
            let left = fs::read_to_string(d.path().join("CLAUDE.md")).unwrap();
            // A final newline is the only byte init may leave behind.
            assert_eq!(left.trim_end_matches('\n'), original.trim_end_matches('\n'));
            assert!(!left.contains("xerj"), "{left}");
            assert!(!d.path().join("AGENTS.md").exists(), "{lines:?}");
            assert!(!d.path().join("AGENTS.md.bak").exists());
            assert!(!d.path().join("CLAUDE.md.bak").exists());
            assert!(has_report(&lines, "removed", "AGENTS.md"), "{lines:?}");
            assert!(has_report(&lines, "cleaned", "CLAUDE.md"), "{lines:?}");
            let none = remove_notes(d.path(), false).unwrap();
            assert!(none[0].contains("nothing to remove"), "{none:?}");
        }
        let flags = read_init_flags(["--notes", "--remove"].map(String::from)).unwrap();
        assert!(flags.notes && flags.remove);
        for bad in [vec!["--notes"], vec!["--notes", "--remove", "--hooks"]] {
            assert!(read_init_flags(bad.into_iter().map(String::from)).is_err());
        }
    }

    /// Index first, then init (the llms.txt order): the CLAUDE.md and
    /// AGENTS.md init creates are newer than the index but hold no page of
    /// the user's, so the stale-index check stays silent, and no `.bak` is
    /// left for the next autoindex to index. Re-running init with the prefix
    /// (an `updated` pair) stays silent too. A CLAUDE.md of the user's that
    /// got the section appended is named, and init's note says so.
    #[test]
    fn init_after_the_index_does_not_make_the_index_stale() {
        use crate::staleness::{hint_for_stamp, IndexStamp, WalkLimits};
        use std::time::{Duration, SystemTime};
        fn touch(path: &Path, when: SystemTime) {
            fs::File::open(path).unwrap().set_modified(when).unwrap();
        }
        fn hint(root: &Path, at: SystemTime) -> Option<String> {
            let stamp = IndexStamp {
                prefix: "myrepo".into(),
                run_id: "run-1".into(),
                root: root.display().to_string(),
                indexed_at: at,
                indexed_at_raw: "2026-12-08T00:00:00Z".into(),
            };
            hint_for_stamp(&stamp, &WalkLimits::default(), Vec::new).map(|h| h.path)
        }
        let indexed_at = SystemTime::now() - Duration::from_secs(3600);
        let old = indexed_at - Duration::from_secs(3600);
        let indexed = Notes {
            claude_md: true,
            prefix: Some("myrepo".into()),
        };

        let d = tmp();
        fs::create_dir_all(d.path().join("src")).unwrap();
        fs::write(d.path().join("src/a.py"), "def a():\n    pass\n").unwrap();
        touch(&d.path().join("src/a.py"), old);
        touch(&d.path().join("src"), old);
        touch(d.path(), old);
        assert_eq!(hint(d.path(), indexed_at), None);
        let lines =
            run_init_with_platforms(d.path(), DEFAULT_URL, false, true, &[], &indexed).unwrap();
        assert!(has_report(&lines, "wrote", "CLAUDE.md"), "{lines:?}");
        assert!(!lines.iter().any(|l| l.starts_with("  note ")), "{lines:?}");
        assert_eq!(hint(d.path(), indexed_at), None);
        // The prefix rule section, then the re-run that writes the prefix in.
        for file in ["CLAUDE.md", "AGENTS.md"] {
            fs::write(d.path().join(file), notes_section(file, None, DEFAULT_URL)).unwrap();
        }
        let lines =
            run_init_with_platforms(d.path(), DEFAULT_URL, false, true, &[], &indexed).unwrap();
        assert!(has_report(&lines, "updated", "CLAUDE.md"), "{lines:?}");
        assert!(!lines.iter().any(|l| l.starts_with("  note ")), "{lines:?}");
        assert_eq!(hint(d.path(), indexed_at), None);
        let names: Vec<String> = fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.ends_with(".bak")), "{names:?}");

        let mine = tmp();
        fs::write(mine.path().join("CLAUDE.md"), "# Team notes\n").unwrap();
        touch(&mine.path().join("CLAUDE.md"), old);
        touch(mine.path(), old);
        let lines =
            run_init_with_platforms(mine.path(), DEFAULT_URL, false, true, &[], &indexed).unwrap();
        assert!(has_report(&lines, "appended", "CLAUDE.md"), "{lines:?}");
        assert_eq!(hint(mine.path(), indexed_at).as_deref(), Some("CLAUDE.md"));
        let note: Vec<&String> = lines.iter().filter(|l| l.starts_with("  note ")).collect();
        assert_eq!(note.len(), 1, "{lines:?}");
        assert!(!mine.path().join("CLAUDE.md.bak").exists());
    }

    /// A file that names the commands outside the markers is the user's (or
    /// an older init's unmarked AGENTS.md section): kept, with the reason.
    #[test]
    fn a_file_that_names_xerj_outside_the_markers_is_kept() {
        let d = tmp();
        let mine = "# Notes\n\nWe use `xerj search` here.\n";
        fs::write(d.path().join("CLAUDE.md"), mine).unwrap();
        fs::write(d.path().join("AGENTS.md"), mine).unwrap();
        let lines = run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        for file in ["CLAUDE.md", "AGENTS.md"] {
            assert_eq!(fs::read_to_string(d.path().join(file)).unwrap(), mine);
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("kept") && l.contains(file) && l.contains("yours")),
                "{lines:?}"
            );
        }
        assert!(!d.path().join("CLAUDE.md.bak").exists());
    }

    /// What the section has to say, and what it may not: both commands, both
    /// sides of the choice, no obligation language (llms.txt study, mistake
    /// 1), and small. It is in context on every turn, so its size is pinned:
    /// the unmarked AGENTS.md section it replaces was 1,409 bytes.
    #[test]
    fn the_section_is_short_honest_and_names_both_commands() {
        for (prefix, url) in [
            (None, DEFAULT_URL),
            (Some("ax"), DEFAULT_URL),
            (Some("myrepo"), "http://127.0.0.1:9311"),
        ] {
            let text = notes_section("CLAUDE.md", prefix, url);
            assert!(text.starts_with(NOTES_BEGIN) && text.ends_with(&format!("{NOTES_END}\n")));
            for needed in [
                "xerj search",
                "\"<2-4 keywords>\"",
                "xerj def",
                "<symbol>",
                "xerj rg",
                "answer from them",
                "xerj autoindex .",
                "xerj init --notes --remove",
                "`xerj_search` `{query: \"<2-4 keywords>\"",
                "`xerj_def` `{symbol",
            ] {
                assert!(text.contains(needed), "{needed}:\n{text}");
            }
            let at = |s: &str| text.find(s).unwrap();
            // What the hooks already did comes first, then one-call commands.
            assert!(at("answer from them") < at("xerj search"), "{text}");
            assert!(at("xerj search") < at("`xerj_search`"), "{text}");
            assert!(at("xerj def") < at("`xerj_def`"), "{text}");
            assert!(text.len() <= 1_000, "{} bytes", text.len());
            for line in text.lines() {
                assert!(line.chars().count() <= 300, "{line}");
            }
        }
        // The default prefix and the default node need no flag on the
        // commands, and a folder known to be under `ax` reads the same as an
        // unindexed one (nothing to rewrite after a plain `xerj autoindex .`).
        let plain = notes_section("CLAUDE.md", Some("ax"), DEFAULT_URL);
        assert!(plain.contains("`xerj search \"<2-4 keywords>\"`") && !plain.contains("--url"));
        assert_eq!(plain, notes_section("CLAUDE.md", None, DEFAULT_URL));
        assert!(!notes_section("CLAUDE.md", None, DEFAULT_URL).contains("--prefix myrepo"));
        let custom = notes_section("CLAUDE.md", Some("myrepo"), "http://127.0.0.1:9311");
        assert!(custom.contains("xerj autoindex . --prefix myrepo --url http://127.0.0.1:9311"));
    }

    /// What a fresh `xerj init` leaves on disk: `.mcp.json` registers the
    /// server, and every text file that teaches local search names both the
    /// shell command and the MCP tool. The command is first: it is one call,
    /// a deferred MCP tool is two.
    #[test]
    fn init_output_names_the_commands_and_the_mcp_tools() {
        let d = tmp();
        fs::create_dir(d.path().join(".cursor")).unwrap();
        run_init_in(d.path(), DEFAULT_URL, false).unwrap();
        let mcp: Value =
            serde_json::from_str(&fs::read_to_string(d.path().join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["xerj"]["args"], json!(["mcp"]));
        for file in [
            "CLAUDE.md",
            "AGENTS.md",
            ".claude/skills/xerj/SKILL.md",
            ".cursor/rules/xerj.mdc",
        ] {
            let text = fs::read_to_string(d.path().join(file)).unwrap();
            assert!(!text.contains("Two shell commands"), "{file}:\n{text}");
            for (tool, shell) in [("xerj_search", "xerj search"), ("xerj_def", "xerj def")] {
                let tool_at = text.find(&format!("`{tool}`")).expect(file);
                let shell_at = text.find(shell).expect(file);
                assert!(shell_at < tool_at, "{file}: {shell} after {tool}:\n{text}");
            }
        }
    }

    /// Every agent prompt pays for the CLAUDE.md / AGENTS.md section, and an
    /// agent that opens the skill pays for that too. They may not grow:
    /// before (bytes, main 43bea528b) section 843 per file, skill 1,695,
    /// total 3,381.
    #[test]
    fn the_teaching_texts_do_not_grow() {
        let section = notes_section("CLAUDE.md", None, DEFAULT_URL).len();
        let agents = notes_section("AGENTS.md", None, DEFAULT_URL).len();
        let skill = skill_md().len();
        assert!(section <= 843 && agents <= 843, "{section} {agents}");
        assert!(
            section + agents + skill <= 3_381,
            "{section} + {agents} + {skill}"
        );
    }

    /// The injected text budget. Before (bytes, rc.105): AGENTS.md section
    /// 1,409, xerj skill 1,833, hub skill 5,608.
    #[test]
    fn teaching_texts_stay_inside_their_size_budget() {
        assert!(skill_md().len() <= 1_900, "{}", skill_md().len());
        assert!(HUB_SKILL_MD.len() <= 3_000, "{}", HUB_SKILL_MD.len());
        let rest = skill_md();
        let front = rest[4..].split_once("\n---\n").unwrap().0;
        let description = front
            .lines()
            .find_map(|l| l.strip_prefix("description: "))
            .unwrap();
        // The description is the only part in context before the skill opens.
        assert!(description.contains("xerj_search"));
        assert!(description.contains("xerj_def"));
        assert!(description.contains("xerj rg"));
        assert!(!description.contains(": ") && !description.contains(" #"));
        assert!(!description.contains('<') && !description.contains('>'));
    }

    /// The printed Claude Code line is pasteable in any shell: it carries the
    /// absolute path init resolved (the one `.mcp.json` got), not a
    /// `$(command -v xerj)` that only a POSIX shell expands, and it registers
    /// the same node `.mcp.json` points at.
    #[test]
    fn printed_claude_line_uses_this_binary_and_this_url() {
        let printed = mcp_registration("/opt/x y/xerj", DEFAULT_URL);
        assert!(!printed.contains("$("), "{printed}");
        assert!(
            !printed.contains("XERJ_URL"),
            "default URL needs no env: {printed}"
        );
        let quoted = shell_quote("/opt/x y/xerj");
        assert!(
            printed.contains(&format!("claude mcp add --scope user xerj -- {quoted} mcp")),
            "{printed}"
        );
        let custom = mcp_registration("/opt/xerj", "http://10.0.0.7:9200");
        let url = shell_quote("http://10.0.0.7:9200");
        assert!(
            custom.contains(&format!(
                "claude mcp add --scope user xerj -e XERJ_URL={url} -- "
            )),
            "{custom}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shell_quote_survives_a_single_quote_on_unix() {
        assert_eq!(shell_quote("/a b/xerj"), "'/a b/xerj'");
        assert_eq!(shell_quote("/it's/xerj"), r"'/it'\''s/xerj'");
    }

    /// The hub tools `xerj mcp` serves (plan step 7; `xerj-mcp/src/hub.rs`,
    /// whose own test pins the same three names to `tool_specs()`). The skill
    /// names each, says a tool call never downloads a pack, and promises no
    /// other `xerj_hub_*` tool; the printed registration still proves itself
    /// with `xerj_search`.
    #[test]
    fn the_hub_skill_names_exactly_the_hub_tools_mcp_serves() {
        const SERVED: [&str; 3] = ["xerj_hub_ask", "xerj_hub_def", "xerj_hub_find"];
        for name in SERVED {
            assert!(
                HUB_SKILL_MD.contains(name),
                "the skill does not name {name}"
            );
        }
        let mut rest = HUB_SKILL_MD;
        while let Some(at) = rest.find("xerj_hub_") {
            let tail = &rest[at..];
            let end = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(tail.len());
            let named = &tail[..end];
            assert!(
                SERVED.contains(&named),
                "the skill names an unserved tool {named}"
            );
            rest = &tail[end..];
        }
        assert!(HUB_SKILL_MD.contains("never downloads one"));
        assert!(HUB_SKILL_MD.contains("run `xerj hub sync` in a shell once"));
        assert!(!HUB_SKILL_MD.contains("has no hub tool"));
        let printed = mcp_registration("/usr/local/bin/xerj", DEFAULT_URL);
        assert!(printed.contains("xerj_search"));
    }

    #[test]
    fn disable_feedback_is_accepted_in_any_position() {
        let help = usage(false);
        assert!(
            help.contains("--disable-feedback"),
            "xerj init --help must document the off-switch:\n{help}"
        );
        for args in [
            vec!["--disable-feedback"],
            vec!["--dry-run", "--disable-feedback"],
            vec!["--disable-feedback", "--url", "http://127.0.0.1:9"],
            vec!["--url", "http://127.0.0.1:9", "--disable-feedback"],
        ] {
            let flags = read_init_flags(args.iter().map(|s| (*s).to_string()))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert!(!flags.help, "{args:?}");
        }
        match read_init_flags(["--nope".to_string()]) {
            Err(err) => assert!(err.contains("unexpected argument"), "{err}"),
            Ok(_) => panic!("--nope must be rejected"),
        }
    }

    /// `--help` lists every file init can write. The hub pair is listed only
    /// when this build can verify hub packs; otherwise the help must not
    /// teach `xerj "<question>"`, which exits 5.
    #[test]
    fn help_lists_every_file_init_writes() {
        let with_hub = usage(true);
        for file in [
            ".mcp.json",
            ".cursor/mcp.json",
            ".claude/skills/xerj/SKILL.md",
            ".claude/skills/xerj-hub/SKILL.md",
            ".cursor/rules/xerj.mdc",
            ".cursor/rules/xerj-hub.mdc",
            ".codex/config.toml",
            "opencode.json",
            ".gemini/settings.json",
            ".qwen/settings.json",
            ".kiro/settings/mcp.json",
            ".factory/mcp.json",
            "~/.hermes/config.yaml",
            "AGENTS.md",
            "CLAUDE.md",
            "--no-claude-md",
            "--notes",
            "--platform",
        ] {
            assert!(with_hub.contains(file), "--help does not list {file}");
        }
        assert!(
            with_hub.contains("xerj autoindex <folder> --prefix <name>"),
            "{with_hub}"
        );
        assert!(with_hub.contains("default `ax` prefix"), "{with_hub}");
        assert!(with_hub.contains("asks the hub"), "{with_hub}");

        let no_hub = usage(false);
        for file in [
            ".mcp.json",
            ".claude/skills/xerj/SKILL.md",
            ".cursor/rules/xerj.mdc",
            ".codex/config.toml",
            "opencode.json",
            ".gemini/settings.json",
            ".qwen/settings.json",
            ".kiro/settings/mcp.json",
            ".factory/mcp.json",
            "~/.hermes/config.yaml",
            "AGENTS.md",
        ] {
            assert!(no_hub.contains(file), "--help does not list {file}");
        }
        assert!(
            !no_hub.contains("xerj-hub"),
            "a no-key build must not list hub teaching files it will not write:\n{no_hub}"
        );
        assert!(
            !no_hub.contains(r#"asks the hub"#),
            "a no-key build must not say the hub answers:\n{no_hub}"
        );
        assert!(
            no_hub.contains("exits 5") && no_hub.contains("xerj code"),
            "{no_hub}"
        );
    }

    // ── the version marker: upgrade only what init wrote and nobody edited ──

    /// The marker sits after the frontmatter (a loader reads `---` on line 1),
    /// and removing it gives back the text exactly.
    #[test]
    fn stamp_goes_after_the_frontmatter_and_reads_back_pristine() {
        for text in [skill_md(), HUB_SKILL_MD.to_string()] {
            let s = stamped(&text);
            assert!(s.starts_with("---\n"), "{s}");
            assert_eq!(read_stamp(&s), Stamp::Pristine(INIT_FILES_VERSION));
            let (front, _) = s[4..].split_once("\n---\n").unwrap();
            assert!(!front.contains(MARKER_PREFIX));
        }
        assert!(stamped("plain\n").starts_with(MARKER_PREFIX));
        assert_eq!(read_stamp("my own rules\n"), Stamp::None);
    }

    /// `text` as an init of generation `v` would have written it.
    fn stamped_as(v: u32, text: &str) -> String {
        stamped(text).replacen(
            &format!("{MARKER_PREFIX}{INIT_FILES_VERSION} "),
            &format!("{MARKER_PREFIX}{v} "),
            1,
        )
    }

    /// Case 1: an older marker on an unedited file — upgraded, old text in
    /// `.bak`.
    #[test]
    fn an_unedited_file_from_an_older_init_is_upgraded_with_a_backup() {
        let d = tmp();
        let hub = d.path().join(".claude/skills/xerj-hub/SKILL.md");
        fs::create_dir_all(hub.parent().unwrap()).unwrap();
        let old = stamped_as(0, "---\nname: xerj-hub\n---\n\nold text\n");
        fs::write(&hub, &old).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert!(
            has_report(&lines, "upgraded", "skills/xerj-hub/SKILL.md"),
            "{lines:?}"
        );
        assert_eq!(fs::read_to_string(&hub).unwrap(), stamped(HUB_SKILL_MD));
        assert_eq!(
            fs::read_to_string(hub.with_extension("md.bak")).unwrap(),
            old
        );
    }

    /// The upgrade is fail-closed like `.mcp.json`: no backup, no edit.
    #[test]
    fn a_failed_backup_blocks_the_upgrade() {
        let d = tmp();
        let hub = d.path().join(".claude/skills/xerj-hub/SKILL.md");
        fs::create_dir_all(hub.with_extension("md.bak")).unwrap();
        let old = stamped_as(0, "old text\n");
        fs::write(&hub, &old).unwrap();
        let err = run_init_in(d.path(), "http://x:1", false).unwrap_err();
        assert!(err.contains("could not back up"), "{err}");
        assert_eq!(fs::read_to_string(&hub).unwrap(), old);
    }

    /// Case 2: an older marker on a file the user edited — kept, one line
    /// saying why, no backup made.
    #[test]
    fn an_edited_file_from_an_older_init_is_kept_with_a_notice() {
        let d = tmp();
        let hub = d.path().join(".claude/skills/xerj-hub/SKILL.md");
        fs::create_dir_all(hub.parent().unwrap()).unwrap();
        let edited = format!("{}my addition\n", stamped_as(0, "old text\n"));
        fs::write(&hub, &edited).unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert_eq!(fs::read_to_string(&hub).unwrap(), edited);
        assert!(!hub.with_extension("md.bak").exists());
        let notice: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("xerj-hub") && l.contains("edited since xerj init"))
            .collect();
        assert_eq!(notice.len(), 1, "{lines:?}");
        assert!(notice[0].contains("kept"), "{lines:?}");
    }

    /// Case 3: no marker — the user's file, kept untouched (also covered for
    /// plain text by `an_edited_hub_skill_is_kept_not_overwritten`). Even the
    /// exact current text without a marker is not claimed.
    #[test]
    fn a_file_without_a_marker_is_user_owned() {
        let d = tmp();
        let rule = d.path().join(".cursor/rules/xerj-hub.mdc");
        fs::create_dir_all(rule.parent().unwrap()).unwrap();
        fs::write(&rule, "old unmarked text\n").unwrap();
        let lines = run_init_in(d.path(), "http://x:1", false).unwrap();
        assert_eq!(fs::read_to_string(&rule).unwrap(), "old unmarked text\n");
        assert!(!rule.with_extension("mdc.bak").exists());
        assert!(
            has_report(&lines, "kept", "rules/xerj-hub.mdc"),
            "{lines:?}"
        );
    }

    /// The hub skill's LOCAL bullet used to teach a bare `xerj autoindex` and
    /// a bare `xerj search` / `xerj def`, the same omission as the project
    /// skill (#1580). An agent that followed it searched the default `ax`
    /// prefix.
    #[test]
    fn hub_skill_shows_prefix_on_index_and_query() {
        assert!(
            HUB_SKILL_MD.contains("xerj autoindex <folder> --prefix <name>"),
            "{HUB_SKILL_MD}"
        );
        assert!(HUB_SKILL_MD.contains("`--prefix <name>`"), "{HUB_SKILL_MD}");
        assert!(
            HUB_SKILL_MD.contains("default `ax` prefix"),
            "{HUB_SKILL_MD}"
        );
    }

    /// The skill used to teach `xerj search` / `xerj def` with no `--prefix`,
    /// so an agent on a node whose repos sit under their own prefixes searched
    /// the default `ax-*` and found nothing (#1580).
    #[test]
    fn skill_shows_prefix_on_index_and_query() {
        let text = skill_md();
        assert!(
            text.contains("xerj autoindex <folder> --prefix <name>"),
            "{text}"
        );
        assert!(text.contains("same `--prefix <name>`"), "{text}");
        assert!(text.contains("default `ax` prefix"), "{text}");
        assert!(text.contains("LeanT wire"), "{text}");
        assert!(text.contains("format: \"leant\""), "{text}");
        assert!(text.contains("--leant"), "{text}");
        assert!(
            !text.contains("LEANE") && !text.contains("--leane") && !text.contains("\"leane\""),
            "{text}"
        );
        // Setup never asks for feedback: no field-report or rating request in
        // anything `xerj init` writes or prints (user decision, 2026-12-09).
        for (what, body) in [
            ("SKILL.md", text.clone()),
            (
                "CLAUDE.md section",
                notes_section("CLAUDE.md", None, DEFAULT_URL),
            ),
            (
                "AGENTS.md section",
                notes_section("AGENTS.md", Some("proj"), DEFAULT_URL),
            ),
            ("init --help", usage(false)),
            ("init --help (hub)", usage(true)),
            ("xerj-hub SKILL.md", HUB_SKILL_MD.to_string()),
        ] {
            for ask in [
                "field report",
                "xerj feedback",
                "xerj_field_report",
                "hub feedback",
                "xerj_corpus_feedback",
                "no need to ask",
            ] {
                assert!(
                    !body.contains(ask),
                    "{what} asks for feedback ({ask}):\n{body}"
                );
            }
        }
    }

    /// #2644: an agent with many installed skills finds the right one by
    /// what it wants to do. The skill shows the two commands that do that on
    /// any build: index the skills folder under its own prefix, then search
    /// that prefix. It makes no claim about which fields a hit carries. The
    /// CLAUDE.md / AGENTS.md section does not repeat it: that text is paid
    /// for on every turn.
    #[test]
    fn the_skill_shows_how_to_find_a_skill_by_intent() {
        let text = skill_md();
        assert!(text.contains("xerj autoindex --skills"), "{text}");
        // Indexing one folder under the bare stem as well would put each
        // skill in the search twice.
        assert!(!text.contains("--prefix skills`"), "{text}");
        assert!(
            text.contains("xerj search --prefix skills \"<what you want to do>\""),
            "{text}"
        );
    }

    /// A text change without a version bump would leave every pristine older
    /// file un-upgraded. Changing either text fails here until
    /// `INIT_FILES_VERSION` is bumped and these hashes are re-pinned.
    #[test]
    fn teaching_texts_are_pinned_to_the_init_files_version() {
        assert_eq!(
            (
                INIT_FILES_VERSION,
                content_hash(&skill_md()).as_str(),
                content_hash(HUB_SKILL_MD).as_str()
            ),
            (16, "52a818cc828297fa", "7eea80ebc3553d68"),
            "a teaching text changed: bump INIT_FILES_VERSION and re-pin"
        );
    }

    // ── auth note (#961) ────────────────────────────────────────────────

    /// The auth note reads the working directory and `HOME` (that is what
    /// admin-key discovery does), so its tests sandbox both — serialised,
    /// because they are per-process state.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Sandbox {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        previous_dir: PathBuf,
        previous_home: Option<std::ffi::OsString>,
    }

    impl Sandbox {
        fn new() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let previous_dir = std::env::current_dir().unwrap();
            let previous_home = std::env::var_os("HOME");
            std::env::set_current_dir(dir.path()).unwrap();
            std::env::set_var("HOME", dir.path().join("home"));
            Self {
                _lock: lock,
                dir,
                previous_dir,
                previous_home,
            }
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.dir.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.previous_dir).unwrap();
            match &self.previous_home {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    /// The happy path of #961: a local node's key exists, init says the MCP
    /// server will use it — and the secret still goes nowhere near the
    /// committable `.mcp.json`.
    #[test]
    fn auth_note_names_the_discovered_key_and_writes_no_secret() {
        let sandbox = Sandbox::new();
        sandbox.write("data/admin.key", "local-admin-key\n");
        let lines = run_init_in(sandbox.dir.path(), "http://localhost:9200", false).unwrap();
        assert!(
            lines.iter().any(|l| l.contains("admin key at")
                && l.ends_with("data/admin.key (local node, found under the working directory)")),
            "the note must name the file the MCP server will use: {lines:?}"
        );
        let mcp = fs::read_to_string(sandbox.dir.path().join(".mcp.json")).unwrap();
        assert!(
            !mcp.contains("local-admin-key") && !mcp.contains("XERJ_AUTH"),
            "a credential must never be written into a committable file: {mcp}"
        );
    }

    /// No key on disk: the note must say the manual step plainly instead of
    /// letting the first tool call be the user's first 401.
    #[test]
    fn auth_note_gives_the_manual_step_when_no_key_exists() {
        let sandbox = Sandbox::new();
        let lines = run_init_in(sandbox.dir.path(), "http://localhost:9200", false).unwrap();
        let note = lines
            .iter()
            .find(|l| l.contains("auth"))
            .expect("the auth note is always present");
        assert!(
            note.contains("XERJ_AUTH") && note.contains("admin.key"),
            "the fallback note must name the env var and the key file: {note}"
        );
        assert!(
            note.contains("http://localhost:9200") && !note.contains("{url}"),
            "the note names the node it means, not a literal placeholder: {note}"
        );
    }

    /// A build with no hub signing key can verify no pack, so `xerj ask` only
    /// ever exits 5 there: init must not teach it. No hub skill, no hub rule,
    /// no `xerj "<question>"` line; the local skill and MCP wiring are intact.
    #[test]
    fn a_build_without_a_hub_key_does_not_teach_the_hub() {
        let d = tmp();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        fs::create_dir_all(d.path().join(".cursor")).unwrap();
        let lines = run_init_with(d.path(), "http://x:1", false, false).unwrap();
        assert!(d.path().join(".claude/skills/xerj/SKILL.md").exists());
        assert!(d.path().join(".cursor/rules/xerj.mdc").exists());
        assert!(d.path().join(".mcp.json").exists());
        assert!(
            !d.path().join(".claude/skills/xerj-hub").exists(),
            "{lines:?}"
        );
        assert!(
            !d.path().join(".cursor/rules/xerj-hub.mdc").exists(),
            "{lines:?}"
        );
        let closing = closing_message("/usr/local/bin/xerj", DEFAULT_URL, false);
        assert!(!closing.contains(r#"xerj "<question>""#), "{closing}");
        assert!(
            closing.contains("xerj autoindex <folder> --prefix <name>"),
            "{closing}"
        );
        assert!(closing.contains("default `ax` prefix"), "{closing}");
    }

    /// A non-loopback URL never triggers discovery, even with a local key
    /// sitting right there — reading it would only encourage sending it
    /// off-box.
    #[test]
    fn remote_url_gets_no_discovery_even_with_a_local_key_present() {
        let sandbox = Sandbox::new();
        sandbox.write("data/admin.key", "local-admin-key\n");
        let lines =
            run_init_in(sandbox.dir.path(), "http://search.example.com:9200", false).unwrap();
        let note = lines
            .iter()
            .find(|l| l.contains("auth"))
            .expect("the auth note is always present");
        assert!(
            note.contains("XERJ_AUTH") && !note.contains("admin key at"),
            "a remote node gets the manual step, never a local key: {note}"
        );
    }

    #[test]
    fn hermes_config_is_written_only_when_hermes_home_exists_and_merges_profiles() {
        let bare = tmp();
        let bare_hermes = bare.path().join(".hermes");
        run_init_with_hermes(
            bare.path(),
            "http://127.0.0.1:9200",
            false,
            &[],
            Some(&bare_hermes),
        )
        .unwrap();
        assert!(
            !bare_hermes.exists(),
            "~/.hermes must stay absent when missing"
        );

        // Existing `~/.hermes/config.yaml` and `~/.hermes/profiles/coder/config.yaml`
        // are merged non-destructively with `.bak` backups.
        let d = tmp();
        let hermes = d.path().join("home/.hermes");
        let main_cfg = hermes.join("config.yaml");
        let coder_cfg = hermes.join("profiles/coder/config.yaml");
        let empty_profile_dir = hermes.join("profiles/research");
        fs::create_dir_all(coder_cfg.parent().unwrap()).unwrap();
        fs::create_dir_all(&empty_profile_dir).unwrap();
        // Hidden directory (even with a config.yaml) and plain file inside profiles/ must be ignored.
        fs::create_dir_all(hermes.join("profiles/.hidden")).unwrap();
        fs::write(
            hermes.join("profiles/.hidden/config.yaml"),
            "model: hidden\n",
        )
        .unwrap();
        fs::write(hermes.join("profiles/.DS_Store"), "noise").unwrap();

        let original_main = "\
# Primary Hermes config
model: anthropic/claude-sonnet-4
# Existing MCP servers
mcp_servers:
  # Local filesystem server
  filesystem:
    command: npx
    args:
      - -y
      - '@modelcontextprotocol/server-filesystem'
";
        let original_coder = "\
# Coder profile
model: openai/gpt-5
mcp_servers:
";
        fs::write(&main_cfg, original_main).unwrap();
        fs::write(&coder_cfg, original_coder).unwrap();

        let lines =
            run_init_with_hermes(d.path(), "http://127.0.0.1:9200", false, &[], Some(&hermes))
                .unwrap();
        assert!(
            has_report(&lines, "merged", ".hermes/config.yaml"),
            "{lines:?}"
        );
        assert!(
            has_report(&lines, "merged", "profiles/coder/config.yaml"),
            "{lines:?}"
        );
        // Empty non-profile directories under profiles/ must NOT get a new config.yaml.
        assert!(
            !empty_profile_dir.join("config.yaml").exists(),
            "empty profile dir must not get a synthesized config.yaml: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.replace('\\', "/").contains("profiles/research")),
            "empty profile dir must not be reported: {lines:?}"
        );
        assert_eq!(
            fs::read_to_string(hermes.join("profiles/.hidden/config.yaml")).unwrap(),
            "model: hidden\n"
        );

        assert_eq!(
            fs::read_to_string(main_cfg.with_extension("yaml.bak")).unwrap(),
            original_main
        );
        assert_eq!(
            fs::read_to_string(coder_cfg.with_extension("yaml.bak")).unwrap(),
            original_coder
        );

        let updated_main = fs::read_to_string(&main_cfg).unwrap();
        assert!(
            updated_main.contains("# Primary Hermes config")
                && updated_main.contains("# Existing MCP servers")
                && updated_main.contains("# Local filesystem server")
                && updated_main.contains("'@modelcontextprotocol/server-filesystem'"),
            "existing comments and formatting must be preserved:\n{updated_main}"
        );
        let parsed_main: serde_yaml::Value = serde_yaml::from_str(&updated_main).unwrap();
        assert_eq!(parsed_main["model"], "anthropic/claude-sonnet-4");
        assert_eq!(parsed_main["mcp_servers"]["filesystem"]["command"], "npx");
        assert_eq!(parsed_main["mcp_servers"]["xerj"]["command"], self_bin());
        assert_eq!(
            parsed_main["mcp_servers"]["xerj"]["args"],
            serde_yaml::Value::Sequence(vec![serde_yaml::Value::String("mcp".into())])
        );
        assert_eq!(
            parsed_main["mcp_servers"]["xerj"]["env"]["XERJ_URL"],
            "http://127.0.0.1:9200"
        );

        let updated_coder = fs::read_to_string(&coder_cfg).unwrap();
        assert!(
            updated_coder.contains("# Coder profile"),
            "profile comments must be preserved:\n{updated_coder}"
        );
        let parsed_coder: serde_yaml::Value = serde_yaml::from_str(&updated_coder).unwrap();
        assert_eq!(parsed_coder["model"], "openai/gpt-5");
        assert_eq!(parsed_coder["mcp_servers"]["xerj"]["command"], self_bin());
        assert!(!empty_profile_dir.join("config.yaml").exists());

        // Second run is idempotent (`kept`) and leaves bytes untouched.
        let before_main = fs::read_to_string(&main_cfg).unwrap();
        let again = run_init_with_hermes(d.path(), "http://127.0.0.1:9", false, &[], Some(&hermes))
            .unwrap();
        assert!(
            has_report(&again, "kept", ".hermes/config.yaml"),
            "{again:?}"
        );
        assert!(
            has_report(&again, "kept", "profiles/coder/config.yaml"),
            "{again:?}"
        );
        assert!(
            !again
                .iter()
                .any(|l| l.replace('\\', "/").contains("profiles/research")),
            "empty profile dir must remain absent on re-run: {again:?}"
        );
        assert_eq!(fs::read_to_string(&main_cfg).unwrap(), before_main);
    }

    #[test]
    fn hermes_merge_preserves_comments_across_yaml_shapes_and_handles_flow_fallback() {
        // 1) Config without `mcp_servers` keeps comments and trailing document marker.
        let cases = [
            (
                "no_mcp_key",
                "# Top comment\nmodel: anthropic/claude-sonnet-4 # inline\n",
                &["# Top comment", "# inline"][..],
            ),
            (
                "empty_flow_map",
                "# Header\nmcp_servers: {} # add servers here\nterminal:\n  backend: local\n",
                &["# Header", "# add servers here", "backend: local"][..],
            ),
            (
                "null_value",
                "# Header\nmcp_servers: null # empty for now\nmodel: gpt-5\n",
                &["# Header", "# empty for now", "model: gpt-5"][..],
            ),
            (
                "comment_only",
                "# Freshly generated Hermes config\n# Edit below\n",
                &["# Freshly generated Hermes config", "# Edit below"][..],
            ),
            (
                "four_space_indent",
                "# 4-space style\nmcp_servers:\n    fs:\n        command: npx\n# Footer\nmodel: gpt-5\n",
                &["# 4-space style", "# Footer", "    xerj:"][..],
            ),
            (
                "doc_end_marker",
                "---\n# Before end\nmodel: gpt-5\n...\n",
                &["---", "# Before end", "..."][..],
            ),
            (
                "commented_out_mcp_servers",
                "# mcp_servers:\n#   example:\n#     command: foo\nmodel: gpt-5\n",
                &["# mcp_servers:", "#   example:", "model: gpt-5"][..],
            ),
            (
                "anchors_and_aliases",
                "# Shared defaults\ndefaults: &defaults\n  timeout: 30\nmcp_servers:\n  fs:\n    <<: *defaults\n    command: npx\n",
                &["# Shared defaults", "&defaults", "*defaults"][..],
            ),
            (
                "crlf_line_endings",
                "# Windows config\r\nmodel: gpt-5\r\nmcp_servers:\r\n  fs:\r\n    command: npx\r\n",
                &["# Windows config\r\n", "  xerj:\r\n"][..],
            ),
        ];

        for (label, original, expected_snippets) in cases {
            let d = tmp();
            let hermes = d.path().join(".hermes");
            fs::create_dir_all(&hermes).unwrap();
            let cfg = hermes.join("config.yaml");
            fs::write(&cfg, original).unwrap();

            let lines =
                run_init_with_hermes(d.path(), "http://127.0.0.1:9200", false, &[], Some(&hermes))
                    .unwrap();
            assert!(
                has_report(&lines, "merged", ".hermes/config.yaml"),
                "{label}: {lines:?}"
            );
            let updated = fs::read_to_string(&cfg).unwrap();
            for snippet in expected_snippets {
                assert!(
                    updated.contains(snippet),
                    "{label}: expected {snippet:?} in:\n{updated}"
                );
            }
            let parsed: serde_yaml::Value = serde_yaml::from_str(&updated)
                .unwrap_or_else(|e| panic!("{label}: invalid YAML ({e}):\n{updated}"));
            assert_eq!(
                parsed["mcp_servers"]["xerj"]["command"],
                self_bin(),
                "{label}: {updated}"
            );
            assert_eq!(
                parsed["mcp_servers"]["xerj"]["env"]["XERJ_URL"], "http://127.0.0.1:9200",
                "{label}: {updated}"
            );
            // Re-run is idempotent and leaves bytes unchanged.
            let again =
                run_init_with_hermes(d.path(), "http://127.0.0.1:9200", false, &[], Some(&hermes))
                    .unwrap();
            assert!(
                has_report(&again, "kept", ".hermes/config.yaml"),
                "{label}: {again:?}"
            );
            assert_eq!(fs::read_to_string(&cfg).unwrap(), updated, "{label}");
        }

        // 2) Accepted AST-fallback shapes: output YAML is valid and idempotent,
        //    and original comments remain preserved in the `.bak` copy.
        let fallback_cases = [
            (
                "flow mapping",
                "# flow comment\nmcp_servers: { fs: { command: npx } }\n",
            ),
            (
                "indented top-level document",
                "# indented doc comment\n  mcp_servers:\n    fs:\n      command: npx\n",
            ),
            (
                "anchored mcp_servers",
                "# anchored comment\nmcp_servers: &servers\n  fs:\n    command: npx\n",
            ),
        ];
        for (label, original) in fallback_cases {
            let flow = tmp();
            let flow_hermes = flow.path().join(".hermes");
            fs::create_dir_all(&flow_hermes).unwrap();
            let flow_cfg = flow_hermes.join("config.yaml");
            fs::write(&flow_cfg, original).unwrap();
            let flow_lines = run_init_with_hermes(
                flow.path(),
                "http://127.0.0.1:9200",
                false,
                &[],
                Some(&flow_hermes),
            )
            .unwrap();
            assert!(
                has_report(&flow_lines, "merged", ".hermes/config.yaml"),
                "{label}: {flow_lines:?}"
            );
            assert_eq!(
                fs::read_to_string(flow_cfg.with_extension("yaml.bak")).unwrap(),
                original,
                "{label}: backup should preserve original comments"
            );
            let parsed_flow: serde_yaml::Value =
                serde_yaml::from_str(&fs::read_to_string(&flow_cfg).unwrap()).unwrap();
            assert_eq!(
                parsed_flow["mcp_servers"]["fs"]["command"], "npx",
                "{label}"
            );
            assert_eq!(
                parsed_flow["mcp_servers"]["xerj"]["command"],
                self_bin(),
                "{label}"
            );
            assert_eq!(
                parsed_flow["mcp_servers"]["xerj"]["env"]["XERJ_URL"], "http://127.0.0.1:9200",
                "{label}"
            );
            let again = run_init_with_hermes(
                flow.path(),
                "http://127.0.0.1:9200",
                false,
                &[],
                Some(&flow_hermes),
            )
            .unwrap();
            assert!(
                has_report(&again, "kept", ".hermes/config.yaml"),
                "{label}: {again:?}"
            );
        }
    }

    #[test]
    fn hermes_bad_profile_fails_closed_before_writing_main_or_other_hosts() {
        let d = tmp();
        let hermes = d.path().join("home/.hermes");
        let main_cfg = hermes.join("config.yaml");
        let good_profile = hermes.join("profiles/alpha/config.yaml");
        let bad_profile = hermes.join("profiles/zeta/config.yaml");
        fs::create_dir_all(good_profile.parent().unwrap()).unwrap();
        fs::create_dir_all(bad_profile.parent().unwrap()).unwrap();

        let original_main = "model: anthropic/claude-sonnet-4\n";
        let original_good = "model: openai/gpt-5\n";
        let original_bad = ":\n  - [unclosed";
        fs::write(&main_cfg, original_main).unwrap();
        fs::write(&good_profile, original_good).unwrap();
        fs::write(&bad_profile, original_bad).unwrap();

        let err =
            run_init_with_hermes(d.path(), "http://127.0.0.1:9200", false, &[], Some(&hermes))
                .unwrap_err();
        assert!(err.contains("not valid YAML"), "{err}");

        // Neither main Hermes config, valid sibling profile, nor earlier project hosts were written.
        assert_eq!(fs::read_to_string(&main_cfg).unwrap(), original_main);
        assert!(!main_cfg.with_extension("yaml.bak").exists());
        assert_eq!(fs::read_to_string(&good_profile).unwrap(), original_good);
        assert!(!good_profile.with_extension("yaml.bak").exists());
        assert_eq!(fs::read_to_string(&bad_profile).unwrap(), original_bad);
        assert!(!bad_profile.with_extension("yaml.bak").exists());
        assert!(!d.path().join(".mcp.json").exists());
        assert!(!d.path().join("AGENTS.md").exists());

        // A non-regular-file `profiles/<name>/config.yaml` (e.g. a directory) also fails closed.
        let non_file = tmp();
        let nf_hermes = non_file.path().join(".hermes");
        fs::create_dir_all(nf_hermes.join("profiles/broken/config.yaml")).unwrap();
        fs::write(nf_hermes.join("config.yaml"), original_main).unwrap();
        let err = run_init_with_hermes(
            non_file.path(),
            "http://127.0.0.1:9200",
            false,
            &[],
            Some(&nf_hermes),
        )
        .unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        assert_eq!(
            fs::read_to_string(nf_hermes.join("config.yaml")).unwrap(),
            original_main
        );
        assert!(!non_file.path().join(".mcp.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn hermes_broken_symlink_fails_closed_and_valid_symlink_merges() {
        use std::os::unix::fs::symlink;

        let original_main = "model: anthropic/claude-sonnet-4\n";

        // A) Dangling symlink at `profiles/<name>/config.yaml` fails closed.
        let dangling_profile = tmp();
        let dp_hermes = dangling_profile.path().join(".hermes");
        let dp_dir = dp_hermes.join("profiles/dangling");
        fs::create_dir_all(&dp_dir).unwrap();
        let dp_main = dp_hermes.join("config.yaml");
        fs::write(&dp_main, original_main).unwrap();
        let missing_target = dangling_profile.path().join("does-not-exist.yaml");
        symlink(&missing_target, dp_dir.join("config.yaml")).unwrap();

        let err = run_init_with_hermes(
            dangling_profile.path(),
            "http://127.0.0.1:9200",
            false,
            &[],
            Some(&dp_hermes),
        )
        .unwrap_err();
        assert!(err.contains("could not read"), "{err}");
        assert_eq!(fs::read_to_string(&dp_main).unwrap(), original_main);
        assert!(!dp_main.with_extension("yaml.bak").exists());
        assert!(!dangling_profile.path().join(".mcp.json").exists());

        // B) Dangling symlink at main `.hermes/config.yaml` fails closed.
        let dangling_main = tmp();
        let dm_hermes = dangling_main.path().join(".hermes");
        fs::create_dir_all(&dm_hermes).unwrap();
        let missing_main = dangling_main.path().join("missing.yaml");
        symlink(&missing_main, dm_hermes.join("config.yaml")).unwrap();

        let err = run_init_with_hermes(
            dangling_main.path(),
            "http://127.0.0.1:9200",
            false,
            &[],
            Some(&dm_hermes),
        )
        .unwrap_err();
        assert!(err.contains("could not read"), "{err}");
        assert!(!missing_main.exists());
        assert!(!dangling_main.path().join(".mcp.json").exists());

        // C) Positive control: valid symlink to a regular file merges cleanly.
        let valid = tmp();
        let valid_hermes = valid.path().join(".hermes");
        let valid_profile_dir = valid_hermes.join("profiles/linked");
        fs::create_dir_all(&valid_profile_dir).unwrap();
        let valid_main = valid_hermes.join("config.yaml");
        fs::write(&valid_main, original_main).unwrap();
        let real_profile = valid.path().join("real-profile.yaml");
        fs::write(&real_profile, "model: gpt-5\n").unwrap();
        symlink(&real_profile, valid_profile_dir.join("config.yaml")).unwrap();

        let lines = run_init_with_hermes(
            valid.path(),
            "http://127.0.0.1:9200",
            false,
            &[],
            Some(&valid_hermes),
        )
        .unwrap();
        assert!(
            has_report(&lines, "merged", "profiles/linked/config.yaml"),
            "{lines:?}"
        );
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&real_profile).unwrap()).unwrap();
        assert_eq!(parsed["mcp_servers"]["xerj"]["command"], self_bin());
        assert_eq!(
            parsed["mcp_servers"]["xerj"]["env"]["XERJ_URL"],
            "http://127.0.0.1:9200"
        );
    }

    #[test]
    fn hermes_platform_flag_forces_creation_and_fails_closed_on_bad_yaml_or_backup() {
        let parsed = read_init_flags(["--platform", "hermes"].map(String::from)).unwrap();
        assert_eq!(parsed.platforms, vec![Platform::Hermes]);
        let alias = read_init_flags(["--platform=hermes-agent".into()]).unwrap();
        assert_eq!(alias.platforms, vec![Platform::Hermes]);

        // `--platform hermes` + `--dry-run` previews without creating `~/.hermes`.
        let dry = tmp();
        let dry_hermes = dry.path().join(".hermes");
        let dry_lines = run_init_with_hermes(
            dry.path(),
            "http://127.0.0.1:9200",
            true,
            &[Platform::Hermes],
            Some(&dry_hermes),
        )
        .unwrap();
        assert!(
            has_report(&dry_lines, "would write", ".hermes/config.yaml"),
            "{dry_lines:?}"
        );
        assert!(!dry_hermes.exists());

        // `--platform hermes` creates missing `~/.hermes/config.yaml`.
        let forced = tmp();
        let forced_hermes = forced.path().join(".hermes");
        let lines = run_init_with_hermes(
            forced.path(),
            "http://127.0.0.1:9200",
            false,
            &[Platform::Hermes],
            Some(&forced_hermes),
        )
        .unwrap();
        assert!(
            has_report(&lines, "wrote", ".hermes/config.yaml"),
            "{lines:?}"
        );
        assert!(forced_hermes.join("config.yaml").is_file());

        // Invalid YAML or non-mapping root / `mcp_servers` fails closed without `.bak` or edits.
        for bad_text in [":\n  - [unclosed", "- list_root\n", "mcp_servers: bad\n"] {
            let bad = tmp();
            let bad_hermes = bad.path().join(".hermes");
            fs::create_dir_all(&bad_hermes).unwrap();
            let cfg = bad_hermes.join("config.yaml");
            fs::write(&cfg, bad_text).unwrap();
            let err = run_init_with_hermes(
                bad.path(),
                "http://127.0.0.1:9200",
                false,
                &[],
                Some(&bad_hermes),
            )
            .unwrap_err();
            assert!(
                err.contains("not valid YAML") || err.contains("not a YAML mapping"),
                "{err}"
            );
            assert!(!cfg.with_extension("yaml.bak").exists());
            assert_eq!(fs::read_to_string(&cfg).unwrap(), bad_text);
        }

        // Failed backup leaves `config.yaml` untouched.
        let fail_bak = tmp();
        let fail_hermes = fail_bak.path().join(".hermes");
        fs::create_dir_all(fail_hermes.join("config.yaml.bak")).unwrap();
        let original = "model: gpt-5\n";
        fs::write(fail_hermes.join("config.yaml"), original).unwrap();
        let err = run_init_with_hermes(
            fail_bak.path(),
            "http://127.0.0.1:9200",
            false,
            &[],
            Some(&fail_hermes),
        )
        .unwrap_err();
        assert!(err.contains("could not back up"), "{err}");
        assert_eq!(
            fs::read_to_string(fail_hermes.join("config.yaml")).unwrap(),
            original
        );
    }

    #[test]
    fn hermes_home_resolution_prefers_hermes_home_over_dot_hermes() {
        let map_env = |pairs: &[(&str, &str)]| {
            let owned: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            move |key: &str| -> Option<std::ffi::OsString> {
                owned
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };

        assert_eq!(
            resolve_hermes_home_from(&map_env(&[("HOME", "/u")])),
            Some(PathBuf::from("/u/.hermes"))
        );
        assert_eq!(
            resolve_hermes_home_from(&map_env(&[
                ("HOME", "/u"),
                ("HERMES_HOME", "/custom/hermes"),
            ])),
            Some(PathBuf::from("/custom/hermes"))
        );
        assert_eq!(
            resolve_hermes_home_from(&map_env(
                &[("HOME", "/u"), ("HERMES_HOME", "~/alt-hermes"),]
            )),
            Some(PathBuf::from("/u/alt-hermes"))
        );
        assert_eq!(resolve_hermes_home_from(&map_env(&[])), None);
    }
}
