#!/usr/bin/env python3
"""Offline (no LLM) token measurement of search outputs an agent reads.

For the 30 ground-truth questions of benchmarks/rc106-agent-vs-grep-2026-12
(16 code, 14 docs) and a seeded sample of real agent rg/grep/Grep calls mined
from that benchmark's transcripts, run each search method and record the
bytes of what the agent would read, an approximate token count (bytes/4, an
approximation, not a tokenizer), and whether the ground-truth file / line
appears in it.

Methods
  a  raw rg/grep as the agent ran it (Bash), or `rg -n` equivalent of a Grep call
  b  the Claude Code Grep tool's recorded output (from the transcript)
  c  `xerj search` CLI as shipped (rc.106 candidate), question text
  d  MCP xerj_search (rc.106 compact replies), question text
  e  new: `xerj rg`/`xerj grep` (same args as a/b), `xerj find` (question text),
     and the prefetch hook block (UserPromptSubmit, question prompt)

Usage: measure.py --new-bin PATH --old-bin PATH --url URL --bench DIR --out DIR
Every raw output is written under --out so each number can be re-read.
"""
import argparse
import glob
import hashlib
import json
import os
import random
import re
import shutil
import subprocess
import time

CODE_ROOT = "/home/make/ai/xerj-bench-data/corpus/xerj-6dc137b19"
CORP_ROOT = "/home/make/ai/xerj-bench-data/corpus/corp-brain-6dc137b19"
SCRATCH_RE = re.compile(r"/home/make/ai/xerj-bench-data/scratch-runs/[^\s'\"]*?/tree")
# rg/grep as Claude Code's Bash tool runs them (bundled ripgrep; embedded ugrep with
# --ignore-files --hidden -I ...): wrapper scripts, see token-cli/shim/.
SHIM = os.environ.get("XERJ_MEASURE_SHIM", "/home/make/ai/xerj-bench-data/token-cli/shim")
HERE = os.path.dirname(os.path.abspath(__file__))
HOOK = os.path.join(HERE, "..", "..", "packaging", "npm", "xerj", "lib", "hook.cjs")
NODE = os.environ.get("NODE", "/home/make/ai/xerj-bench-data/node/current/bin/node")
SEP = "@@XERJ-MEASURE-CALL "  # separates two calls' outputs inside one saved file (not counted)
RULES = ("Answer the question below about the source tree in the current working directory. "
         "Cite path:line for every fact.")


def sh(cmd, cwd, env=None, timeout=60, shell=False):
    t0 = time.time()
    try:
        e = {**os.environ, **(env or {})}
        e["PATH"] = SHIM + ":" + e.get("PATH", "")
        p = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, shell=shell, stdin=subprocess.DEVNULL,
                           env=e, executable="/bin/bash" if shell else shutil.which(cmd[0], path=e["PATH"]))
        out = p.stdout.decode("utf-8", "replace")
        code = p.returncode
    except subprocess.TimeoutExpired:
        out, code = "", -9
    return out, code, time.time() - t0


def norm_path(p, root):
    p = p.strip().strip("'\"")
    for r in (root + "/", CODE_ROOT + "/", CORP_ROOT + "/"):
        if p.startswith(r):
            p = p[len(r):]
    p = SCRATCH_RE.sub("", p).lstrip("/") if "scratch-runs" in p else p
    return p[2:] if p.startswith("./") else p


LOC_RE = re.compile(r"((?:[\w.@+-]+/)*[\w.@+-]+\.[A-Za-z0-9]+)(?::|#L| line )(\d+)")
GROUP_LINE_RE = re.compile(r"^\s{0,3}(\d+)[:-]\s")
HEADER_RE = re.compile(r"^((?:[\w.@+-]+/)*[\w.@+-]+\.[A-Za-z0-9]+)$")


def cited(text, root, single_file=None):
    """(file, line) pairs an output cites, across the formats measured."""
    pairs, files = set(), set()
    cur = single_file
    for raw in text.splitlines():
        if raw.startswith(SEP):
            # Next call's output: its own single-file context, no header carried over.
            single_file = raw[len(SEP):].strip() or None
            cur = single_file
            continue
        line = raw.replace("─── ", "")
        h = HEADER_RE.match(line.strip())
        if h and not line.startswith(" "):
            cur = norm_path(h.group(1), root)
            files.add(cur)
            continue
        g = GROUP_LINE_RE.match(line)
        if g and cur:
            pairs.add((cur, int(g.group(1))))
            continue
        for m in LOC_RE.finditer(line):
            f = norm_path(m.group(1), root)
            files.add(f)
            pairs.add((f, int(m.group(2))))
        if single_file and re.match(r"^(\d+)[:-]", line):
            pairs.add((single_file, int(line.split(":")[0].split("-")[0])))
        for tok in re.findall(r"(?:[\w.@+-]+/)+[\w.@+-]+\.[A-Za-z0-9]+", line):
            files.add(norm_path(tok, root))
    return pairs, files


def truth_hit(text, q, root, single_file=None, slack=3):
    pairs, files = cited(text, root, single_file)
    tf = q["truth_file"]
    file_hit = any(f == tf or f.endswith("/" + tf) or tf.endswith("/" + f) for f in files) or \
        any(f == tf for f, _ in pairs)
    line_hit = any((f == tf or f.endswith("/" + tf)) and any(abs(n - t) <= slack for t in q["truth_lines"])
                   for f, n in pairs)
    return file_hit, line_hit


def tool_calls(path):
    """Ordered (tool_use, result_text) pairs from a stream-json transcript."""
    uses, results = [], {}
    for line in open(path):
        try:
            o = json.loads(line)
        except ValueError:
            continue
        msg = o.get("message") if isinstance(o, dict) else None
        if not isinstance(msg, dict) or not isinstance(msg.get("content"), list):
            continue
        for c in msg["content"]:
            if not isinstance(c, dict):
                continue
            if c.get("type") == "tool_use":
                uses.append(c)
            elif c.get("type") == "tool_result":
                cont = c.get("content")
                if isinstance(cont, list):
                    cont = "".join(x.get("text", "") for x in cont if isinstance(x, dict))
                results[c.get("tool_use_id")] = cont or ""
    return [(u, results.get(u["id"])) for u in uses]


def hookfns(items, xbin):
    p = subprocess.run([NODE, os.path.join(HERE, "hookfns.cjs"), HOOK, xbin],
                       input="".join(json.dumps(i) + "\n" for i in items).encode(), capture_output=True)
    return [json.loads(l) for l in p.stdout.decode().splitlines()]


def map_cmd(cmd, root):
    return SCRATCH_RE.sub(root, cmd)


def search_calls(path, root, xbin, limit=None):
    """Grep tool calls and rewritable Bash rg/grep calls, with recorded results."""
    out = []
    pairs = tool_calls(path)
    cands = []
    for u, res in pairs:
        if res is None:
            continue
        if u["name"] == "Grep":
            cands.append(("grep", u["input"], res))
        elif u["name"] == "Bash" and re.search(r"(^|[;&|(]\s*|\s)(rg|grep|egrep)\s", u["input"].get("command", "")):
            cands.append(("bash", u["input"], res))
    if not cands:
        return out
    info = hookfns([{"grep": c[1]} if c[0] == "grep" else {"cmd": map_cmd(c[1]["command"], root)} for c in cands], xbin)
    for (kind, inp, res), fn in zip(cands, info):
        if kind == "grep" and fn.get("args"):
            g = dict(inp)
            if isinstance(g.get("path"), str):
                g["path"] = map_cmd(g["path"], root)
            args = hookfns([{"grep": g}], xbin)[0]["args"]
            out.append({"kind": "grep", "input": g, "recorded": res, "xargs": args})
        elif kind == "bash" and fn.get("rewritten"):
            out.append({"kind": "bash", "cmd": map_cmd(inp["command"], root), "rewritten": fn["rewritten"], "recorded": res})
        if limit and len(out) >= limit:
            break
    return out


def rg_equiv(g):
    """The `rg` command line Claude Code's Grep tool runs for an input (approximation:
    -n for content mode, -l / -c for the other modes, no head_limit)."""
    a = ["rg", "--no-heading", "--color", "never"]
    mode = g.get("output_mode", "files_with_matches")
    a += {"files_with_matches": ["-l"], "count": ["-c"]}.get(mode, ["-n"])
    if g.get("-i"):
        a.append("-i")
    for f in ("-A", "-B", "-C"):
        if isinstance(g.get(f), int) and mode == "content":
            a.append(f"{f}{g[f]}")
    if g.get("glob"):
        a += ["-g", g["glob"]]
    if g.get("type"):
        a += ["-t", g["type"]]
    a += ["-e", g["pattern"]]
    if g.get("path"):
        a.append(g["path"])
    return a


def mcp_search(old_bin, url, prefix, query, cwd):
    reqs = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "measure", "version": "0"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "xerj_search", "arguments": {"query": query, "prefix": prefix}}},
    ]
    t0 = time.time()
    p = subprocess.run([old_bin, "mcp", "--url", url], input="".join(json.dumps(r) + "\n" for r in reqs).encode(),
                       capture_output=True, cwd=cwd, timeout=60)
    for line in p.stdout.decode("utf-8", "replace").splitlines():
        try:
            o = json.loads(line)
        except ValueError:
            continue
        if o.get("id") == 2:
            content = (o.get("result") or {}).get("content") or []
            return "".join(c.get("text", "") for c in content), time.time() - t0
    return "", time.time() - t0


def prefetch(new_bin, url, prefix, root, ask):
    ev = {"hook_event_name": "UserPromptSubmit", "session_id": "measure", "cwd": root,
          "prompt": RULES + "\n\nQUESTION: " + ask}
    t0 = time.time()
    p = subprocess.run([NODE, HOOK, "--mode", "prefetch", "--url", url, "--prefix", prefix, "--xerj-cmd", new_bin,
                        "--cap", "1400", "--k", "6"], input=json.dumps(ev).encode(), capture_output=True, timeout=30,
                       env={**os.environ, "XERJ_HOOKS_STATE": "/tmp/claude-1000/xerj-measure-state"})
    ms = time.time() - t0
    try:
        return json.loads(p.stdout)["hookSpecificOutput"]["additionalContext"], ms
    except (ValueError, KeyError, TypeError):
        return "", ms


def save(outdir, name, text):
    path = os.path.join(outdir, name)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    return os.path.relpath(path, outdir)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--new-bin", required=True)
    ap.add_argument("--old-bin", required=True)
    ap.add_argument("--url", required=True)
    ap.add_argument("--bench", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--sample", type=int, default=40)
    ap.add_argument("--seed", type=int, default=7)
    a = ap.parse_args()
    env = {"XERJ_URL": a.url}
    rows = []
    qsets = [(json.loads(l), CODE_ROOT, "ax", "code") for l in open(os.path.join(a.bench, "questions.jsonl"))] + \
            [(json.loads(l), CORP_ROOT, "corp", "corp") for l in open(os.path.join(a.bench, "corp", "questions_corp.jsonl"))]
    for q, root, prefix, suite in qsets:
        qid = q["id"]
        rec = {"qid": qid, "suite": suite, "methods": {}}
        # Query methods on the question text.
        out, code, dt = sh([a.old_bin, "search", "--prefix", prefix, q["ask"]], root, env)
        rec["methods"]["c_search_cli"] = (save(a.out, f"q/{qid}/c_search_cli.txt", out), out, dt)
        out, dt = mcp_search(a.old_bin, a.url, prefix, q["ask"], root)
        rec["methods"]["d_mcp_search"] = (save(a.out, f"q/{qid}/d_mcp_search.txt", out), out, dt)
        out, code, dt = sh([a.new_bin, "find", "--prefix", prefix, q["ask"]], root, env)
        rec["methods"]["e_find"] = (save(a.out, f"q/{qid}/e_find.txt", out), out, dt)
        out, dt = prefetch(a.new_bin, a.url, prefix, root, q["ask"])
        rec["methods"]["e_prefetch"] = (save(a.out, f"q/{qid}/e_prefetch.txt", out), out, dt)
        # The agent's own first two searches in the grep arm (first transcript with any).
        pats = sorted(glob.glob(os.path.join(a.bench, "runs", f"*grep__{qid}__r*.jsonl")) +
                      glob.glob(os.path.join(a.bench, "runs", "corp_qa", f"*__grep__{qid}__r*.jsonl")))
        calls = []
        for tp in pats:
            calls = search_calls(tp, root, a.new_bin, limit=2)
            if calls:
                rec["transcript"] = os.path.relpath(tp, a.bench)
                break
        agg = {"a_raw": "", "b_grep_tool": "", "e_xerj_rg": ""}
        times = {"a_raw": 0.0, "b_grep_tool": 0.0, "e_xerj_rg": 0.0}
        for i, c in enumerate(calls):
            if c["kind"] == "grep":
                raw, _, dt = sh(rg_equiv(c["input"]), root)
                new, _, dt2 = sh([a.new_bin, "rg"] + c["xargs"], root, env)
                rec_txt = c["recorded"]
                p = c["input"].get("path")
                single = norm_path(p, root) if p and os.path.isfile(os.path.join(root, p)) else ""
            else:
                raw, _, dt = sh(c["cmd"], root, shell=True)
                new, _, dt2 = sh(c["rewritten"], root, env, shell=True)
                rec_txt = raw  # a Bash call has no Grep-tool rendering; count what it printed
                single = ""
            for k, v in (("a_raw", raw), ("b_grep_tool", rec_txt), ("e_xerj_rg", new)):
                agg[k] += f"{SEP}{single}\n" + v + ("" if v.endswith("\n") or not v else "\n")
            times["a_raw"] += dt
            times["e_xerj_rg"] += dt2
        rec["calls"] = [{k: v for k, v in c.items() if k != "recorded"} for c in calls]
        if calls:
            for k, v in agg.items():
                rec["methods"][k] = (save(a.out, f"q/{qid}/{k}.txt", v), v, times[k], None)
        rows.append(rec)
        print(qid, {k: len(v[1].encode()) for k, v in rec["methods"].items()}, flush=True)

    # Seeded sample of real agent calls (all transcripts, all suites).
    allt = sorted(glob.glob(os.path.join(a.bench, "runs", "**", "*.jsonl"), recursive=True))
    rnd = random.Random(a.seed)
    rnd.shuffle(allt)
    sample = []
    seen = set()
    for tp in allt:
        if len(sample) >= a.sample:
            break
        root = CORP_ROOT if "/corp_qa/" in tp else CODE_ROOT
        for c in search_calls(tp, root, a.new_bin):
            key = hashlib.sha1(json.dumps(c.get("input") or c.get("cmd"), sort_keys=True).encode()).hexdigest()
            if key in seen:
                continue
            seen.add(key)
            c["root"], c["transcript"] = root, os.path.relpath(tp, a.bench)
            sample.append(c)
            break
    srows = []
    for i, c in enumerate(sample):
        root = c["root"]
        if c["kind"] == "grep":
            raw, _, dt = sh(rg_equiv(c["input"]), root)
            new, _, dt2 = sh([a.new_bin, "rg"] + c["xargs"], root, env)
            rec_txt = c["recorded"]
        else:
            raw, _, dt = sh(c["cmd"], root, shell=True)
            new, _, dt2 = sh(c["rewritten"], root, env, shell=True)
            rec_txt = c["recorded"]
        save(a.out, f"sample/{i:02d}_a_raw.txt", raw)
        save(a.out, f"sample/{i:02d}_b_recorded.txt", rec_txt)
        save(a.out, f"sample/{i:02d}_e_xerj.txt", new)
        srows.append({"i": i, "kind": c["kind"], "transcript": c["transcript"],
                      "call": c.get("input") or c.get("cmd"), "xerj": c.get("xargs") or c.get("rewritten"),
                      "a_bytes": len(raw.encode()), "b_bytes": len(rec_txt.encode()), "e_bytes": len(new.encode()),
                      "a_s": round(dt, 3), "e_s": round(dt2, 3)})
    # Summaries.
    qs = {q["id"]: q for q, *_ in qsets}
    roots = {q["id"]: r for q, r, *_ in qsets}
    summary = {}
    per_q = []
    for rec in rows:
        q = qs[rec["qid"]]
        line = {"qid": rec["qid"], "suite": rec["suite"]}
        for m, v in rec["methods"].items():
            text = v[1]
            single = v[3] if len(v) > 3 else None
            fh, lh = truth_hit(text, q, roots[rec["qid"]], single)
            b = sum(len(l.encode()) + 1 for l in text.splitlines() if not l.startswith(SEP))
            line[m] = {"bytes": b, "file_hit": fh, "line_hit": lh, "s": round(v[2], 3), "raw": v[0]}
            s = summary.setdefault((rec["suite"], m), {"n": 0, "bytes": [], "file_hit": 0, "line_hit": 0, "s": []})
            s["n"] += 1
            s["bytes"].append(b)
            s["file_hit"] += fh
            s["line_hit"] += lh
            s["s"].append(v[2])
        per_q.append(line)
    with open(os.path.join(a.out, "results.json"), "w") as f:
        json.dump({"per_question": per_q, "sample": srows,
                   "summary": {f"{k[0]}/{k[1]}": v for k, v in summary.items()}}, f, indent=1)
    med = lambda xs: sorted(xs)[len(xs) // 2] if xs else 0
    lines = ["| suite | method | n | median bytes | mean bytes | ≈tokens (mean/4) | truth file | truth line ±3 | median s |",
             "|---|---|---|---|---|---|---|---|---|"]
    for (suite, m), s in sorted(summary.items()):
        mean = sum(s["bytes"]) / max(s["n"], 1)
        lines.append(f"| {suite} | {m} | {s['n']} | {med(s['bytes'])} | {mean:.0f} | {mean / 4:.0f} | "
                     f"{s['file_hit']}/{s['n']} | {s['line_hit']}/{s['n']} | {med(s['s']):.2f} |")
    if srows:
        tot = {k: sum(r[k] for r in srows) for k in ("a_bytes", "b_bytes", "e_bytes")}
        lines += ["", f"Sample of {len(srows)} real agent calls (seed {a.seed}): total bytes raw a={tot['a_bytes']} "
                  f"recorded b={tot['b_bytes']} xerj e={tot['e_bytes']}; median a={med([r['a_bytes'] for r in srows])} "
                  f"b={med([r['b_bytes'] for r in srows])} e={med([r['e_bytes'] for r in srows])}"]
    with open(os.path.join(a.out, "summary.md"), "w") as f:
        f.write("\n".join(lines) + "\n")
    print("\n".join(lines))


if __name__ == "__main__":
    main()
