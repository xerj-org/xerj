#!/usr/bin/env python3
"""Symbol-span (AST-aware) passage picker simulation. Falls back to line windows where a file has no symbols."""
import json, sys, re, math, collections, psim
SY = json.load(open('symbols.json'))
def is_comment(l):
    t = l.strip(); return t.startswith(('//', '#[', '/*', '*', '#!'))
def spans_for(f, lines):
    syms = SY.get(f) or []
    out = []
    starts = sorted(set(s['start_line'] for s in syms))
    for s in syms:
        a, b = s['start_line'], s.get('end_line') or s['start_line']
        if s['kind'] in ('module', 'impl', 'trait', 'class') and b - a > 80: b = a  # container: head only
        b = min(b, len(lines))
        # doc comment above
        c = a - 1
        while c - 1 >= 0 and is_comment(lines[c - 1]) : c -= 1
        out.append(dict(name=s['name'], kind=s['kind'], a=a, b=b, c=c + 1))
    return out
def pick_spans(f, lines, toks, terms, nspan, maxlines, key, lennorm=True, ctx=1):
    sp = spans_for(f, lines)
    if not sp: return None
    d = psim.term_lines(key, toks, terms)
    own = collections.defaultdict(set)
    for x, ls in d.items():
        for i in ls: own[i].add(x)
    # per span term sets
    idxs = sorted(own)
    import bisect
    info = []
    df = collections.Counter()
    for s in sp:
        lo = bisect.bisect_left(idxs, s['c'] - 1); hi = bisect.bisect_right(idxs, s['b'] - 1)
        ts = set()
        for i in idxs[lo:hi]: ts |= own[i]
        nm = set(psim.stem(w) for w in psim.subwords(s['name']))
        info.append((s, ts, nm & set(terms), idxs[lo:hi]))
        for t in ts: df[t] += 1
    w = {t: 1.0 / math.log(2 + df[t]) for t in terms}
    scored = []
    for s, ts, nm, li in info:
        if not ts: continue
        sc = sum(w[t] for t in ts) + 0.3 * len(ts) + 1.0 * sum(w[t] for t in nm)
        if lennorm: sc /= (1 + 0.15 * math.log(1 + (s['b'] - s['c'] + 1) / 30.0))
        scored.append((sc, -s['a'], s, li))
    scored.sort(key=lambda x: (x[0], x[1]), reverse=True)
    chosen = []; used = set()
    for sc, _, s, li in scored:
        if len(chosen) >= nspan: break
        rng = set(range(s['c'], s['b'] + 1))
        if rng & used: continue
        used |= rng
        # lines to show: signature line(s), doc lines with terms (first 2), matched lines ranked by weight (+ctx after)
        show = {s['a']}
        cand = sorted(li, key=lambda i: (-sum(w[t] for t in own[i]), i))
        for i in cand:
            if len(show) >= maxlines: break
            show.add(i + 1)
            for j in range(1, ctx + 1):
                if i + 1 + j <= s['b'] and len(show) < maxlines: show.add(i + 1 + j)
        if s['b'] - s['c'] + 1 <= maxlines: show = set(range(s['c'], s['b'] + 1))
        chosen.append((s, sorted(show)))
    return chosen
def render(f, lines, chosen):
    out = [f]
    for s, show in chosen:
        prev = None
        for ln in show:
            if prev is not None and ln != prev + 1: out.append(' …')
            t = lines[ln - 1].strip()
            if t: out.append(f"{ln}: {t[:160]}")
            prev = ln
        out.append(' …')
    return '\n'.join(out)
def run(res_path, cfg):
    R = json.load(open(res_path)); Q = {q['n']: q for q in json.load(open('/home/make/ai/xerj-bench-data/rank-eval/queries.json'))}
    by = collections.defaultdict(collections.Counter)
    for r in R:
        q = Q[r['n']]; root = psim.CORP[q['qid'][0]]; terms = psim.qterms(q['args']['query'])
        text = []; hit = False
        for rank, f in enumerate(r['files'][:cfg['nfiles']]):
            lines, toks = psim.load(root, f)
            if not lines: text.append(f); continue
            deep = rank < cfg['deep']
            ch = pick_spans(f, lines, toks, terms, cfg['nspan'] if deep else 1, cfg['maxlines'] if deep else cfg.get('rest_lines', 2), root + f, cfg.get('lennorm', True), cfg.get('ctx', 1)) if root.endswith('19/') and q['qid'][0] == 'q' else None
            if ch:
                text.append(render(f, lines, ch))
                shown = set(l for _, sh in ch for l in sh)
            else:
                wins = psim.pick(lines, toks, terms, cfg['nwin'] if deep else 1, cfg['before'], cfg['after'] if deep else 0, 'log', 2, key=root + f)
                text.append(psim.render(f, lines, wins)); shown = set(l for lo, hi in wins for l in range(lo + 1, hi + 2))
            if f == q['truth_file'] and any(t in shown for t in q['truth_lines']): hit = True
        b = len('\n'.join(text).encode())
        g = 'code' if q['qid'][0] == 'q' else 'docs'
        for k in ('ALL', g, q['kind'] if q['kind'] != 'agent_written' else 'agent'):
            by[k]['n'] += 1; by[k]['shown'] += hit; by[k]['bytes'] += b
    return by
if __name__ == '__main__':
    base = dict(nfiles=10, deep=3, nwin=2, before=2, after=5)
    cfgs = {
      'sym deep3 3span x8l': dict(base, nspan=3, maxlines=8),
      'sym deep3 4span x8l': dict(base, nspan=4, maxlines=8),
      'sym deep3 5span x6l': dict(base, nspan=5, maxlines=6),
      'sym deep3 4span x12l': dict(base, nspan=4, maxlines=12),
      'sym deep3 6span x8l': dict(base, nspan=6, maxlines=8),
      'sym deep3 4span x8l nolen': dict(base, nspan=4, maxlines=8, lennorm=False),
      'sym deep3 4span x8l ctx0': dict(base, nspan=4, maxlines=8, ctx=0),
      'sym deep3 4span x10l ctx2': dict(base, nspan=4, maxlines=10, ctx=2),
      'sym deep5 3span x8l': dict(base, deep=5, nspan=3, maxlines=8),
    }
    for name, cfg in cfgs.items():
        by = run(sys.argv[1], cfg)
        print(f"{name:30s} " + ' | '.join(f"{k}: {v['shown']}/{v['n']} {v['bytes']//v['n']}B" for k, v in by.items() if k in ('ALL','code','docs','question','agent','ident')))
