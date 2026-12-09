#!/usr/bin/env python3
"""analyze.py -- per-run ledger, blind judge queue and scored results for the
rc106 agent-vs-grep benchmark. Python 3 standard library only. It reads the raw
stream-json transcripts that run.sh keeps; nothing upstream summarises a run.

  python3 -I analyze.py [RUNS_DIR] [--questions FILE] [--logs DIR] [--out DIR]
                        [--allow-unreconciled]

RUNS_DIR   transcripts named <arm>__<qid>__r<rep>.jsonl (default: ./runs here)
--out      default: this directory when RUNS_DIR is ./runs, else RUNS_DIR/analysis
--logs     run.sh LOGS_DIR (meta/prompt files); default: ./logs for ./runs, else RUNS_DIR/logs
--questions  default: ./questions.jsonl for ./runs; for another RUNS_DIR the single
           RUNS_DIR/questions*.jsonl if there is exactly one, else ./questions.jsonl

Written on every invocation (into --out):
  ledger.jsonl            one record per kept run: billed input/output tokens,
                          cache-neutral and CLI costs, turns, API calls, tool calls
                          by tool name, chars returned by tools (grep-type / MCP /
                          other), flags, final answer text, is_error
  judge_queue.jsonl       one item per kept run with the arm removed, shuffled with
                          a fixed seed: jid, qid, class, question, reference fields
                          of the question record, advisory substring checks, answer
                          (uncited first-person tool-use sentences dropped, MCP
                          tool and ax-* index names elided as "[...]"; best effort,
                          counted in the key)
  judge_key.json          jid -> arm, qid, rep, file, answer sha256 (+ the salt).
                          Keep it away from the judge.
  judge_instructions.txt  what the judge writes, and where
When --out/judge_verdicts.jsonl exists ({"jid": ..., "correct": true|false} per
line), additionally:
  results.json, results.md  per-arm medians, accuracy, billed tokens and cost per
                            CORRECT answer; overall, per class and per question
Scoring is REFUSED (exit 3; earlier results files are renamed *.stale) while any
kept run has no verdict, a verdict names a jid not in the current queue (its
answer changed, or the run is gone), a run shows the wrong tool surface for its
arm, or a run fails token reconciliation (the last one: unless
--allow-unreconciled, which is then stamped into the results).

TOKEN ACCOUNTING (checked on Claude Code 2.1.340 transcripts)
* Billed input = input_tokens + cache_creation_input_tokens + cache_read_input_tokens
  and billed output = output_tokens of the main model (the init event's model),
  taken from result.modelUsage. Sidecar models, if any, are reported apart.
* Assistant events repeat one message.id once per content block. Deduplicated by
  id, their input-side counters must sum exactly to the result's (checked). Their
  output_tokens is a snapshot taken before a tool call's input is generated
  (16-26 per tool-calling message, against 1,400 in total for the grep smoke
  question), so output is taken from the result only. The summed snapshots are
  checked never to exceed it.
* Cache-neutral cost = billed input x $5.00/Mtok + billed output x $25.00/Mtok,
  the prices fixed by the benchmark plan. Every input token is priced the same,
  cached or not, so the cache timing between parallel runs cannot move the number.
* Claude Opus 5.5 list prices (platform.claude.com/docs/en/about-claude/pricing,
  read 2026-12-08), per Mtok: input $4, 5-minute cache write $5, 1-hour cache write $8,
  cache read $0.20, output $20. Recomputing modelUsage at these prices must reproduce
  the CLI's costUSD (checked per run). $5/$25 is exactly 1.25 x $4/$20, so ratios
  between arms are identical under either price pair.
"""
import argparse
import datetime
import hashlib
import json
import os
import random
import re
import secrets
import statistics
import sys
from collections import Counter

BENCH = os.path.dirname(os.path.abspath(__file__))
PRICE_IN_PER_MTOK = 5.00
PRICE_OUT_PER_MTOK = 25.00
LIST_PRICES_PER_MTOK = {   # platform.claude.com/docs/en/about-claude/pricing, 2026-12-08
    "claude-opus-5-5": {"input": 4.00, "cache_write_5m": 5.00, "cache_write_1h": 8.00,
                        "cache_read": 0.20, "output": 20.00},
}
SHUFFLE_SEED = 20261208
COST_TOLERANCE_USD = 1e-6
RUN_RE = re.compile(r"^(?P<arm>.+?)__(?P<qid>.+)__r(?P<rep>[0-9]+)\.jsonl$")
QUESTION_TEXT_KEYS = ("question", "ask", "q", "prompt")
NOT_REFERENCE_KEYS = {"id", "qid", "class", "prompt_mode", *QUESTION_TEXT_KEYS}
GREP_TYPE_TOOLS = {"Grep", "Glob", "Read", "Bash", "LS"}
# MCP tools flagged per run, matched on the tool's short name (rc.105 names;
# patterns, so renamed or new tools in rc.106 with the same words still match).
FEEDBACK_RE = re.compile(r"field_report|feedback")
MUTATING_RE = re.compile(r"memory_store|brain_link|brain_unlink|autoindex_remove|"
                         r"field_report|feedback|sources")
NETWORK_RE = re.compile(r"field_report|feedback|hub_ask|hub_find")   # per tool descriptions
READ_ONLY_SOURCE_ACTIONS = {None, "", "list", "status"}
# Paths outside the corpus that Claude Code itself hands to the model
# (large tool outputs persisted to a file) are not counted as leaks.
ALLOWED_OUTSIDE = (re.compile(r"^/tmp/claude-[^/]*(/|$)"),
                   re.compile(r"/\.claude/projects/[^/]+/.*tool-results(/|$)"),
                   re.compile(r"^/dev/(null|stdin|stdout|stderr)$"),
                   # the xerj binary the CLI arms run by absolute path (no earlier run names it)
                   re.compile(r"^/home/user/ai/xerj-bench-data/bin/[^/]+/xerj$"),
                   # `--url http://127.0.0.1:19206` of the CLI arms: a URL, which the Bash path
                   # heuristic reads as `//127.0.0.1:19206` (no earlier run has one)
                   re.compile(r"^//(?:127\.0\.0\.1|localhost)(?::\d+)?(?:/|$)"))

# ------------------------------------------------ arms and suites added 2026-12-08 (next/)
# Runs of these arms or suites get extra ledger keys (xerj_use, hooks) and extra results
# sections; runs of the base arms in the base suites keep their records byte-identical.
CLI_ARMS = ("xerj-rc106-cli", "xerj-rc106-cli-redirect")
# round 3 (2026-12-09): product-hook arms on the candidate node (run.sh header)
R3_NOMCP_ARMS = ("cand-prefetch", "cand-prefetch-compact")
R3_ARMS = (*R3_NOMCP_ARMS, "cand-mcp-named")
NEW_ARMS = ("xerj-rc106-named", "xerj-rc106-hint", "xerj-rc106-augment", "xerj-rc106-redirect",
            *CLI_ARMS, *R3_ARMS)
NEW_SUITES = ("code_edit2", "ref_code")
# a shell command that runs the xerj binary (by absolute path, or bare `xerj`)
XERJ_CLI_RE = re.compile(r"(?:^|[\s;&|(`])(?:[^\s;&|(`'\"]*/)?xerj(?=\s|$)")
XERJ_CLI_FEEDBACK_RE = re.compile(r"(?:^|[\s;&|(`])(?:[^\s;&|(`'\"]*/)?xerj\s+(?:\S+\s+)*?(?:hub\s+)?feedback\b")


def arm_uses_mcp(arm):
    return arm != "grep" and arm not in CLI_ARMS and arm not in R3_NOMCP_ARMS


def is_new(arm, suite):
    return arm in NEW_ARMS or suite in NEW_SUITES


def xerj_cli_calls(commands):
    """Bash/shell commands -> (commands that run the xerj binary, of which feedback commands)"""
    runs = [c for c in commands if isinstance(c, str) and XERJ_CLI_RE.search(c)]
    return len(runs), [c[:300] for c in runs if XERJ_CLI_FEEDBACK_RE.search(c)]


def hook_events(path):
    """<logs>/<run>.hooks.jsonl (hook.cjs XERJ_HOOKS_LOG lines) -> summary, or None if absent"""
    if not os.path.isfile(path):
        return None
    out, bad = Counter(), 0
    by_outcome_bytes = Counter()
    for line in open(path, encoding="utf-8", errors="replace"):
        if not line.strip():
            continue
        try:
            m = json.loads(line)
        except json.JSONDecodeError:
            bad += 1
            continue
        oc = str(m.get("outcome"))
        out[oc] += 1
        if m.get("stdout"):
            by_outcome_bytes[oc] += int(m.get("bytes") or 0)
    delivered = {"redirect", "augment", "hint", "session-line", "prefetch", "grep-compact"}
    return {"calls": sum(out.values()), "outcomes": dict(sorted(out.items())),
            "denies": out.get("redirect", 0), "augments": out.get("augment", 0),
            "hints": out.get("hint", 0), "session_lines": out.get("session-line", 0),
            "deliveries": sum(out.get(k, 0) for k in delivered),
            "bytes_injected": sum(by_outcome_bytes.values()),
            "bytes_by_outcome": dict(sorted(by_outcome_bytes.items())),
            "abstains": sum(v for k, v in out.items() if k not in delivered), "bad_lines": bad}
BASH_ABS_RE = re.compile(r"""(?:^|[\s=:'"(<>|;&])(~?/[^\s'"|;&<>()`]*)""")
BASH_UP_RE = re.compile(r"""(?:^|[\s=:'"(])(\.\./[^\s'"|;&<>()`]*)""")

# Blinding: a sentence is dropped only when it is a first-person statement about
# the agent's own process (PROCESS_RE), names a tool (METHOD_TERM_RE) and carries
# no path:line citation. Sentences with a citation are never changed, so no fact
# about this corpus (a search engine: "index", "code search", xerj_search ...)
# can be mangled; anything left is for the judge to ignore.
PROCESS_RE = re.compile(
    r"\b(?:I|I've|I'd|I'll|I'm|[Ww]e|[Mm]y|[Oo]ur)\b[^.!?\n]*?\b(?:use[ds]?|using|didn't use|"
    r"did not use|ran|run|called|tried|searched|grepped|queried|loaded|sent|send|filed|"
    r"found (?:this|it|that|these|them) (?:with|via|using|through|by))\b")
METHOD_TERM_RE = re.compile(
    r"field[ _-]?reports?|\bMCP\b|\bXERJ (?:tools?|index(?:es)?|search(?: tools?)?|server)\b|"
    r"\bxerj_[a-z_]+\b|\bToolSearch\b|\bdeferred tools?\b|\bripgrep\b|\brg\b|"
    r"\bgrep(?:ped|ping)?\b|\bGrep tool\b|\bGlob\b|\bfile search(?:es)?\b", re.I)
CITATION_RE = re.compile(r"[\w./-]+\.[A-Za-z0-9]+:\d+")
SENTENCE_SPLIT_RE = re.compile(r"(?<=[.!?])\s+")


def die(msg, code=2):
    print(f"analyze.py: ERROR: {msg}", file=sys.stderr)
    sys.exit(code)


def sha256_bytes(b):
    return hashlib.sha256(b).hexdigest()


def sha256_text(s):
    return sha256_bytes(s.encode("utf-8"))


def sha256_file(path):
    with open(path, "rb") as f:
        return sha256_bytes(f.read())


def write_atomic(path, text):
    tmp = f"{path}.tmp.{os.getpid()}"
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(text)
    os.replace(tmp, path)


def jsonl(records):
    return "".join(json.dumps(r, ensure_ascii=False, sort_keys=True) + "\n" for r in records)


def median(xs):
    xs = [x for x in xs if x is not None]
    return statistics.median(xs) if xs else None


# ----------------------------------------------------------------- inputs

def load_questions(path):
    qs = {}
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            if not line.strip():
                continue
            try:
                d = json.loads(line)
            except json.JSONDecodeError as e:
                die(f"{path}:{n}: not JSON ({e})")
            qid = d.get("id", d.get("qid"))
            text = next((d[k] for k in QUESTION_TEXT_KEYS if d.get(k)), None)
            if not qid or not text:
                die(f"{path}:{n}: needs an id/qid and a question/ask/q/prompt field")
            if qid in qs:
                die(f"{path}:{n}: duplicate question id {qid}")
            qs[qid] = {"record": d, "text": text, "class": d.get("class") or "unclassified",
                       "raw": d.get("prompt_mode") == "raw"}
    return qs


def find_runs(runs_dir):
    runs = []
    for fn in sorted(os.listdir(runs_dir)):
        m = RUN_RE.match(fn)
        path = os.path.join(runs_dir, fn)
        if not m or not os.path.isfile(path):
            continue
        if os.path.getsize(path) == 0:
            continue                      # run.sh treats an empty file as not run
        runs.append((m["arm"], m["qid"], int(m["rep"]), path))
    return runs


# ------------------------------------------------------------ one transcript

def tool_result_size(content):
    """chars of text the model received, images, tool_reference names, other blocks"""
    if content is None:
        return 0, 0, [], 0
    if isinstance(content, str):
        return len(content), 0, [], 0
    if not isinstance(content, list):
        return len(json.dumps(content, ensure_ascii=False)), 0, [], 1
    chars = images = other = 0
    refs = []
    for b in content:
        if not isinstance(b, dict):
            chars += len(str(b))
            continue
        t = b.get("type")
        if t == "text":
            chars += len(b.get("text") or "")
        elif t == "image":
            images += 1
        elif t == "tool_reference":
            refs.append(b.get("tool_name") or b.get("name") or "?")
        else:
            other += 1
            chars += len(json.dumps(b, ensure_ascii=False))
    return chars, images, refs, other


def category(name):
    if name.startswith("mcp__"):
        return "mcp"
    return "grep_type" if name in GREP_TYPE_TOOLS else "other"


def mcp_short(name):
    parts = name.split("__", 2)
    return parts[2] if len(parts) == 3 and parts[0] == "mcp" else name


def outside_corpus(path, corpus):
    if not isinstance(path, str) or not path.strip() or not corpus:
        return None
    p = os.path.expanduser(path.strip())
    if not os.path.isabs(p):
        p = os.path.join(corpus, p)
    p = os.path.normpath(p)
    if p == corpus or p.startswith(corpus.rstrip("/") + "/"):
        return None
    if any(rx.search(p) for rx in ALLOWED_OUTSIDE):
        return None
    return p


def path_candidates(name, inp):
    """(path, heuristic?) pairs a tool call reads from"""
    if not isinstance(inp, dict):
        return []
    if name in ("Read", "Edit", "Write", "MultiEdit", "NotebookEdit"):
        return [(inp.get("file_path") or inp.get("notebook_path"), False)]
    if name in ("Grep", "LS"):
        return [(inp.get("path"), False)]
    if name == "Glob":
        out = [(inp.get("path"), False)]
        pat = inp.get("pattern")
        if isinstance(pat, str) and pat.startswith(("/", "~")):
            out.append((pat.split("*", 1)[0] or "/", False))
        return out
    if name == "Bash":
        cmd = inp.get("command") or ""
        return ([(m, True) for m in BASH_ABS_RE.findall(cmd)] +
                [(m, True) for m in BASH_UP_RE.findall(cmd)])
    return []


def list_cost(model, tok, prices=None):
    p = (LIST_PRICES_PER_MTOK if prices is None else prices).get(model)
    if p is None:
        return None
    return (tok["input"] * p["input"] + tok["cache_creation_5m"] * p["cache_write_5m"] +
            tok["cache_creation_1h"] * p["cache_write_1h"] + tok["cache_read"] * p["cache_read"] +
            tok["output"] * p["output"]) / 1e6


def model_usage_tokens(mu):
    return {"input": int(mu.get("inputTokens") or 0),
            "cache_creation": int(mu.get("cacheCreationInputTokens") or 0),
            "cache_read": int(mu.get("cacheReadInputTokens") or 0),
            "output": int(mu.get("outputTokens") or 0),
            "cache_creation_5m": int(mu.get("cacheCreationEphemeral5mInputTokens") or 0),
            "cache_creation_1h": int(mu.get("cacheCreationEphemeral1hInputTokens") or 0)}


def parse_run(arm, qid, rep, path, runs_dir, logs_dir, question, prices=None, extras=False):
    name = os.path.basename(path)[:-len(".jsonl")]
    events, bad_lines = [], 0
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            s = line.strip()
            if not s:
                continue
            try:
                events.append(json.loads(s))
            except json.JSONDecodeError:
                bad_lines += 1
    init = next((e for e in events if e.get("type") == "system" and e.get("subtype") == "init"), {})
    results = [e for e in events if e.get("type") == "result"]
    res = results[-1] if results else {}
    corpus = os.path.normpath(init["cwd"]) if init.get("cwd") else None

    # assistant messages, deduplicated by id; tool uses by id
    calls, order, tool_uses, tool_order = {}, [], {}, []
    for e in events:
        if e.get("type") != "assistant":
            continue
        m = e.get("message") or {}
        mid = m.get("id") or f"_noid_{len(order)}"
        if mid not in calls:
            calls[mid] = {"side": e.get("parent_tool_use_id") is not None, "model": m.get("model"),
                          "input": 0, "cache_creation": 0, "cache_read": 0, "output": 0, "texts": []}
            order.append(mid)
        c = calls[mid]
        u = m.get("usage") or {}
        for src, dst in (("input_tokens", "input"), ("cache_creation_input_tokens", "cache_creation"),
                         ("cache_read_input_tokens", "cache_read"), ("output_tokens", "output")):
            c[dst] = max(c[dst], int(u.get(src) or 0))
        for b in m.get("content") or []:
            if not isinstance(b, dict):
                continue
            if b.get("type") == "tool_use" and b.get("id") not in tool_uses:
                tool_uses[b.get("id")] = {"name": b.get("name") or "?", "input": b.get("input") or {},
                                          "side": c["side"]}
                tool_order.append(b.get("id"))
            elif b.get("type") == "text" and b.get("text"):
                c["texts"].append(b["text"])

    # tool results
    tres = {}
    for e in events:
        if e.get("type") != "user":
            continue
        content = (e.get("message") or {}).get("content")
        if not isinstance(content, list):
            continue
        for b in content:
            if isinstance(b, dict) and b.get("type") == "tool_result":
                chars, images, refs, other = tool_result_size(b.get("content"))
                tres[b.get("tool_use_id")] = {"chars": chars, "images": images, "refs": refs,
                                              "other_blocks": other, "is_error": bool(b.get("is_error"))}

    # main model and its token counters
    mu_all = res.get("modelUsage") or {}
    main_model = init.get("model")
    if main_model not in mu_all:
        canon = [k for k, v in mu_all.items() if v.get("canonicalModel") == main_model]
        if canon:
            main_model = canon[0]
        elif mu_all:
            main_model = max(mu_all, key=lambda k: mu_all[k].get("outputTokens") or 0)
    ru = res.get("usage") or {}
    if main_model in mu_all:
        tok = model_usage_tokens(mu_all[main_model])
    else:
        cc = ru.get("cache_creation") or {}
        tok = {"input": int(ru.get("input_tokens") or 0),
               "cache_creation": int(ru.get("cache_creation_input_tokens") or 0),
               "cache_read": int(ru.get("cache_read_input_tokens") or 0),
               "output": int(ru.get("output_tokens") or 0),
               "cache_creation_5m": int(cc.get("ephemeral_5m_input_tokens") or 0),
               "cache_creation_1h": int(cc.get("ephemeral_1h_input_tokens") or 0)}
    billed_in = tok["input"] + tok["cache_creation"] + tok["cache_read"]
    billed_out = tok["output"]
    sidecars = {k: {**model_usage_tokens(v), "cost_usd": v.get("costUSD")}
                for k, v in mu_all.items() if k != main_model}

    main_calls = [calls[i] for i in order
                  if not calls[i]["side"] and calls[i]["model"] not in (None, "<synthetic>")]
    ev = {k: sum(c[k] for c in main_calls if c["model"] == main_model)
          for k in ("input", "cache_creation", "cache_read", "output")}
    ru_t = (int(ru.get("input_tokens") or 0), int(ru.get("cache_creation_input_tokens") or 0),
            int(ru.get("cache_read_input_tokens") or 0), int(ru.get("output_tokens") or 0))
    main_t = (tok["input"], tok["cache_creation"], tok["cache_read"], tok["output"])
    all_t = tuple(sum(model_usage_tokens(v)[k] for v in mu_all.values())
                  for k in ("input", "cache_creation", "cache_read", "output"))
    lc = list_cost(main_model, tok, prices)
    mu_cost = (mu_all.get(main_model) or {}).get("costUSD")
    total_cost = res.get("total_cost_usd")
    checks = {
        "has_result_event": bool(res),
        "has_model_usage": main_model in mu_all,
        "events_input_side_equal_result": (ev["input"], ev["cache_creation"], ev["cache_read"])
                                          == main_t[:3],
        "events_output_not_above_result": ev["output"] <= tok["output"],
        "result_usage_equals_model_usage": ru_t in (main_t, all_t),
        "cache_creation_split_sums": tok["cache_creation_5m"] + tok["cache_creation_1h"]
                                     == tok["cache_creation"],
        "list_cost_reproduces_cli": (None if lc is None or mu_cost is None
                                     else abs(lc - mu_cost) <= COST_TOLERANCE_USD),
        "model_costs_sum_to_total": (None if total_cost is None else
                                     abs(sum((v.get("costUSD") or 0) for v in mu_all.values())
                                         - total_cost) <= COST_TOLERANCE_USD),
    }

    # tools
    calls_by_name, chars_by_name = Counter(), Counter()
    calls_by_cat, chars_by_cat = Counter(), Counter()
    tool_errors = results_missing = toolsearch = 0
    loaded, feedback, mutating, network, oob = set(), [], [], [], []
    for tid in tool_order:
        tu = tool_uses[tid]
        nm, inp = tu["name"], tu["input"]
        for cand, heuristic in path_candidates(nm, inp):
            o = outside_corpus(cand, corpus)
            if o:
                oob.append({"tool": nm, "path": cand, "resolved": o, "heuristic": heuristic,
                            **({"command": (inp.get("command") or "")[:300]} if nm == "Bash" else {}),
                            "subagent": tu["side"]})
        if tu["side"]:
            continue
        cat = category(nm)
        calls_by_name[nm] += 1
        calls_by_cat[cat] += 1
        r = tres.get(tid)
        if r is None:
            results_missing += 1
        else:
            chars_by_name[nm] += r["chars"]
            chars_by_cat[cat] += r["chars"]
            tool_errors += r["is_error"]
        if nm == "ToolSearch":
            toolsearch += 1
            if r:
                loaded.update(r["refs"])
        if cat == "mcp":
            short = mcp_short(nm)
            entry = {"tool": nm, "input": json.dumps(inp, ensure_ascii=False)[:300]}
            if FEEDBACK_RE.search(short):
                feedback.append(entry)
            if MUTATING_RE.search(short) and not (
                    "sources" in short and isinstance(inp, dict)
                    and inp.get("action") in READ_ONLY_SOURCE_ACTIONS):
                mutating.append(entry)
            if NETWORK_RE.search(short):
                network.append(entry)

    # surface: the arm's tools and nothing else
    servers = {s.get("name"): s.get("status") for s in init.get("mcp_servers") or []}
    tools = init.get("tools") or []
    if not arm_uses_mcp(arm):   # grep and the CLI arms
        surface_ok = not servers and not any(t.startswith("mcp__") for t in tools)
    else:
        surface_ok = (list(servers) == ["xerj"] and servers["xerj"] == "connected"
                      and any(t.startswith("mcp__xerj__") for t in tools))
    surface_ok = surface_ok and not any(t in ("Agent", "Task") for t in tools)

    # final answer
    if isinstance(res.get("result"), str):
        answer, answer_source = res["result"], "result"
    else:
        last = next((calls[i] for i in reversed(order) if not calls[i]["side"] and calls[i]["texts"]), None)
        answer = "\n".join(last["texts"]) if last else ""
        answer_source = "last_assistant_text" if last else "none"

    # runner metadata and prompt integrity
    meta, prompt_check = None, "no_prompt_file"
    meta_path = os.path.join(logs_dir, f"{name}.meta.json")
    if os.path.isfile(meta_path):
        try:
            with open(meta_path, encoding="utf-8") as f:
                m = json.load(f)
            meta = {k: m.get(k) for k in ("started", "ended", "exit_code", "runner_verdict",
                                          "claude_version", "mcp_config", "mcp_config_sha256",
                                          "prompt_sha256")}
        except (OSError, json.JSONDecodeError):
            meta = {"error": "unreadable meta file"}
    prompt_path = os.path.join(logs_dir, f"{name}.prompt.txt")
    if os.path.isfile(prompt_path):
        with open(prompt_path, encoding="utf-8", errors="replace") as f:
            ptxt = f.read()
        if question["raw"]:
            prompt_check = "ok" if ptxt == question["text"] else "question_changed_since_run"
        else:
            prompt_check = "ok" if ("QUESTION: " + question["text"]) in ptxt else "question_changed_since_run"
        if meta and meta.get("prompt_sha256") and meta["prompt_sha256"] != sha256_text(ptxt):
            prompt_check = "prompt_file_changed_since_run"

    status = (res.get("subagent_stats") or {})
    extra = {}
    if extras or arm in NEW_ARMS:
        cmds = [tool_uses[t]["input"].get("command") for t in tool_order
                if not tool_uses[t]["side"] and tool_uses[t]["name"] == "Bash"
                and isinstance(tool_uses[t]["input"], dict)]
        ncli, fb = xerj_cli_calls(cmds)
        feedback = feedback + [{"tool": "Bash", "input": c} for c in fb]
        extra = {"xerj_use": {"mcp_calls": calls_by_cat.get("mcp", 0), "cli_calls": ncli,
                              "calls": calls_by_cat.get("mcp", 0) + ncli,
                              "used": bool(calls_by_cat.get("mcp", 0) + ncli),
                              "cli_feedback_commands": fb},
                 "hooks": hook_events(os.path.join(logs_dir, f"{name}.hooks.jsonl"))}
    return {**extra,
        "run": name, "file": os.path.relpath(path, runs_dir), "arm": arm, "qid": qid, "rep": rep,
        "class": question["class"], "baseline": question["raw"],
        "claude_code_version": init.get("claude_code_version"), "model": main_model,
        "permission_mode": init.get("permissionMode"), "cwd": init.get("cwd"),
        "mcp_servers": servers, "tools_exposed": len(tools),
        "mcp_tools_exposed": sum(1 for t in tools if t.startswith("mcp__")),
        "plugins": [p.get("name") for p in init.get("plugins") or []],
        "skills": len(init.get("skills") or []), "surface_ok": surface_ok,
        "subtype": res.get("subtype"), "is_error": bool(res.get("is_error")),
        "stop_reason": res.get("stop_reason"), "terminal_reason": res.get("terminal_reason"),
        "num_turns": res.get("num_turns"), "api_calls": len(main_calls),
        "duration_ms": res.get("duration_ms"), "duration_api_ms": res.get("duration_api_ms"),
        "tokens": {**tok, "billed_input": billed_in, "billed_output": billed_out,
                   "billed_total": billed_in + billed_out},
        "events_sum": ev,
        "cost_cache_neutral_usd": round(billed_in * PRICE_IN_PER_MTOK / 1e6
                                        + billed_out * PRICE_OUT_PER_MTOK / 1e6, 7),
        "cost_cli_total_usd": total_cost,
        "cost_list_recomputed_usd": None if lc is None else round(lc, 7),
        "sidecar_models": sidecars,
        "tool_calls": dict(sorted(calls_by_name.items())),
        "tool_calls_total": sum(calls_by_name.values()),
        "tool_calls_by_category": {k: calls_by_cat.get(k, 0) for k in ("grep_type", "mcp", "other")},
        "tool_result_chars": {**{k: chars_by_cat.get(k, 0) for k in ("grep_type", "mcp", "other")},
                              "total": sum(chars_by_cat.values())},
        "tool_result_chars_by_tool": dict(sorted(chars_by_name.items())),
        "tool_errors": tool_errors, "tool_results_missing": results_missing,
        "toolsearch_calls": toolsearch, "toolsearch_loaded": sorted(loaded),
        "subagent_tool_calls": sum(1 for t in tool_order if tool_uses[t]["side"]),
        "subagents_spawned": status.get("spawned", 0),
        "permission_denials": [d.get("tool_name") for d in res.get("permission_denials") or []],
        "api_retries": sum(1 for e in events if e.get("type") == "system" and e.get("subtype") == "api_retry"),
        "feedback_calls": feedback, "mutating_calls": mutating, "network_capable_calls": network,
        "out_of_corpus": oob,
        "answer": answer, "answer_source": answer_source, "answer_chars": len(answer),
        "answer_sha256": sha256_text(answer),
        "reconciliation": checks,
        "reconciled": all(v is not False for v in checks.values()),
        "bad_json_lines": bad_lines, "runner_meta": meta, "prompt_check": prompt_check,
    }


# ------------------------------------------------------------------ blinding

def redact(answer):
    """-> (text, number of redactions). Best effort; the judge is told to ignore method talk.
    First-person process sentences that name a tool and cite nothing are dropped silently
    (a marker would itself hint at the arm). MCP tool names (mcp__*) and autoindex index
    names (ax-<name>) are elided as "[...]" everywhere."""
    n = 0

    def elide(_m):
        nonlocal n
        n += 1
        return "[...]"

    text = re.sub(r"\bmcp__[A-Za-z0-9_]+", elide, answer)
    text = re.sub(r"/home/user/ai/xerj-bench-data/bin/[^/\s]+/xerj\b", elide, text)   # CLI arms
    text = re.sub(r"\bax-[a-z0-9](?:[a-z0-9._-]*[a-z0-9])?", elide, text)
    lines = []
    for line in text.split("\n"):
        kept = []
        for s in SENTENCE_SPLIT_RE.split(line):
            if PROCESS_RE.search(s) and METHOD_TERM_RE.search(s) and not CITATION_RE.search(s):
                n += 1
                continue
            kept.append(s)
        if kept or not line.strip():
            lines.append(" ".join(kept))
    text = re.sub(r"\n{3,}", "\n\n", "\n".join(lines)).strip()
    return text, n


def auto_check(record, answer):
    out = {}
    low = answer.lower()
    if isinstance(record.get("must_match"), list):
        out["must_match_missing"] = [s for s in record["must_match"] if str(s).lower() not in low]
    if isinstance(record.get("must_not_match"), list):
        out["must_not_match_present"] = [s for s in record["must_not_match"] if str(s).lower() in low]
    return out


JUDGE_INSTRUCTIONS = """Blind grading for the rc106 agent-vs-grep benchmark
==============================================

judge_queue.jsonl holds one item per run, in a shuffled order and without the
arm that produced it:
  jid         opaque id; copy it into your verdict
  qid, class  the question id and class
  question    the question as asked
  reference   fields copied from the question record (for example truth_fact,
              truth_file, truth_line, must_match, must_not_match, grader_note)
  auto_check  substring hints from must_match/must_not_match (advisory only)
  answer      the run's final answer. Sentences about which tools were used
              were removed where found, and tool or index names elided as
              "[...]"; ignore any statement about method that remains.

For every item decide whether the answer is correct, using the reference and
its grader_note:
  * correct iff the answer commits to the reference fact the way the
    grader_note requires. Hedging between a right and a wrong value is
    incorrect.
  * "NOT FOUND", an empty answer or an answer to another question is incorrect.
  * judge citations only where the grader_note says so.

Write one JSON object per line to judge_verdicts.jsonl in this directory:
  {"jid": "<jid>", "correct": true, "note": "<optional, one line>"}
Every jid in judge_queue.jsonl needs exactly one verdict. analyze.py refuses
to score while any jid has none, and refuses verdicts for jids that are not in
the current queue (a changed answer gets a new jid).
"""


# ------------------------------------------------------------------- scoring

def group_stats(rs):
    n = len(rs)
    c = sum(1 for r in rs if r["correct"])
    tin = sum(r["tokens"]["billed_input"] for r in rs)
    tout = sum(r["tokens"]["billed_output"] for r in rs)
    cost = sum(r["cost_cache_neutral_usd"] for r in rs)
    cli = sum(r["cost_cli_total_usd"] or 0 for r in rs)
    per = (lambda x: round(x / c, 1)) if c else (lambda x: None)
    return {
        "runs": n, "correct": c, "accuracy": round(c / n, 4) if n else None,
        "median_billed_input": median([r["tokens"]["billed_input"] for r in rs]),
        "median_billed_output": median([r["tokens"]["billed_output"] for r in rs]),
        "median_billed_total": median([r["tokens"]["billed_total"] for r in rs]),
        "median_cost_cache_neutral_usd": median([r["cost_cache_neutral_usd"] for r in rs]),
        "median_num_turns": median([r["num_turns"] for r in rs]),
        "median_api_calls": median([r["api_calls"] for r in rs]),
        "median_tool_calls": median([r["tool_calls_total"] for r in rs]),
        "median_chars_grep_type": median([r["tool_result_chars"]["grep_type"] for r in rs]),
        "median_chars_mcp": median([r["tool_result_chars"]["mcp"] for r in rs]),
        "median_chars_other": median([r["tool_result_chars"]["other"] for r in rs]),
        "sum_billed_input": tin, "sum_billed_output": tout, "sum_billed_total": tin + tout,
        "sum_cost_cache_neutral_usd": round(cost, 6), "sum_cost_cli_usd": round(cli, 6),
        "billed_tokens_per_correct": per(tin + tout),
        "billed_input_per_correct": per(tin), "billed_output_per_correct": per(tout),
        "cost_cache_neutral_per_correct_usd": round(cost / c, 6) if c else None,
        "is_error_runs": sum(1 for r in rs if r["is_error"]),
        "runs_calling_mcp": sum(1 for r in rs if r["tool_calls_by_category"]["mcp"]),
        "toolsearch_calls": sum(r["toolsearch_calls"] for r in rs),
        "feedback_calls": sum(len(r["feedback_calls"]) for r in rs),
        "mutating_calls": sum(len(r["mutating_calls"]) for r in rs),
        "network_capable_calls": sum(len(r["network_capable_calls"]) for r in rs),
        "runs_out_of_corpus": sum(1 for r in rs if r["out_of_corpus"]),
        "permission_denials": sum(len(r["permission_denials"]) for r in rs),
        "api_retries": sum(r["api_retries"] for r in rs),
    }


def fmt_int(x):
    return "-" if x is None else f"{x:,.0f}"


def fmt_usd(x):
    return "-" if x is None else f"${x:.4f}"


def fmt_acc(s):
    return f"{s['correct']}/{s['runs']} ({100 * s['accuracy']:.0f}%)" if s["runs"] else "-"


def table(rows, header):
    out = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    out += ["| " + " | ".join(str(c) for c in row) + " |" for row in rows]
    return "\n".join(out)


def stats_row(label, s):
    return [label, fmt_acc(s), fmt_int(s["median_billed_input"]), fmt_int(s["median_billed_output"]),
            fmt_usd(s["median_cost_cache_neutral_usd"]), s["median_num_turns"], s["median_tool_calls"],
            fmt_int(s["median_chars_grep_type"]), fmt_int(s["median_chars_mcp"]),
            fmt_int(s["billed_tokens_per_correct"]), fmt_usd(s["cost_cache_neutral_per_correct_usd"])]


STATS_HEADER = ["arm", "correct", "median billed in", "median out", "median cost",
                "median turns", "median tool calls", "median grep-type chars",
                "median MCP chars", "billed tokens / correct", "cost / correct"]


# ---------------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("runs_dir", nargs="?", default=os.path.join(BENCH, "runs"))
    ap.add_argument("--questions")
    ap.add_argument("--logs")
    ap.add_argument("--out")
    ap.add_argument("--allow-unreconciled", action="store_true")
    ap.add_argument("--suite-file", action="append", default=[], metavar="SUITE=PATH",
                    help="multi-suite mode: override a suite file (qa, corp_qa, memory, code_edit)")
    ap.add_argument("--multi", action="store_true",
                    help="use the AGENT x ARM x SUITE analysis even when RUNS_DIR has no suite subdirectory")
    a = ap.parse_args()

    runs_dir = os.path.realpath(a.runs_dir)
    if not os.path.isdir(runs_dir):
        die(f"runs dir {runs_dir} not found")
    if a.multi or any(os.path.isdir(os.path.join(runs_dir, x)) for x in SUITES):
        return main_multi(a, runs_dir)
    default_layout = runs_dir == os.path.realpath(os.path.join(BENCH, "runs"))
    out = os.path.realpath(a.out or (BENCH if default_layout else os.path.join(runs_dir, "analysis")))
    logs = os.path.realpath(a.logs or (os.path.join(BENCH, "logs") if default_layout
                                       else os.path.join(runs_dir, "logs")))
    if a.questions:
        qpath = os.path.realpath(a.questions)
    else:
        local = sorted(f for f in os.listdir(runs_dir) if f.startswith("questions") and f.endswith(".jsonl"))
        qpath = (os.path.join(runs_dir, local[0]) if not default_layout and len(local) == 1
                 else os.path.join(BENCH, "questions.jsonl"))
    if not os.path.isfile(qpath):
        die(f"questions file {qpath} not found (use --questions)")
    questions = load_questions(qpath)
    os.makedirs(out, exist_ok=True)

    found = find_runs(runs_dir)
    if not found:
        die(f"no <arm>__<qid>__r<rep>.jsonl transcripts in {runs_dir}")
    unknown = sorted({q for _, q, _, _ in found if q not in questions})
    if unknown:
        die(f"runs for question ids not in {qpath}: {', '.join(unknown)}")
    runs = [parse_run(arm, qid, rep, p, runs_dir, logs, questions[qid]) for arm, qid, rep, p in found]
    arms = sorted({r["arm"] for r in runs}, key=lambda x: (x != "grep", x))

    failed_dir = os.path.join(runs_dir, "failed")
    failed = sorted(os.listdir(failed_dir)) if os.path.isdir(failed_dir) else []
    partial_dir = os.path.join(runs_dir, ".partial")
    partial = sorted(os.listdir(partial_dir)) if os.path.isdir(partial_dir) else []

    write_atomic(os.path.join(out, "ledger.jsonl"), jsonl(runs))

    # ---- blind judge queue
    key_path = os.path.join(out, "judge_key.json")
    salt = None
    if os.path.isfile(key_path):
        try:
            with open(key_path, encoding="utf-8") as f:
                salt = json.load(f).get("salt")
        except (OSError, json.JSONDecodeError):
            salt = None
    salt = salt or secrets.token_hex(16)
    items, key_items, review = [], {}, []
    for r in runs:
        q = questions[r["qid"]]
        jid = sha256_text(f"{salt}|{r['arm']}|{r['qid']}|{r['rep']}|{r['answer_sha256']}")[:16]
        red, nred = redact(r["answer"])
        ac_seen, ac_raw = auto_check(q["record"], red), auto_check(q["record"], r["answer"])
        if ac_seen != ac_raw:
            review.append(jid)
        reference = {k: v for k, v in q["record"].items() if k not in NOT_REFERENCE_KEYS}
        items.append({"jid": jid, "qid": r["qid"], "class": q["class"], "question": q["text"],
                      "reference": reference, **({"auto_check": ac_seen} if ac_seen else {}),
                      "answer": red})
        key_items[jid] = {"arm": r["arm"], "qid": r["qid"], "rep": r["rep"], "file": r["file"],
                          "answer_sha256": r["answer_sha256"], "redactions": nred,
                          "redaction_changed_auto_check": ac_seen != ac_raw}
        r["jid"] = jid
    items.sort(key=lambda d: d["jid"])
    random.Random(SHUFFLE_SEED).shuffle(items)
    write_atomic(os.path.join(out, "judge_queue.jsonl"), jsonl(items))
    write_atomic(key_path, json.dumps({
        "note": "jid -> run. Do not show this file to the judge.",
        "salt": salt, "shuffle_seed": SHUFFLE_SEED, "runs_dir": runs_dir, "questions": qpath,
        "items": dict(sorted(key_items.items()))}, indent=1, sort_keys=True) + "\n")
    write_atomic(os.path.join(out, "judge_instructions.txt"), JUDGE_INSTRUCTIONS)

    print(f"runs: {len(runs)} kept in {runs_dir} (arms: {', '.join(arms)}); "
          f"failed/quarantined: {len(failed)}; in progress (.partial): {len(partial)}")
    for r in runs:
        print(f"  {r['run']:<40} {r['subtype'] or '?':<22} in={r['tokens']['billed_input']:>8,} "
              f"out={r['tokens']['billed_output']:>6,} cost5/25=${r['cost_cache_neutral_usd']:.4f} "
              f"cli=${(r['cost_cli_total_usd'] or 0):.4f} turns={r['num_turns']} "
              f"tools={r['tool_calls_total']} reconciled={r['reconciled']} surface_ok={r['surface_ok']}")
    print(f"wrote {out}/ledger.jsonl, judge_queue.jsonl ({len(items)} items), judge_key.json, "
          f"judge_instructions.txt")
    if review:
        print(f"note: redaction changed the advisory auto_check for {len(review)} item(s): "
              f"{', '.join(review[:10])} (review those answers by hand)")

    # ---- scoring
    vpath = os.path.join(out, "judge_verdicts.jsonl")
    if not os.path.isfile(vpath):
        print(f"no {vpath} yet: grade judge_queue.jsonl first; results are not written")
        return 0

    def refuse(msg):
        for fn in ("results.json", "results.md"):
            p = os.path.join(out, fn)
            if os.path.isfile(p):
                os.replace(p, p + ".stale")
                print(f"renamed {p} -> {p}.stale", file=sys.stderr)
        die(f"refusing to score: {msg}", code=3)

    verdicts, problems = {}, []
    with open(vpath, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            if not line.strip():
                continue
            try:
                d = json.loads(line)
            except json.JSONDecodeError:
                problems.append(f"line {n}: not JSON")
                continue
            jid, ok = d.get("jid"), d.get("correct")
            if not isinstance(jid, str) or not isinstance(ok, bool):
                problems.append(f"line {n}: needs a string jid and a boolean correct")
            elif jid in verdicts and verdicts[jid] != ok:
                problems.append(f"line {n}: conflicting verdicts for {jid}")
            else:
                verdicts[jid] = ok
    if problems:
        refuse(f"{vpath}: " + "; ".join(problems[:10]))
    stale = sorted(set(verdicts) - set(key_items))
    if stale:
        refuse(f"{len(stale)} verdict(s) name jids that are not in the current queue "
               f"(answer changed or run removed): {', '.join(stale[:10])}")
    ungraded = sorted(set(key_items) - set(verdicts))
    if ungraded:
        refuse(f"{len(ungraded)} of {len(key_items)} runs have no verdict "
               f"(first: {', '.join(ungraded[:10])}); grade every judge_queue.jsonl item")
    wrong_surface = [r["run"] for r in runs if not r["surface_ok"]]
    if wrong_surface:
        refuse(f"wrong tool surface for the arm in {', '.join(wrong_surface)}; move those "
               f"transcripts to {failed_dir}/ and rerun them")
    unreconciled = [r["run"] for r in runs if not r["reconciled"]]
    if unreconciled and not a.allow_unreconciled:
        refuse(f"token reconciliation failed for {', '.join(unreconciled)} (see reconciliation in "
               f"ledger.jsonl); --allow-unreconciled scores anyway and says so in the results")
    for r in runs:
        r["correct"] = verdicts[r["jid"]]

    scored = [r for r in runs if not r["baseline"]]
    cells = {arm: {(r["qid"], r["rep"]) for r in runs if r["arm"] == arm} for arm in arms}
    every = set().union(*cells.values())
    missing = {arm: sorted(f"{q}__r{p}" for q, p in every - cells[arm]) for arm in arms}
    complete = not any(missing.values())
    classes = sorted({r["class"] for r in runs})
    qids = sorted({r["qid"] for r in runs})

    res = {
        "generated": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "inputs": {"runs_dir": runs_dir, "questions": qpath, "questions_sha256": sha256_file(qpath),
                   "verdicts": vpath, "verdicts_sha256": sha256_file(vpath),
                   "judge_key_sha256": sha256_file(key_path)},
        "prices": {"cache_neutral_usd_per_mtok": {"billed_input": PRICE_IN_PER_MTOK,
                                                  "output": PRICE_OUT_PER_MTOK},
                   "list_usd_per_mtok_for_cli_check": LIST_PRICES_PER_MTOK,
                   "billed_input_definition": "input_tokens + cache_creation_input_tokens + "
                                              "cache_read_input_tokens (main model, result.modelUsage)"},
        "overall_excludes_baselines": sorted({r["qid"] for r in runs if r["baseline"]}),
        "matrix": {"complete": complete, "missing_cells": missing,
                   "failed_quarantined": failed, "in_progress": partial},
        "reconciliation": {"runs": len(runs), "reconciled": len(runs) - len(unreconciled),
                           "unreconciled": unreconciled,
                           "scored_despite_unreconciled": bool(unreconciled)},
        "surface": {arm: {
            "claude_code_versions": dict(Counter(str(r["claude_code_version"]) for r in runs if r["arm"] == arm)),
            "tools_exposed": dict(Counter(str(r["tools_exposed"]) for r in runs if r["arm"] == arm)),
            "mcp_tools_exposed": dict(Counter(str(r["mcp_tools_exposed"]) for r in runs if r["arm"] == arm)),
            "plugin_sets": dict(Counter(",".join(r["plugins"]) for r in runs if r["arm"] == arm))}
            for arm in arms},
        "arms": {arm: group_stats([r for r in scored if r["arm"] == arm]) for arm in arms},
        "classes": {c: {arm: group_stats([r for r in runs if r["class"] == c and r["arm"] == arm])
                        for arm in arms} for c in classes},
        "questions": {q: {arm: group_stats([r for r in runs if r["qid"] == q and r["arm"] == arm])
                          for arm in arms} for q in qids},
        "runs": [{k: v for k, v in r.items() if k != "events_sum"} for r in runs],
    }
    write_atomic(os.path.join(out, "results.json"), json.dumps(res, indent=1, ensure_ascii=False) + "\n")

    md = [f"# rc106 agent-vs-grep results: {os.path.basename(runs_dir)}", "",
          f"Generated {res['generated']} by analyze.py from {len(runs)} kept runs in `{runs_dir}`, "
          f"graded blind in `{vpath}`.", "",
          f"* Cost is cache-neutral: billed input x ${PRICE_IN_PER_MTOK:.2f}/Mtok + output x "
          f"${PRICE_OUT_PER_MTOK:.2f}/Mtok, every input token priced alike, cached or not. Billed "
          f"input = input + cache-creation + cache-read tokens of the main model "
          f"(result.modelUsage). Claude Opus 5.5 list prices are $4/$20 per Mtok (cache write "
          f"5m $5, 1h $8, read $0.20); the CLI's own list-price cost is kept per run in "
          f"results.json for reference.",
          "* Tokens and cost per correct answer = everything the arm spent on the group "
          "(wrong and capped runs included) / its correct answers.",
          "* Grep-type chars = text returned to the model by Grep, Glob, Read and Bash; MCP chars = "
          "text returned by mcp__* tools.",
          f"* Matrix: {'complete' if complete else 'INCOMPLETE: ' + json.dumps(missing)}. "
          f"Quarantined failures: {len(failed)}. In progress: {len(partial)}.",
          f"* Token reconciliation: {len(runs) - len(unreconciled)}/{len(runs)} runs"
          + (f" (SCORED DESPITE FAILURES: {', '.join(unreconciled)})" if unreconciled else "") + ".",
          ]
    for arm in arms:
        sf = res["surface"][arm]
        md.append(f"* Surface {arm}: Claude Code {', '.join(f'{k} x{v}' for k, v in sf['claude_code_versions'].items())}; "
                  f"tools exposed {', '.join(f'{k} x{v}' for k, v in sf['tools_exposed'].items())} "
                  f"(MCP {', '.join(f'{k} x{v}' for k, v in sf['mcp_tools_exposed'].items())}); "
                  f"built-in plugin sets: " + "; ".join(f"[{k or 'none'}] x{v}" for k, v in sf["plugin_sets"].items()))
    if res["overall_excludes_baselines"]:
        md.append(f"* Overall excludes raw-prompt baselines: {', '.join(res['overall_excludes_baselines'])} "
                  f"(see their class row).")
    md += ["", "## Overall", "", table([stats_row(arm, res["arms"][arm]) for arm in arms], STATS_HEADER)]
    md += ["", "## By class"]
    for c in classes:
        md += ["", f"### {c}", "",
               table([stats_row(arm, res["classes"][c][arm]) for arm in arms if res["classes"][c][arm]["runs"]],
                     STATS_HEADER)]
    md += ["", "## By question", "",
           table([[q, questions[q]["class"], arm, fmt_acc(s), fmt_int(s["median_billed_total"]),
                   fmt_usd(s["median_cost_cache_neutral_usd"]), s["median_num_turns"], s["median_tool_calls"]]
                  for q in qids for arm in arms for s in [res["questions"][q][arm]] if s["runs"]],
                 ["qid", "class", "arm", "correct", "median billed tokens", "median cost",
                  "median turns", "median tool calls"])]
    md += ["", "## Flags", ""]
    flag_lines = []
    for r in runs:
        f = []
        if r["out_of_corpus"]:
            f.append("paths outside the corpus: " + ", ".join(
                f"{o['tool']} {o['path']}{' (heuristic)' if o['heuristic'] else ''}" for o in r["out_of_corpus"]))
        if r["feedback_calls"]:
            f.append(f"feedback calls: {len(r['feedback_calls'])}")
        if r["mutating_calls"]:
            f.append("state-changing MCP calls: " + ", ".join(m["tool"] for m in r["mutating_calls"]))
        if r["network_capable_calls"]:
            f.append("network-capable MCP calls: " + ", ".join(m["tool"] for m in r["network_capable_calls"]))
        if r["permission_denials"]:
            f.append("permission denials: " + ", ".join(map(str, r["permission_denials"])))
        if r["api_retries"]:
            f.append(f"API retries: {r['api_retries']}")
        if r["sidecar_models"]:
            f.append("sidecar models: " + ", ".join(r["sidecar_models"]))
        if r["is_error"]:
            f.append(f"is_error ({r['subtype']})")
        if r["prompt_check"] != "ok":
            f.append(f"prompt check: {r['prompt_check']}")
        if r["tool_results_missing"]:
            f.append(f"tool calls without a result: {r['tool_results_missing']}")
        if f:
            flag_lines.append(f"* {r['run']}: " + "; ".join(f))
    md += flag_lines or ["None."]
    write_atomic(os.path.join(out, "results.md"), "\n".join(md) + "\n")
    print(f"wrote {out}/results.json and results.md ({len(runs)} runs graded)")
    return 0


# ===================================================================== multi
# AGENT x ARM x SUITE analysis. Used when RUNS_DIR has a suite subdirectory
# (qa/, corp_qa/, memory/, code_edit/) or with --multi. A RUNS_DIR without one is
# analysed by main() above exactly as before (byte-identical outputs).
#
# Layout read: RUNS_DIR/<arm>__<qid>__r<rep>.jsonl = agent claude-opus, suite qa
# (logs in LOGS_DIR); RUNS_DIR/<suite>/<agent>__<arm>__<qid>__r<rep>.jsonl (logs in
# LOGS_DIR/<suite>). memory: <run>.jsonl is session B, <run>.sessA.jsonl and
# <run>.sessD.jsonl the earlier sessions (their tokens and tool calls are added).
# code_edit: <run>.grade.json ({"pass": bool, ...}) decides correctness.
# code_edit2 likewise; ref_code: grade.json for kind ref_port, judge verdicts for ref_qa.
# Arms/suites added 2026-12-08 (NEW_ARMS, NEW_SUITES): their runs also carry xerj_use (MCP calls
# plus Bash/shell commands running the xerj binary) and hooks (<logs>/<run>.hooks.jsonl, the
# hook metrics log run.sh gives each hook-arm run); cells with such runs get xerj-use/hook
# keys, and results.md a "XERJ use and hook events" section. Base arms in base suites: unchanged.
#
# TOKEN ACCOUNTING
# * claude-*: as above (result.modelUsage of the main model, per session).
# * opencode-*: from the `step_finish` events of `opencode run --format json`. In
#   opencode 2.4.3 (source read from the binary: Cq = {input: nonCachedInputTokens,
#   output: visibleOutputTokens = outputTokens - reasoningTokens, reasoning, cache:
#   {read, write}}) the step fields are disjoint, so
#     billed input  = tokens.input + tokens.cache.read + tokens.cache.write
#     billed output = tokens.output + tokens.reasoning
#   Absent fields are counted as absent (token_fields_missing), never imputed.
#   Reconciled against the session totals opencode stored (run.sh saves
#   GET /api/session/<id> as <run>.oc_session.json after the run); a mismatch means
#   a model call outside the event stream (e.g. title generation).
#   opencode free models cost $0 (step cost fields are checked to be 0).
# * Cost = list price per model (PRICES_BY_MODEL), applied to the cache breakdown
#   ("cost_list_usd", for Claude the CLI's own costUSD recomputed) and cache-neutral
#   ("cost_cn_list_usd" = billed input x input price + billed output x output price).

SUITES = ("qa", "corp_qa", "memory", "code_edit", "code_edit2", "ref_code")
AGENT_ORDER = ("claude-opus", "claude-sonnet", "claude-haiku", "opencode-deepseek", "opencode-nemotron")
ARM_ORDER = ("grep", "xerj-rc105", "xerj-rc106", "xerj-rc105-first", "xerj-rc106-first", *NEW_ARMS)
RUN4_RE = re.compile(r"^(?P<agent>[a-z0-9-]+)__(?P<arm>[a-z0-9-]+)__(?P<qid>.+?)__r(?P<rep>[0-9]+)\.jsonl$")
SUITE_DEFAULT_FILES = {"qa": "questions.jsonl", "corp_qa": "corp/questions_corp.jsonl",
                       "memory": "corp/memory_scenarios.jsonl", "code_edit": "code_edit/tasks.jsonl",
                       "code_edit2": "code_edit2/tasks.jsonl", "ref_code": "ref_code/tasks.jsonl"}


def graded(suite, qobj):
    """True: a grader's pass decides (code_edit, code_edit2, ref_code ref_port); False: judged"""
    return suite in ("code_edit", "code_edit2") or (suite == "ref_code"
                                                    and qobj["record"].get("kind") == "ref_port")
# USD per Mtok. Source: the claude-api skill model table (cached 2026-11-03) and its
# model sections, read 2026-12-08: Opus 5.5 $4/$20, cache read $0.20 (cache writes
# $5 5m / $8 1h, reproduced against the CLI's costUSD on the 2026-12-08 runs);
# Sonnet 5.5 $2/$10, cache read $0.10; Haiku 5.5 $0.10/$0.50 for prompts up to 100K
# tokens ($0.50/$2.50 beyond, NOT modelled). Entries marked "assumed" carry cache
# prices not stated in that source (cache write 1.25x / 2x input, Haiku cache read
# 0.1x input): their CLI-cost check is reported as price_check, not as a token
# reconciliation failure, and results label them.
PRICES_BY_MODEL = {
    "claude-opus-5-5": {"input": 4.00, "cache_write_5m": 5.00, "cache_write_1h": 8.00,
                        "cache_read": 0.20, "output": 20.00, "assumed": []},
    "claude-sonnet-5-5": {"input": 2.00, "cache_write_5m": 2.50, "cache_write_1h": 4.00,
                          "cache_read": 0.10, "output": 10.00,
                          "assumed": ["cache_write_5m", "cache_write_1h"]},
    "claude-haiku-5-5": {"input": 0.10, "cache_write_5m": 0.125, "cache_write_1h": 0.20,
                         "cache_read": 0.01, "output": 0.50,
                         "assumed": ["cache_write_5m", "cache_write_1h", "cache_read"]},
}
FREE_MODEL_RE = re.compile(r"^opencode/.*-free$")
OC_GREP_TYPE = {"read", "glob", "grep", "list", "shell", "bash"}
OC_TO_CLAUDE = {"read": "Read", "glob": "Glob", "grep": "Grep", "list": "LS", "shell": "Bash",
                "bash": "Bash", "edit": "Edit", "write": "Write", "patch": "Edit"}


def price_entry(model):
    if not model:
        return None
    if model in PRICES_BY_MODEL:
        return PRICES_BY_MODEL[model]
    for k, v in PRICES_BY_MODEL.items():      # dated variants, e.g. claude-haiku-5-5-2026...
        if model.startswith(k):
            return v
    return None


def load_suite(suite, path):
    """-> {qid: {"record", "text", "class", "raw", "questions"(memory)}}"""
    qs = {}
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            if not line.strip():
                continue
            try:
                d = json.loads(line)
            except json.JSONDecodeError as e:
                die(f"{path}:{n}: not JSON ({e})")
            qid = d.get("id", d.get("qid"))
            if not qid:
                die(f"{path}:{n}: needs an id")
            if suite in ("qa", "corp_qa") or (suite == "ref_code" and d.get("kind") == "ref_qa"):
                text = next((d[k] for k in QUESTION_TEXT_KEYS if d.get(k)), None)
            elif suite == "memory":
                text = d.get("session_a_prompt")
            else:
                text = d.get("task")
            if not text:
                die(f"{path}:{n}: no question/prompt/task text")
            qs[qid] = {"record": d, "text": text, "class": d.get("class") or suite,
                       "raw": d.get("prompt_mode") == "raw",
                       "questions": d.get("session_b_questions") or []}
    return qs


def find_runs_multi(runs_dir):
    out = []
    for fn in sorted(os.listdir(runs_dir)):
        m = RUN_RE.match(fn)
        p = os.path.join(runs_dir, fn)
        if m and os.path.isfile(p) and os.path.getsize(p) > 0:
            out.append(("claude-opus", "qa", m["arm"], m["qid"], int(m["rep"]), p, ""))
    for suite in SUITES:
        d = os.path.join(runs_dir, suite)
        if not os.path.isdir(d):
            continue
        for fn in sorted(os.listdir(d)):
            m = RUN4_RE.match(fn)
            p = os.path.join(d, fn)
            if m and os.path.isfile(p) and os.path.getsize(p) > 0:
                if m["agent"] == "claude-opus" and suite == "qa":
                    die(f"{p}: claude-opus/qa runs belong in RUNS_DIR/<arm>__<qid>__r<rep>.jsonl")
                out.append((m["agent"], suite, m["arm"], m["qid"], int(m["rep"]), p, suite))
    return out


def read_events(path):
    events, bad = [], 0
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            t = line.strip()
            if not t:
                continue
            try:
                events.append(json.loads(t))
            except json.JSONDecodeError:
                bad += 1
    return events, bad


def parse_oc_run(arm, path, logs_dir, name, extras=False):
    events, bad = read_events(path)
    steps = [e for e in events if e.get("type") == "step_finish"]
    starts = [e for e in events if e.get("type") == "step_start"]
    errors = [e for e in events if e.get("type") == "error"]
    tok = {"input": 0, "output": 0, "reasoning": 0, "cache_read": 0, "cache_write": 0}
    missing, cost = Counter(), 0.0
    for e in steps:
        t = (e.get("part") or {}).get("tokens")
        if not isinstance(t, dict):
            missing["tokens"] += 1
            continue
        for k in ("input", "output", "reasoning"):
            if isinstance(t.get(k), (int, float)):
                tok[k] += int(t[k])
            else:
                missing[k] += 1
        c = t.get("cache")
        for k in ("read", "write"):
            if isinstance(c, dict) and isinstance(c.get(k), (int, float)):
                tok["cache_" + k] += int(c[k])
            else:
                missing["cache." + k] += 1
        pc = (e.get("part") or {}).get("cost")
        if isinstance(pc, (int, float)):
            cost += pc
        else:
            missing["cost"] += 1
    billed_in = tok["input"] + tok["cache_read"] + tok["cache_write"]
    billed_out = tok["output"] + tok["reasoning"]
    sid = next((e.get("sessionID") for e in events if e.get("sessionID")), None)

    # tools
    calls_by_name, chars_by_name, calls_by_cat, chars_by_cat = Counter(), Counter(), Counter(), Counter()
    tool_errors = unfinished = 0
    feedback, mutating, network, oob, denials = [], [], [], [], []
    tool_parts = [e.get("part") or {} for e in events if e.get("type") == "tool_use"]
    corpus = None
    meta = None
    mp = os.path.join(logs_dir, f"{name}.meta.json")
    if os.path.isfile(mp):
        try:
            meta = json.load(open(mp, encoding="utf-8"))
            corpus = os.path.normpath(meta["cwd"]) if meta.get("cwd") else None
        except (OSError, json.JSONDecodeError, KeyError):
            meta = {"error": "unreadable meta file"}
    for p in tool_parts:
        nm = p.get("tool") or "?"
        st = p.get("state") or {}
        inp = st.get("input") or {}
        mcp = nm.startswith("xerj_")
        cat = "mcp" if mcp else ("grep_type" if nm in OC_GREP_TYPE else "other")
        calls_by_name[nm] += 1
        calls_by_cat[cat] += 1
        status = st.get("status")
        if status == "completed":
            n = len(st.get("output") or "")
        elif status == "error":
            n = len(st.get("error") or "")
            tool_errors += 1
            if "permission denied" in (st.get("error") or "").lower():
                denials.append(nm)
        else:
            n = 0
            unfinished += 1
        chars_by_name[nm] += n
        chars_by_cat[cat] += n
        cn = OC_TO_CLAUDE.get(nm)
        if cn and isinstance(inp, dict):
            ci = {"file_path": inp.get("path") or inp.get("filePath") or inp.get("file_path"),
                  "path": inp.get("path"), "pattern": inp.get("pattern"), "command": inp.get("command")}
            for cand, heur in path_candidates(cn, ci):
                o = outside_corpus(cand, corpus)
                if o:
                    oob.append({"tool": nm, "path": cand, "resolved": o, "heuristic": heur,
                                **({"command": (inp.get("command") or "")[:300]} if cn == "Bash" else {}),
                                "subagent": False})
        if mcp:
            short = nm[len("xerj_"):]
            entry = {"tool": nm, "input": json.dumps(inp, ensure_ascii=False)[:300]}
            if FEEDBACK_RE.search(short):
                feedback.append(entry)
            if MUTATING_RE.search(short) and not ("sources" in short and isinstance(inp, dict)
                                                  and inp.get("action") in READ_ONLY_SOURCE_ACTIONS):
                mutating.append(entry)
            if NETWORK_RE.search(short):
                network.append(entry)

    extra = {}
    if extras or arm in NEW_ARMS:
        cmds = [((p.get("state") or {}).get("input") or {}).get("command") for p in tool_parts
                if (p.get("tool") or "") in ("shell", "bash")
                and isinstance((p.get("state") or {}).get("input"), dict)]
        ncli, fb = xerj_cli_calls(cmds)
        feedback = feedback + [{"tool": "shell", "input": c} for c in fb]
        extra = {"xerj_use": {"mcp_calls": calls_by_cat.get("mcp", 0), "cli_calls": ncli,
                              "calls": calls_by_cat.get("mcp", 0) + ncli,
                              "used": bool(calls_by_cat.get("mcp", 0) + ncli),
                              "cli_feedback_commands": fb},
                 "hooks": None}   # hooks are Claude Code only

    # final answer: the text parts of the message of the last step
    last_mid = (steps[-1].get("part") or {}).get("messageID") if steps else None
    texts = [(e.get("part") or {}).get("text") or "" for e in events
             if e.get("type") == "text" and (e.get("part") or {}).get("messageID") == last_mid]
    answer = "\n".join(t for t in texts if t)
    if not answer:
        alltexts = [(e.get("part") or {}).get("text") or "" for e in events if e.get("type") == "text"]
        answer = alltexts[-1] if alltexts else ""
        src = "last_text_event" if alltexts else "none"
    else:
        src = "last_step_text"

    # session totals saved by run.sh
    sess, sess_tok = None, None
    sp = os.path.join(logs_dir, f"{name}.oc_session.json")
    if os.path.isfile(sp):
        try:
            sess = (json.load(open(sp, encoding="utf-8")) or {}).get("data")
            t = (sess or {}).get("tokens") or {}
            c = t.get("cache") or {}
            sess_tok = {"input": t.get("input"), "output": t.get("output"), "reasoning": t.get("reasoning"),
                        "cache_read": c.get("read"), "cache_write": c.get("write")}
        except (OSError, json.JSONDecodeError):
            sess = None
    ts = [e.get("timestamp") for e in events if isinstance(e.get("timestamp"), (int, float))]
    model = (sess or {}).get("model") or {}
    model_id = (f"{model.get('providerID')}/{model.get('id')}" if model.get("id")
                else (meta or {}).get("model"))
    free = bool(model_id and FREE_MODEL_RE.match(model_id))
    checks = {
        "has_step_finish": bool(steps),
        "steps_balanced": len(starts) == len(steps),
        "all_tool_calls_finished": unfinished == 0,
        "token_fields_present": not missing,
        "session_totals_equal_steps": (None if sess_tok is None else sess_tok == tok),
        "session_id_matches": (None if sess is None else sess.get("id") == sid),
        "free_model_cost_zero": (None if not free else cost == 0 and (sess or {}).get("cost", 0) == 0),
    }
    return {**extra,
        "events": len(events), "bad_json_lines": bad, "session_id": sid, "model": model_id,
        "tokens": {**tok, "billed_input": billed_in, "billed_output": billed_out,
                   "billed_total": billed_in + billed_out},
        "token_fields_missing": dict(missing), "session_tokens": sess_tok,
        "session_outcome": (sess or {}).get("outcome"), "session_title": (sess or {}).get("title"),
        "opencode_reported_cost_usd": cost,
        "subtype": str((steps[-1].get("part") or {}).get("reason")) if steps else None,
        "is_error": bool(errors), "error_events": [e.get("error") for e in errors][:5],
        "num_turns": len(steps), "api_calls": len(steps),
        "duration_ms": (max(ts) - min(ts)) if ts else None,
        "tool_calls": dict(sorted(calls_by_name.items())), "tool_calls_total": sum(calls_by_name.values()),
        "tool_calls_by_category": {k: calls_by_cat.get(k, 0) for k in ("grep_type", "mcp", "other")},
        "tool_result_chars": {**{k: chars_by_cat.get(k, 0) for k in ("grep_type", "mcp", "other")},
                              "total": sum(chars_by_cat.values())},
        "tool_result_chars_by_tool": dict(sorted(chars_by_name.items())),
        "tool_errors": tool_errors, "tool_results_missing": unfinished,
        "permission_denials": denials, "feedback_calls": feedback, "mutating_calls": mutating,
        "network_capable_calls": network, "out_of_corpus": oob,
        # opencode prints no init event: the tool surface is checked per invocation by
        # run.sh's preflight (logs/preflight-opencode-mcp-<arm>.json); here only that a
        # grep run never called an MCP tool
        "surface_ok": not (not arm_uses_mcp(arm) and calls_by_cat.get("mcp")),
        "answer": answer, "answer_source": src, "reconciliation": checks,
        "reconciled": all(v is not False for v in checks.values()), "runner_meta": meta,
    }


def parse_claude_session(arm, qid, rep, path, runs_dir, logs_dir, qobj, extras=False):
    r = parse_run(arm, qid, rep, path, runs_dir, logs_dir, qobj, prices=PRICES_BY_MODEL, extras=extras)
    pe = price_entry(r["model"])
    rc = r["reconciliation"]
    r["price_check"] = None
    if pe is not None:
        lc = list_cost(r["model"], r["tokens"], {r["model"]: pe})
        r["cost_list_usd"] = round(lc, 7)
        cli = (r["sidecar_models"] and None) or r["cost_cli_total_usd"]
        if pe["assumed"]:
            r["price_check"] = rc.pop("list_cost_reproduces_cli", None)
            r["reconciled"] = all(v is not False for v in rc.values())
        r["cost_cn_list_usd"] = round((r["tokens"]["billed_input"] * pe["input"]
                                       + r["tokens"]["billed_output"] * pe["output"]) / 1e6, 7)
    else:
        r["cost_list_usd"] = r["cost_cn_list_usd"] = None
    return r


def combine_sessions(parts):
    """memory: sum D, A, B sessions; the answer and flags of B, checks of all"""
    b = dict(parts[-1])
    if len(parts) == 1:
        return b
    tk = {}
    for k in parts[-1]["tokens"]:
        tk[k] = sum((p["tokens"].get(k) or 0) for p in parts)
    b["tokens"] = tk
    for k in ("num_turns", "api_calls", "tool_calls_total", "tool_errors", "tool_results_missing",
              "duration_ms"):
        b[k] = sum((p.get(k) or 0) for p in parts)
    for k in ("cost_list_usd", "cost_cn_list_usd", "cost_cli_total_usd", "cost_cache_neutral_usd",
              "opencode_reported_cost_usd"):
        if k in b:
            vals = [p.get(k) for p in parts]
            b[k] = None if any(v is None for v in vals) else round(sum(vals), 7)
    for k in ("tool_calls", "tool_result_chars_by_tool", "tool_calls_by_category", "tool_result_chars"):
        c = Counter()
        for p in parts:
            c.update(p.get(k) or {})
        b[k] = dict(sorted(c.items()))
    for k in ("permission_denials", "feedback_calls", "mutating_calls", "network_capable_calls",
              "out_of_corpus"):
        b[k] = [x for p in parts for x in (p.get(k) or [])]
    b["surface_ok"] = all(p["surface_ok"] for p in parts)
    b["reconciled"] = all(p["reconciled"] for p in parts)
    b["is_error"] = any(p.get("is_error") for p in parts)
    if "xerj_use" in b:
        xs = [p.get("xerj_use") or {} for p in parts]
        b["xerj_use"] = {"mcp_calls": sum(x.get("mcp_calls", 0) for x in xs),
                         "cli_calls": sum(x.get("cli_calls", 0) for x in xs),
                         "calls": sum(x.get("calls", 0) for x in xs),
                         "used": any(x.get("used") for x in xs),
                         "cli_feedback_commands": [c for x in xs for c in x.get("cli_feedback_commands", [])]}
    b["sessions"] = [{"session": p["_session"], "tokens": p["tokens"], "subtype": p.get("subtype"),
                      "tool_calls": p.get("tool_calls"), "reconciliation": p["reconciliation"],
                      "answer_chars": len(p.get("answer") or "")} for p in parts]
    return b


def parse_multi(agent, suite, arm, qid, rep, path, runs_dir, logs_root, qobj):
    sub = "" if (agent == "claude-opus" and suite == "qa") else suite
    logs_dir = os.path.join(logs_root, sub) if sub else logs_root
    name = os.path.basename(path)[:-len(".jsonl")]
    files = [("B" if suite == "memory" else "main", path)]
    if suite == "memory":
        for tag in ("sessA", "sessD"):
            p = path[:-len(".jsonl")] + f".{tag}.jsonl"
            if os.path.isfile(p):
                files.insert(0, (tag[-1], p))
        files.sort(key=lambda x: "DAB".index(x[0]) if x[0] in "DAB" else 9)
    parts = []
    for tag, p in files:
        if agent.startswith("opencode"):
            nm = os.path.basename(p)[:-len(".jsonl")]
            r = parse_oc_run(arm, p, logs_dir, name if tag in ("main", "B") else nm, extras=is_new(arm, suite))
            r["cost_list_usd"] = r["cost_cn_list_usd"] = (0.0 if r["model"] and FREE_MODEL_RE.match(r["model"])
                                                          else None)
        else:
            r = parse_claude_session(arm, qid, rep, p, runs_dir, logs_dir, qobj, extras=is_new(arm, suite))
        r["_session"] = tag
        parts.append(r)
    r = combine_sessions(parts)
    r.pop("_session", None)
    # prompt integrity for the suites the legacy check does not know
    pp = os.path.join(logs_dir, f"{name}.prompt.txt")
    if os.path.isfile(pp):
        ptxt = open(pp, encoding="utf-8", errors="replace").read()
        if suite == "memory":
            need = [next((q[k] for k in QUESTION_TEXT_KEYS if q.get(k)), "") for q in qobj["questions"]]
        elif graded(suite, qobj):
            need = ["TASK: " + qobj["text"]]
        elif qobj["raw"]:
            need = None
            r["prompt_check"] = "ok" if ptxt == qobj["text"] else "question_changed_since_run"
        else:
            need = ["QUESTION: " + qobj["text"]]
        if need is not None:
            r["prompt_check"] = "ok" if all(x in ptxt for x in need) else "question_changed_since_run"
    else:
        r["prompt_check"] = "no_prompt_file"
    # code_edit grader (also code_edit2 and ref_code ref_port)
    if graded(suite, qobj):
        gp = path[:-len(".jsonl")] + ".grade.json"
        g = None
        if os.path.isfile(gp):
            try:
                txt = open(gp, encoding="utf-8").read().strip()
                g = None
                if txt:
                    try:
                        g = json.loads(txt)  # graders pretty-print one object
                    except json.JSONDecodeError:
                        g = json.loads(txt.splitlines()[-1])  # last-line JSON after log noise
            except (json.JSONDecodeError, IndexError):
                g = None
        r["grader"] = g
        r["grader_pass"] = (g.get("pass") if isinstance(g, dict) and isinstance(g.get("pass"), bool) else None)
        allowed = qobj["record"].get("allowed_paths") or []
        if isinstance(allowed, str):
            allowed = [allowed]
        ad = path[:-len(".jsonl")] + ".agent.diff"
        changed = []
        if os.path.isfile(ad):
            for line in open(ad, encoding="utf-8", errors="replace"):
                if line.startswith("diff -ruN "):
                    toks = line.split()
                    tgt = toks[-1]
                    m = re.search(r"/tree/(.*)$", tgt)
                    changed.append(m.group(1) if m else tgt)
        r["files_changed_by_agent"] = changed
        r["changes_outside_allowed"] = [c for c in changed if allowed and not any(
            c == a.rstrip("/") or c.startswith(a.rstrip("/") + "/") or
            (any(ch in a for ch in "*?[") and __import__("fnmatch").fnmatch(c, a)) for a in allowed)]
    r.update({"agent": agent, "suite": suite, "arm": arm, "qid": qid, "rep": rep,
              "class": qobj["class"], "baseline": qobj["raw"], "run": name,
              "file": os.path.relpath(path, runs_dir)})
    r["answer_sha256"] = sha256_text(r.get("answer") or "")
    r["answer_chars"] = len(r.get("answer") or "")
    r.pop("events_sum", None)
    return r


JUDGE_INSTRUCTIONS_MULTI = JUDGE_INSTRUCTIONS.replace(
    "  qid, class  the question id and class\n",
    "  suite       qa | corp_qa (one question per item) or memory (one item per\n"
    "              session-B question; the answer is the whole session-B reply:\n"
    "              grade ONLY the numbered answer to `question`, item `question_no`)\n"
    "  qid, class  the question id and class (memory: the session-B question id)\n").replace(
    "the arm that produced it:", "the agent or arm that produced it:")


def mgroup(rs):
    """stats over runs of one agent x arm x suite; correct = per item (memory: per question)"""
    n = len(rs)
    items = sum(r["items"] for r in rs)
    c = sum(r["correct_items"] for r in rs)
    tin = sum(r["tokens"]["billed_input"] for r in rs)
    tout = sum(r["tokens"]["billed_output"] for r in rs)
    costs = [r.get("cost_list_usd") for r in rs]
    cost = None if any(x is None for x in costs) else sum(costs)
    mcp_runs = sum(1 for r in rs if r["tool_calls_by_category"].get("mcp"))
    return {
        "runs": n, "items": items, "correct": c, "accuracy": round(c / items, 4) if items else None,
        "runs_calling_mcp": mcp_runs, "frac_runs_calling_mcp": round(mcp_runs / n, 4) if n else None,
        "median_billed_input": median([r["tokens"]["billed_input"] for r in rs]),
        "median_billed_output": median([r["tokens"]["billed_output"] for r in rs]),
        "median_billed_total": median([r["tokens"]["billed_total"] for r in rs]),
        "median_cost_list_usd": median([r.get("cost_list_usd") for r in rs]),
        "median_cost_cn_list_usd": median([r.get("cost_cn_list_usd") for r in rs]),
        "median_num_turns": median([r["num_turns"] for r in rs]),
        "median_tool_calls": median([r["tool_calls_total"] for r in rs]),
        "median_grep_type_calls": median([r["tool_calls_by_category"].get("grep_type", 0) for r in rs]),
        "median_mcp_calls": median([r["tool_calls_by_category"].get("mcp", 0) for r in rs]),
        "sum_grep_type_calls": sum(r["tool_calls_by_category"].get("grep_type", 0) for r in rs),
        "sum_mcp_calls": sum(r["tool_calls_by_category"].get("mcp", 0) for r in rs),
        "sum_other_calls": sum(r["tool_calls_by_category"].get("other", 0) for r in rs),
        "median_chars_grep_type": median([r["tool_result_chars"].get("grep_type", 0) for r in rs]),
        "median_chars_mcp": median([r["tool_result_chars"].get("mcp", 0) for r in rs]),
        "sum_billed_total": tin + tout, "sum_cost_list_usd": None if cost is None else round(cost, 6),
        "billed_tokens_per_correct": round((tin + tout) / c, 1) if c else None,
        "cost_list_per_correct_usd": (None if cost is None or not c else round(cost / c, 6)),
        "is_error_runs": sum(1 for r in rs if r.get("is_error")),
        "feedback_calls": sum(len(r["feedback_calls"]) for r in rs),
        "mutating_calls": sum(len(r["mutating_calls"]) for r in rs),
        "runs_out_of_corpus": sum(1 for r in rs if r["out_of_corpus"]),
        **(xerj_use_stats(rs) if any("xerj_use" in r for r in rs) else {}),
    }


def xerj_use_stats(rs):
    """XERJ use (MCP calls OR Bash/shell calls of the xerj binary) and hook events of a cell.
    Base-arm runs carry no xerj_use record: their MCP calls are their XERJ calls."""
    n = len(rs)
    xu = [r.get("xerj_use") or {"mcp_calls": r["tool_calls_by_category"].get("mcp", 0), "cli_calls": 0,
                                "calls": r["tool_calls_by_category"].get("mcp", 0),
                                "used": bool(r["tool_calls_by_category"].get("mcp", 0))} for r in rs]
    used = sum(1 for x in xu if x["used"])
    hk = [r.get("hooks") for r in rs if r.get("hooks")]
    out = {"runs_using_xerj": used, "frac_runs_using_xerj": round(used / n, 4) if n else None,
           "sum_xerj_calls": sum(x["calls"] for x in xu), "sum_xerj_cli_calls": sum(x["cli_calls"] for x in xu),
           "median_xerj_calls": median([x["calls"] for x in xu]),
           "xerj_cli_feedback_commands": sum(len(x.get("cli_feedback_commands") or []) for x in xu)}
    if hk:
        out["hooks"] = {"runs_with_log": len(hk),
                        "runs_with_delivery": sum(1 for h in hk if h["denies"] + h["augments"] + h["hints"]),
                        "denies": sum(h["denies"] for h in hk), "augments": sum(h["augments"] for h in hk),
                        "hints": sum(h["hints"] for h in hk), "session_lines": sum(h["session_lines"] for h in hk),
                        "bytes_injected": sum(h["bytes_injected"] for h in hk),
                        "median_bytes_injected": median([h["bytes_injected"] for h in hk]),
                        "abstains": sum(h["abstains"] for h in hk), "calls": sum(h["calls"] for h in hk)}
    return out


def order_key(x, order):
    return (order.index(x) if x in order else len(order), x)


def main_multi(a, runs_dir):
    default_layout = runs_dir == os.path.realpath(os.path.join(BENCH, "runs"))
    out = os.path.realpath(a.out or (BENCH if default_layout else os.path.join(runs_dir, "analysis")))
    logs = os.path.realpath(a.logs or (os.path.join(BENCH, "logs") if default_layout
                                       else os.path.join(runs_dir, "logs")))
    files = {s: os.path.join(BENCH, f) for s, f in SUITE_DEFAULT_FILES.items()}
    if a.questions:
        files["qa"] = os.path.realpath(a.questions)
    elif not default_layout:
        local = sorted(f for f in os.listdir(runs_dir) if f.startswith("questions") and f.endswith(".jsonl"))
        if len(local) == 1:
            files["qa"] = os.path.join(runs_dir, local[0])
    for sf in a.suite_file:
        k, _, v = sf.partition("=")
        if k not in SUITES or not v:
            die(f"--suite-file {sf}: expected SUITE=PATH with SUITE in {SUITES}")
        files[k] = os.path.realpath(v)
    found = find_runs_multi(runs_dir)
    if not found:
        die(f"no transcripts in {runs_dir}")
    used = sorted({s for _, s, *_ in found})
    suites = {}
    for s in used:
        if not os.path.isfile(files[s]):
            die(f"suite {s}: file {files[s]} not found (use --suite-file {s}=PATH)")
        suites[s] = load_suite(s, files[s])
    unknown = sorted({f"{s}/{q}" for _, s, _, q, *_ in found if q not in suites[s]})
    if unknown:
        die(f"runs for ids not in their suite file: {', '.join(unknown[:10])}")
    os.makedirs(out, exist_ok=True)
    runs = [parse_multi(ag, s, arm, q, rep, p, runs_dir, logs, suites[s][q])
            for ag, s, arm, q, rep, p, _ in found]

    failed, partial = [], []
    for sub in ("",) + SUITES:
        d = os.path.join(runs_dir, sub, "failed")
        if os.path.isdir(d):
            failed += [os.path.join(sub, x) for x in sorted(os.listdir(d))]
        d = os.path.join(runs_dir, sub, ".partial")
        if os.path.isdir(d):
            partial += [os.path.join(sub, x) for x in sorted(os.listdir(d))]
    write_atomic(os.path.join(out, "ledger.jsonl"), jsonl(runs))

    # ---- blind judge queue (qa, corp_qa: per run; memory: per session-B question)
    key_path = os.path.join(out, "judge_key.json")
    salt = None
    if os.path.isfile(key_path):
        try:
            salt = json.load(open(key_path, encoding="utf-8")).get("salt")
        except (OSError, json.JSONDecodeError):
            salt = None
    salt = salt or secrets.token_hex(16)
    items, key_items, review = [], {}, []
    for r in runs:
        r["jids"] = []
        q = suites[r["suite"]][r["qid"]]
        if graded(r["suite"], q):
            continue
        red, nred = redact(r["answer"] or "")
        if r["suite"] in ("qa", "corp_qa", "ref_code"):
            if r["agent"] == "claude-opus" and r["suite"] == "qa":     # legacy jid: old verdicts stay valid
                jid = sha256_text(f"{salt}|{r['arm']}|{r['qid']}|{r['rep']}|{r['answer_sha256']}")[:16]
            else:
                jid = sha256_text(f"{salt}|{r['agent']}|{r['suite']}|{r['arm']}|{r['qid']}|{r['rep']}|"
                                  f"{r['answer_sha256']}")[:16]
            ac_seen, ac_raw = auto_check(q["record"], red), auto_check(q["record"], r["answer"] or "")
            if ac_seen != ac_raw:
                review.append(jid)
            reference = {k: v for k, v in q["record"].items()
                         if k not in NOT_REFERENCE_KEYS and k not in ("suite", "corpus")}
            items.append({"jid": jid, "suite": r["suite"], "qid": r["qid"], "class": q["class"],
                          "question": q["text"], "reference": reference,
                          **({"auto_check": ac_seen} if ac_seen else {}), "answer": red})
            key_items[jid] = {"agent": r["agent"], "suite": r["suite"], "arm": r["arm"], "qid": r["qid"],
                              "rep": r["rep"], "file": r["file"], "answer_sha256": r["answer_sha256"],
                              "redactions": nred, "redaction_changed_auto_check": ac_seen != ac_raw}
            r["jids"].append(jid)
        else:   # memory
            for k, mq in enumerate(q["questions"], 1):
                qid2 = mq.get("id") or f"{r['qid']}_q{k}"
                qt = next((mq[x] for x in QUESTION_TEXT_KEYS if mq.get(x)), "")
                jid = sha256_text(f"{salt}|{r['agent']}|memory|{r['arm']}|{r['qid']}|{r['rep']}|{k}|"
                                  f"{r['answer_sha256']}")[:16]
                ac_seen, ac_raw = auto_check(mq, red), auto_check(mq, r["answer"] or "")
                if ac_seen != ac_raw:
                    review.append(jid)
                reference = {x: v for x, v in mq.items() if x not in ("id", *QUESTION_TEXT_KEYS)}
                items.append({"jid": jid, "suite": "memory", "qid": qid2, "class": q["class"],
                              "scenario": r["qid"], "question_no": k, "question": qt,
                              "reference": reference, **({"auto_check": ac_seen} if ac_seen else {}),
                              "answer": red})
                key_items[jid] = {"agent": r["agent"], "suite": "memory", "arm": r["arm"], "qid": r["qid"],
                                  "question_no": k, "question_id": qid2, "rep": r["rep"], "file": r["file"],
                                  "answer_sha256": r["answer_sha256"], "redactions": nred,
                                  "redaction_changed_auto_check": ac_seen != ac_raw}
                r["jids"].append(jid)
    items.sort(key=lambda d: d["jid"])
    random.Random(SHUFFLE_SEED).shuffle(items)
    write_atomic(os.path.join(out, "judge_queue.jsonl"), jsonl(items))
    write_atomic(key_path, json.dumps({
        "note": "jid -> run. Do not show this file to the judge.",
        "salt": salt, "shuffle_seed": SHUFFLE_SEED, "runs_dir": runs_dir,
        # the new suites are listed only when used, so a base-only key stays byte-identical
        "suite_files": {k: v for k, v in files.items() if k not in NEW_SUITES or k in used},
        "items": dict(sorted(key_items.items()))}, indent=1, sort_keys=True) + "\n")
    write_atomic(os.path.join(out, "judge_instructions.txt"), JUDGE_INSTRUCTIONS_MULTI)

    print(f"runs: {len(runs)} kept in {runs_dir} (suites: {', '.join(used)}); "
          f"failed/quarantined: {len(failed)}; in progress (.partial): {len(partial)}")
    for r in sorted(runs, key=lambda r: (r["suite"], r["agent"], r["arm"], r["qid"], r["rep"])):
        t = r["tokens"]
        extra = (f" reasoning={t.get('reasoning', 0):,}" if r["agent"].startswith("opencode") else "")
        cl = r.get("cost_list_usd")
        print(f"  {r['suite']:<9} {r['agent']:<17} {r['arm']:<16} {r['qid']:<30} r{r['rep']} "
              f"{str(r.get('subtype')):<10} in={t['billed_input']:>8,} out={t['billed_output']:>6,}{extra} "
              f"cost_list={'-' if cl is None else f'${cl:.4f}'} turns={r['num_turns']} "
              f"tools={r['tool_calls_total']} (grep-type {r['tool_calls_by_category'].get('grep_type', 0)}, "
              f"mcp {r['tool_calls_by_category'].get('mcp', 0)}) reconciled={r['reconciled']} "
              f"surface_ok={r['surface_ok']}"
              + (f" grader_pass={r.get('grader_pass')}" if graded(r["suite"], suites[r["suite"]][r["qid"]]) else "")
              + (f" xerj_calls={r['xerj_use']['calls']} (cli {r['xerj_use']['cli_calls']})"
                 if r.get("xerj_use") else "")
              + (f" hooks: {r['hooks']['denies']} deny, {r['hooks']['augments']} augment, "
                 f"{r['hooks']['hints']} hint, {r['hooks']['bytes_injected']} B"
                 if r.get("hooks") else ""))
    print(f"wrote {out}/ledger.jsonl, judge_queue.jsonl ({len(items)} items), judge_key.json, "
          f"judge_instructions.txt")
    if review:
        print(f"note: redaction changed the advisory auto_check for {len(review)} item(s): "
              f"{', '.join(review[:10])} (review those answers by hand)")

    # ---- scoring
    vpath = os.path.join(out, "judge_verdicts.jsonl")

    def refuse(msg):
        for fn in ("results.json", "results.md"):
            p = os.path.join(out, fn)
            if os.path.isfile(p):
                os.replace(p, p + ".stale")
                print(f"renamed {p} -> {p}.stale", file=sys.stderr)
        die(f"refusing to score: {msg}", code=3)

    verdicts, problems = {}, []
    if os.path.isfile(vpath):
        for n, line in enumerate(open(vpath, encoding="utf-8"), 1):
            if not line.strip():
                continue
            try:
                d = json.loads(line)
            except json.JSONDecodeError:
                problems.append(f"line {n}: not JSON")
                continue
            jid, ok = d.get("jid"), d.get("correct")
            if not isinstance(jid, str) or not isinstance(ok, bool):
                problems.append(f"line {n}: needs a string jid and a boolean correct")
            elif jid in verdicts and verdicts[jid] != ok:
                problems.append(f"line {n}: conflicting verdicts for {jid}")
            else:
                verdicts[jid] = ok
    if problems:
        refuse(f"{vpath}: " + "; ".join(problems[:10]))
    stale = sorted(set(verdicts) - set(key_items))
    if stale:
        refuse(f"{len(stale)} verdict(s) name jids that are not in the current queue: {', '.join(stale[:10])}")
    wrong_surface = [f"{r['suite']}/{r['run']}" for r in runs if not r["surface_ok"]]
    if wrong_surface:
        refuse(f"wrong tool surface for the arm in {', '.join(wrong_surface)}; quarantine and rerun them")
    unreconciled = [f"{r['suite']}/{r['run']}" for r in runs if not r["reconciled"]]
    if unreconciled and not a.allow_unreconciled:
        refuse(f"token reconciliation failed for {', '.join(unreconciled)} (see reconciliation in "
               f"ledger.jsonl); --allow-unreconciled scores anyway and says so in the results")

    # per suite: scored only when every item of the suite has its verdict / grader result
    scored_suites, not_scored = [], {}
    for s in used:
        rs = [r for r in runs if r["suite"] == s]
        if s == "code_edit":
            miss = [r["run"] for r in rs if r["grader_pass"] is None]
        elif s in NEW_SUITES:   # code_edit2: graded; ref_code: graded (ref_port) or judged (ref_qa)
            miss = ([r["run"] for r in rs if graded(s, suites[s][r["qid"]]) and r["grader_pass"] is None]
                    + [j for r in rs for j in r["jids"] if j not in verdicts])
        else:
            miss = [j for r in rs for j in r["jids"] if j not in verdicts]
        if miss:
            not_scored[s] = (f"{len(miss)} item(s) without a "
                             f"{'grader result' if s in ('code_edit', 'code_edit2') else 'grader result or verdict' if s == 'ref_code' else 'verdict'}")
        else:
            scored_suites.append(s)
    if not scored_suites:
        print(f"no suite fully graded ({json.dumps(not_scored)}); grade judge_queue.jsonl "
              f"({vpath}) first; results are not written")
        return 0
    for r in runs:
        if r["suite"] not in scored_suites:
            continue
        if graded(r["suite"], suites[r["suite"]][r["qid"]]):
            r["items"], r["correct_items"] = 1, int(bool(r["grader_pass"]))
        else:
            r["items"], r["correct_items"] = len(r["jids"]), sum(verdicts[j] for j in r["jids"])
        r["correct"] = r["correct_items"] == r["items"]
    sr = [r for r in runs if r["suite"] in scored_suites]
    agents = sorted({r["agent"] for r in sr}, key=lambda x: order_key(x, AGENT_ORDER))
    arms = sorted({r["arm"] for r in sr}, key=lambda x: order_key(x, ARM_ORDER))
    res = {
        "generated": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "inputs": {"runs_dir": runs_dir, "suite_files": {s: files[s] for s in used},
                   "suite_files_sha256": {s: sha256_file(files[s]) for s in used},
                   "verdicts": vpath if os.path.isfile(vpath) else None,
                   "verdicts_sha256": sha256_file(vpath) if os.path.isfile(vpath) else None,
                   "judge_key_sha256": sha256_file(key_path)},
        "prices_usd_per_mtok": PRICES_BY_MODEL, "free_models": FREE_MODEL_RE.pattern,
        "scored_suites": scored_suites, "not_scored": not_scored,
        "reconciliation": {"runs": len(runs), "unreconciled": unreconciled,
                           "scored_despite_unreconciled": bool(unreconciled)},
        "price_checks_failed": [f"{r['suite']}/{r['run']}" for r in runs if r.get("price_check") is False],
        "failed_quarantined": failed, "in_progress": partial,
        "cells": {}, "questions": {},
    }
    for s in scored_suites:
        res["cells"][s] = {}
        for ag in agents:
            for arm in arms:
                rs = [r for r in sr if r["suite"] == s and r["agent"] == ag and r["arm"] == arm
                      and not r["baseline"]]
                if rs:
                    res["cells"][s][f"{ag}|{arm}"] = mgroup(rs)
        res["questions"][s] = {}
        for q in sorted({r["qid"] for r in sr if r["suite"] == s}):
            for ag in agents:
                for arm in arms:
                    rs = [r for r in sr if r["suite"] == s and r["qid"] == q and r["agent"] == ag
                          and r["arm"] == arm]
                    if rs:
                        res["questions"][s].setdefault(q, {})[f"{ag}|{arm}"] = mgroup(rs)
    res["runs"] = runs
    write_atomic(os.path.join(out, "results.json"), json.dumps(res, indent=1, ensure_ascii=False) + "\n")

    def usd(x):
        return "-" if x is None else f"${x:.4f}"

    md = [f"# agent x arm x suite results: {os.path.basename(runs_dir)}", "",
          f"Generated {res['generated']} by analyze.py from {len(runs)} kept runs in `{runs_dir}`.", "",
          "* Billed input = every input token the model processed (Claude: input + cache creation + "
          "cache read of the main model; opencode: input + cache.read + cache.write); billed output = "
          "output tokens (opencode: output + reasoning, which opencode reports apart).",
          "* Cost = list price per model on the cache breakdown (Claude Opus 5.5 $4/$20 per Mtok, "
          "Sonnet 5.5 $2/$10, Haiku 5.5 $0.10/$0.50; opencode free models $0, their tokens still "
          "counted). Sonnet/Haiku cache-write and Haiku cache-read prices are ASSUMED multipliers "
          "(see results.json prices_usd_per_mtok); "
          + (f"their CLI cost check FAILED for {len(res['price_checks_failed'])} run(s)."
             if res["price_checks_failed"] else "the CLI cost check passed wherever it applied."),
          "* Correct: judge verdicts (qa, corp_qa; memory per session-B question, so its counts are "
          "questions, not runs) or the grader's pass (code_edit). Tokens/cost per correct = all the "
          "cell spent (wrong and capped runs included) / correct items.",
          "* MCP runs = runs with at least one MCP tool call / runs.",
          f"* Not scored: {json.dumps(not_scored) if not_scored else 'none'}. Quarantined failures: "
          f"{len(failed)}. In progress: {len(partial)}.",
          f"* Token reconciliation: {len(runs) - len(unreconciled)}/{len(runs)} runs"
          + (f" (SCORED DESPITE FAILURES: {', '.join(unreconciled)})" if unreconciled else "") + "."]
    hdr = ["agent", "arm", "runs", "correct", "MCP runs", "median billed in", "median billed out",
           "median cost", "median turns", "median tool calls", "median grep-type calls",
           "median MCP calls", "billed tokens / correct", "cost / correct"]
    for s in scored_suites:
        rows = []
        for key, g in res["cells"][s].items():
            ag, arm = key.split("|")
            rows.append([ag, arm, g["runs"],
                         f"{g['correct']}/{g['items']} ({100 * g['accuracy']:.0f}%)" if g["items"] else "-",
                         f"{g['runs_calling_mcp']}/{g['runs']} ({100 * g['frac_runs_calling_mcp']:.0f}%)",
                         fmt_int(g["median_billed_input"]), fmt_int(g["median_billed_output"]),
                         usd(g["median_cost_list_usd"]), g["median_num_turns"], g["median_tool_calls"],
                         g["median_grep_type_calls"], g["median_mcp_calls"],
                         fmt_int(g["billed_tokens_per_correct"]), usd(g["cost_list_per_correct_usd"])])
        md += ["", f"## {s}", "", table(rows, hdr)]
        md += ["", f"### {s}: tool-call mix (sums over runs)", "",
               table([[*k.split("|"), g["sum_grep_type_calls"], g["sum_mcp_calls"], g["sum_other_calls"]]
                      for k, g in res["cells"][s].items()],
                     ["agent", "arm", "grep-type calls", "MCP calls", "other calls"])]
    if any(is_new(r["arm"], r["suite"]) for r in sr):
        md += ["", "## XERJ use and hook events", "",
               "* XERJ runs = runs with at least one XERJ call: an MCP tool call, or a Bash/shell command "
               "that runs the xerj binary (CLI arms). Hook events come from each run's own hook metrics log "
               "(<logs>/<run>.hooks.jsonl): deny = a redirect, augment = XERJ results appended to a "
               "Grep/Glob/Bash result, hint = an advisory line, bytes = model-visible text the hooks injected "
               "(session-start lines included); abstain = every other hook outcome (not indexed, no words, "
               "throttled, retry allowed, budget spent, ...)."]
        if any(r["suite"] in NEW_SUITES for r in sr):
            md += ["* Correct, code_edit2 and ref_code/ref_port: the grader's pass; ref_code/ref_qa: judge "
                   "verdicts."]
        for s in scored_suites:
            rows = []
            for key, g in res["cells"][s].items():
                ag, arm = key.split("|")
                rs = [r for r in sr if r["suite"] == s and r["agent"] == ag and r["arm"] == arm
                      and not r["baseline"]]
                x = xerj_use_stats(rs)
                h = x.get("hooks")
                rows.append([ag, arm, g["runs"], f"{x['runs_using_xerj']}/{g['runs']} "
                             f"({100 * x['frac_runs_using_xerj']:.0f}%)", x["sum_xerj_calls"],
                             x["sum_xerj_cli_calls"], x["median_xerj_calls"],
                             *([h["denies"], h["augments"], h["hints"], f"{h['runs_with_delivery']}/{h['runs_with_log']}",
                                fmt_int(h["bytes_injected"]), h["abstains"]] if h else ["-"] * 6)])
            md += ["", f"### {s}: XERJ use and hook events", "",
                   table(rows, ["agent", "arm", "runs", "XERJ runs", "XERJ calls", "of which CLI",
                                "median XERJ calls", "hook denies", "hook augments", "hook hints",
                                "runs with a hook delivery", "hook bytes injected", "hook abstains"])]
    md += ["", "## Flags", ""]
    fl = []
    for r in runs:
        f = []
        if r["out_of_corpus"]:
            f.append("paths outside the cwd: " + ", ".join(
                f"{o['tool']} {o['path']}{' (heuristic)' if o['heuristic'] else ''}" for o in r["out_of_corpus"]))
        if r["feedback_calls"]:
            f.append(f"feedback calls: {len(r['feedback_calls'])}")
        if r["mutating_calls"]:
            f.append("state-changing MCP calls: " + ", ".join(m["tool"] for m in r["mutating_calls"]))
        if r["network_capable_calls"]:
            f.append("network-capable MCP calls: " + ", ".join(m["tool"] for m in r["network_capable_calls"]))
        if r["permission_denials"]:
            f.append("permission denials: " + ", ".join(map(str, r["permission_denials"])))
        if r.get("token_fields_missing"):
            f.append(f"token fields absent in step events: {r['token_fields_missing']}")
        if r.get("price_check") is False:
            f.append("list price does not reproduce the CLI cost (assumed cache prices)")
        if r.get("is_error"):
            f.append(f"is_error ({r.get('subtype')})")
        if r.get("prompt_check") != "ok":
            f.append(f"prompt check: {r.get('prompt_check')}")
        if r.get("changes_outside_allowed"):
            f.append("edits outside allowed_paths: " + ", ".join(r["changes_outside_allowed"]))
        if is_new(r["arm"], r["suite"]) and r.get("hooks") is None and any(
                r["arm"] == a for a in ("xerj-rc106-hint", "xerj-rc106-augment", "xerj-rc106-redirect",
                                        "xerj-rc106-cli-redirect")) and not r["agent"].startswith("opencode"):
            f.append("hook arm without a hook metrics log")
        if f:
            fl.append(f"* {r['suite']}/{r['run']}: " + "; ".join(f))
    md += fl or ["None."]
    write_atomic(os.path.join(out, "results.md"), "\n".join(md) + "\n")
    print(f"wrote {out}/results.json and results.md (scored: {', '.join(scored_suites)}"
          + (f"; not scored: {json.dumps(not_scored)}" if not_scored else "") + ")")
    return 0


if __name__ == "__main__":
    sys.exit(main())
