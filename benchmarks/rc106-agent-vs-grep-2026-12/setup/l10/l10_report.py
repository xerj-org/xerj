#!/usr/bin/env python3
"""Lane 10 (2026-12-09): memory suite, grep vs cand-memory (and the round-3 cand-mcp-named runs).

  python3 -I setup/l10/l10_report.py queue  RUNS_DIR ANALYSIS_DIR          blind judge queue + key
  python3 -I setup/l10/l10_report.py report RUNS_DIR LOGS_DIR ANALYSIS_DIR [--md OUT.md] [--json OUT.json]
  python3 -I setup/l10/l10_report.py causes RUNS_DIR [ARM ...]             per-session cause breakdown

RUNS_DIR is a run.sh RUNS_DIR (transcripts under RUNS_DIR/memory/). Metrics are the round-3
definitions (analyze.py / setup/r3/r3_report.py): per run the sessions D (distractor), A and B
are summed; billed input = input + cache creation + cache read of the main model (the init
event's model, from result.modelUsage); turns = num_turns; wall = duration_ms; cost =
total_cost_usd. Correct = the blind verdict per session-B question (setup/r3/judge.py on the
queue written by `queue`, same item shape, redaction and rubric as analyze.py --multi).
Deltas vs grep: paired by (agent, scenario), mean over repeats, 95 % bootstrap CI (2000
resamples, seed 20261209) of sum(arm)/sum(grep) - 1, two-sided sign test. Nothing is estimated.
"""
import collections, glob, hashlib, importlib.util, json, math, os, random, statistics, sys

BENCH = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
spec = importlib.util.spec_from_file_location("analyze", os.path.join(BENCH, "analyze.py"))
AN = importlib.util.module_from_spec(spec); spec.loader.exec_module(AN)
SCEN = {}
for l in open(os.path.join(BENCH, "corp", "memory_scenarios.jsonl")):
    if l.strip():
        d = json.loads(l); SCEN[d["id"]] = d


def session(path):
    init = res = None; calls = []; msgs = collections.OrderedDict()
    for l in open(path, errors="replace"):
        try:
            e = json.loads(l)
        except json.JSONDecodeError:
            continue
        t = e.get("type")
        if t == "system" and e.get("subtype") == "init" and init is None:
            init = e
        elif t == "result":
            res = e
        elif t == "assistant":
            m = e["message"]; msgs.setdefault(m.get("id"), m.get("usage") or {})
            for c in m.get("content") or []:
                if c.get("type") == "tool_use":
                    calls.append(c["name"])
    model = (init or {}).get("model", "")
    mu = (res or {}).get("modelUsage") or {}
    u = mu.get(model) or next((v for k, v in mu.items() if k.startswith(model) or model.startswith(k)), None)
    if u is None and mu:
        u = max(mu.values(), key=lambda v: v.get("inputTokens", 0) + v.get("cacheReadInputTokens", 0))
    u = u or {}
    first = list(msgs.values())[0] if msgs else {}
    return {"in": u.get("inputTokens", 0) + u.get("cacheCreationInputTokens", 0) + u.get("cacheReadInputTokens", 0),
            "out": u.get("outputTokens", 0), "turns": (res or {}).get("num_turns") or 0,
            "wall": ((res or {}).get("duration_ms") or 0) / 1000, "cost": (res or {}).get("total_cost_usd") or 0,
            "api": len(msgs), "tools": collections.Counter(calls), "answer": (res or {}).get("result") or "",
            "subtype": (res or {}).get("subtype"),
            "first_in": first.get("input_tokens", 0) + first.get("cache_creation_input_tokens", 0)
            + first.get("cache_read_input_tokens", 0)}


def runs(runs_dir):
    out = []
    for p in sorted(glob.glob(os.path.join(runs_dir, "memory", "*.jsonl"))):
        b = os.path.basename(p)
        if ".sess" in b:
            continue
        agent, arm, qid, rep = b[:-len(".jsonl")].split("__")
        parts = {"B": session(p)}
        for tag in ("sessA", "sessD"):
            q = p[:-len(".jsonl")] + f".{tag}.jsonl"
            if os.path.isfile(q):
                parts[tag[-1]] = session(q)
        tot = {k: sum(s[k] for s in parts.values()) for k in ("in", "out", "turns", "wall", "cost", "api")}
        out.append({"agent": agent, "arm": arm, "qid": qid, "rep": int(rep[1:]), "file": os.path.relpath(p, runs_dir),
                    "parts": parts, **tot, "answer": parts["B"]["answer"]})
    return out


def cmd_queue(runs_dir, adir):
    os.makedirs(adir, exist_ok=True)
    kp = os.path.join(adir, "judge_key.json")
    salt = json.load(open(kp)).get("salt") if os.path.isfile(kp) else os.urandom(16).hex()
    items, key = [], {}
    for r in runs(runs_dir):
        red, nred = AN.redact(r["answer"])
        sha = hashlib.sha256(r["answer"].encode()).hexdigest()
        for k, mq in enumerate(SCEN[r["qid"]]["session_b_questions"], 1):
            qid2 = mq.get("id") or f"{r['qid']}_q{k}"
            jid = hashlib.sha256(f"{salt}|{r['agent']}|memory|{r['arm']}|{r['qid']}|{r['rep']}|{k}|{sha}".encode()).hexdigest()[:16]
            ac = AN.auto_check(mq, red)
            ref = {x: v for x, v in mq.items() if x not in ("id", *AN.QUESTION_TEXT_KEYS)}
            items.append({"jid": jid, "suite": "memory", "qid": qid2, "class": "memory", "scenario": r["qid"],
                          "question_no": k, "question": mq["q"], "reference": ref,
                          **({"auto_check": ac} if ac else {}), "answer": red})
            key[jid] = {"agent": r["agent"], "suite": "memory", "arm": r["arm"], "qid": r["qid"], "question_no": k,
                        "question_id": qid2, "rep": r["rep"], "file": r["file"], "answer_sha256": sha, "redactions": nred}
    items.sort(key=lambda d: d["jid"]); random.Random(20261209).shuffle(items)
    with open(os.path.join(adir, "judge_queue.jsonl"), "w") as f:
        f.writelines(json.dumps(i, ensure_ascii=False) + "\n" for i in items)
    json.dump({"note": "jid -> run. Do not show this file to the judge.", "salt": salt, "items": key},
              open(kp, "w"), indent=1, sort_keys=True)
    print(f"{len(items)} items -> {adir}/judge_queue.jsonl")


def binom(k, n):
    if n == 0:
        return None
    return min(1.0, 2 * sum(math.comb(n, i) for i in range(0, min(k, n - k) + 1)) / 2 ** n)


def paired(rs, arm, field, base="grep", seed=20261209):
    def per_q(a):
        d = collections.defaultdict(list)
        for x in rs:
            if x["arm"] == a:
                d[x["pq"]].append(x[field])
        return {q: statistics.fmean(v) for q, v in d.items()}
    t, b = per_q(arm), per_q(base)
    qs = sorted(set(t) & set(b))
    if not qs:
        return None
    ratio = lambda Q: sum(t[q] for q in Q) / sum(b[q] for q in Q) - 1
    rnd = random.Random(seed)
    boots = sorted(ratio([rnd.choice(qs) for _ in qs]) for _ in range(2000))
    w = sum(t[q] < b[q] for q in qs); l = sum(t[q] > b[q] for q in qs)
    return {"q": len(qs), "delta": ratio(qs), "lo": boots[49], "hi": boots[1949], "wins": w, "losses": l, "p": binom(min(w, l), w + l)}


def paired_acc(rs, arm, base="grep", seed=20261209):
    def per_q(a):
        d = collections.defaultdict(list)
        for x in rs:
            if x["arm"] == a and x["items"]:
                d[x["pq"]].append(x["correct"] / x["items"])
        return {q: statistics.fmean(v) for q, v in d.items()}
    t, b = per_q(arm), per_q(base)
    qs = sorted(set(t) & set(b))
    if not qs:
        return None
    diff = lambda Q: statistics.fmean(t[q] - b[q] for q in Q)
    rnd = random.Random(seed)
    boots = sorted(diff([rnd.choice(qs) for _ in qs]) for _ in range(2000))
    return {"delta": diff(qs), "lo": boots[49], "hi": boots[1949], "better": sum(t[q] > b[q] for q in qs),
            "worse": sum(t[q] < b[q] for q in qs)}


def hook_log(logs_dir, r):
    out = collections.Counter(); ms = []
    base = os.path.join(logs_dir, "memory", r["file"].split("/")[-1][:-len(".jsonl")])
    for tag in ("", ".sessA", ".sessD"):
        p = base + tag + ".hooks.jsonl"
        if os.path.isfile(p):
            for l in open(p):
                if l.strip():
                    e = json.loads(l); out[f"{e.get('event')}:{e.get('outcome')}"] += 1
                    if e.get("event") == "UserPromptSubmit" and e.get("ms") is not None:
                        ms.append(e["ms"])
    return out, ms


def cmd_report(runs_dir, logs_dir, adir):
    key = json.load(open(os.path.join(adir, "judge_key.json")))["items"]
    verd = {}
    vp = os.path.join(adir, "judge_verdicts.jsonl")
    if os.path.isfile(vp):
        for l in open(vp):
            if l.strip():
                d = json.loads(l); verd[d["jid"]] = bool(d["correct"])
    by_run = collections.defaultdict(list)
    for jid, k in key.items():
        by_run[(k["agent"], k["arm"], k["qid"], k["rep"])].append(jid)
    rows = []
    for r in runs(runs_dir):
        j = by_run.get((r["agent"], r["arm"], r["qid"], r["rep"]), [])
        r["items"] = len(j) if j and all(x in verd for x in j) else None
        r["correct"] = sum(verd[x] for x in j) if r["items"] else None
        r["pq"] = r["agent"] + "|" + r["qid"]
        r["hooks"], r["ups_ms"] = hook_log(logs_dir, r)
        rows.append(r)
    agents = sorted({r["agent"] for r in rows}) + ["all (pooled)"]
    arms = ["grep"] + sorted({r["arm"] for r in rows} - {"grep"})
    med = lambda xs: statistics.median(xs) if xs else None
    out = ["| agent | arm | runs | correct | median billed in | mean billed in | billed in / correct | median turns | "
           "median wall s | total cost | Δ billed in [95% CI] | sign W/L (p) | Δ turns [95% CI] | Δ wall [95% CI] | Δ acc [95% CI] |",
           "|" + "---|" * 15]
    summ = {}
    for ag in agents:
        rs = rows if ag == "all (pooled)" else [r for r in rows if r["agent"] == ag]
        for arm in arms:
            c = [r for r in rs if r["arm"] == arm]
            if not c:
                continue
            sc = [r for r in c if r["items"]]
            items = sum(r["items"] for r in sc); corr = sum(r["correct"] for r in sc)
            d = paired(rs, arm, "in") if arm != "grep" else None
            dt = paired(rs, arm, "turns") if arm != "grep" else None
            dw = paired(rs, arm, "wall") if arm != "grep" else None
            da = paired_acc(rs, arm) if arm != "grep" else None
            f = lambda x: "" if x is None else f"{x['delta']*100:+.0f}% [{x['lo']*100:+.0f}%, {x['hi']*100:+.0f}%]"
            summ[f"{ag}|{arm}"] = {"n": len(c), "items": items, "correct": corr, "d_in": d, "d_turns": dt, "d_wall": dw, "d_acc": da,
                                   "med_in": med([r["in"] for r in c]), "med_turns": med([r["turns"] for r in c]),
                                   "cost": sum(r["cost"] for r in c)}
            out.append(f"| {ag} | {arm} | {len(c)} | {corr}/{items} ({(corr / items * 100 if items else 0):.0f}%) | "
                       f"{med([r['in'] for r in c]):,.0f} | {statistics.fmean([r['in'] for r in c]):,.0f} | "
                       f"{(sum(r['in'] for r in c) / corr if corr else float('nan')):,.0f} | {med([r['turns'] for r in c])} | "
                       f"{med([r['wall'] for r in c]):.0f} | ${sum(r['cost'] for r in c):.2f} | {f(d)} | "
                       + ("" if d is None else f"{d['wins']}/{d['losses']} ({d['p']:.2g})") + f" | {f(dt)} | {f(dw)} | "
                       + ("" if da is None else f"{da['delta']*100:+.0f} pp [{da['lo']*100:+.0f}, {da['hi']*100:+.0f}] "
                          f"({da['better']}↑/{da['worse']}↓)") + " |")
    out.append("")
    out.append("Per session (pooled; sums over runs): billed input | API calls | turns")
    for arm in arms:
        for ph in "DAB":
            ps = [r["parts"][ph] for r in rows if r["arm"] == arm and ph in r["parts"]]
            out.append(f"- {arm} {ph}: {sum(p['in'] for p in ps):,} | {sum(p['api'] for p in ps)} | {sum(p['turns'] for p in ps)}"
                       f" | tools {dict(sum((p['tools'] for p in ps), collections.Counter()))}")
    hk = collections.Counter(); ms = []
    for r in rows:
        hk.update(r["hooks"]); ms += r["ups_ms"]
    if hk:
        out.append("")
        out.append(f"Hook outcomes (all runs with hooks): {dict(sorted(hk.items()))}")
        if ms:
            ms.sort()
            out.append(f"UserPromptSubmit hook latency ms: median {ms[len(ms)//2]:.0f}, p90 {ms[int(len(ms)*0.9)]:.0f}, max {ms[-1]:.0f} (n={len(ms)})")
    txt = "\n".join(out)
    print(txt)
    md = sys.argv[sys.argv.index("--md") + 1] if "--md" in sys.argv else None
    if md:
        open(md, "w").write(txt + "\n")
    js = sys.argv[sys.argv.index("--json") + 1] if "--json" in sys.argv else None
    if js:
        json.dump(summ, open(js, "w"), indent=1)


def cmd_causes(runs_dir, arms):
    rows = [r for r in runs(runs_dir) if not arms or r["arm"] in arms]
    for arm in sorted({r["arm"] for r in rows}):
        rs = [r for r in rows if r["arm"] == arm]
        print(f"== {arm}: {len(rs)} runs, billed in {sum(r['in'] for r in rs):,}, API calls {sum(r['api'] for r in rs)}")
        for ph in "DAB":
            ps = [r["parts"][ph] for r in rs if ph in r["parts"]]
            print(f"  {ph}: in {sum(p['in'] for p in ps):,} api {sum(p['api'] for p in ps)} first-call median "
                  f"{statistics.median([p['first_in'] for p in ps]) if ps else '-'} tools {dict(sum((p['tools'] for p in ps), collections.Counter()))}")


if __name__ == "__main__":
    c = sys.argv[1]
    if c == "queue":
        cmd_queue(sys.argv[2], sys.argv[3])
    elif c == "report":
        cmd_report(sys.argv[2], sys.argv[3], sys.argv[4])
    elif c == "causes":
        cmd_causes(sys.argv[2], sys.argv[3:])
    else:
        sys.exit(__doc__)
