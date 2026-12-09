#!/usr/bin/env python3
"""extract.py -- why do agents pick built-in tools over XERJ? Per-run tool-choice extraction.

Standard library only. Reads every transcript under BENCH/runs (skipping */failed/ and
*.partial), writes:
  analysis_prefs/runs.jsonl    one record per transcript (session)
  analysis_prefs/summary.json  aggregates per agent x arm x suite
  analysis_prefs/summary.txt   the same, human readable
  analysis_prefs/reasons.json  keyword-rule reason counts (rules are in REASON_RULES below)

Usage: python3 analysis_prefs/extract.py [BENCH_DIR]

Layouts handled:
  runs/<arm>__<qid>__r<rep>.jsonl                       claude-opus, suite qa (legacy)
  runs/<suite>/<agent>__<arm>__<qid>__r<rep>[.sessD|.sessA].jsonl
Formats: Claude Code stream-json (type=system/assistant/user/result) and
opencode JSON events (type=step_start/tool_use/text/step_finish).

Note: neither harness writes reasoning text into these transcripts (Claude Code emits only
system/thinking_tokens counts; opencode only step_finish.tokens.reasoning), so "the reasoning
before a tool call" is limited to visible assistant text blocks.
"""
import glob
import json
import os
import re
import statistics as st
import sys
from collections import Counter, defaultdict

BENCH = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), ".."))
OUT = os.path.join(BENCH, "analysis_prefs")

BUILTIN = {"Grep", "Glob", "Read", "Bash", "Edit", "Write", "grep", "glob", "read", "list", "bash", "shell",
           "edit", "write", "patch"}
META = {"ToolSearch"}


def kind_of(name):
    if name.startswith("mcp__") or name.startswith("xerj_"):
        return "xerj"
    if name in META:
        return "meta"
    return "builtin"


def short(name, inp):
    if not isinstance(inp, dict):
        return str(inp)[:120]
    for k in ("query", "pattern", "symbol", "command", "file_path", "path", "filePath", "q", "ask"):
        if k in inp:
            v = inp[k]
            v = v if isinstance(v, str) else json.dumps(v)
            extra = ""
            if k == "file_path" or k == "filePath" or (k == "path" and name.lower() == "read"):
                extra = f" @{inp.get('offset', '')}"
            return f"{k}={v[:110]}{extra}"
    return json.dumps(inp)[:120]


def result_text(content):
    """Plain text the model saw for a tool_result content (string or block list)."""
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        out = []
        for b in content:
            if isinstance(b, dict):
                if b.get("type") == "text":
                    out.append(b.get("text", ""))
                elif b.get("type") == "tool_reference":
                    out.append(f"<tool_reference {b.get('tool_name')}>")
                else:
                    out.append(json.dumps(b))
        return "\n".join(out)
    return json.dumps(content) if content is not None else ""


def parse_name(path):
    rel = os.path.relpath(path, os.path.join(BENCH, "runs"))
    parts = rel.split(os.sep)
    fname = parts[-1]
    session = "main"
    stem = fname[:-len(".jsonl")]
    m = re.search(r"\.(sess[A-Z])$", stem)
    if m:
        session = m.group(1)
        stem = stem[:m.start()]
    if len(parts) == 1:
        suite, agent = "qa", "claude-opus"
        arm, qid, rep = stem.split("__")
    else:
        suite = parts[0]
        agent, arm, qid, rep = stem.split("__")
    return {"run_id": rel, "suite": suite, "agent": agent, "arm": arm, "qid": qid,
            "rep": rep.lstrip("r"), "session": session}


def is_error_text(t):
    s = t.lstrip()[:400].lower()
    return (s.startswith("error") or '"error"' in s[:200] or "mcp error" in s or "connection refused" in s
            or "inputvalidationerror" in s or "status\":4" in s or "status\":5" in s)


def parse_claude(lines):
    rec = {"harness": "claude"}
    calls, pending = [], {}
    texts_since_tool = []          # visible text since the last tool call
    msg_ids = []
    first_turn_prompt = None
    init = None
    result = None
    denials = []
    for ev in lines:
        t = ev.get("type")
        if t == "system" and ev.get("subtype") == "init" and init is None:
            init = ev
        elif t == "system" and ev.get("subtype") == "permission_denied":
            denials.append(ev.get("tool_name"))
        elif t == "result":
            result = ev
        elif t == "assistant":
            msg = ev.get("message", {})
            mid = msg.get("id")
            if mid not in msg_ids:
                msg_ids.append(mid)
                if first_turn_prompt is None:
                    u = msg.get("usage", {})
                    first_turn_prompt = (u.get("input_tokens", 0) + u.get("cache_creation_input_tokens", 0)
                                         + u.get("cache_read_input_tokens", 0))
            turn = msg_ids.index(mid)
            for b in msg.get("content") or []:
                if b.get("type") == "text" and b.get("text", "").strip():
                    texts_since_tool.append(b["text"].strip())
                elif b.get("type") == "tool_use":
                    c = {"i": len(calls), "turn": turn, "name": b["name"], "kind": kind_of(b["name"]),
                         "args": short(b["name"], b.get("input")), "input": b.get("input"),
                         "text_before": "\n".join(texts_since_tool), "result_chars": None,
                         "is_error": None, "result_head": "", "result_full": ""}
                    texts_since_tool = []
                    pending[b["id"]] = c
                    calls.append(c)
        elif t == "user":
            content = ev.get("message", {}).get("content")
            if isinstance(content, list):
                for b in content:
                    if isinstance(b, dict) and b.get("type") == "tool_result" and b.get("tool_use_id") in pending:
                        c = pending[b["tool_use_id"]]
                        txt = result_text(b.get("content"))
                        c["result_chars"] = len(txt)
                        c["is_error"] = bool(b.get("is_error")) or (c["kind"] == "xerj" and is_error_text(txt))
                        c["result_head"] = txt[:300]
                        c["result_full"] = txt[:4000]
    final_text = "\n".join(texts_since_tool)
    tools = (init or {}).get("tools") or []
    rec.update({
        "init_tools": len(tools),
        "init_mcp_tools": sum(1 for x in tools if x.startswith("mcp__")),
        "toolsearch_available": "ToolSearch" in tools,
        "mcp_status": {s.get("name"): s.get("status") for s in (init or {}).get("mcp_servers") or []},
        "first_turn_prompt_tokens": first_turn_prompt,
        "turns": len(msg_ids),
        "num_turns_reported": (result or {}).get("num_turns"),
        "permission_denied": denials,
        "final_text": final_text[:4000],
    })
    if result:
        u = result.get("usage", {})
        rec["billed_input"] = u.get("input_tokens", 0) + u.get("cache_creation_input_tokens", 0) + u.get("cache_read_input_tokens", 0)
        rec["billed_output"] = u.get("output_tokens", 0)
        rec["cost_usd"] = result.get("total_cost_usd")
        rec["duration_ms"] = result.get("duration_ms")
    return rec, calls


def parse_opencode(lines):
    rec = {"harness": "opencode"}
    calls = []
    texts_since_tool = []
    step = -1
    tin = tout = treason = tcache = 0
    for ev in lines:
        t = ev.get("type")
        p = ev.get("part", {})
        if t == "step_start":
            step += 1
        elif t == "text":
            if p.get("text", "").strip():
                texts_since_tool.append(p["text"].strip())
        elif t == "tool_use":
            name = p.get("tool", "?")
            stt = p.get("state", {})
            out = stt.get("output")
            if out is None and stt.get("error") is not None:
                out = str(stt.get("error"))
            out = out if isinstance(out, str) else json.dumps(out)
            k = kind_of(name)
            calls.append({"i": len(calls), "turn": max(step, 0), "name": name, "kind": k,
                          "args": short(name, stt.get("input")), "input": stt.get("input"),
                          "text_before": "\n".join(texts_since_tool), "result_chars": len(out or ""),
                          "is_error": stt.get("status") == "error" or (k == "xerj" and is_error_text(out or "")),
                          "result_head": (out or "")[:300], "result_full": (out or "")[:4000]})
            texts_since_tool = []
        elif t == "step_finish":
            tk = p.get("tokens", {})
            tin += tk.get("input", 0)
            tout += tk.get("output", 0)
            treason += tk.get("reasoning", 0)
            c = tk.get("cache", {})
            tcache += c.get("read", 0) + c.get("write", 0)
    rec.update({"init_tools": None, "init_mcp_tools": None, "toolsearch_available": False,
                "first_turn_prompt_tokens": None, "turns": step + 1, "num_turns_reported": None,
                "permission_denied": [], "final_text": "\n".join(texts_since_tool)[:4000],
                "billed_input": tin + tcache, "billed_output": tout + treason, "cost_usd": None})
    return rec, calls


def analyse(path):
    lines = []
    with open(path, errors="replace") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                lines.append(json.loads(line))
            except json.JSONDecodeError:
                pass
    if not lines:
        return None
    meta = parse_name(path)
    if any(ev.get("type") in ("step_start", "step_finish") for ev in lines[:5]):
        rec, calls = parse_opencode(lines)
    else:
        rec, calls = parse_claude(lines)
    rec = {**meta, **rec}
    seq = [c for c in calls]
    rec["n_calls"] = len(seq)
    rec["n_xerj_calls"] = sum(c["kind"] == "xerj" for c in seq)
    rec["n_builtin_calls"] = sum(c["kind"] == "builtin" for c in seq)
    rec["n_toolsearch_calls"] = sum(c["kind"] == "meta" for c in seq)
    rec["tool_seq"] = [f"{c['name'].replace('mcp__xerj__', 'X:').replace('xerj_xerj_', 'X:xerj_')}({c['args'][:70]})" for c in seq]
    rec["xerj_tools_used"] = sorted({c["name"].split("__")[-1].replace("xerj_xerj_", "xerj_") for c in seq if c["kind"] == "xerj"})
    fx = next((c for c in seq if c["kind"] == "xerj"), None)
    fts = next((c for c in seq if c["kind"] == "meta"), None)
    rec["used_xerj"] = fx is not None
    rec["first_xerj_call_index"] = fx["i"] if fx else None
    rec["first_xerj_turn"] = fx["turn"] if fx else None
    rec["first_toolsearch_index"] = fts["i"] if fts else None
    rec["toolsearch_queries"] = [c["args"] for c in seq if c["kind"] == "meta"]
    rec["toolsearch_without_xerj_call"] = fts is not None and fx is None
    first_real = next((c for c in seq if c["kind"] != "meta"), None)
    rec["first_tool"] = seq[0]["name"] if seq else None
    rec["first_real_tool"] = first_real["name"] if first_real else None
    rec["first_real_kind"] = first_real["kind"] if first_real else None
    rec["text_before_first_tool"] = seq[0]["text_before"][:1500] if seq else ""
    # switches between xerj and builtin (meta calls ignored)
    sw, prev = [], None
    for c in seq:
        if c["kind"] == "meta":
            continue
        if prev is not None and c["kind"] != prev["kind"]:
            sw.append({"at": c["i"], "from": prev["kind"], "to": c["kind"], "tool": c["name"],
                       "text_before": c["text_before"][:800],
                       "prev_result_head": (prev.get("result_head") or "")[:200],
                       "prev_result_chars": prev.get("result_chars")})
        prev = c
    rec["switches"] = sw
    rec["n_switches"] = len(sw)
    rec["xerj_errors"] = [{"i": c["i"], "tool": c["name"], "head": c["result_head"][:300]}
                          for c in seq if c["kind"] == "xerj" and c["is_error"]]
    def sizes(pred):
        return [c["result_chars"] for c in seq if pred(c) and c["result_chars"] is not None]
    rec["xerj_result_chars"] = sizes(lambda c: c["kind"] == "xerj")
    rec["grep_result_chars"] = sizes(lambda c: c["name"].lower() in ("grep", "glob")
                                     or (c["name"].lower() in ("bash", "shell") and re.match(r"\s*(cd [^;&]*[;&]+\s*)?(rg|grep|find)\b", str((c["input"] or {}).get("command", "")))))
    rec["read_result_chars"] = sizes(lambda c: c["name"].lower() == "read")
    # what happened after the first xerj result
    if fx:
        after = [c for c in seq[fx["i"] + 1:] if c["kind"] != "meta"][:4]
        rec["after_first_xerj"] = [c["name"].split("__")[-1] for c in after]
        nxt = after[0] if after else None
        if nxt is None:
            a = "answered"
        elif nxt["kind"] == "xerj":
            a = "xerj-again"
        elif nxt["name"].lower() == "read" or (nxt["name"].lower() in ("bash", "shell") and re.match(r"\s*(cd [^;&]*[;&]+\s*)?(sed|cat|head|tail)\b", str((nxt["input"] or {}).get("command", "")))):
            a = "read-file"
        else:
            a = "grep-search"
        rec["after_first_xerj_class"] = a
        rec["first_xerj_result_chars"] = fx["result_chars"]
        rec["first_xerj_tool"] = fx["name"].split("__")[-1]
        rec["first_xerj_args"] = fx["args"]
        rec["first_xerj_result_head"] = fx["result_head"]
    else:
        rec["after_first_xerj"] = None
        rec["after_first_xerj_class"] = None
    rec["_blind_calls"] = sum(1 for c in seq if c["kind"] == "xerj" and "input schema was not in your prompt" in (c.get("result_full") or c["result_head"]))
    rec["text_after_first_xerj"] = "\n---\n".join(c["text_before"] for c in seq[fx["i"] + 1:] if c["text_before"])[:3000] if fx else ""
    if fx and not rec["text_after_first_xerj"]:
        rec["text_after_first_xerj"] = rec["final_text"][:300] if not [c for c in seq[fx["i"] + 1:]] else ""
    rec["all_text"] = "\n---\n".join(c["text_before"] for c in seq if c["text_before"])[:6000]
    return rec


# ----------------------------------------------------------------- reasons
# Applied to the visible text of each xerj-arm run (text before tool calls + final text), plus
# structural signals. A run can match several rules. Structural rules (prefixed S_) need no text.
REASON_RULES = [
    ("S_no_toolsearch_no_xerj", "structural (claude): XERJ schemas are deferred behind ToolSearch and the agent never called ToolSearch nor any XERJ tool",
     lambda r, t, ta: r["harness"] == "claude" and not r["used_xerj"] and r["n_toolsearch_calls"] == 0),
    ("S_loaded_but_unused", "structural: called ToolSearch to load XERJ schemas, then never called a XERJ tool",
     lambda r, t, ta: r["toolsearch_without_xerj_call"]),
    ("S_first_tool_builtin", "structural: first non-ToolSearch tool call was a built-in (Grep/Glob/Read/Bash)",
     lambda r, t, ta: r["first_real_kind"] == "builtin"),
    ("S_called_without_schema", "structural: a XERJ call was answered 'This tool's input schema was not in your prompt' (called a deferred tool blind)",
     lambda r, t, ta: r.get("_blind_calls", 0) > 0),
    ("S_xerj_error", "structural: at least one XERJ call returned an error",
     lambda r, t, ta: bool(r["xerj_errors"])),
    ("S_fellback_after_xerj", "structural: the call right after the first XERJ result was a built-in search (Grep/Glob/rg/grep/find), not a Read",
     lambda r, t, ta: r.get("after_first_xerj_class") == "grep-search"),
    ("S_question_has_identifier", "structural: question text contains a code-like identifier (snake_case, CamelCase, CONST_CASE, path, --flag, file.ext, `code`)",
     lambda r, t, ta: r.get("_q_has_ident", False)),
    ("T_any_pretool_text", "text: any visible assistant text before a tool call (no reasoning text is logged by either harness)",
     lambda r, t, ta: bool(t.strip())),
    ("T_mentions_xerj", "text: pre-tool text mentions xerj / MCP / 'the index' / 'search index'",
     lambda r, t, ta: re.search(r"\b(xerj|mcp tool|the index|search index|indexed)\b", t, re.I) is not None),
    ("T_xerj_unhelpful", "text after the first XERJ result: 'not helpful/useful', 'noisy', 'not the answer', 'found X but not Y', 'search the source/files directly', 'try grep'",
     lambda r, t, ta: re.search(r"(not (helpful|useful|relevant|it|the answer)|noisy|irrelevant|unhelpful|didn'?t (find|help)|but not the|search (the )?(source|files?|code) directly|try grep|grep (on|the) files)", ta, re.I) is not None),
    ("T_verify_with_files", "text after the first XERJ result: wants to read/confirm/verify exact lines",
     lambda r, t, ta: re.search(r"\b(verify|confirm|exact line|line numbers?|get line)\b", ta, re.I) is not None),
    ("T_cost_or_speed", "text: mentions cheap/cheaper/faster/quick/direct(ly)/efficient",
     lambda r, t, ta: re.search(r"\b(cheap|cheaper|cheapest|faster|quick(ly)?|direct(ly)?|efficient)\b", t, re.I) is not None),
    ("T_index_freshness", "text: doubts index freshness (stale/outdated/up to date/before your edits)",
     lambda r, t, ta: re.search(r"\b(stale|out of date|outdated|up.to.date|before (my|the) edits)\b", t, re.I) is not None),
    ("T_bash_denied", "text: reacts to a denied Bash command (permission friction)",
     lambda r, t, ta: re.search(r"(bash|shell|sed|mkdir)[^.\n]{0,30}(is |was )?(denied|isn'?t allowed|not allowed)", t, re.I) is not None),
]

IDENT_RE = re.compile(r"`[^`]+`|\b[a-z]+_[a-z0-9_]+\b|\b[A-Z][a-z]+[A-Z][A-Za-z]+\b|\b[A-Z]{2,}_[A-Z_]+\b|--[a-z][a-z-]+|\b[\w-]+/[\w./-]+\b|\b\w+\.(rs|md|toml|json|py)\b")


def load_questions():
    q = {}
    for p in (os.path.join(BENCH, "questions.jsonl"), os.path.join(BENCH, "corp", "questions_corp.jsonl"),
              os.path.join(BENCH, "code_edit", "tasks.jsonl")):
        for f in glob.glob(p) + glob.glob(os.path.join(os.path.dirname(p), "*.jsonl")):
            try:
                for line in open(f):
                    if line.strip():
                        d = json.loads(line)
                        k = d.get("id", d.get("qid"))
                        txt = d.get("question") or d.get("ask") or d.get("q") or d.get("prompt") or d.get("task")
                        if k and isinstance(txt, str) and k not in q:
                            q[k] = txt
            except (OSError, json.JSONDecodeError):
                pass
    return q


def med(xs):
    return round(st.median(xs), 1) if xs else None


def mean(xs):
    return round(sum(xs) / len(xs), 2) if xs else None


def main():
    files = [p for p in glob.glob(os.path.join(BENCH, "runs", "**", "*.jsonl"), recursive=True)
             if os.sep + "failed" + os.sep not in p and ".partial" not in p]
    questions = load_questions()
    recs = []
    for p in sorted(files):
        try:
            r = analyse(p)
        except Exception as e:  # keep going; report
            print(f"skip {p}: {e}", file=sys.stderr)
            continue
        if r:
            qt = questions.get(r["qid"], "")
            r["_q_has_ident"] = bool(IDENT_RE.search(qt))
            r["question_idents"] = IDENT_RE.findall(qt)[:0] or [m.group(0) for m in IDENT_RE.finditer(qt)][:6]
            recs.append(r)
    os.makedirs(OUT, exist_ok=True)
    with open(os.path.join(OUT, "runs.jsonl"), "w") as f:
        for r in recs:
            f.write(json.dumps(r) + "\n")

    # ---------------- aggregates (main sessions + memory sessions counted separately)
    groups = defaultdict(list)
    for r in recs:
        groups[(r["agent"], r["arm"], r["suite"])].append(r)
    rows = []
    for (agent, arm, suite), rs in sorted(groups.items()):
        x = arm != "grep"
        row = {"agent": agent, "arm": arm, "suite": suite, "n": len(rs),
               "used_xerj": sum(r["used_xerj"] for r in rs),
               "toolsearch_called": sum(r["n_toolsearch_calls"] > 0 for r in rs),
               "toolsearch_but_no_xerj": sum(r["toolsearch_without_xerj_call"] for r in rs),
               "first_real_tool_xerj": sum(r["first_real_kind"] == "xerj" for r in rs),
               "xerj_calls_mean": mean([r["n_xerj_calls"] for r in rs]),
               "builtin_calls_mean": mean([r["n_builtin_calls"] for r in rs]),
               "calls_mean": mean([r["n_calls"] for r in rs]),
               "turns_mean": mean([r["turns"] for r in rs]),
               "runs_with_xerj_error": sum(bool(r["xerj_errors"]) for r in rs),
               "xerj_result_chars_median": med([c for r in rs for c in r["xerj_result_chars"]]),
               "grep_result_chars_median": med([c for r in rs for c in r["grep_result_chars"]]),
               "read_result_chars_median": med([c for r in rs for c in r["read_result_chars"]]),
               "first_turn_prompt_tokens_median": med([r["first_turn_prompt_tokens"] for r in rs if r["first_turn_prompt_tokens"]]),
               "text_before_first_tool": sum(bool(r["text_before_first_tool"]) for r in rs),
               "after_first_xerj": dict(Counter(r["after_first_xerj_class"] for r in rs if r["after_first_xerj_class"])),
               } if x else {"agent": agent, "arm": arm, "suite": suite, "n": len(rs),
                            "calls_mean": mean([r["n_calls"] for r in rs]),
                            "turns_mean": mean([r["turns"] for r in rs]),
                            "grep_result_chars_median": med([c for r in rs for c in r["grep_result_chars"]]),
                            "read_result_chars_median": med([c for r in rs for c in r["read_result_chars"]]),
                            "first_turn_prompt_tokens_median": med([r["first_turn_prompt_tokens"] for r in rs if r["first_turn_prompt_tokens"]])}
        rows.append(row)

    # ---------------- outcome link (descriptive): within xerj arms, used vs not
    outcome = []
    og = defaultdict(lambda: {"used": [], "not": []})
    for r in recs:
        if r["arm"] == "grep":
            og[(r["agent"], "grep", r["suite"])]["not"].append(r)
        else:
            og[(r["agent"], r["arm"], r["suite"])]["used" if r["used_xerj"] else "not"].append(r)
    for k, v in sorted(og.items()):
        for lab in ("used", "not"):
            rs = v[lab]
            if not rs:
                continue
            outcome.append({"agent": k[0], "arms": k[1], "suite": k[2], "xerj_used": lab, "n": len(rs),
                            "calls_med": med([r["n_calls"] for r in rs]),
                            "turns_med": med([r["turns"] for r in rs]),
                            "billed_input_med": med([r["billed_input"] for r in rs if r.get("billed_input") is not None]),
                            "billed_output_med": med([r["billed_output"] for r in rs if r.get("billed_output") is not None]),
                            "cost_med": (round(st.median([r["cost_usd"] for r in rs if r.get("cost_usd") is not None]), 4) if any(r.get("cost_usd") is not None for r in rs) else None)})

    # ---------------- reasons
    reason_counts = defaultdict(Counter)
    reason_examples = defaultdict(list)
    for r in recs:
        if r["arm"] == "grep":
            continue
        t = r["all_text"]
        ta = r.get("text_after_first_xerj", "")
        key = f"{r['agent']}|{'first' if r['arm'].endswith('-first') else 'neutral'}|{'used' if r['used_xerj'] else 'not'}"
        reason_counts[key]["_runs"] += 1
        for name, _desc, fn in REASON_RULES:
            try:
                hit = fn(r, t, ta)
            except Exception:
                hit = False
            if hit:
                reason_counts[key][name] += 1
                if len(reason_examples[name]) < 6:
                    reason_examples[name].append(r["run_id"])
    summary = {"n_transcripts": len(recs), "groups": rows, "outcome": outcome,
               "reason_rules": [{"name": n, "definition": d} for n, d, _ in REASON_RULES],
               "reason_counts": {k: dict(v) for k, v in sorted(reason_counts.items())},
               "reason_examples": reason_examples}
    with open(os.path.join(OUT, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)

    # ---------------- text summary
    L = [f"transcripts: {len(recs)}  (BENCH={BENCH})", "",
         "== XERJ arms: adoption and mechanics (counts are runs/sessions)"]
    hdr = ["agent", "arm", "suite", "n", "used_xerj", "toolsearch_called", "toolsearch_but_no_xerj",
           "first_real_tool_xerj", "xerj_calls_mean", "builtin_calls_mean", "runs_with_xerj_error",
           "xerj_result_chars_median", "grep_result_chars_median", "read_result_chars_median",
           "first_turn_prompt_tokens_median", "text_before_first_tool", "after_first_xerj"]
    L.append("\t".join(hdr))
    for row in rows:
        if row["arm"] != "grep":
            L.append("\t".join(str(row.get(h)) for h in hdr))
    L += ["", "== grep arm baselines", "agent\tsuite\tn\tcalls_mean\tturns_mean\tgrep_chars_med\tread_chars_med\tfirst_turn_prompt_tokens_med"]
    for row in rows:
        if row["arm"] == "grep":
            L.append("\t".join(str(row.get(h)) for h in ("agent", "suite", "n", "calls_mean", "turns_mean",
                                                          "grep_result_chars_median", "read_result_chars_median",
                                                          "first_turn_prompt_tokens_median")))
    L += ["", "== outcome link (descriptive only; medians)", "agent\tarms\tsuite\txerj_used\tn\tcalls\tturns\tbilled_in\tbilled_out\tcost"]
    for o in outcome:
        L.append("\t".join(str(o[h]) for h in ("agent", "arms", "suite", "xerj_used", "n", "calls_med", "turns_med",
                                                 "billed_input_med", "billed_output_med", "cost_med")))
    L += ["", "== reason rules (xerj arms; key = agent|prompt|used-xerj)"]
    names = [n for n, _, _ in REASON_RULES]
    L.append("key\t_runs\t" + "\t".join(names))
    for k, v in sorted(reason_counts.items()):
        L.append(k + "\t" + str(v["_runs"]) + "\t" + "\t".join(str(v.get(n, 0)) for n in names))
    L += ["", "rule definitions:"] + [f"  {n}: {d}" for n, d, _ in REASON_RULES]
    with open(os.path.join(OUT, "summary.txt"), "w") as f:
        f.write("\n".join(L) + "\n")
    print("\n".join(L))


if __name__ == "__main__":
    main()
