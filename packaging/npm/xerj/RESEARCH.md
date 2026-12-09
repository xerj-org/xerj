# How code-search tools get coding agents to use them

Sources were read on 2026-12-08: raw repository files, product docs and the Claude
Code docs. The table lists only mechanisms seen in a source. "None found" means
the sources linked here show no agent-steering mechanism; it does not mean the
tool has none.

| Tool | Mechanism | Source |
|---|---|---|
| mixedbread mgrep | `mgrep install-claude-code` installs a Claude Code plugin with two parts. (1) A **SessionStart hook** (matcher `startup\|resume`) whose `additionalContext` reads "CRITICAL: You MUST use the mgrep skill for ALL searches. NEVER use built-in WebSearch or Grep tools." (2) A **skill** described as "MANDATORY: Replaces ALL built-in search tools." There is no PreToolUse deny and no permission change. | github.com/mixedbread-ai/mgrep: `src/install/claude-code.ts`, `plugins/mgrep/hooks/hook.json`, `skills/mgrep/SKILL.md` |
| zilliz claude-context | **MCP tool descriptions only** (`claude mcp add claude-context …`). They list use cases but never say to prefer the tool over Grep. No hooks, skill or CLAUDE.md snippet found. | github.com/zilliztech/claude-context: `README.md`, `packages/mcp/src/index.ts` |
| Serena | (1) **`--context claude-code`** injects a system prompt that calls Read "FORBIDDEN for discovery" and says "It is of paramount importance that you overcome this preference". It also drops Serena's own overlapping tools via `excluded_tools`. (2) **Optional PreToolUse hook** `serena-hooks remind`, which **denies** a call after 3 consecutive greps or reads (at most once per 120 s). Its reason says "You can continue using grep now if needed, the counter was reset", and `additionalContext` adds "Consider using Serena's symbolic mcp tools instead". (3) Further hooks: SessionStart `activate` (additionalContext), PreToolUse auto-approve for `mcp__serena__*`, and PostToolUse `reset`. | github.com/oraios/serena: `src/serena/resources/config/contexts/claude-code.yml`, `src/serena/hooks.py`, `docs/02-usage/030_clients.md` |
| probe | **MCP tool description**: "ALWAYS use this tool instead of built-in Grep tool when searching for code in source files." Probe also has an agent mode (`agent --mcp`). | github.com/probelabs/probe: `npm/src/mcp/index.ts`, `README.md` |
| ck | **MCP server `instructions`** that describe the tools neutrally, plus an AGENTS.md reference page. Neither says to prefer ck over Grep. No hooks found. | github.com/BeaconBay/ck: `ck-cli/src/mcp_server.rs`, `docs-site/public/AGENTS.md` |
| semtools | **CLAUDE.md / AGENTS.md snippet only**: "Seed your `AGENTS.md` file (or `CLAUDE.md`, etc.) with knowledge about semtools". No MCP server and no hooks. | github.com/run-llama/semtools: `examples/use_with_coding_agents.md`, `examples/example_CLAUDE.md` |
| Sourcegraph Amp | Amp is its own agent, so it does not steer another agent's tools. It delegates search to **subagents**: "Amp chooses subagents automatically for suitable tasks", and the `finder` subagent "searches your workspace and returns the relevant files and line ranges". | ampcode.com/docs/models-and-subagents, ampcode.com/docs/tools |
| Augment context engine | MCP tool `codebase-retrieval`. Its Claude Code plugin adds a **skill** ("use the codebase-retrieval tool to find relevant code instead of guessing…") and a **subagent** `context-expert` built around that tool. No hooks found. | docs.augmentcode.com/context-services/mcp/quickstart-claude-code; github.com/augmentcode/context-engine-plugin |

No tool examined uses `permissions.deny` on Grep or PreToolUse `updatedInput`. Serena's
counter-based deny is the only hard intervention found. The rest rely on wording,
either injected (SessionStart, a system prompt, a skill) or in tool descriptions.

## Claude Code hook contract used here

Source: https://code.claude.com/docs/en/hooks.

- **PreToolUse output.** `hookSpecificOutput.permissionDecision` is one of `allow|deny|ask|defer`. With `deny`, `permissionDecisionReason` is "shown to Claude". `updatedInput` replaces the whole input. When hooks disagree, precedence is `deny` > `defer` > `ask` > `allow`.
- **Other events.** PostToolUse and SessionStart accept `hookSpecificOutput.additionalContext`. It is wrapped in a system reminder, and each value is capped at 10,000 characters.
- **Stdin.** Every event carries `session_id`, `transcript_path`, `cwd` and `hook_event_name`. Tool events add `tool_name`, `tool_input` and `tool_use_id`.
- **`timeout`.** Given in seconds. A timed-out PreToolUse hook does not block the call.
- **Matchers.** A matcher made only of letters, digits, `_` and `|` is an exact list of tool names. Anything else is an unanchored JavaScript regex. MCP tools are named `mcp__<server>__<tool>`.
- **`--settings <file-or-json>`.** Documented in the CLI reference. The docs do not say outright that hooks in that file load. **Verified here:** `claude -p --setting-sources project --settings FILE` ran the file's SessionStart, PreToolUse and PostToolUse hooks. The transcripts are in `/home/make/ai/xerj-bench-data/hooks-verify/` (runs 1–4).

## Benchmark evidence that shaped the design

Source: `benchmarks/rc106-agent-vs-grep-2026-12/analysis_prefs`, as relayed by the coordinator.

- Claude Code defers MCP tool schemas behind ToolSearch. In 208 of the 225 XERJ-arm runs that never used XERJ, the agent also never called ToolSearch. So every line that names an MCP tool also says how to load that one tool. The CLI has no schema step.
- Naming one exact tool works. Globs such as `mcp__xerj__*` did not.
- After one XERJ result, agents return to Grep. A single redirect therefore buys at most a few XERJ calls; augment attaches XERJ hits to every Grep.
