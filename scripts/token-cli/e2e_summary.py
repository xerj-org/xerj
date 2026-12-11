#!/usr/bin/env python3
"""Summarize token-CLI e2e runs: tool calls, hook outcomes, tokens, answer check.
usage: e2e_summary.py RUN.jsonl [...]   (RUN.hooks.jsonl next to each)"""
import json, os, re, sys
B = "/home/make/ai/xerj/benchmarks/rc106-agent-vs-grep-2026-12"
Q = {}
for f in (f"{B}/questions.jsonl", f"{B}/corp/questions_corp.jsonl"):
    for l in open(f):
        d = json.loads(l); Q[d["id"]] = d
for p in sys.argv[1:]:
    calls, res, final, usage = [], {}, "", {}
    for line in open(p):
        try: o = json.loads(line)
        except ValueError: continue
        for c in (o.get("message") or {}).get("content") or []:
            if isinstance(c, dict) and c.get("type") == "tool_use":
                calls.append((c["id"], c["name"], json.dumps(c["input"])[:150]))
            if isinstance(c, dict) and c.get("type") == "tool_result":
                cont = c.get("content")
                if isinstance(cont, list): cont = "".join(x.get("text", "") for x in cont if isinstance(x, dict))
                res[c["tool_use_id"]] = len((cont or "").encode())
        if o.get("type") == "result":
            final = o.get("result") or ""; usage = o.get("usage") or {}; cost = o.get("total_cost_usd")
            turns = o.get("num_turns")
    qid = os.path.basename(p).split(".")[2]
    q = Q.get(qid, {})
    ok = all(m.lower() in final.lower() for m in q.get("must_match", []))
    tl = q.get("truth_file", "")
    hooks = [json.loads(l) for l in open(p[:-6] + ".hooks.jsonl")] if os.path.exists(p[:-6] + ".hooks.jsonl") else []
    print(f"== {os.path.basename(p)}")
    print(f"  turns={turns} cost=${cost:.4f} in={usage.get('input_tokens')} cache_read={usage.get('cache_read_input_tokens')} cache_create={usage.get('cache_creation_input_tokens')} out={usage.get('output_tokens')}")
    print(f"  must_match={ok} cites_truth_file={tl in final}")
    for cid, n, i in calls: print(f"  call {n} result={res.get(cid)}B {i}")
    for h in hooks: print(f"  hook {h.get('event')} {h.get('tool')} {h.get('outcome')} {h.get('bytes')}B {h.get('ms', 0):.0f}ms" + (f" orig={h['orig']}B" if 'orig' in h else ""))
    print("  answer:", final[:300].replace("\n", " "))
