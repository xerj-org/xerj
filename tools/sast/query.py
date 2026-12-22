#!/usr/bin/env python3
"""FreeBSD kernel security-review retrieval over XERJ. Every hit is a candidate to review, not a confirmed vulnerability.
  query.py next [--class C] [--subsystem S] [--entry K] [-k N]   ranked review queue (past-bug look-alikes)
  query.py func NAME [--path P]      one-call dossier: code, sinks, features, callers, similar past bugs
  query.py ast NAME [--path P]       syntax tree, as an S-expression with line numbers
  query.py sinks [--class C] [--callee F] [--feature X] [--subsystem S] [-k N]
  query.py feature NAME [--subsystem S] [--entry K] [-k N]       functions with a structural feature
  query.py bug SA-YY:NN[.mod]        advisory, the functions its fix changed, and code that resembles them
  query.py search "TEXT" [-k N]      advisories and functions by text
  query.py stats                     what is indexed
Add --json for machine output."""
import argparse, json, os, sys, urllib.request
URL = os.environ.get("XERJ_URL", "http://localhost:9200")
def es(index, body):
    r = urllib.request.Request(f"{URL}/{index}/_search", json.dumps(body).encode(), {"Content-Type": "application/json"})
    return json.load(urllib.request.urlopen(r, timeout=60))
def find(index, filt, k=20, sort=None, q=None, src=None):
    b = {"size": k, "query": {"bool": {"filter": [{"term": {a: v}} for a, v in filt if v]}}}
    if q: b["query"]["bool"]["must"] = [q]
    if sort: b["sort"] = sort
    if src: b["_source"] = src
    return [h["_source"] for h in es(index, b)["hits"]["hits"]]
def cat(x): return ", ".join(map(str, x or [])) or "-"
def main():
    p = argparse.ArgumentParser(usage=__doc__); p.add_argument("cmd"); p.add_argument("arg", nargs="?")
    for o in ("class", "subsystem", "entry", "path", "callee", "feature"): p.add_argument("--" + o, dest=o + "_")
    p.add_argument("-k", type=int, default=20); p.add_argument("--json", action="store_true"); a = p.parse_args(); out, txt = None, []
    if a.cmd in ("func", "ast", "bug", "search", "feature") and not a.arg: p.error(a.cmd + " needs an argument")
    if a.cmd == "next":
        rows = find("fbsd-lookalike", [("bug_class", a.class_), ("subsystem", a.subsystem_), ("entry_kind", a.entry_)], min(a.k * 20, 5000), [{"score": "desc"}])
        g = {}
        for r in rows: g.setdefault(r["loc"], []).append(r)
        rank = lambda rs: max(r["score"] + (.15 if r["missing_guards"] else 0) + (.1 if r.get("entry_kind") else 0) for r in rs)
        out = [dict(loc=l, name=rs[0]["name"], rank=round(rank(rs), 3), entry_kind=rs[0].get("entry_kind"), like=[{k: r[k] for k in ("advisory", "bug_class", "vuln_func", "vuln_path", "score", "missing_guards")} for r in rs[:4]]) for l, rs in g.items()]
        out = sorted(out, key=lambda r: -r["rank"])[:a.k]
        for r in out:
            txt.append(f"{r['rank']:.2f} {r['loc']} {r['name']}  entry={cat(r['entry_kind'])}")
            txt += [f"      like {x['advisory']} {x['vuln_func']} [{x['bug_class']}] sim={x['score']:.2f} lacks-from-fix={cat(x['missing_guards'])}" for x in r["like"]]
    elif a.cmd == "func":
        fs = find("fbsd-func", [("name.raw", a.arg), ("path", a.path_)], 5); out = []
        for f in fs:
            sk = find("fbsd-sink", [("func.raw", f["name"]), ("path", f["path"])], 100, [{"line": "asc"}])
            cl = find("fbsd-func", [("calls", f["name"])], 40, src=["loc", "name", "entry_kind"])
            lk = find("fbsd-lookalike", [("name", None), ("loc", f"{f['path']}:{f['line']}")], 8, [{"score": "desc"}])
            past = find("fbsd-vuln", [("name.raw", f["name"]), ("path", f["path"])], 10, src=["advisory", "bug_class", "added_guards"])
            out.append(dict(function=f, sinks=sk, callers=cl, lookalikes=lk, past_fixes=past))
            txt += [f"## {f['path']}:{f['line']}-{f.get('end_line')} {f['name']}", f"entry={cat(f.get('entry_kind'))} features={cat(f.get('features'))}",
              "callers (by name): " + cat(f"{c['name']}@{c['loc']}" for c in cl), "past fixes here: " + cat(f"{x['advisory']}[{x['bug_class']}]" for x in past)]
            txt += [f"sink {s['line']} {s['callee']} [{s['sink_class']}] {' '.join(s['snippet'].split())[:160]}" for s in sk]
            txt += [f"like {x['advisory']} {x['vuln_path']}:{x['vuln_func']} [{x['bug_class']}] sim={x['score']:.2f} lacks-from-fix={cat(x['missing_guards'])}" for x in lk]
            txt += [f["code"], ""]
    elif a.cmd == "ast":
        out = find("fbsd-ast", [("name.raw", a.arg), ("path", a.path_)], a.k)
        txt = [f"## {d['path']}:{d['line']} {d['name']}\n{d['ast']}\n" for d in out]
    elif a.cmd == "sinks":
        out = find("fbsd-sink", [("sink_class", a.class_), ("callee", a.callee_), ("features", a.feature_), ("subsystem", a.subsystem_), ("path", a.path_)], a.k)
        txt = [f"{s['path']}:{s['line']} {s['func']} {s['callee']} [{s['sink_class']}] features={cat(s.get('features'))} {' '.join(s['snippet'].split())[:140]}" for s in out]
    elif a.cmd == "feature":
        out = find("fbsd-func", [("features", a.arg), ("subsystem", a.subsystem_), ("entry_kind", a.entry_)], a.k, src=["loc", "path", "line", "name", "entry_kind", "features", "sinks"])
        txt = [f"{f['path']}:{f['line']} {f['name']} entry={cat(f.get('entry_kind'))} features={cat(f['features'])}" for f in out]
    elif a.cmd == "bug":
        q = {"prefix": {"advisory": a.arg}}
        ad = [h["_source"] | {"id": h["_id"]} for h in es("fbsd-advisory", {"size": 1000, "query": {"match_all": {}}})["hits"]["hits"] if h["_id"] == a.arg or h["_id"].startswith(a.arg + ".")]
        vs = find("fbsd-vuln", [], 30, q=q); lk = find("fbsd-lookalike", [], a.k, [{"score": "desc"}], q=q); out = dict(advisory=ad, fixed_functions=vs, lookalikes=lk)
        txt += [f"# {x['id']} {x['title']} [{x['bug_class']}] {x['announced']}\n{x['problem']}\n" for x in ad]
        txt += [f"## fixed {v['path']} {v['name']}\n{v.get('diff') or ''}" for v in vs]
        txt += [f"like {x['loc']} {x['name']} sim={x['score']:.2f} ({x['vuln_func']}) lacks-from-fix={cat(x['missing_guards'])}" for x in lk]
    elif a.cmd == "search":
        m = lambda f: {"multi_match": {"query": a.arg, "fields": f}}
        ad = es("fbsd-advisory", {"size": a.k, "query": m(["title^3", "problem^2", "impact"])})["hits"]["hits"]
        fn = es("fbsd-func", {"size": a.k, "query": m(["name^4", "signature^2", "code"]), "_source": ["path", "line", "name", "features"]})["hits"]["hits"]
        out = dict(advisories=[h["_source"] | {"id": h["_id"]} for h in ad], functions=[h["_source"] for h in fn])
        txt = [f"{x['id']} [{x['bug_class']}] {x['title']}" for x in out["advisories"]] + [f"{f['path']}:{f['line']} {f['name']} features={cat(f.get('features'))}" for f in out["functions"]]
    elif a.cmd == "stats":
        out = {}
        for i, fld in [("fbsd-func", "features"), ("fbsd-sink", "sink_class"), ("fbsd-advisory", "bug_class"), ("fbsd-vuln", "bug_class"), ("fbsd-lookalike", "bug_class")]:
            r = es(i, {"size": 0, "track_total_hits": True, "aggs": {"a": {"terms": {"field": fld, "size": 40}}}})
            out[i] = {"docs": r["hits"]["total"]["value"], fld: {b["key"]: b["doc_count"] for b in r["aggregations"]["a"]["buckets"]}}
            txt.append(f"{i}: {out[i]['docs']}  " + " ".join(f"{k}={v}" for k, v in out[i][fld].items()))
    else: p.error("unknown command " + a.cmd)
    print(json.dumps(out, indent=1) if a.json else "\n".join(txt) or "no match")
if __name__ == "__main__": main()
