#!/usr/bin/env python3
"""runlib.py -- helpers for run.sh (agent x arm x suite). Standard library only.

Subcommands (all output on stdout, errors on stderr with exit != 0):
  ids SUITE FILE                         question/scenario/task ids, space separated
  prompt SUITE FILE QID AGENT ARM PHASE [NS]   prompt text (PHASE: main; memory: D | A | B,
                                         NS = '<run namespace>|<notes dir>')
  has-distractor FILE QID                prints yes/no
  task-field FILE QID FIELD              one field of a code_edit task (JSON-encoded if not a string)
  oc-config ARM_MCP_JSON SUITE RUNDIR OUT [ARM [EXTRA_DIR...]]  write an opencode config file for
                                         one run (ARM: CLI arms get the xerj binary allowed in the
                                         shell; EXTRA_DIR: read access outside the cwd, ref_code)
  classify AGENT ARM FILE                "keep <subtype>" | "fail <reason>"
  hook-settings TEMPLATE OUT LOG STATE [--prefix P] [--cwd-map FROM TO ADAPTER]
                                         per-run copy of a setup/hooks settings file: the hook's
                                         metrics log and state dir point at this run's files,
                                         optionally another index prefix, optionally the hook
                                         wrapped in the cwd adapter (edit suites)
  arm-uses-mcp ARM                       prints yes/no
  ref-info FILE QID                      a ref_code record's workspace, as KEY=VALUE lines
  meta OUT key=value ... -- argv...      write a run's .meta.json
  sha256-check FILE                      compare FILE with FILE's .sha256 sibling

The prompt strings for suite qa are byte-identical to the original run.sh (RULES,
XERJ_NOTE, "QUESTION: "), so claude-opus/qa prompts and their sha256 are unchanged.
"""
import hashlib
import json
import os
import re
import sys

QUESTION_TEXT_KEYS = ("question", "ask", "q", "prompt")

# ------------------------------------------------------------------ prompts
RULES = ('Answer the question below about the source tree in the current working directory, a snapshot of the XERJ repository (its engine/ and docs/ directories). Rules: (1) Answer ONLY from what you actually retrieve or read in this session. Do NOT answer from prior knowledge, because this snapshot may differ from any version you remember. (2) Cite path:line for every fact. (3) Be concise: the answer, then the citations. (4) If you cannot find it, say NOT FOUND.')

XERJ_NOTE = ('A XERJ MCP server is connected to this session (tools named {tools}). It serves a search index of this same snapshot, built with `xerj autoindex` before the session started. Use whichever tools you judge cheapest for this question: the XERJ tools, the file tools, or both.')

CORP_RULES = ('Answer the question below about the document collection in the current working directory, a snapshot of the XERJ project\'s documentation, notes and reports. Rules: (1) Answer ONLY from what you actually retrieve or read in this session. Do NOT answer from prior knowledge, because this snapshot may differ from any version you remember. (2) Cite path:line for every fact. (3) Be concise: the answer, then the citations. (4) If you cannot find it, say NOT FOUND.')

CORP_XERJ_NOTE = ('A XERJ MCP server is connected to this session (tools named {tools}). It serves a search index of this same collection, built with `xerj autoindex` before the session started under the index prefix `corp` (its indices are named corp-*; where a tool takes a prefix or an index, use the prefix corp or the pattern corp-*). Use whichever tools you judge cheapest for this question: the XERJ tools, the file tools, or both.')

# "-first" arms (xerj-rc105-first, xerj-rc106-first): same tools and MCP config as the
# neutral xerj arm, but the XERJ paragraph steers searching to the XERJ tools.
FIRST_NOTE = ('A XERJ MCP server is connected (tools named {tools}) with an index of this same snapshot. Use the XERJ tools for searching and locating code/docs; use the file tools to read a file or confirm a line once you know where to look.')
CORP_FIRST_NOTE = ('A XERJ MCP server is connected (tools named {tools}) with an index of this same collection under the index prefix `corp` (its indices are named corp-*; where a tool takes a prefix or an index, use the prefix corp or the pattern corp-*). Use the XERJ tools for searching and locating documents; use the file tools to read a file or confirm a line once you know where to look.')
EDIT_FIRST_NOTE = ('A XERJ MCP server is connected (tools named {tools}) with an index of this codebase as it was before your edits. Use the XERJ tools for searching and locating code/docs; use the file tools to read a file or confirm a line once you know where to look.')

EDIT_RULES = ('You are working in the source tree in the current working directory, a snapshot of the XERJ repository (its engine/ and docs/ directories). Make the change described in the task below by editing files in this tree. Rules: (1) Change only files under: {allowed}. (2) Shell access is limited to read-only commands (rg, grep, sed, find, wc, head, tail, cat, ls); you cannot build, run tests or use git. (3) When you are done, reply with a short summary of what you changed, citing path:line.')
EDIT_XERJ_NOTE = ('A XERJ MCP server is connected to this session (tools named {tools}). It serves an index of this codebase as it was before your edits. Use whichever tools you judge cheapest: the XERJ tools, the file tools, or both.')

# ---------------------------------------------------------- arms added 2026-12-08 (next/)
# xerj-rc106-named        MCP rc106; the XERJ paragraph names the two tools and the ToolSearch
#                         line that loads them (Claude Code defers MCP schemas behind ToolSearch)
# xerj-rc106-hint|augment|redirect   MCP rc106, the neutral paragraph of xerj-rc106, plus the
#                         XERJ Claude Code hooks of that mode (setup/hooks/<mode>-<code|corp>.settings.json)
# xerj-rc106-cli          no MCP server; Bash allowed to run the xerj binary; CLI paragraph
# xerj-rc106-cli-redirect the CLI arm plus the redirect hooks that name the CLI
CLI_ARMS = ("xerj-rc106-cli", "xerj-rc106-cli-redirect")
HOOK_ARMS = {"xerj-rc106-hint": "hint", "xerj-rc106-augment": "augment",
             "xerj-rc106-redirect": "redirect", "xerj-rc106-cli-redirect": "redirect"}
NAMED_ARMS = ("xerj-rc106-named",)
# grep-fable-prefetch: the grep arm (prompt, tools, no MCP) plus a UserPromptSubmit prefetch hook
PREFETCH_ARMS = ("grep-fable-prefetch",)
# round 3 (2026-12-09): cand-prefetch / cand-prefetch-compact = the grep arm (prompt, tools, no MCP)
# plus the product hook (prefetch | prefetch,compact); cand-mcp-named = the xerj-rc106-named prompt
# and tools on the candidate's MCP server, plus the prefetch,compact hooks
R3_PREFETCH_ARMS = ("cand-prefetch", "cand-prefetch-compact")
R3_NAMED_ARMS = ("cand-mcp-named",)
# lane 10 (2026-12-09): cand-memory = the grep arm (prompt, tools, no MCP) plus the product hook in
# mode prefetch,compact,memory (memory suite only; run.sh skips it elsewhere)
L10_MEMORY_ARMS = ("cand-memory",)
XERJ_CLI = os.environ.get("XERJ_CLI", "/home/user/ai/xerj-bench-data/bin/rc106/xerj")
XERJ_CLI_URL = os.environ.get("XERJ_CLI_URL", "http://127.0.0.1:19206")


def arm_uses_mcp(arm):
    return (arm != "grep" and arm not in CLI_ARMS and arm not in PREFETCH_ARMS and arm not in R3_PREFETCH_ARMS
            and arm not in L10_MEMORY_ARMS)


def cli_note(kind, prefix, agent):
    head = {"qa": f"This folder is indexed by XERJ (index prefix `{prefix}`).",
            "corp": f"This folder is indexed by XERJ (index prefix `{prefix}`).",
            "edit": f"This codebase is indexed by XERJ (index prefix `{prefix}`; the index reflects the tree as it was before your edits).",
            "ref": f"The peer projects are indexed by XERJ (index prefix `{prefix}`)."}[kind]
    rd = "the read tool" if agent.startswith("opencode") else "Read"
    end = "before you edit" if kind == "edit" else "before you cite"
    return (f"{head} To find code or text, run `{XERJ_CLI} search --prefix {prefix} --url {XERJ_CLI_URL} "
            f"'<words or identifiers>'` — it prints ranked path:line passages; for a known symbol run "
            f"`{XERJ_CLI} def --prefix {prefix} --url {XERJ_CLI_URL} '<Symbol>'`. Confirm with {rd} {end}.")


def named_note(kind, prefix, agent):
    scope = {"qa": "", "corp": f" (index prefix `{prefix}`: pass prefix \"{prefix}\")",
             "edit": " (their index reflects this codebase as it was before your edits)",
             "ref": f" (index prefix `{prefix}`: pass prefix \"{prefix}\")"}[kind]
    what = "documents" if kind == "corp" else "code"
    if agent.startswith("opencode"):   # opencode exposes MCP tools directly (no ToolSearch)
        return (f"XERJ search tools are connected{scope}: use xerj_xerj_search (concepts, phrases) and "
                f"xerj_xerj_def (a known symbol) to locate {what}; use the read tool to confirm lines.")
    return (f"XERJ search tools are connected{scope}. Load them first with ToolSearch using "
            f"select:mcp__xerj__xerj_search,mcp__xerj__xerj_def, then use xerj_search (concepts, phrases) "
            f"and xerj_def (a known symbol) to locate {what}; use Read to confirm lines.")


# memory, named arm (Claude only): the scenario's xerj texts plus the ToolSearch line
MEM_NAMED_NOTE = ("The XERJ memory tools are deferred: load them first with ToolSearch using "
                  "select:mcp__xerj__xerj_memory_store,mcp__xerj__xerj_memory_recall.")

# ref_code (BENCH/ref_code/tasks.jsonl), schema as written there on 2026-12-08:
#   id, kind: "ref_qa" | "ref_port", xerj_prefix (index prefix of the peer corpus; default "ref";
#   "prefix" is accepted too), repo, class, and
#   workspace: {"type": "peers_readonly", "peers_dir": D, "cwd": D}          (ref_qa)
#            | {"type": "scaffold_copy", "scaffold": "ref_code/scaffold", "peers_dir": D, ...} (ref_port)
#     (a plain string is taken as {"type": "peers_readonly", "cwd": it}; relative paths resolve
#     against BENCH, else the suite file's dir)
#   ref_qa: ask/question (judged like qa; cwd = workspace.cwd, read-only, fingerprinted)
#   ref_port: task, grader, allowed_paths, optional plant (graded like code_edit; cwd = a per-run
#     scratch copy of workspace.scaffold). peers_dir is named in the rules (the task says "the peer
#     directory"), readable (claude --add-dir, opencode external_directory), and is the dir the
#     hooks see as the session cwd (hookcwd.cjs), since the scratch copy is not indexed.
#   Optional add_dirs (more readable dirs), context (replaces REF_DEFAULT_CONTEXT).
REF_RULES = ('Answer the question below about the source code in the current working directory, {context}. Rules: (1) Answer ONLY from what you actually retrieve or read in this session. Do NOT answer from prior knowledge, because this snapshot may differ from any version you remember. (2) Cite path:line for every fact. (3) Be concise: the answer, then the citations. (4) If you cannot find it, say NOT FOUND.')
REF_DEFAULT_CONTEXT = 'a read-only checkout of open-source peer projects (one directory per project)'
REF_PEERS_LINE = ('The peer projects are checked out, read-only, under {peers_dir} (one directory per project).')
REF_PORT_RULES = ('You are working in the source tree in the current working directory. Make the change described in the task below by editing files in this tree. Rules: (1) Change only files under: {allowed}. (2) Shell access is limited to read-only commands (rg, grep, sed, find, wc, head, tail, cat, ls); you cannot build, run tests or use git. (3) When you are done, reply with a short summary of what you changed, citing path:line.')
# round 3, REF_PORT_CARGO=1 (run.sh then allows Bash(cargo test|build|check:*) for every arm)
REF_PORT_RULES_CARGO = ('You are working in the source tree in the current working directory. Make the change described in the task below by editing files in this tree. Rules: (1) Change only files under: {allowed}. (2) Shell access is limited to read-only commands (rg, grep, sed, find, wc, head, tail, cat, ls) plus `cargo build`, `cargo check` and `cargo test` in this crate (no dependencies; it builds offline); you cannot use git. (3) When you are done, reply with a short summary of what you changed, citing path:line.')
REF_XERJ_NOTE = ('A XERJ MCP server is connected to this session (tools named {tools}). It serves a search index of the peer projects under the index prefix `{prefix}` (its indices are named {prefix}-*; where a tool takes a prefix or an index, use the prefix {prefix} or the pattern {prefix}-*). Use whichever tools you judge cheapest: the XERJ tools, the file tools, or both.')
REF_FIRST_NOTE = ('A XERJ MCP server is connected (tools named {tools}) with an index of the peer projects under the index prefix `{prefix}` (its indices are named {prefix}-*; where a tool takes a prefix or an index, use the prefix {prefix} or the pattern {prefix}-*). Use the XERJ tools for searching and locating code; use the file tools to read a file or confirm a line once you know where to look.')


def tools_glob(agent):
    return "xerj_*" if agent.startswith("opencode") else "mcp__xerj__*"


def load_records(path):
    recs = []
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            if not line.strip():
                continue
            try:
                recs.append((n, json.loads(line)))
            except json.JSONDecodeError as e:
                sys.exit(f"{path}:{n}: not JSON ({e})")
    return recs


def qtext(d):
    return next((d[k] for k in QUESTION_TEXT_KEYS if d.get(k)), None)


def check_record(suite, path, n, d):
    qid = d.get("id", d.get("qid"))
    if not qid:
        sys.exit(f"{path}:{n}: needs an id/qid")
    if "__" in qid or "/" in qid or " " in qid or "." in qid:
        sys.exit(f"{path}:{n}: id {qid!r} must not contain '__', '/', '.' or spaces")
    if suite in ("qa", "corp_qa"):
        if not qtext(d):
            sys.exit(f"{path}:{n}: needs a question/ask/q/prompt field")
    elif suite == "memory":
        for k in ("namespace", "session_a_prompt", "save_instructions_grep", "save_instructions_xerj",
                  "session_b_preamble_grep", "session_b_preamble_xerj"):
            if not d.get(k):
                sys.exit(f"{path}:{n}: memory scenario needs {k}")
        qs = d.get("session_b_questions")
        if not isinstance(qs, list) or not qs:
            sys.exit(f"{path}:{n}: memory scenario needs a non-empty session_b_questions list")
        for k, q in enumerate(qs, 1):
            if not isinstance(q, dict) or not qtext(q):
                sys.exit(f"{path}:{n}: session_b_questions[{k}] needs a question/ask/q/prompt field")
    elif suite in ("code_edit", "code_edit2"):
        if not d.get("task") or not d.get("grader"):
            sys.exit(f"{path}:{n}: {suite} task needs task and grader")
    elif suite == "ref_code":
        kind = d.get("kind")
        if kind not in ("ref_qa", "ref_port"):
            sys.exit(f"{path}:{n}: ref_code record needs kind ref_qa or ref_port")
        ws = d.get("workspace")
        if not (isinstance(ws, str) and ws) and not (isinstance(ws, dict) and ws.get("type") in
                                                     ("peers_readonly", "scaffold_copy")):
            sys.exit(f"{path}:{n}: ref_code workspace must be a path or an object with type "
                     f"peers_readonly | scaffold_copy")
        if isinstance(ws, dict) and not ws.get("cwd" if ws["type"] == "peers_readonly" else "scaffold"):
            sys.exit(f"{path}:{n}: workspace of type {ws['type']} needs "
                     f"{'cwd' if ws['type'] == 'peers_readonly' else 'scaffold'}")
        if kind == "ref_qa" and not qtext(d):
            sys.exit(f"{path}:{n}: ref_qa needs a question/ask/q/prompt field")
        if kind == "ref_port" and (not d.get("task") or not d.get("grader")):
            sys.exit(f"{path}:{n}: ref_port needs task and grader")
        if not re.fullmatch(r"[a-z0-9_-]{1,64}", ref_prefix(d)):
            sys.exit(f"{path}:{n}: xerj_prefix {ref_prefix(d)!r} is not an index prefix")
    else:
        sys.exit(f"unknown suite {suite}")
    return qid


def ref_prefix(d):
    return str(d.get("xerj_prefix") or d.get("prefix") or "ref")


def resolve_rel(p, suite_path):
    """absolute as is; else relative to BENCH (this file's dir) if it exists there, else to the suite file's dir"""
    if os.path.isabs(p):
        return p
    bench = os.path.dirname(os.path.abspath(__file__))
    if os.path.exists(os.path.join(bench, p)):
        return os.path.join(bench, p)
    return os.path.join(os.path.dirname(os.path.abspath(suite_path)), p)


def cmd_ref_info(path, qid):
    """one ref_code record -> lines KEY=VALUE for run.sh: kind, mode (readonly | copy), dir (the
    cwd, or the dir copied per run), peers (peers_dir or empty), prefix, then add_dir=... lines"""
    d = find(path, qid)
    ws = d["workspace"]
    if isinstance(ws, str):
        ws = {"type": "peers_readonly", "cwd": ws}
    mode = "readonly" if ws["type"] == "peers_readonly" else "copy"
    dr = resolve_rel(ws["cwd"] if mode == "readonly" else ws["scaffold"], path)
    peers = resolve_rel(ws["peers_dir"], path) if ws.get("peers_dir") else ""
    out = [f"kind={d['kind']}", f"mode={mode}", f"dir={dr}", f"peers={peers}", f"prefix={ref_prefix(d)}"]
    adds = list(d.get("add_dirs") or [])
    if peers and mode == "copy":
        adds.insert(0, peers)
    for a in adds:
        out.append(f"add_dir={resolve_rel(a, path)}")
    for line in out:
        if "\n" in line:
            sys.exit("ref-info: newline in a value")
    print("\n".join(out))


def cmd_ids(suite, path):
    ids = [check_record(suite, path, n, d) for n, d in load_records(path)]
    if len(set(ids)) != len(ids):
        sys.exit(f"{path}: duplicate ids")
    print(" ".join(ids))


def find(path, qid):
    for _, d in load_records(path):
        if d.get("id", d.get("qid")) == qid:
            return d
    sys.exit(f"unknown id {qid} in {path}")


def xerj_note(kind, agent, arm, prefix=None):
    """the XERJ paragraph of a prompt, or None for the grep arm. kind: qa | corp | edit | ref"""
    if not arm.startswith("xerj-") and arm not in R3_NAMED_ARMS:
        return None
    tg = tools_glob(agent)
    if arm in CLI_ARMS:
        return cli_note(kind, prefix or {"corp": "corp", "ref": "ref"}.get(kind, "ax"), agent)
    if arm in NAMED_ARMS or arm in R3_NAMED_ARMS:
        return named_note(kind, prefix or {"corp": "corp", "ref": "ref"}.get(kind, "ax"), agent)
    first = arm.endswith("-first")   # hook arms: the neutral paragraph of xerj-rc106
    if kind == "qa":
        return (FIRST_NOTE if first else XERJ_NOTE).format(tools=tg)
    if kind == "corp":
        return (CORP_FIRST_NOTE if first else CORP_XERJ_NOTE).format(tools=tg)
    if kind == "edit":
        return (EDIT_FIRST_NOTE if first else EDIT_XERJ_NOTE).format(tools=tg)
    return (REF_FIRST_NOTE if first else REF_XERJ_NOTE).format(tools=tg, prefix=prefix or "ref")


def cmd_prompt(suite, path, qid, agent, arm, phase, ns=""):
    d = find(path, qid)
    xerj = arm.startswith("xerj-") or arm in R3_NAMED_ARMS
    if suite in ("qa", "corp_qa"):
        q = qtext(d)
        if d.get("prompt_mode") == "raw":
            out = q
        else:
            parts = [RULES if suite == "qa" else CORP_RULES]
            note = xerj_note("qa" if suite == "qa" else "corp", agent, arm)
            if note:
                parts.append(note)
            parts.append("QUESTION: " + q)
            out = "\n\n".join(parts)
    elif suite == "memory":
        # The scenario carries its own texts (the -first arms use the same xerj texts,
        # which already name the XERJ memory tools) (save instructions, session-B preamble);
        # {NOTES_DIR} is substituted, and the scenario namespace is replaced by the
        # per-run namespace so repeats never see each other's memories.
        # ns argument: "<per-run namespace>|<notes dir>"
        # New arms: only xerj-rc106-named runs memory (its Claude prompts add MEM_NAMED_NOTE);
        # the CLI and hook arms do not (run.sh skips them: the notes dir is not indexed, so
        # the hooks abstain, and the CLI arm has no memory surface).
        if arm in CLI_ARMS or arm in HOOK_ARMS or arm in R3_PREFETCH_ARMS:
            sys.exit(f"arm {arm} does not run the memory suite")
        run_ns, _, notes = ns.partition("|")
        if not notes:
            sys.exit("memory prompts need '<namespace>|<notes dir>'")
        side = "xerj" if xerj else "grep"
        extra = ("\n\n" + MEM_NAMED_NOTE) if (arm in NAMED_ARMS or arm in R3_NAMED_ARMS) and not agent.startswith("opencode") else ""

        def sub(t):
            t = t.replace("{NOTES_DIR}", notes)
            return t.replace(d["namespace"], run_ns) if xerj else t
        if phase == "D":
            if not d.get("distractor_session_a_prompt"):
                sys.exit(f"scenario {qid} has no distractor_session_a_prompt")
            out = sub(d["distractor_session_a_prompt"]) + "\n\n" + sub(d[f"save_instructions_{side}"]) + extra
        elif phase == "A":
            out = sub(d["session_a_prompt"]) + "\n\n" + sub(d[f"save_instructions_{side}"]) + extra
        elif phase == "B":
            qs = "\n".join(f"{k}. {qtext(q)}" for k, q in enumerate(d["session_b_questions"], 1))
            out = sub(d[f"session_b_preamble_{side}"]) + extra + "\n\nQUESTIONS:\n" + qs
        else:
            sys.exit("memory prompts have phases D (distractor), A and B")
    elif suite in ("code_edit", "code_edit2"):
        allowed = d.get("allowed_paths") or ["(anywhere in this tree)"]
        if isinstance(allowed, str):
            allowed = [allowed]
        parts = [EDIT_RULES.format(allowed=", ".join(allowed))]
        note = xerj_note("edit", agent, arm)
        if note:
            parts.append(note)
        parts.append("TASK: " + d["task"])
        out = "\n\n".join(parts)
    elif suite == "ref_code":
        prefix = ref_prefix(d)
        note = xerj_note("ref", agent, arm, prefix)
        ws = d["workspace"] if isinstance(d["workspace"], dict) else {}
        peers = resolve_rel(ws["peers_dir"], path) if ws.get("peers_dir") else ""
        if d["kind"] == "ref_qa":
            q = qtext(d)
            if d.get("prompt_mode") == "raw":
                out = q
            else:
                parts = [REF_RULES.format(context=d.get("context") or REF_DEFAULT_CONTEXT)]
                if note:
                    parts.append(note)
                parts.append("QUESTION: " + q)
                out = "\n\n".join(parts)
        else:
            allowed = d.get("allowed_paths") or ["(anywhere in this tree)"]
            if isinstance(allowed, str):
                allowed = [allowed]
            rules = REF_PORT_RULES_CARGO if os.environ.get("REF_PORT_CARGO") == "1" else REF_PORT_RULES
            parts = [rules.format(allowed=", ".join(allowed))]
            if peers:
                parts[0] += " " + REF_PEERS_LINE.format(peers_dir=peers)
            if note:
                parts.append(note)
            parts.append("TASK: " + d["task"])
            out = "\n\n".join(parts)
    else:
        sys.exit(f"unknown suite {suite}")
    sys.stdout.write(out)


def cmd_task_field(path, qid, field):
    v = find(path, qid).get(field)
    if v is None:
        return
    sys.stdout.write(v if isinstance(v, str) else json.dumps(v))


# ------------------------------------------------------------ opencode config
SHELL_READ = ["rg", "grep", "sed", "find", "wc", "head", "tail", "cat", "ls"]   # = the Claude Bash(...) allowlist


EDIT_SUITES = ("code_edit", "code_edit2", "memory", "ref_port")   # ref_port = ref_code's edit kind


def cmd_oc_config(mcp_json, suite, rundir, out, arm="", *extra_dirs):
    servers = json.load(open(mcp_json))["mcpServers"]
    rules = [{"action": "*", "resource": "*", "effect": "deny"}]
    for a in ("read", "glob", "grep", "list"):
        rules.append({"action": a, "resource": "*", "effect": "allow"})
    for c in SHELL_READ:
        rules.append({"action": "shell", "resource": f"{c} *", "effect": "allow"})
    if arm in CLI_ARMS:
        # the xerj CLI by absolute path (= the Claude allow rule Bash(<XERJ_CLI>:*)); feedback
        # subcommands (they send data to xerj.org / hub.xerj.org) denied after it when
        # DENY_FEEDBACK_TOOLS=1
        rules.append({"action": "shell", "resource": f"{XERJ_CLI} *", "effect": "allow"})
        if os.environ.get("DENY_FEEDBACK_TOOLS") == "1":
            for sub in ("feedback", "hub feedback"):
                rules.append({"action": "shell", "resource": f"{XERJ_CLI} {sub}*", "effect": "deny"})
    if suite in EDIT_SUITES:
        rules.append({"action": "edit", "resource": "*", "effect": "allow"})
    # opencode saves truncated tool output under its data dir; let the agent read
    # back its own spill files (Claude Code's equivalent is allowed too)
    data = os.path.join(rundir, "data")
    rules.append({"action": "external_directory", "resource": data + "/*", "effect": "allow"})
    for d in extra_dirs:   # ref_code add_dirs
        rules.append({"action": "external_directory", "resource": d.rstrip("/") + "/*", "effect": "allow"})
    for name in servers:
        rules.append({"action": f"{name}_*", "resource": "*", "effect": "allow"})
    if os.environ.get("DENY_FEEDBACK_TOOLS") == "1":
        for name in servers:
            for t in ("xerj_field_report", "xerj_corpus_feedback"):
                rules.append({"action": f"{name}_{t}", "resource": "*", "effect": "deny"})
    for a in ("webfetch", "websearch", "subagent", "skill", "question", "generate_image",
              "execute", "browser"):
        rules.append({"action": a, "resource": "*", "effect": "deny"})
    mcp = {}
    for name, s in servers.items():
        mcp[name] = {"type": "local", "command": [s["command"], *s.get("args", [])],
                     "environment": dict(s.get("env", {})),
                     # direct MCP tools, as in Claude Code; Code Mode (the opencode
                     # default) would route every MCP call through an `execute` tool
                     "codemode": os.environ.get("OC_CODEMODE", "0") == "1"}
    cfg = {"$schema": "https://opencode.ai/config.json",
           "update": "disable", "share": "disabled", "snapshots": False,
           "lsp": False, "formatter": False, "websearch": False,
           "permissions": rules,
           "agents": {"build": {"steps": int(os.environ.get("OC_MAX_STEPS", "80"))}}}
    if mcp:
        cfg["mcp"] = {"servers": mcp}
    with open(out, "w") as f:
        json.dump(cfg, f, indent=1)
        f.write("\n")


# ------------------------------------------------------------------ classify
def classify_claude(path, arm):
    res = init = None
    for line in open(path, errors="replace"):
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        if ev.get("type") == "result":
            res = ev
        elif ev.get("type") == "system" and ev.get("subtype") == "init" and init is None:
            init = ev
    if res is None:
        return "fail no-result-event"
    if init is None:
        return "fail no-init-event"
    servers = {s.get("name"): s.get("status") for s in init.get("mcp_servers") or []}
    tools = init.get("tools") or []
    if any(t in ("Agent", "Task") for t in tools):
        return "fail subagent-tool-present"
    if not arm_uses_mcp(arm):   # grep and the CLI arms: no MCP server at all
        if servers or any(t.startswith("mcp__") for t in tools):
            return "fail grep-arm-has-mcp"
    else:
        if list(servers) != ["xerj"] or servers["xerj"] != "connected":
            return f"fail mcp-not-connected-{'_'.join(f'{k}:{v}' for k, v in servers.items()) or 'none'}"
        if not any(t.startswith("mcp__xerj__") for t in tools):
            return "fail no-xerj-tools"
    sub = str(res.get("subtype"))
    api = res.get("api_error_status")
    if sub.startswith("error_max"):
        return f"keep {sub}"
    if api not in (None, "", 0):
        return f"fail api-error-{api}"
    if sub == "success" and not res.get("is_error"):
        return "keep success"
    return f"fail {sub}-is_error={res.get('is_error')}"


def classify_opencode(path, arm, exit_code):
    steps, errors, texts, tools = [], [], 0, []
    for line in open(path, errors="replace"):
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        t = ev.get("type")
        p = ev.get("part") or {}
        if t == "step_finish":
            steps.append(p)
        elif t == "error" or (isinstance(ev.get("error"), dict) and t != "tool_use"):
            errors.append(ev)
        elif t == "text" and p.get("text"):
            texts += 1
        elif t == "tool_use":
            tools.append(p.get("tool") or "?")
    if errors:
        e = errors[-1].get("error") or {}
        name = e.get("name") or e.get("type") or "error"
        return f"fail error-event-{name}"
    if exit_code not in ("0", 0):
        return f"fail exit-{exit_code}"
    if not steps:
        return "fail no-step-finish"
    if not arm_uses_mcp(arm) and any(x.startswith("xerj_") for x in tools):
        return "fail grep-arm-has-mcp"
    reason = str(steps[-1].get("reason"))
    if reason == "stop" and texts:
        return "keep stop"
    if reason == "stop":
        return "fail stop-without-text"
    if reason in ("length", "max-steps", "steps"):
        return f"keep cap-{reason}"
    return f"fail last-step-reason-{reason}"


def cmd_classify(agent, arm, path, exit_code="0"):
    if agent.startswith("opencode"):
        print(classify_opencode(path, arm, exit_code))
    else:
        print(classify_claude(path, arm))


# ------------------------------------------------------------ hook settings
def cmd_hook_settings(template, out, log, state, *opts):
    """Per-run copy of a setup/hooks/*.settings.json. Each hook command is
    `XERJ_HOOKS_LOG=<shared log> <node> <hook.cjs> <args>`; the copy gets
    `XERJ_HOOKS_LOG=<run log> XERJ_HOOKS_STATE=<run state dir> <node> [<adapter> FROM TO] <hook.cjs> <args>`
    with --prefix replaced when asked. Refuses any other command shape."""
    import shlex
    prefix = cwd_map = None
    envs = []   # --env K=V (round 3): extra leading assignments after XERJ_HOOKS_LOG/STATE
    o = list(opts)
    while o:
        a = o.pop(0)
        if a == "--env":
            kv = o.pop(0)
            if not re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", kv):
                sys.exit(f"hook-settings: --env {kv!r} is not K=V")
            envs.append(kv)
        elif a == "--prefix":
            prefix = o.pop(0)
        elif a == "--cwd-map":
            cwd_map = (o.pop(0), o.pop(0), o.pop(0))
        else:
            sys.exit(f"hook-settings: unknown option {a}")
    doc = json.load(open(template))
    if set(doc) != {"hooks"}:
        sys.exit(f"{template}: expected only a 'hooks' key, got {sorted(doc)}")
    n = 0
    for groups in doc["hooks"].values():
        for g in groups:
            for h in g.get("hooks") or []:
                toks = shlex.split(h["command"])
                while toks and re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", toks[0]):
                    toks.pop(0)
                if len(toks) < 2 or not toks[1].endswith("hook.cjs") or "--prefix" not in toks:
                    sys.exit(f"{template}: unexpected hook command {h['command']!r}")
                if prefix:
                    toks[toks.index("--prefix") + 1] = prefix
                if cwd_map:
                    frm, to, adapter = cwd_map
                    toks = [toks[0], adapter, frm, to] + toks[1:]
                h["command"] = " ".join(shlex.quote(t) for t in
                                        [f"XERJ_HOOKS_LOG={log}", f"XERJ_HOOKS_STATE={state}", *envs]) + " " + \
                    " ".join(shlex.quote(t) for t in toks)
                n += 1
    if not n:
        sys.exit(f"{template}: no hook commands")
    with open(out, "w") as f:
        json.dump(doc, f, indent=2)
        f.write("\n")


# --------------------------------------------------------------------- misc
def sha(p):
    with open(p, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def cmd_meta(out, rest):
    i = rest.index("--")
    kv, argv = rest[:i], rest[i + 1:]
    m = {}
    for item in kv:
        k, v = item.split("=", 1)
        if k in ("rep", "exit_code") and re.fullmatch(r"-?[0-9]+", v):
            v = int(v)
        elif k.endswith("_json"):
            k, v = k[:-5], json.loads(v) if v else None
        m[k] = v
    for k in ("mcp_config", "prompt_file", "prompt_file_A", "oc_config", "plant_file", "grader_file",
              "hook_settings", "hook_settings_template"):
        if m.get(k) and os.path.isfile(m[k]):
            m[k + "_sha256"] = sha(m[k])
    if m.get("prompt_file") and "prompt_sha256" not in m and os.path.isfile(m["prompt_file"]):
        m["prompt_sha256"] = sha(m["prompt_file"])
    m["argv"] = argv
    with open(out, "w") as f:
        json.dump(m, f, indent=1)


def cmd_sha256_check(path):
    """FILE.sha256 sibling (first token = hash), else any *.sha256 in the same
    directory with a `<hash>  <basename>` line (sha256sum format)."""
    d, base = os.path.dirname(os.path.abspath(path)), os.path.basename(path)
    want, src = None, None
    side = re.sub(r"\.jsonl$", "", path) + ".sha256"
    if os.path.isfile(side):
        toks = open(side).read().split()
        want, src = (toks[0] if toks else ""), side
    else:
        for fn in sorted(os.listdir(d)):
            if not fn.endswith(".sha256"):
                continue
            for line in open(os.path.join(d, fn)):
                parts = line.split()
                if len(parts) == 2 and parts[1].lstrip("*") == base:
                    want, src = parts[0], os.path.join(d, fn)
    if want is None:
        sys.exit(f"{path}: no sha256 lock ({side}, or a sha256sum line in a *.sha256 file of that directory); "
                 f"write one once the file is frozen, or set ALLOW_UNLOCKED=1 for a throwaway run")
    got = sha(path)
    if want != got:
        sys.exit(f"{path}: sha256 {got} differs from {src} ({want}); the suite file changed")
    print(f"{got} {src}")


def main(argv):
    if not argv:
        sys.exit(__doc__)
    c, a = argv[0], argv[1:]
    if c == "ids":
        cmd_ids(*a)
    elif c == "prompt":
        cmd_prompt(*a)
    elif c == "has-distractor":
        print("yes" if find(a[0], a[1]).get("distractor_session_a_prompt") else "no")
    elif c == "task-field":
        cmd_task_field(*a)
    elif c == "oc-config":
        cmd_oc_config(*a)
    elif c == "classify":
        cmd_classify(*a)
    elif c == "meta":
        cmd_meta(a[0], a[1:])
    elif c == "sha256-check":
        cmd_sha256_check(*a)
    elif c == "hook-settings":
        cmd_hook_settings(*a)
    elif c == "ref-info":
        cmd_ref_info(*a)
    elif c == "arm-uses-mcp":
        print("yes" if arm_uses_mcp(a[0]) else "no")
    else:
        sys.exit(f"unknown subcommand {c}")


if __name__ == "__main__":
    main(sys.argv[1:])
