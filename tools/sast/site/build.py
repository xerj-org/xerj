#!/usr/bin/env python3
"""Turn the SAST ndjson into static, gzip-compressed lookup shards for a Workers free-tier site.

  build.py --data DIR --out DIR [--prefix fbsd]

Static requests are free and unlimited, so every answer is precomputed: a query reads one shard per key.
Limits kept (Workers Free): fewer than 20,000 files, each under 25 MiB; shards stay small enough to parse in the 10 ms CPU budget.
Output is deterministic: same ndjson in, same bytes out."""
import argparse, collections, gc, gzip, hashlib, itertools, json, math, multiprocessing, os, re, shutil

SHARDS = dict(f=4096, a=4096, t=6144, l=1024, b=512)
PAGE, CAP = 200, 1000
BIG = 96_000                      # a value above this many bytes gets its own file, so its neighbours stay cheap to parse
WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_]{1,63}")
fork, WORKERS = multiprocessing.get_context("fork"), min(8, os.cpu_count() or 1)
STOP = set("the a an of to in is and or for if by on with that this be as it not are was may can from which an at int void char struct return static const unsigned else case break goto null sizeof while define".split())

def fnv(s):
    h = 0x811C9DC5
    for b in s.encode(): h = ((h ^ b) * 0x01000193) & 0xFFFFFFFF
    return h

def tokens(text):
    for w in WORD.findall(text or ""):
        w = w.lower()
        if len(w) > 2 and w not in STOP: yield w
        if "_" in w:
            for p in w.split("_"):
                if len(p) > 2 and p not in STOP: yield p

def dump(v): return json.dumps(v, separators=(",", ":"), ensure_ascii=False, sort_keys=True).encode()

def write(job):
    n, i = job; shard, extra = [], []
    for k, v in sorted(KV[n].get(i, {}).items()):
        raw = dump(v)
        if len(raw) > BIG: extra.append((f"{i}-{len(extra)}", raw)); raw = dump({"$file": extra[-1][0]})
        shard.append(dump(k) + b":" + raw)
    sizes = []
    for name, raw in [(str(i), b"{" + b",".join(shard) + b"}")] + extra:
        z = gzip.compress(raw, 6, mtime=0); assert len(z) < 24 << 20, (n, name)
        with open(f"{OUT}/{n}/{name}.gz", "wb") as fh: fh.write(z)
        sizes.append((len(z), len(raw), not name.isdigit()))
    return sizes

def weigh(doc):
    row, strong, weak = doc; c = collections.Counter(tokens(weak)); st = set(tokens(strong)); n = sum(c.values()) or 1
    return row, [(t, -round((5 if t in st else 0) + c[t] * 2.2 / (c[t] + 1.2 * (.25 + .75 * n / 200)), 2)) for t in sorted(set(c) | st)]

def main():
    global KV, OUT
    gc.disable()                                       # large, acyclic data: collection passes only cost time
    p = argparse.ArgumentParser(); p.add_argument("--data", required=True); p.add_argument("--out", required=True); p.add_argument("--prefix", default="fbsd")
    a = p.parse_args()
    rd = lambda n: (json.loads(l) for l in open(f"{a.data}/{a.prefix}-{n}.ndjson"))
    kv = {n: collections.defaultdict(dict) for n in SHARDS}
    put = lambda n, k, v: kv[n][fnv(k) % SHARDS[n]].__setitem__(k, v)

    F = sorted(rd("func"), key=lambda f: (f["path"], f["line"], f["name"]))
    S = sorted(rd("sink"), key=lambda s: (s["path"], s["line"], s["_id"]))
    callers, sinks, like, past = (collections.defaultdict(list) for _ in range(4))
    for f in F:
        for c in f["calls"]: callers[c].append(f"{f['name']}@{f['path']}:{f['line']}")
    for s in S: sinks[(s["path"], s["func"])].append([s["line"], s["callee"], s["sink_class"], " ".join(s["snippet"].split())[:160]])
    L = sorted(rd("lookalike"), key=lambda r: (-r["score"], r["_id"])); V = sorted(rd("vuln"), key=lambda v: v["_id"])
    for r in L: like[r["loc"]].append(r)
    for v in V: past[(v["path"], v["name"])].append(f"{v['advisory']}[{v.get('bug_class')}]")

    # f: name -> dossiers. a: name -> {loc: syntax tree}
    byname = collections.defaultdict(list)
    short = lambda r: [r["advisory"], r["bug_class"], r["vuln_func"], r["vuln_path"], r["score"], r["missing_guards"]]
    for f in F:
        loc = f"{f['path']}:{f['line']}"
        byname[f["name"]].append(dict(loc=loc, end=f["end_line"], sig=f.get("signature"), entry=f.get("entry_kind") or [], features=f.get("features") or [],
            calls=f["calls"], sinks=sinks[(f["path"], f["name"])], callers=callers[f["name"]][:40], n_callers=len(callers[f["name"]]),
            like=[short(r) for r in like[loc][:8]], past=past[(f["path"], f["name"])], code=f["code"]))
    for n, v in byname.items(): put("f", n, v)
    trees = collections.defaultdict(dict)
    for d in rd("ast"):
        loc, name = d["_id"].rsplit(":", 1); trees[name][loc] = d["ast"]
    for n, v in trees.items(): put("a", n, v)

    # t: token -> {f: functions, b: advisories}, each [document frequency, [row, ...]]: best rows precomputed (BM25-style impact, names weighted up)
    def index(docs, tag, cap):
        post = collections.defaultdict(list)
        with fork.Pool(WORKERS) as pool:
            for row, ts in pool.imap(weigh, docs, 512):
                for t, w in ts: post[t].append((w, row))
        for t, ps in post.items():
            ps.sort(); kv["t"][fnv(t) % SHARDS["t"]].setdefault(t, {})[tag] = [len(ps), [[r, -w] for w, r in ps[:cap]]]
        return len(post)
    nt = index(((f"{f['path']}:{f['line']}:{f['name']}", f["name"], f["code"]) for f in F), "f", 150)
    A = sorted(rd("advisory"), key=lambda x: x["_id"])
    index(((x["_id"], x.get("title") or "", " ".join(filter(None, (x.get("problem"), x.get("impact"), x.get("background"))))) for x in A), "b", 150)

    # l: filtered lists, paged. Key = kind|dim=value|sub=subsystem|page
    lists = collections.defaultdict(list)
    for s in S:
        row = [f"{s['path']}:{s['line']}", s["func"], s["callee"], s["sink_class"], " ".join(s["snippet"].split())[:140], s.get("features") or []]
        for k in [f"class={s['sink_class']}", f"callee={s['callee']}"]:
            for sub in ("", s["subsystem"]): lists[f"sinks|{k}|sub={sub}"].append(row)
    for f in F:
        row = [f"{f['path']}:{f['line']}", f["name"], f.get("entry_kind") or [], f.get("features") or []]
        for k in [f"feature={x}" for x in f.get("features") or []] + [f"entry={x}" for x in f.get("entry_kind") or []]:
            for sub in ("", f["subsystem"]): lists[f"funcs|{k}|sub={sub}"].append(row)
    G = collections.defaultdict(list)
    for r in L: G[r["loc"]].append(r)
    rank = lambda r: r["score"] + (.15 if r["missing_guards"] else 0) + (.1 if r.get("entry_kind") else 0)
    for loc, rs in G.items():
        rs.sort(key=lambda r: (-rank(r), r["_id"]))
        for bc, sub, en in itertools.product([""] + sorted({r["bug_class"] for r in rs}), ["", rs[0]["subsystem"]], [""] + (rs[0].get("entry_kind") or [])):
            sel = [r for r in rs if not bc or r["bug_class"] == bc]
            lists[f"next|class={bc}|entry={en}|sub={sub}"].append([loc, rs[0]["name"], round(rank(sel[0]), 3), rs[0].get("entry_kind") or [], [short(r) for r in sel[:4]]])
    for k, rows in lists.items():
        if k.startswith("next"): rows.sort(key=lambda r: (-r[2], r[0]))
        # callers get the true total; at most CAP rows are browsable per filter, so narrow by subsystem for the rest
        for i in range(0, min(len(rows), CAP), PAGE): put("l", f"{k}|{i // PAGE}", [len(rows), rows[i:i + PAGE]])

    # b: advisory -> record, fixed functions, look-alikes
    vb, lb = collections.defaultdict(list), collections.defaultdict(list)
    for v in V: vb[v["advisory"]].append(dict(path=v["path"], name=v["name"], partial=v.get("partial", False), guards=v.get("added_guards"), diff=(v.get("diff") or "")[:20000]))
    for r in L: lb[r["advisory"]].append([r["loc"], r["name"], r["score"], r["vuln_func"], r["missing_guards"]])
    for x in A: put("b", x["_id"], dict(adv={k: v for k, v in x.items() if k != "_id"}, fixed=vb[x["_id"]], like=lb[x["_id"]][:40]))

    KV, OUT = kv, os.path.join(a.out, "d"); out = OUT
    if os.path.isdir(out): shutil.rmtree(out)          # generated directory, rebuilt whole
    for n in SHARDS: os.makedirs(f"{out}/{n}")
    jobs = [(n, i) for n in SHARDS for i in range(SHARDS[n])]
    with fork.Pool(WORKERS) as pool:
        sizes = [x for r in pool.imap_unordered(write, jobs, 64) for x in r]
    files, total = len(sizes) + 1, sum(x[0] for x in sizes); own = sum(x[2] for x in sizes)
    big, huge = max(x[1] for x in sizes if not x[2]), max((x[1] for x in sizes if x[2]), default=0)
    count = lambda k, rows: dict(sorted(collections.Counter(x for r in rows for x in (r.get(k) if isinstance(r.get(k), list) else [r.get(k)]) if x).items(), key=lambda t: (-t[1], t[0])))
    man = dict(shards=SHARDS, page=PAGE, cap=CAP, functions=len(F), sinks=len(S), advisories=len(A), fixed_functions=len(V), lookalike_pairs=len(L), search_terms=nt,
        by_sink_class=count("sink_class", S), by_callee=count("callee", S), by_feature=count("features", F), by_entry=count("entry_kind", F), by_bug_class=count("bug_class", A), by_subsystem=count("subsystem", F),
        advisory_ids=[[x["_id"], x.get("bug_class"), x.get("title"), x.get("announced")] for x in A],
        datasets={n: hashlib.sha256(open(f"{a.data}/{a.prefix}-{n}.ndjson", "rb").read()).hexdigest() for n in ("func", "sink", "ast", "advisory", "vuln", "lookalike")})
    src = f"{a.data}/source.json"
    if os.path.exists(src): man["source"] = json.load(open(src))
    json.dump(man, open(f"{out}/manifest.json", "w"), separators=(",", ":"), sort_keys=True)
    assert files < 19000, files
    print(f"{files} files, {total/1e6:.0f} MB compressed; largest shard {big/1e3:.0f} KB raw; {own} large values in their own file, up to {huge/1e3:.0f} KB raw")

if __name__ == "__main__": main()
