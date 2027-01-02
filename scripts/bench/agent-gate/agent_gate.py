#!/usr/bin/env python3
"""agent_gate.py: does this XERJ release save real coding agents tokens?

The release gate (docs/RELEASING.md). Real agents answer the same 16 questions
about a pinned snapshot of this repository in one project copy per arm:

  grep        the agent's own file and search tools, no XERJ
  <release>   the same tools plus only what that release's own `xerj autoindex`
              and `xerj init` write: no extra flags, no extra prompt text

Agents (--agents): claude:haiku  claude:sonnet  claude:opus
                   agy:<model>   opencode:<provider/model>

  agent_gate.py setup  --dir D --arm rc107=/path/xerj --arm rc108=/path/xerj
  agent_gate.py run    --dir D --agents claude:haiku,agy:gemini-4-neon-medium --reps 2
  agent_gate.py judge  --dir D --batches 4     blind answers for a grader
  agent_gate.py report --dir D --new rc108 --prev rc107

`run` resumes: an existing transcript is kept. The runs are real and billed or
counted against the account each tool is signed in to. `report` exits 1 when
the gate fails. Standard library only.
"""
import argparse
import collections
import glob
import hashlib
import json
import os
import queue
import random
import re
import shutil
import signal
import statistics as st
import subprocess
import sys
import threading
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
QUESTIONS = [json.loads(l) for l in open(f"{HERE}/questions.jsonl", encoding="utf-8")]
# The snapshot the questions and their reference lines were written against.
SNAPSHOT = "6dc137b19"
RULES = (
    "Answer the question below about the source tree in the current working directory, a snapshot of "
    "the XERJ repository (its engine/ and docs/ directories). Rules: (1) Answer ONLY from what you "
    "actually retrieve or read in this session. Do NOT answer from prior knowledge, because this "
    "snapshot may differ from any version you remember. (2) Cite path:line for every fact. (3) Be "
    "concise: the answer, then the citations. (4) If you cannot find it, say NOT FOUND."
)
READ_ONLY = "rg grep sed find wc head tail cat ls".split()
CLAUDE_BUDGET_USD = {"opus": "2", "sonnet": "1", "haiku": "0.5"}


def node_port(directory, arm):
    return json.load(open(f"{directory}/arms.json"))[arm]


def workspace(directory, arm):
    return f"{directory}/ws/{arm}/xerj-src"


def answering(port):
    try:
        urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=2).read()
        return True
    except OSError:
        return False


# ---------------------------------------------------------------- setup
def setup(a):
    """One node, one project copy and one `xerj init` per release."""
    d = os.path.abspath(a.dir)
    arms = dict(x.split("=", 1) for x in a.arm)
    ports = {}
    if os.path.exists(f"{d}/arms.json"):
        ports = json.load(open(f"{d}/arms.json"))
    tar = subprocess.run(["git", "-C", REPO, "archive", a.snapshot, "engine", "docs"], check=True, capture_output=True).stdout
    for arm in ["grep", *arms]:
        ws = workspace(d, arm)
        if not os.path.isdir(ws):
            os.makedirs(ws)
            subprocess.run(["tar", "-x", "-C", ws], input=tar, check=True)
    for i, (arm, binary) in enumerate(arms.items()):
        ports.setdefault(arm, a.port + 10 * len(ports))
        port, ws, own = ports[arm], workspace(d, arm), f"{d}/bin/{arm}/xerj"
        for p in (f"{d}/bin/{arm}", f"{d}/data/{arm}"):
            os.makedirs(p, exist_ok=True)
        env = dict(os.environ, XERJ_DISABLE_FEEDBACK="true", XERJ_VECTOR_BACKFILL_THREADS="2")
        pidfile = f"{d}/node-{arm}.pid"
        if os.path.exists(pidfile):
            pid = int(open(pidfile).read())
            try:
                os.kill(pid, signal.SIGTERM)
                while True:  # it flushes before it exits
                    os.kill(pid, 0)
                    time.sleep(0.5)
            except ProcessLookupError:
                pass
        shutil.copy2(binary, own)
        with open(f"{d}/node-{arm}.log", "w") as log:
            node = subprocess.Popen(
                [own, "--insecure", "--port", str(port), "--data-dir", f"{d}/data/{arm}"],
                stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=env, start_new_session=True)
        open(pidfile, "w").write(str(node.pid))
        for _ in range(120):
            if answering(port):
                break
            time.sleep(0.5)
        else:
            sys.exit(f"{arm}: no node on port {port}, see {d}/node-{arm}.log")
        url = f"http://localhost:{port}"
        r = subprocess.run([own, "autoindex", ws, "--prefix", "ax", "--url", url, "--yes"], cwd=ws, env=env, capture_output=True, text=True)
        if r.returncode not in (0, 3):
            sys.exit(f"{arm}: autoindex exit {r.returncode}\n{r.stderr[-800:]}")
        for platform in ("claude", "opencode"):
            r = subprocess.run([own, "init", "--platform", platform, "--url", url], cwd=ws, env=env, capture_output=True, text=True)
            if r.returncode:
                sys.exit(f"{arm}: init --platform {platform} exit {r.returncode}\n{r.stderr[-800:]}")
        print(f"{arm}: ready on port {port}")
        json.dump(ports, open(f"{d}/arms.json", "w"))


# ---------------------------------------------------------------- run
def command(d, agent, arm, prompt):
    """(argv, stdin, env, cwd) of one run."""
    tool, model = agent.split(":", 1)
    ws = workspace(d, arm)
    path = f"{d}/tools:/usr/local/bin:/usr/bin:/bin"
    if arm != "grep":
        path = f"{d}/bin/{arm}:{path}"
    env = {k: os.environ[k] for k in ("HOME", "USER") if k in os.environ}
    env.update(PATH=path, LANG="C.UTF-8", TERM="dumb", SHELL="/bin/bash", XERJ_DISABLE_FEEDBACK="true")
    if tool == "claude":
        allowed = ["Grep", "Glob", "Read"] + [f"Bash({c}:*)" for c in READ_ONLY]
        mcp = f"{d}/mcp-empty.json"
        if arm != "grep":
            mcp = f"{ws}/.mcp.json"
            allowed += ["mcp__xerj", f"Bash({d}/bin/{arm}/xerj:*)", "Bash(xerj:*)"]
        env.update(LOGNAME=env.get("USER", ""), DISABLE_AUTOUPDATER="1", CLAUDE_CODE_DISABLE_AUTO_MEMORY="1",
                   ENABLE_CLAUDEAI_MCP_SERVERS="false", CLAUDE_CODE_SKIP_PROMPT_HISTORY="1")
        argv = [shutil.which("claude"), "-p", "--model", model, "--output-format", "stream-json", "--verbose",
                "--max-budget-usd", CLAUDE_BUDGET_USD.get(model, "1"), "--setting-sources", "project",
                "--strict-mcp-config", "--mcp-config", mcp, "--include-hook-events", "--no-session-persistence",
                "--permission-mode", "dontAsk", "--allowedTools", ",".join(allowed), "--disallowedTools",
                "WebSearch,WebFetch,Task,Agent,Edit,Write,NotebookEdit,mcp__xerj__xerj_field_report,mcp__xerj__xerj_corpus_feedback"]
        return argv, prompt, env, ws
    if tool == "agy":
        commands = READ_ONLY + ["sort", "uniq", "cut", "echo", "printf", "pwd", "cd", "true"] + ([] if arm == "grep" else ["xerj"])
        settings = {"permissions": {"allow": [f"command({c})" for c in commands]}, "trustedWorkspaces": [ws]}
        argv = [shutil.which("agy"), "-p", prompt, "--model", model, "--output-format", "stream-json",
                "--settings", json.dumps(settings), "--no-server", "--print-timeout", "8m"]
        return argv, "", env, ws
    if tool == "opencode":
        # Read-only like the others; config from the environment, never the user's file.
        bash = {"*": "deny", **{f"{c} *": "allow" for c in READ_ONLY}}
        if arm != "grep":
            bash.update({"xerj *": "allow", f"{d}/bin/{arm}/xerj *": "allow"})
        env["OPENCODE_CONFIG_CONTENT"] = json.dumps(
            {"permission": {"edit": "deny", "webfetch": "deny", "external_directory": "deny", "bash": bash}})
        argv = [shutil.which("opencode"), "run", "--standalone", "--format", "json", "-m", model, prompt]
        return argv, "", env, ws
    sys.exit(f"unknown agent {agent}")


def transcript(d, agent, arm, qid, rep):
    return f"{d}/runs/{re.sub(r'[^A-Za-z0-9.-]+', '-', agent)}__{arm}__{qid}__r{rep}.jsonl"


OUT_OF_QUOTA = set()


def one(d, agent, arm, q, rep, timeout):
    out = transcript(d, agent, arm, q["id"], rep)
    if agent in OUT_OF_QUOTA or (os.path.exists(out) and os.path.getsize(out)):
        return
    argv, stdin, env, cwd = command(d, agent, arm, f"{RULES}\n\nQUESTION: {q['ask']}")
    started = time.time()
    try:
        r = subprocess.run(argv, cwd=cwd, env=env, input=stdin, text=True, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        print("TIMEOUT", os.path.basename(out), flush=True)
        return
    seconds = json.dumps({"gate_seconds": round(time.time() - started, 1)})
    body = r.stdout.rstrip("\n") + "\n" + seconds + "\n"
    m = measure_text(body)
    good = r.returncode == 0 and m["answer"].strip() and m["calls"]
    with open(out if good else out + ".failed", "w", encoding="utf-8") as f:
        f.write(body if good else body + r.stderr)
    if good and os.path.exists(out + ".failed"):
        os.remove(out + ".failed")
    if not good and re.search(r"FreeUsageLimitError|RESOURCE_EXHAUSTED|usage limit reached", body + r.stderr):
        # Asking again before the account's window resets only adds refusals.
        if agent not in OUT_OF_QUOTA:
            print(f"{agent}: usage limit reached, its other runs are skipped; run again later", flush=True)
        OUT_OF_QUOTA.add(agent)
    elif not good:
        print("FAILED", os.path.basename(out), r.returncode, (r.stderr or r.stdout)[-200:], flush=True)


def run(a):
    d = os.path.abspath(a.dir)
    os.makedirs(f"{d}/runs", exist_ok=True)
    os.makedirs(f"{d}/tools", exist_ok=True)
    json.dump({"mcpServers": {}}, open(f"{d}/mcp-empty.json", "w"))
    # Every arm gets the same `rg`: a grep arm without it is not a fair one.
    if a.rg or not os.path.exists(f"{d}/tools/rg"):
        rg = a.rg or shutil.which("rg")
        if not rg:
            sys.exit("no `rg` on PATH: pass --rg /path/to/rg")
        shutil.copy2(rg, f"{d}/tools/rg")
    arms = a.arms.split(",") if a.arms else ["grep", *json.load(open(f"{d}/arms.json"))]
    for arm in arms:
        if arm != "grep" and not answering(node_port(d, arm)):
            sys.exit(f"{arm}: its node does not answer, run setup again")
    agents = a.agents.split(",")
    jobs = queue.Queue()
    for rep in range(1, a.reps + 1):
        for i, q in enumerate(QUESTIONS):
            if a.questions and q["id"].split("_")[0] not in a.questions.split(","):
                continue
            # Rotate, so no arm always runs first or while the machine is busiest.
            combo = [(g, x) for g in agents for x in arms]
            k = (i + rep) % len(combo)
            for g, x in combo[k:] + combo[:k]:
                jobs.put((g, x, q, rep))

    def worker():
        while True:
            try:
                g, x, q, rep = jobs.get_nowait()
            except queue.Empty:
                return
            one(d, g, x, q, rep, a.timeout)

    threads = [threading.Thread(target=worker) for _ in range(a.parallel)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    return 1 if OUT_OF_QUOTA else 0


# ---------------------------------------------------------------- measure
def measure_text(text):
    """Billed input (fresh + cache write + cache read), output, calls, answer."""
    m = dict(billed=0, out=0, calls=0, cost=0.0, xerj=0, prefetch=0, seconds=0.0, answer="")
    claude = {}
    for line in text.splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        if not isinstance(e, dict):
            continue
        m["seconds"] = e.get("gate_seconds", m["seconds"])
        # Claude Code
        if e.get("type") == "assistant" and "message" in e:
            u = e["message"].get("usage", {})
            claude[e["message"]["id"]] = (
                u.get("input_tokens", 0) + u.get("cache_creation_input_tokens", 0) + u.get("cache_read_input_tokens", 0))
            for c in e["message"].get("content", []):
                if c.get("type") == "tool_use":
                    cmd = str(c["input"].get("command", ""))
                    m["xerj"] += c["name"].startswith("mcp__xerj") or bool(re.match(r"\S*xerj ", cmd))
        if e.get("subtype") == "hook_response" and e.get("hook_event") == "UserPromptSubmit":
            m["prefetch"] += len(e.get("stdout") or "") > 50
        if e.get("type") == "result":
            m["answer"], m["cost"] = e.get("result") or "", e.get("total_cost_usd", 0)
            use = max(e.get("modelUsage", {}).values(), default={},
                      key=lambda x: x.get("cacheReadInputTokens", 0) + x.get("inputTokens", 0))
            m["billed"] = sum(use.get(k, 0) for k in ("inputTokens", "cacheReadInputTokens", "cacheCreationInputTokens"))
            m["out"] = use.get("outputTokens", 0)
        # agy
        s = e.get("step_update") or {}
        if s:
            u = s.get("usage")
            if u and s.get("state") == "DONE":
                m["billed"] += u["input_tokens"] + u.get("cache_read_tokens", 0)
                m["out"] += u["output_tokens"]
                m["calls"] += 1
            if s.get("step_type") == "tool" and s.get("state") == "DONE":
                cmd = str(s["tool_info"].get("parameters", {}).get("CommandLine", ""))
                m["xerj"] += bool(re.search(r"(^|[;&| /])xerj ", cmd))
            m["answer"] += s.get("text_delta") or ""
        # OpenCode
        part = e.get("part") or {}
        if e.get("type") == "step_finish":
            t = part.get("tokens", {})
            m["billed"] += t.get("input", 0) + t.get("cache", {}).get("read", 0) + t.get("cache", {}).get("write", 0)
            m["out"] += t.get("output", 0) + t.get("reasoning", 0)
            m["cost"] += part.get("cost", 0) or 0
            m["calls"] += 1
        elif e.get("type") == "tool_use":
            given = part.get("state", {}).get("input", {})
            cmd = str(given.get("command", ""))
            # OpenCode calls an MCP tool from its `execute` tool: tools.xerj.xerj_search(...)
            m["xerj"] += (str(part.get("tool", "")).startswith("xerj") or "tools.xerj" in str(given.get("code", ""))
                          or bool(re.search(r"(^|[;&| /])xerj ", cmd)))
        elif e.get("type") == "text":
            m["answer"] += part.get("text", "")
    m["calls"] = m["calls"] or len(claude)
    return m


def load(d):
    runs = {}
    for f in sorted(glob.glob(f"{d}/runs/*.jsonl")):
        name = os.path.basename(f)[:-6]
        agent, arm, qid, rep = name.split("__")
        runs[agent, arm, qid, rep] = dict(measure_text(open(f, encoding="utf-8").read()), run=name)
    verdicts = {}
    if os.path.exists(f"{d}/verdicts.jsonl"):
        verdicts = {v["run"]: v["correct"] for v in map(json.loads, open(f"{d}/verdicts.jsonl"))}
    for r in runs.values():
        r["ok"] = verdicts.get(r["run"])
    return runs


def judge(a):
    """Answers shuffled, arm hidden, tool names masked; the key stays apart."""
    d = os.path.abspath(a.dir)
    by_id = {q["id"]: q for q in QUESTIONS}
    os.makedirs(f"{d}/judge", exist_ok=True)
    items, key = [], {}
    for (agent, arm, qid, rep), r in load(d).items():
        if r["ok"] is not None:
            continue
        text = re.sub(r"ws/[^/\s]+/", "ws/", r["answer"])
        text = re.sub(r"(?i)mcp__xerj__\w+|\bxerj_\w+\b|\bprefetch(ed)?\b", "[...]", text)
        jid = hashlib.sha256(("gate" + r["run"]).encode()).hexdigest()[:12]
        key[jid] = r["run"]
        q = by_id[qid]
        items.append({"jid": jid, "question": q["ask"], "answer": text,
                      "reference": {k: q[k] for k in q if k not in ("ask", "id")}})
    random.Random(7).shuffle(items)
    for i in range(a.batches):
        with open(f"{d}/judge/batch{i}.jsonl", "w", encoding="utf-8") as f:
            f.writelines(json.dumps(x) + "\n" for x in items[i :: a.batches])
    json.dump(key, open(f"{d}/judge/key.json", "w"))
    print(f"{len(items)} answers in {a.batches} batches. A grader writes judge/verdict*.jsonl lines "
          '{"jid": ..., "correct": true|false}; then run `report --join`.')


def join(d):
    key = json.load(open(f"{d}/judge/key.json"))
    with open(f"{d}/verdicts.jsonl", "a", encoding="utf-8") as out:
        done = {r["run"] for r in load(d).values() if r["ok"] is not None}
        for f in sorted(glob.glob(f"{d}/judge/verdict*.jsonl")):
            for v in map(json.loads, open(f, encoding="utf-8")):
                run_name = key.get(v["jid"])
                if run_name and run_name not in done:
                    done.add(run_name)
                    out.write(json.dumps({"run": run_name, "correct": bool(v["correct"])}) + "\n")


def compare(runs, agents, arm, base, field):
    """Sum over questions of arm / base - 1, and a 95% bootstrap interval over questions."""
    by_q = collections.defaultdict(list)
    for g in agents:
        for q in {k[2] for k in runs}:
            x = [r[field] for k, r in runs.items() if k[:3] == (g, arm, q)]
            y = [r[field] for k, r in runs.items() if k[:3] == (g, base, q)]
            if x and y:
                by_q[q].append((st.mean(x), st.mean(y)))
    pairs = [p for v in by_q.values() for p in v]
    if not pairs or not sum(p[1] for p in pairs):
        return None
    ratio = lambda ps: sum(p[0] for p in ps) / sum(p[1] for p in ps) - 1
    rnd, names = random.Random(1), sorted(by_q)
    boot = sorted(ratio([p for q in rnd.choices(names, k=len(names)) for p in by_q[q]]) for _ in range(4000))
    return ratio(pairs), boot[100], boot[3899], len(pairs)


def report(a):
    d = os.path.abspath(a.dir)
    if a.join:
        join(d)
    runs = load(d)
    agents = sorted({k[0] for k in runs})
    arms = [x for x in ["grep", a.prev, a.new] if any(k[1] == x for k in runs)]
    pct = lambda c: f"{c[0]:+.0%} [{c[1]:+.0%}, {c[2]:+.0%}]" if c else "-"
    print("| agent | arm | runs | correct | billed input | calls | used XERJ | vs grep | vs " + a.prev + " |")
    print("|---|---|---|---|---|---|---|---|---|")
    right = {}
    for g in [*agents, "ALL"]:
        members = agents if g == "ALL" else [g]
        for arm in arms:
            rs = [r for k, r in runs.items() if k[0] in members and k[1] == arm]
            if not rs:
                continue
            graded = [r["ok"] for r in rs if r["ok"] is not None]
            right[g, arm] = (sum(graded), len(graded))
            print(f"| {g} | {arm} | {len(rs)} | {sum(graded)}/{len(graded)} | {st.mean(r['billed'] for r in rs):,.0f} "
                  f"| {st.mean(r['calls'] for r in rs):.1f} | {sum(r['xerj'] + r['prefetch'] > 0 for r in rs)} "
                  f"| {pct(compare(runs, members, arm, 'grep', 'billed')) if arm != 'grep' else ''} "
                  f"| {pct(compare(runs, members, arm, a.prev, 'billed')) if arm == a.new else ''} |")
    checks = []
    vs_grep = compare(runs, agents, a.new, "grep", "billed")
    vs_prev = compare(runs, agents, a.new, a.prev, "billed")
    checks.append(("saves billed input against grep, whole 95% interval below zero", bool(vs_grep) and vs_grep[2] < 0))
    checks.append((f"uses less billed input than {a.prev}", bool(vs_prev) and vs_prev[0] < 0))
    for tool in sorted({g.split("-")[0] for g in agents}):
        c = compare(runs, [g for g in agents if g.split("-")[0] == tool], a.new, a.prev, "billed")
        checks.append((f"{tool}: no more billed input than {a.prev}", bool(c) and c[0] <= 0))
    (n1, t1), (n0, t0), (ng, tg) = (right.get(("ALL", x), (0, 0)) for x in (a.new, a.prev, "grep"))
    checks.append(("every answer graded, and as many correct as grep and " + a.prev + " within 2 points",
                   min(t1, t0, tg) > 0 and n1 / t1 >= max(n0 / t0, ng / tg) - 0.02
                   and all(r["ok"] is not None for k, r in runs.items() if k[1] in arms)))
    reps = min((len([1 for k in runs if k[:3] == (g, x, q["id"])]) for g in agents for x in arms for q in QUESTIONS), default=0)
    checks.append((f"at least 2 repeats of every cell (found {reps})", reps >= 2))
    print()
    for text, ok in checks:
        print(f"{'PASS' if ok else 'FAIL'}  {text}")
    return 0 if all(ok for _, ok in checks) else 1


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    s = p.add_subparsers(dest="cmd", required=True)
    c = s.add_parser("setup")
    c.add_argument("--dir", required=True)
    c.add_argument("--arm", action="append", required=True, metavar="NAME=BINARY")
    c.add_argument("--port", type=int, default=19800)
    c.add_argument("--snapshot", default=SNAPSHOT)
    c = s.add_parser("run")
    c.add_argument("--dir", required=True)
    c.add_argument("--agents", default="claude:haiku,claude:sonnet,claude:opus")
    c.add_argument("--arms")
    c.add_argument("--reps", type=int, default=2)
    c.add_argument("--parallel", type=int, default=4)
    c.add_argument("--questions", help="q01,q02,... (default all 16)")
    c.add_argument("--timeout", type=int, default=900)
    c.add_argument("--rg", help="ripgrep binary given to every arm (default: the one on PATH)")
    c = s.add_parser("judge")
    c.add_argument("--dir", required=True)
    c.add_argument("--batches", type=int, default=4)
    c = s.add_parser("report")
    c.add_argument("--dir", required=True)
    c.add_argument("--new", required=True)
    c.add_argument("--prev", required=True)
    c.add_argument("--join", action="store_true", help="add judge/verdict*.jsonl to verdicts.jsonl first")
    a = p.parse_args()
    sys.exit({"setup": setup, "run": run, "judge": judge, "report": report}[a.cmd](a) or 0)


if __name__ == "__main__":
    main()
