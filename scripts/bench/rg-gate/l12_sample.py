#!/usr/bin/env python3
"""l12 dev-set sampler (seed base 1212).

Mirrors the sealed-set construction with a NEW seed: per scenario stratum k,
rng = random.Random(1212 + k); files < 20 lines dropped; weight sqrt(lines);
weighted sampling without replacement of a 4x oversampled ordered list; one
uniform anchor line per file.  Output: candidates as JSON lines on stdout.

Strata (k, scenario, name, quota):
  0..5  ref: fjall 5, lsm-tree 5, redb 5, tantivy 5, usearch 3, instant-distance 3
  6     feedback/jsonl : user-feedback/**/*.jsonl            quota 7
  7     feedback/field : user-feedback/16-agent-field-reports/*.md  quota 4
  8     feedback/kibana: user-feedback/kibana/** non-jsonl (themes, category READMEs, INDEX...)  quota 2
  9     feedback/other : remaining user-feedback md/json/txt  quota 1
"""
import json, math, os, random, sys

REF = "/home/make/ai/xerj-bench-data/corpus/ref-peers-2026-12-08"
FB = "/home/make/ai/xerj-bench-data/corpus/corp-brain-6dc137b19"
SRC_EXT = {"rs", "cpp", "hpp", "h", "c", "py", "cu", "cuh"}
FB_EXT = {"md", "jsonl", "json", "txt"}
SEED = 1212


def nlines(p):
    with open(p, "rb") as f:
        return sum(1 for _ in f)


def walk(root, sub, exts):
    out = []
    for d, dirs, files in os.walk(os.path.join(root, sub)):
        dirs[:] = sorted(x for x in dirs if x != ".git")
        for fn in sorted(files):
            if fn.rsplit(".", 1)[-1] in exts:
                p = os.path.join(d, fn)
                out.append(os.path.relpath(p, root))
    return out


def sample(k, root, rels, quota):
    rng = random.Random(SEED + k)
    pool = []
    for r in rels:
        n = nlines(os.path.join(root, r))
        if n >= 20:
            pool.append((r, n))
    want = min(4 * quota, len(pool))
    out, items = [], list(pool)
    for _ in range(want):
        tot = sum(math.sqrt(n) for _, n in items)
        x, acc = rng.random() * tot, 0.0
        for i, (r, n) in enumerate(items):
            acc += math.sqrt(n)
            if acc >= x:
                break
        r, n = items.pop(i)
        out.append({"rank": len(out), "file": r, "lines": n, "anchor": rng.randint(1, n)})
    return out


def main():
    strata = []
    for k, (repo, q) in enumerate([("fjall", 5), ("lsm-tree", 5), ("redb", 5),
                                    ("tantivy", 5), ("usearch", 3), ("instant-distance", 3)]):
        strata.append((k, "ref", repo, REF, walk(REF, repo, SRC_EXT), q))
    fb = walk(FB, "user-feedback", FB_EXT)
    jl = [r for r in fb if r.endswith(".jsonl")]
    fr = [r for r in fb if r.startswith("user-feedback/16-agent-field-reports/") and r.endswith(".md")]
    kb = [r for r in fb if r.startswith("user-feedback/kibana/") and r not in set(jl)]
    ot = [r for r in fb if r not in set(jl) | set(fr) | set(kb)]
    strata += [(6, "feedback", "jsonl", FB, jl, 7), (7, "feedback", "field", FB, fr, 4),
               (8, "feedback", "kibana", FB, kb, 2), (9, "feedback", "other", FB, ot, 1)]
    for k, scen, name, root, rels, q in strata:
        for c in sample(k, root, rels, q):
            c.update({"k": k, "scenario": scen, "stratum": name, "quota": q})
            print(json.dumps(c))


if __name__ == "__main__":
    main()
