#!/usr/bin/env python3
"""Summarize retrieval.py output: python3 -I summarize_retrieval.py <rows.json> -> markdown on stdout.
strict = the primary truth file in the top 3 distinct files; any = the primary or an accepted
alternative truth file (another file that holds part of the fact); repo = any top-3 file in the right repo."""
import json, sys, collections
ALT = {
 "r1_fjall_journal_rotation": ["fjall/src/db_config.rs"],
 "r2_redb_multiprocess_commit": ["redb/src/transactions.rs", "redb/src/tree_store/page_store/header.rs"],
 "r3_usearch_default_expansion": ["usearch/include/usearch/dense/types.hpp", "usearch/src/dense_index.cuh"],
 "r4_lsm_tree_cache": ["lsm-tree/src/cache.rs"],
 "r5_tantivy_jitexpr_memo": [],
 "r6_redb_compaction_mode": ["redb/src/transactions.rs"],
 "p1_lsm_blob_gc": ["lsm-tree/src/config/mod.rs", "lsm-tree/src/blob_tree/mod.rs", "lsm-tree/src/vlog/blob_file/mod.rs"],
 "p2_instant_distance_heuristic": [],
 "p3_fjall_backpressure": ["fjall/src/keyspace/write_delay.rs", "fjall/src/keyspace/options.rs"],
 "p4_redb_god_byte": ["redb/src/transactions.rs"],
}
rows = json.load(open(sys.argv[1]))
def m(r, tool):
    top = r[tool + "_top3"]; ok = [r["truth"]] + ALT[r["id"]]
    return (r["truth"] in top, any(f in top for f in ok), any(f.split("/")[0] == r["truth"].split("/")[0] for f in top))
agg = collections.defaultdict(lambda: [0, 0, 0, 0])
lines = ["| node | task | form | xerj code (strict/any/repo) | xerj_search prefix=ref | xerj_code_search | xerj_search top-3 |", "|---|---|---|---|---|---|---|"]
for r in rows:
    cells = []
    for tool in ("code", "search", "mcode"):
        s, a, rp = m(r, tool)
        k = (r["node"], r["kind"], r["form"], tool); g = agg[k]
        g[0] += s; g[1] += a; g[2] += rp; g[3] += 1
        cells.append(f"{'Y' if s else '-'}/{'Y' if a else '-'}/{'Y' if rp else '-'}")
    lines.append(f"| {r['node']} | {r['id']} | {r['form']} | {cells[0]} | {cells[1]} | {cells[2]} | {', '.join(r['search_top3'])} |")
out = ["| node | kind | query form | tool | strict | any-truth-file | right repo |", "|---|---|---|---|---|---|---|"]
for k in sorted(agg):
    g = agg[k]; out.append(f"| {k[0]} | {k[1]} | {k[2]} | {k[3]} | {g[0]}/{g[3]} | {g[1]}/{g[3]} | {g[2]}/{g[3]} |")
print("\n".join(out)); print(); print("\n".join(lines))
