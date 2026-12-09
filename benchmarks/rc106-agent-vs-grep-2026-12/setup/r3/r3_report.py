#!/usr/bin/env python3
"""Round-3 tables from analyze.py's outputs (stdlib only).

  python3 -I setup/r3/r3_report.py ANALYSIS_DIR RUNS_DIR LOGS_DIR [--md OUT.md] [--json OUT.json]

Reads ANALYSIS_DIR/{ledger.jsonl, judge_key.json, judge_verdicts.jsonl} (analyze.py --multi
--out ANALYSIS_DIR), the transcripts (first API call's input, for the injection check) and the
per-run hook logs. Correct = the blind verdict (qa, corp_qa, ref_qa; memory per session-B
question) or the grader's pass (code_edit2, ref_port). Nothing is estimated.

Per suite x agent x arm: n, accuracy, median / mean billed input, billed input per correct,
median turns, median wall time, mean and total CLI cost. Deltas vs grep are paired by question
(per question: mean over repeats), with a 95% bootstrap CI over questions (2000 resamples, seed
fixed) of the aggregate ratio sum(arm)/sum(grep) - 1 and a two-sided sign test on per-question
billed input (ties dropped). Accuracy delta: per-question mean correctness, bootstrap CI.
"""
import json, os, random, statistics, sys, collections, math

A = sys.argv[1]; RUNS = sys.argv[2]; LOGS = sys.argv[3]
opt = lambda k: sys.argv[sys.argv.index(k) + 1] if k in sys.argv else None
ledger = [json.loads(l) for l in open(os.path.join(A, "ledger.jsonl")) if l.strip()]
key = json.load(open(os.path.join(A, "judge_key.json")))["items"]
verd = {}
vp = os.path.join(A, "judge_verdicts.jsonl")
if os.path.isfile(vp):
    for l in open(vp):
        if l.strip():
            d = json.loads(l); verd[d["jid"]] = bool(d["correct"])
# jid -> run identity
by_run = collections.defaultdict(list)
for jid, k in key.items():
    by_run[(k["agent"], k["suite"], k["arm"], k["qid"], int(k["rep"]))].append(jid)

AGENTS = ["claude-opus", "claude-sonnet", "claude-haiku"]
ARMS = ["grep", "cand-prefetch", "cand-prefetch-compact", "cand-mcp-named"]
SUITE_ORDER = ["qa", "corp_qa", "memory", "code_edit2", "ref_qa", "ref_port"]


def first_call_input(path):
    try:
        for l in open(path, errors="replace"):
            if '"type":"assistant"' in l:
                u = json.loads(l)["message"]["usage"]
                return u.get("input_tokens", 0) + u.get("cache_creation_input_tokens", 0) + u.get("cache_read_input_tokens", 0)
    except Exception:
        return None


def hooks(run, suite):
    p = os.path.join(LOGS, suite, run + ".hooks.jsonl")
    if not os.path.isfile(p):   # claude-opus x qa: the legacy flat layout
        p = os.path.join(LOGS, run + ".hooks.jsonl")
    if not os.path.isfile(p):
        return None
    ev = [json.loads(l) for l in open(p) if l.strip()]
    return ev


rows = []
for r in ledger:
    suite = r["suite"]
    sub = suite
    if suite == "ref_code":
        sub = "ref_port" if r.get("grader_pass") is not None or r["qid"].startswith("p") else "ref_qa"
    ident = (r["agent"], r["suite"], r["arm"], r["qid"], int(r["rep"]))
    jids = by_run.get(ident, [])
    if r.get("grader_pass") is not None and not jids:
        items, corr = 1, int(bool(r["grader_pass"]))
    elif jids and all(j in verd for j in jids):
        items, corr = len(jids), sum(verd[j] for j in jids)
    else:
        items, corr = None, None
    ev = hooks(r["run"], suite)
    h = None
    if ev is not None:
        ups = [e for e in ev if e.get("event") == "UserPromptSubmit"]
        gp = [e for e in ev if e.get("event") == "PostToolUse" and e.get("tool") == "Grep"]
        h = {"ups": len(ups), "prefetch": sum(e.get("outcome") == "prefetch" for e in ups),
             "ups_ms": [e.get("ms") for e in ups if e.get("ms") is not None],
             "ups_outcomes": [e.get("outcome") for e in ups],
             "pf_bytes": sum(e.get("bytes") or 0 for e in ups if e.get("outcome") == "prefetch"),
             "grep_post": len(gp), "compact": sum(e.get("outcome") == "grep-compact" for e in gp),
             "compact_orig": sum(e.get("orig") or 0 for e in gp if e.get("outcome") == "grep-compact"),
             "compact_bytes": sum(e.get("bytes") or 0 for e in gp if e.get("outcome") == "grep-compact"),
             "grep_outcomes": collections.Counter(e.get("outcome") for e in gp)}
    t = r["tokens"]
    rows.append({"agent": r["agent"], "suite": sub, "arm": r["arm"], "qid": r["qid"], "rep": int(r["rep"]),
                 "run": r["run"], "in": t["billed_input"], "out": t["billed_output"], "turns": r["num_turns"],
                 "wall": (r.get("duration_ms") or 0) / 1000, "cost": r.get("cost_cli_total_usd") or 0,
                 "subtype": r.get("subtype"), "items": items, "correct": corr,
                 "first_in": first_call_input(os.path.join(RUNS, r["file"])), "hooks": h,
                 "mcp_calls": (r.get("xerj_use") or {}).get("mcp_calls", 0),
                 "denials": len(r.get("permission_denials") or []),
                 "tools": r.get("tool_calls_total"), "grep_chars": (r.get("tool_result_chars") or {}).get("grep_type")})

# pooled over the three agents: paired on (agent, question)
rows += [dict(x, agent="all (pooled)", qid=x["agent"] + "|" + x["qid"]) for x in list(rows)]
AGENTS.append("all (pooled)")
med = lambda xs: statistics.median(xs) if xs else None
mean = lambda xs: statistics.fmean(xs) if xs else None


def cell(rs):
    n = len(rs)
    sc = [x for x in rs if x["items"] is not None]
    items = sum(x["items"] for x in sc); corr = sum(x["correct"] for x in sc)
    return {"n": n, "items": items, "correct": corr, "acc": corr / items if items else None,
            "med_in": med([x["in"] for x in rs]), "mean_in": mean([x["in"] for x in rs]),
            "in_per_correct": sum(x["in"] for x in rs) / corr if corr else None,
            "med_turns": med([x["turns"] for x in rs]), "med_wall": med([x["wall"] for x in rs]),
            "mean_wall": mean([x["wall"] for x in rs]),
            "mean_cost": mean([x["cost"] for x in rs]), "sum_cost": sum(x["cost"] for x in rs),
            "scored": len(sc) == n}


def binom_two_sided(k, n):
    if n == 0:
        return None
    p = sum(math.comb(n, i) for i in range(0, min(k, n - k) + 1)) / 2 ** n
    return min(1.0, 2 * p)


def paired(rs, arm, base="grep", field="in", seed=20261209):
    """per question mean over repeats; aggregate ratio, bootstrap CI, sign test"""
    def per_q(a):
        d = collections.defaultdict(list)
        for x in rs:
            if x["arm"] == a and x[field] is not None:
                d[x["qid"]].append(x[field])
        return {q: statistics.fmean(v) for q, v in d.items()}
    t, b = per_q(arm), per_q(base)
    qs = sorted(set(t) & set(b))
    if not qs:
        return None
    ratio = lambda Q: (sum(t[q] for q in Q) / sum(b[q] for q in Q) - 1) if sum(b[q] for q in Q) else float("nan")
    rnd = random.Random(seed)
    boots = sorted(ratio([rnd.choice(qs) for _ in qs]) for _ in range(2000))
    wins = sum(t[q] < b[q] for q in qs); losses = sum(t[q] > b[q] for q in qs)
    return {"q": len(qs), "delta": ratio(qs), "lo": boots[49], "hi": boots[1949], "wins": wins, "losses": losses,
            "p_sign": binom_two_sided(min(wins, losses), wins + losses)}


def paired_acc(rs, arm, base="grep", seed=20261209):
    def per_q(a):
        d = collections.defaultdict(list)
        for x in rs:
            if x["arm"] == a and x["items"]:
                d[x["qid"]].append(x["correct"] / x["items"])
        return {q: statistics.fmean(v) for q, v in d.items()}
    t, b = per_q(arm), per_q(base)
    qs = sorted(set(t) & set(b))
    if not qs:
        return None
    diff = lambda Q: statistics.fmean(t[q] - b[q] for q in Q)
    rnd = random.Random(seed)
    boots = sorted(diff([rnd.choice(qs) for _ in qs]) for _ in range(2000))
    better = sum(t[q] > b[q] for q in qs); worse = sum(t[q] < b[q] for q in qs)
    return {"q": len(qs), "delta": diff(qs), "lo": boots[49], "hi": boots[1949], "better": better, "worse": worse}


fi = lambda x: "-" if x is None else f"{x:,.0f}"
pct = lambda x: "-" if x is None else f"{x * 100:+.0f}%"
out = []
P = out.append
P("| suite | agent | arm | n | correct | median billed in | mean billed in | billed in / correct | median turns | median wall s | mean cost | total cost | Δ billed in vs grep [95% CI] | sign W/L (p) | Δ wall vs grep [95% CI] | Δ acc vs grep [95% CI] |")
P("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")
summary = {}
for s in SUITE_ORDER:
    for ag in AGENTS:
        rs = [x for x in rows if x["suite"] == s and x["agent"] == ag]
        if not rs:
            continue
        for arm in ARMS:
            ar = [x for x in rs if x["arm"] == arm]
            if not ar:
                continue
            c = cell(ar)
            d = paired(rs, arm) if arm != "grep" else None
            dw = paired(rs, arm, field="wall") if arm != "grep" else None
            da = paired_acc(rs, arm) if arm != "grep" and c["scored"] else None
            summary[f"{s}|{ag}|{arm}"] = {**c, "d_in": d, "d_wall": dw, "d_acc": da}
            acc = f"{c['correct']}/{c['items']} ({c['acc'] * 100:.0f}%)" if c["scored"] and c["items"] else "not scored"
            P(f"| {s} | {ag} | {arm} | {c['n']} | {acc} | {fi(c['med_in'])} | {fi(c['mean_in'])} | {fi(c['in_per_correct'])} | "
              f"{c['med_turns']} | {c['med_wall']:.0f} | ${c['mean_cost']:.4f} | ${c['sum_cost']:.2f} | "
              + (f"{pct(d['delta'])} [{pct(d['lo'])}, {pct(d['hi'])}] | {d['wins']}/{d['losses']} ({d['p_sign']:.2g}) | "
                 f"{pct(dw['delta'])} [{pct(dw['lo'])}, {pct(dw['hi'])}] | " if d else "| | | ")
              + (f"{da['delta'] * 100:+.0f} pp [{da['lo'] * 100:+.0f}, {da['hi'] * 100:+.0f}] ({da['better']}↑/{da['worse']}↓) |" if da else " |"))

# hooks
P("")
P("### Hook firing (per agent x suite x arm; from <logs>/<run>.hooks.jsonl)")
P("")
P("| suite | agent | arm | runs | UserPromptSubmit events | prefetch injected | prefetch ms median / p90 / max | outcomes | injected bytes median | Grep PostToolUse | compacted | Grep bytes orig -> compacted (sum) | first-call input Δ vs grep (median) |")
P("|---|---|---|---|---|---|---|---|---|---|---|---|---|")
for s in SUITE_ORDER:
    for ag in AGENTS:
        rs = [x for x in rows if x["suite"] == s and x["agent"] == ag]
        g_first = {x["qid"]: x["first_in"] for x in rs if x["arm"] == "grep" and x["first_in"]}
        for arm in ARMS[1:]:
            ar = [x for x in rs if x["arm"] == arm]
            if not ar:
                continue
            hs = [x["hooks"] for x in ar if x["hooks"]]
            ms = sorted(m for h in hs for m in h["ups_ms"])
            oc = collections.Counter(o for h in hs for o in h["ups_outcomes"])
            ups = sum(h["ups"] for h in hs); pf = sum(h["prefetch"] for h in hs)
            pfb = [h["pf_bytes"] for h in hs if h["prefetch"]]
            gp = sum(h["grep_post"] for h in hs); cp = sum(h["compact"] for h in hs)
            co = sum(h["compact_orig"] for h in hs); cb = sum(h["compact_bytes"] for h in hs)
            fd = [x["first_in"] - g_first[x["qid"]] for x in ar if x["first_in"] and x["qid"] in g_first]
            p90 = ms[int(0.9 * (len(ms) - 1))] if ms else None
            P(f"| {s} | {ag} | {arm} | {len(ar)} | {ups} | {pf} ({pf / ups * 100:.0f}%) | "
              + (f"{med(ms):.0f} / {p90:.0f} / {ms[-1]:.0f}" if ms else "-") + f" | {dict(oc)} | {fi(med(pfb))} | {gp} | {cp} | "
              + (f"{co:,} -> {cb:,}" if cp else "-") + f" | {fi(med(fd))} |" if ups else
              f"| {s} | {ag} | {arm} | {len(ar)} | 0 | - | - | - | - | {gp} | {cp} | " + (f"{co:,} -> {cb:,}" if cp else "-") + f" | {fi(med(fd))} |")

md = "\n".join(out) + "\n"
if opt("--md"):
    open(opt("--md"), "w").write(md)
if opt("--json"):
    json.dump({"summary": summary, "rows": rows}, open(opt("--json"), "w"), indent=1, default=str)
print(md)
