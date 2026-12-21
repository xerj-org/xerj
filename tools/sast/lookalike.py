#!/usr/bin/env python3
"""Match current functions against the PRE-FIX code of functions changed by past advisories.

Similarity is the IDF-weighted cosine over callee names, normalized syntax-tree shingles and structural features.
The output is a list of review candidates, not findings. Always prints sibling recall: for fixes that touched two or
more functions, how often one function's old code retrieves another function of the same fix among all functions."""
import argparse, collections, json, math, os
import numpy as np, scipy.sparse as sp

SWEEP = 100                         # a fix that changed more functions than this is a tree-wide change, not a bug pattern
TOP, MIN, MIN_TOK, W = 15, 0.30, 8, {"c": 1.5, "s": 1.0, "f": 0.7}
KEEP = ("_id", "path", "name", "line", "subsystem", "entry_kind", "calls", "features")

def toks(calls, shape, feats): return {"c:" + c for c in calls or []} | {"s:" + str(s) for s in shape or []} | {"f:" + f for f in feats or []}

def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0]); p.add_argument("--data", required=True); p.add_argument("--rules", required=True); p.add_argument("--prefix", default="fbsd")
    a = p.parse_args(); skip = tuple(json.load(open(a.rules)).get("non_kernel_paths", []))
    V = [json.loads(l) for l in open(f"{a.data}/{a.prefix}-vuln.ndjson")]
    per = collections.Counter(v["advisory"] for v in V); swept = sorted(k for k, n in per.items() if n > SWEEP)
    if swept: print("not matched, fix is tree-wide: " + ", ".join(f"{k} ({per[k]} functions)" for k in swept))
    V = [v for v in V if per[v["advisory"]] <= SWEEP]
    vt = [toks(v.get("calls_before"), v.get("shape_before"), v.get("features_before")) for v in V]
    want = {t: i for i, t in enumerate(sorted(set().union(*vt)))}
    F, ft, df = [], [], collections.Counter()
    for l in open(f"{a.data}/{a.prefix}-func.ndjson"):
        f = json.loads(l); s = toks(f["calls"], f.get("shape"), f.get("features")); df.update(s); ft.append(s); F.append({k: f.get(k) for k in KEEP})
    idf = {t: W[t[0]] * math.log(1 + len(F) / n) for t, n in df.items()}
    def matrix(sets):                     # only tokens some past bug uses need a column; the norm still covers every token
        r, c, d = [], [], []
        for i, s in enumerate(sets):
            n = math.sqrt(math.fsum(idf.get(t, 0) ** 2 for t in s)) or 1
            for t in sorted(s & want.keys()): r.append(i); c.append(want[t]); d.append(idf.get(t, 0) / n)
        return sp.csr_matrix((d, (r, c)), shape=(len(sets), len(want)))
    A, B = matrix(ft).T.tocsr(), matrix(vt)

    at = collections.defaultdict(set)
    for i, f in enumerate(F): at[(f["path"], f["name"])].add(i)
    fixed = collections.defaultdict(set)
    for v in V: fixed[v["advisory"]] |= at.get((v["path"], v["name"]), set())
    out, hit, queries, small = [], collections.Counter(), 0, 0
    for vi, v in enumerate(V):
        if len(vt[vi]) < MIN_TOK: small += 1; continue
        row = np.asarray(B[vi].dot(A).todense()).ravel().round(6); own = at.get((v["path"], v["name"]), set())
        sib = fixed[v["advisory"]] - own
        if sib:
            queries += 1; s = row.copy(); s[sorted(own)] = -1; best = min(int((s > s[j]).sum()) for j in sib)
            for k in (1, 5, 15, 50): hit[k] += best < k
        added = sorted(set(v.get("calls_after") or []) - set(v.get("calls_before") or [])); k = 0
        for fi in np.argsort(-row, kind="stable")[:TOP * 6]:
            f = F[fi]
            if row[fi] < MIN or k >= TOP: break
            # Leave out code this advisory already fixed, helpers its fix introduced, tiny functions and userland/test code.
            if fi in fixed[v["advisory"]] or f["name"] in added or len(ft[fi]) < MIN_TOK or f["path"].startswith(skip): continue
            shared = sorted(set(f["calls"]) & set(v.get("calls_before") or []))
            if not shared and f["name"] != v["name"]: continue      # shape alone is not evidence
            k += 1
            out.append({"_id": f"{f['_id']}|{v['_id']}", "path": f["path"], "name": f["name"], "line": f["line"], "loc": f"{f['path']}:{f['line']}", "subsystem": f["subsystem"],
                "entry_kind": f["entry_kind"] or [], "advisory": v["advisory"], "bug_class": v["bug_class"], "vuln_path": v["path"], "vuln_func": v["name"], "score": round(float(row[fi]), 4),
                "same_name": f["name"] == v["name"], "missing_guards": [c for c in added if c not in f["calls"]], "added_guards": v.get("added_guards"),
                "shared_calls": shared[:40], "shared_features": sorted(set(f["features"] or []) & set(v.get("features_before") or []))})
    out.sort(key=lambda d: d["_id"])
    with open(f"{a.data}/{a.prefix}-lookalike.ndjson", "w") as fh: fh.writelines(json.dumps(d, sort_keys=True) + "\n" for d in out)
    print(f"{len(out)} candidate pairs, {len({d['loc'] for d in out})} functions, from {len(V) - small} of {len(V)} past-bug functions ({small} too small to match)")
    print(f"sibling recall over {len(F)} functions, {queries} queries: " + " ".join(f"@{k}={hit[k] / max(queries, 1):.2f}" for k in (1, 5, 15, 50)))

if __name__ == "__main__": main()
