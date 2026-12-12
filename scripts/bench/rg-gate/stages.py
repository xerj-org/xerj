#!/usr/bin/env python3
"""Per-stage wall time of `xerj search` / `xerj prefetch` (XERJ_TRACE_STAGES=1).

Runs each query form of a dev set as one CLI process, one at a time, and records
the external wall time, the reply's class (ranked / literal / empty for prefetch),
the rg-gate score (rank of the truth file, line shown) and every `xerj-trace` stage.

  stages.py --bin B --url U --home H --set dev|synth|l12 --arm search|prefetch \
      --out runs/x.jsonl [--forms natural] [--scenarios code] [--limit N] [--env K=V]

  --bin may be given several times as LABEL=PATH: each query then runs once per
  binary, back to back, in an order that alternates per query (paired A/B under
  the same host load); each row carries its binary's label.

Summaries: stages_report.py. A binary built with this tracer prints one
`xerj-trace +START ms DURATION ms STAGE NOTE` line per stage on stderr when
XERJ_TRACE_STAGES=1 (engine/crates/xerj-mcp/src/trace.rs); without the variable
it prints nothing extra.
"""
import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import time

GATE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, GATE)
import rg_gate as G  # noqa: E402

BENCH = G.DEFAULT_BENCH
SETS = {
    'dev': (G.load_dev, f'{BENCH}/rank-eval/queries.json'),
    'synth': (G.load_synth, f'{GATE}/dev-synth.jsonl'),
    'l12': (G.load_synth, f'{GATE}/dev-l12.jsonl'),
}
PREFIX = {'code': 'ax', 'corp': 'corp', 'feedback': 'corp', 'ref': 'ref'}
TRACE = re.compile(r'^xerj-trace\s+([+-]?\d+) ms\s+(\d+) ms\s+(\S+)\s*(.*)$')


def classify(arm, text):
    if not text.strip():
        return 'empty'
    first = text.lstrip().splitlines()[0]
    if arm == 'prefetch':
        if first.startswith('XERJ literal search'):
            return 'literal'
        if first.startswith('XERJ index search'):
            return 'ranked'
        return 'other'
    return 'ranked'


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--bin', required=True, action='append')
    ap.add_argument('--url', required=True)
    ap.add_argument('--home', required=True)
    ap.add_argument('--set', required=True, choices=sorted(SETS))
    ap.add_argument('--arm', default='prefetch',
                    help='search, prefetch, or both (search,prefetch): each query runs once per arm')
    ap.add_argument('--out', required=True)
    ap.add_argument('--forms', default='')
    ap.add_argument('--scenarios', default='')
    ap.add_argument('--limit', type=int, default=0)
    ap.add_argument('--env', action='append', default=[])
    ap.add_argument('--extra', default='', help='extra CLI args, space separated')
    ap.add_argument('--label', default='')
    a = ap.parse_args()

    loader, path = SETS[a.set]
    items = loader(path)
    if a.forms:
        items = [it for it in items if it['form'] in a.forms.split(',')]
    if a.scenarios:
        items = [it for it in items if it['scenario'] in a.scenarios.split(',')]
    if a.limit:
        items = items[:a.limit]
    roots = {sc: os.path.join(BENCH, 'corpus', d) for sc, d in G.CORPUS_DIRS.items()}
    env = dict(os.environ, XERJ_URL=a.url, XERJ_NO_AUTOSTART='1', HOME=a.home, XERJ_TRACE_STAGES='1')
    for kv in a.env:
        k, _, v = kv.partition('=')
        env[k] = v
    out = pathlib.Path(a.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    bins = []
    for b in a.bin:
        lab, sep, path = b.partition('=')
        bins.append((lab, path) if sep else (a.label, b))
    with open(out, 'w') as fh:
        arms = a.arm.split(',')
        for arm in arms:
            if arm not in ('search', 'prefetch'):
                ap.error(f'unknown arm {arm}')
        runs = [(lab, binary, arm) for lab, binary in bins for arm in arms]
        for i, it in enumerate(items):
            order = runs if i % 2 == 0 else runs[::-1]
            for lab, binary, arm in order:
                run_one(a, it, i, len(items), lab, binary, arm, env, roots, fh)


def run_one(a, it, i, n, label, binary, arm, env, roots, fh):
    cmd = [binary, arm, '--url', a.url, '--prefix', PREFIX[it['scenario']]]
    cmd += a.extra.split() if a.extra else []
    cmd += ['--', it['query']] if arm == 'search' else [it['query']]
    load = os.getloadavg()[0]
    t0 = time.perf_counter()
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, env=env, timeout=120)
        text, err, code = p.stdout.rstrip('\n'), p.stderr, p.returncode
    except subprocess.TimeoutExpired:
        text, err, code = '', 'timeout', -1
    ms = (time.perf_counter() - t0) * 1000
    stages = []
    for line in err.splitlines():
        m = TRACE.match(line.strip())
        if m:
            stages.append(dict(start=int(m.group(1)), ms=int(m.group(2)), name=m.group(3),
                               note=m.group(4).strip()))
    root = roots[it['scenario']]
    sc = G.score(it, G.parse_text(text, root), root, len(text.encode()), int(ms), code not in (0, 1))
    row = dict(id=it['id'], scenario=it['scenario'], form=it['form'], query=it['query'],
               arm=arm, label=label, wall_ms=round(ms, 1), exit=code, load1=round(load, 2),
               cls=classify(arm, text), rank=sc['rank'], line=sc['line'], bytes=sc['bytes'],
               files=sc['files'], stages=stages, text=text,
               stderr=[l for l in err.splitlines() if not l.startswith('xerj-trace')][:5])
    fh.write(json.dumps(row) + '\n')
    fh.flush()
    print(f"{i+1:3d}/{n} {label:8s} {arm:8s} {it['scenario']:8s} {it['form']:7s} {ms:7.0f} ms {row['cls']:7s} "
          f"rank={sc['rank']} load={load:.1f}", file=sys.stderr)


if __name__ == '__main__':
    main()
