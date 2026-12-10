#!/usr/bin/env python3
"""Summarise stages.py runs: wall time, page class and score per group; with
--stages, the median start / duration / end of every traced stage.

  stages_report.py runs/a.jsonl [runs/b.jsonl ...] [--by label,scenario,form] [--stages]
      [--scenario code] [--label v2] [--form natural]
"""
import argparse
import collections
import json
import re
import statistics


def pct(xs, q):
    xs = sorted(xs)
    if not xs:
        return float('nan')
    k = (len(xs) - 1) * q
    lo, hi = int(k), min(int(k) + 1, len(xs) - 1)
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def http_key(note):
    # "POST /ax-*/_search q=bool took=12 bytes=.." | "GET /ax-*/_mapping"
    m = re.match(r'(GET|POST) (\S+)(?: q=(\S*))?', note)
    if not m:
        return 'http ?'
    path = m.group(2)
    path = re.sub(r'\?.*$', '', path)
    if '_search' in path and m.group(3) is not None:
        idx = path.split('/')[1]
        idx = 'pattern' if '*' in idx else ('list' if ',' in idx else 'one')
        return f'http {m.group(1)} _search[{idx}] q={m.group(3)}'
    tail = path.rsplit('/', 1)[-1]
    return f'http {m.group(1)} {tail}'


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('files', nargs='+')
    ap.add_argument('--by', default='scenario,form')
    ap.add_argument('--stages', action='store_true')
    ap.add_argument('--scenario', default='')
    ap.add_argument('--label', default='', help='only rows of these binary labels')
    ap.add_argument('--form', default='', help='only these query forms')
    a = ap.parse_args()
    rows = []
    for f in a.files:
        for line in open(f):
            if line.strip():
                rows.append(json.loads(line))
    if a.scenario:
        rows = [r for r in rows if r['scenario'] in a.scenario.split(',')]
    if a.label:
        rows = [r for r in rows if r.get('label', '') in a.label.split(',')]
    if a.form:
        rows = [r for r in rows if r['form'] in a.form.split(',')]
    keys = a.by.split(',')
    groups = collections.defaultdict(list)
    for r in rows:
        groups[tuple(r[k] for k in keys)].append(r)
        groups[('ALL',) + ('',) * (len(keys) - 1)].append(r)
    print(f"{'group':24s} {'n':>4s} {'p50':>6s} {'p90':>6s} {'max':>6s} {'ranked':>7s} {'literal':>7s} "
          f"{'empty':>5s} {'top1':>5s} {'top10':>5s} {'line':>5s} {'load':>5s}")
    for g in sorted(groups):
        rs = groups[g]
        w = [r['wall_ms'] for r in rs]
        c = collections.Counter(r['cls'] for r in rs)
        n = len(rs)
        top1 = sum(1 for r in rs if r['rank'] == 1) / n
        top10 = sum(1 for r in rs if r['rank'] and r['rank'] <= 10) / n
        line = sum(1 for r in rs if r['line']) / n
        load = statistics.mean(r.get('load1', 0) for r in rs)
        print(f"{'/'.join(g):24s} {n:4d} {pct(w, .5):6.0f} {pct(w, .9):6.0f} {max(w):6.0f} "
              f"{c['ranked'] / n:7.3f} {c['literal'] / n:7.3f} {c['empty'] / n:5.2f} "
              f"{top1:5.3f} {top10:5.3f} {line:5.3f} {load:5.1f}")
    if not a.stages:
        return
    print()
    print(f"{'stage':44s} {'n':>4s} {'dur50':>6s} {'dur90':>6s} {'st50':>6s} {'end50':>6s} {'end90':>6s} {'took50':>6s}")
    st = collections.defaultdict(lambda: dict(d=[], s=[], e=[], t=[]))
    for r in rows:
        for s in r['stages']:
            name = s['name'] if s['name'] != 'http' else http_key(s['note'])
            if s['name'] == 'literal-roots':
                name += f" ({s['note']})"
            x = st[name]
            x['d'].append(s['ms'])
            x['s'].append(s['start'])
            x['e'].append(s['start'] + s['ms'])
            m = re.search(r'took=(\d+)', s['note'])
            if m:
                x['t'].append(int(m.group(1)))
    order = sorted(st, key=lambda k: pct(st[k]['s'], .5))
    for k in order:
        x = st[k]
        took = f"{pct(x['t'], .5):6.0f}" if x['t'] else '     -'
        print(f"{k[:44]:44s} {len(x['d']):4d} {pct(x['d'], .5):6.0f} {pct(x['d'], .9):6.0f} "
              f"{pct(x['s'], .5):6.0f} {pct(x['e'], .5):6.0f} {pct(x['e'], .9):6.0f} {took}")


if __name__ == '__main__':
    main()
