#!/usr/bin/env python3
import json, sys, statistics
def agg(rows):
    n = len(rows)
    if not n: return None
    t = lambda k: sum(1 for r in rows if r['rank'] and r['rank'] <= k)
    ms = sorted(r['ms'] for r in rows)
    return (n, t(1), t(3), t(5), round(sum(1 / r['rank'] for r in rows if r['rank']) / n, 3), sum(r['shown'] for r in rows), sum(r['near'] or r['shown'] for r in rows),
            round(sum(r['bytes'] for r in rows) / n), ms[len(ms)//2], sum(r['err'] for r in rows))
print(f"{'arm':34s} {'grp':9s}   n top1 top3 top5   MRR shown shown|near bytes  ms_med err")
for d in sys.argv[1:]:
    R = json.load(open(d + '/results.json'))
    G = {'ALL': R, 'code': [r for r in R if r['qid'][0] == 'q'], 'docs': [r for r in R if r['qid'][0] == 'c'],
         'question': [r for r in R if r['kind'] == 'question'], 'agent': [r for r in R if r['kind'].startswith('agent')], 'ident': [r for r in R if r['kind'] == 'ident']}
    for g, rows in G.items():
        a = agg(rows)
        if a: print(f"{d.rstrip('/').split('/')[-1]:34s} {g:9s} {a[0]:3d} {a[1]:4d} {a[2]:4d} {a[3]:4d} {a[4]:.3f} {a[5]:5d} {a[6]:10d} {a[7]:6d} {a[8]:6d} {a[9]:3d}")
