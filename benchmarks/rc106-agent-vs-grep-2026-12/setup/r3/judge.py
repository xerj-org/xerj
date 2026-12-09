#!/usr/bin/env python3
"""Round-3 blind judge driver (stdlib only).

  python3 -I setup/r3/judge.py ANALYSIS_DIR [--model sonnet] [--chunk 10] [--parallel 3] [--dry-run]

Reads ANALYSIS_DIR/judge_queue.jsonl (analyze.py --multi: no arm, no agent, shuffled) and
ANALYSIS_DIR/judge_verdicts.jsonl (kept: only jids without a verdict are sent). Items are
grouped by (suite, qid) and sent in chunks to `claude -p --model <model>` with no tools, from an
empty scratch dir, with the round-2 rubrics (judge_rubrics.qa.md for qa; judge_rubrics.
corp_memory.md for corp_qa and memory; ref_qa: the record's own grader_note under the qa general
rules) and judge_instructions.txt. The judge never sees judge_key.json. Every answer must come
back with exactly one verdict line; a chunk whose output does not cover its jids exactly is
retried once, then left out (reported). Raw outputs: ANALYSIS_DIR/judge_raw/; cost per call:
ANALYSIS_DIR/judge_calls.jsonl.
"""
import json, os, subprocess, sys, collections, concurrent.futures, hashlib, re, tempfile

BENCH = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
A = os.path.abspath(sys.argv[1])
opt = lambda k, d: sys.argv[sys.argv.index(k) + 1] if k in sys.argv else d
MODEL = opt("--model", "sonnet"); CHUNK = int(opt("--chunk", "10")); PAR = int(opt("--parallel", "3"))
DRY = "--dry-run" in sys.argv
CLAUDE = os.path.realpath(os.popen("command -v claude").read().strip())
queue = [json.loads(l) for l in open(os.path.join(A, "judge_queue.jsonl")) if l.strip()]
vpath = os.path.join(A, "judge_verdicts.jsonl")
done = set()
if os.path.isfile(vpath):
    done = {json.loads(l)["jid"] for l in open(vpath) if l.strip()}
todo = [q for q in queue if q["jid"] not in done]
QA_RUB = open(os.path.join(BENCH, "judge_rubrics.qa.md")).read()
CM_RUB = open(os.path.join(BENCH, "judge_rubrics.corp_memory.md")).read()
INSTR = open(os.path.join(BENCH, "judge_instructions.txt")).read()
QA_GENERAL = "\n".join(QA_RUB.splitlines()[:6])


def rubric(item):
    s = item["suite"]
    if s == "qa":
        return QA_RUB
    if s in ("corp_qa", "memory"):
        return CM_RUB
    return (QA_GENERAL + "\n\nref_qa items (reference code questions about peer projects): apply the item's "
            "reference.grader_note exactly (it lists what is required for `correct` and which values are wrong); "
            "must_match / must_not_match are advisory.")


def prompt(items):
    lines = [json.dumps({k: v for k, v in it.items()}, ensure_ascii=False) for it in items]
    return (
        "You are the blind grader of a benchmark. You have no tools: grade only from the text below.\n\n"
        "=== GRADING INSTRUCTIONS ===\n" + INSTR + "\n\n=== RUBRIC (written before grading; apply it identically "
        "to every answer of a question) ===\n" + rubric(items[0]) + "\n\n=== ITEMS (one JSON object per line; all "
        "for the same question) ===\n" + "\n".join(lines) + "\n\n=== OUTPUT ===\n"
        "Reply with exactly one JSON object per item and NOTHING else (no prose, no code fence), one per line, "
        "in the same order:\n{\"jid\": \"<jid>\", \"correct\": true|false, \"grade\": \"correct|partial|incorrect\", "
        "\"note\": \"<one short line: what decided it>\"}\n")


def call(key, items, attempt):
    tag = hashlib.sha256((key + "|" + ",".join(i["jid"] for i in items) + f"|{attempt}").encode()).hexdigest()[:12]
    raw = os.path.join(A, "judge_raw", f"{key.replace('|', '__')}.{tag}.json")
    os.makedirs(os.path.dirname(raw), exist_ok=True)
    p = prompt(items)
    with tempfile.TemporaryDirectory(prefix="judge.") as d:
        empty = os.path.join(d, "mcp.json"); open(empty, "w").write('{"mcpServers":{}}')
        env = {"HOME": os.environ["HOME"], "PATH": "/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8",
               "DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
               "ENABLE_CLAUDEAI_MCP_SERVERS": "false", "CLAUDE_CODE_SKIP_PROMPT_HISTORY": "1"}
        cmd = [CLAUDE, "-p", "--model", MODEL, "--output-format", "json", "--tools", "", "--setting-sources", "project",
               "--strict-mcp-config", "--mcp-config", empty, "--disable-slash-commands", "--no-session-persistence",
               "--permission-mode", "dontAsk", "--max-budget-usd", "2"]
        r = subprocess.run(cmd, input=p, capture_output=True, text=True, cwd=d, env=env, timeout=900)
    open(raw, "w").write(json.dumps({"key": key, "jids": [i["jid"] for i in items], "attempt": attempt,
                                     "stdout": r.stdout, "stderr": r.stderr[-2000:], "rc": r.returncode}))
    try:
        res = json.loads(r.stdout)
    except Exception:
        return None, 0.0
    text = res.get("result") or ""
    cost = res.get("total_cost_usd") or 0.0
    with open(os.path.join(A, "judge_calls.jsonl"), "a") as f:
        f.write(json.dumps({"key": key, "n": len(items), "attempt": attempt, "cost": cost, "raw": raw,
                            "model": MODEL}) + "\n")
    out = {}
    for line in text.splitlines():
        line = line.strip().strip(",")
        if not line.startswith("{"):
            continue
        try:
            d = json.loads(line)
        except Exception:
            continue
        if isinstance(d.get("jid"), str) and isinstance(d.get("correct"), bool):
            out[d["jid"]] = d
    want = {i["jid"] for i in items}
    if set(out) != want:
        return None, cost
    return [out[i["jid"]] for i in items], cost


groups = collections.defaultdict(list)
for it in todo:
    groups[f"{it['suite']}|{it['qid']}"].append(it)
chunks = [(k, v[i:i + CHUNK]) for k, v in sorted(groups.items()) for i in range(0, len(v), CHUNK)]
print(f"{len(todo)} items without a verdict in {len(groups)} questions -> {len(chunks)} calls ({MODEL})")
if DRY:
    print(prompt(chunks[0][1])[:3000] if chunks else "")
    sys.exit(0)
total, failed = 0.0, []


def work(kc):
    k, items = kc
    for attempt in (1, 2):
        v, c = call(k, items, attempt)
        if v:
            return k, items, v, c
    return k, items, None, c


with concurrent.futures.ThreadPoolExecutor(PAR) as ex:
    for k, items, v, c in ex.map(work, chunks):
        total += c
        if v is None:
            failed.append(k); print("FAILED", k, len(items)); continue
        with open(vpath, "a") as f:
            for d in v:
                f.write(json.dumps({"jid": d["jid"], "correct": d["correct"], "grade": d.get("grade"),
                                    "qid": k.split("|", 1)[1], "note": (d.get("note") or "")[:300],
                                    "judge": f"claude-{MODEL} (setup/r3/judge.py)"}) + "\n")
        print(f"ok {k} {len(items)} items ${c:.3f}")
print(f"judge cost this invocation ${total:.2f}; failed chunks: {failed}")
