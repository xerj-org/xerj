#!/usr/bin/env python3
"""Offline passage-picker simulation: given an arm's ranked files per query (results.json files[:10]),
pick lines to show per file with different pickers; score 'shown' (any truth line inside shown lines) and bytes."""
import json, sys, re, math, pathlib, collections
CORP = {'q': '/home/make/ai/xerj-bench-data/corpus/xerj-6dc137b19/', 'c': '/home/make/ai/xerj-bench-data/corpus/corp-brain-6dc137b19/'}
STOP = set("a an the of to in on for and or is are was were be been it its this that these those with as at by from if then else when where what which who how why do does did can could should would will i my me we our you your not no so than into out up down over under about after before again all any both each few more most other some such only own same too very just there here they them their has have had get gets got also one two per via vs etc s t ll d re ve walk through rather actually really someone something".split())
def stem(w):
    for suf in ('ization','izations','ations','ation','ings','ing','edly','ed','ies','es','s','ly'):
        if w.endswith(suf) and len(w) - len(suf) >= 3:
            w = w[:-len(suf)]; break
    return w
def subwords(tok):
    parts = re.split(r'[_\W]+', tok)
    out = []
    for p in parts:
        out += [x.lower() for x in re.findall(r'[A-Z]+(?![a-z])|[A-Z]?[a-z]+|\d+', p)]
    return out
def qterms(q):
    ts = []
    for tok in re.findall(r"[A-Za-z0-9_]+", q):
        for w in subwords(tok):
            if len(w) < 2 or w in STOP: continue
            s = stem(w)
            if s not in ts: ts.append(s)
    return ts
_cache = {}
def load(root, f):
    k = root + f
    if k not in _cache:
        try: lines = pathlib.Path(k).read_text(errors='replace').splitlines()
        except Exception: lines = []
        toks = [set(stem(w) for t in re.findall(r"[A-Za-z0-9_]+", l) for w in subwords(t)) for l in lines]
        _cache[k] = (lines, toks)
    return _cache[k]
_tl = {}
def term_lines(key, toks, terms):
    k = (key, tuple(terms))
    if k not in _tl:
        d = {x: [] for x in terms}
        for i, t in enumerate(toks):
            for x in terms:
                if x in t: d[x].append(i)
        _tl[k] = d
    return _tl[k]
def pick(lines, toks, terms, nwin, before, after, mode='log', span=0, key=None, decl=None):
    d = term_lines(key, toks, terms)
    if mode == 'rarity': w = {x: (1.0 / (1 + len(d[x])) ** 2 if d[x] else 0) for x in terms}
    elif mode == 'log': w = {x: (1.0 / math.log(2 + len(d[x])) if d[x] else 0) for x in terms}
    else: w = {x: 1.0 if d[x] else 0 for x in terms}
    N = len(lines)
    own = collections.defaultdict(set)
    for x, ls in d.items():
        for i in ls: own[i].add(x)
    sc = []
    for i, o in own.items():
        seen = set()
        for j in range(max(0, i - span), min(N, i + span + 1)):
            if j in own: seen |= own[j]
        bonus = 0.0
        if decl and decl(lines[i]): bonus = 0.25 * sum(w[x] for x in o)
        sc.append((sum(w[x] for x in seen) + 0.5 * sum(w[x] for x in o) + 0.3 * len(seen) + bonus, -i, i))
    sc.sort(reverse=True)
    chosen = []; shown = set()
    for s_, _, i in sc:
        if len(chosen) >= nwin: break
        lo, hi = max(0, i - before), min(N - 1, i + after)
        if any(x in shown for x in range(lo, hi + 1)): continue
        chosen.append((lo, hi)); shown |= set(range(lo, hi + 1))
    return chosen
def render(f, lines, wins):
    out = [f]
    for lo, hi in sorted(wins):
        for i in range(lo, hi + 1):
            t = lines[i].rstrip()
            if not t.strip(): continue
            out.append(f"{i+1}: {t.strip()[:160]}")
        out.append('…')
    return '\n'.join(out)
def run(res_path, cfg):
    R = json.load(open(res_path)); Q = {q['n']: q for q in json.load(open('/home/make/ai/xerj-bench-data/rank-eval/queries.json'))}
    tot = collections.Counter(); by = collections.defaultdict(collections.Counter)
    for r in R:
        q = Q[r['n']]; root = CORP[q['qid'][0]]; terms = qterms(q['args']['query'])
        text = []; hit = False
        for rank, f in enumerate(r['files'][:cfg['nfiles']]):
            lines, toks = load(root, f)
            deep = rank < cfg['deep']
            wins = pick(lines, toks, terms, cfg['nwin'] if deep else cfg.get('nwin_rest', 1), cfg['before'], cfg['after'] if deep else cfg.get('after_rest', 0), cfg.get('mode', 'log'), cfg.get('span', 0), key=root+f) if lines else []
            text.append(render(f, lines, wins))
            if f == q['truth_file'] and any(lo + 1 <= t <= hi + 1 for lo, hi in wins for t in q['truth_lines']): hit = True
        b = len('\n'.join(text).encode())
        g = 'code' if q['qid'][0] == 'q' else 'docs'
        for k in ('ALL', g, q['kind'] if q['kind'] != 'agent_written' else 'agent'):
            by[k]['n'] += 1; by[k]['shown'] += hit; by[k]['bytes'] += b; by[k]['top3'] += bool(r['rank'] and r['rank'] <= 3)
    return by
if __name__ == '__main__':
    res = sys.argv[1]
    cfgs = {
      'cur-like 10f 1win -1+4 rarity': dict(nfiles=10, deep=10, nwin=1, before=1, after=4, mode='rarity'),
      '10f 1win -1+4 log span2': dict(nfiles=10, deep=10, nwin=1, before=1, after=4, span=2),
      '10f deep3 x2win -2+5 rest 1line': dict(nfiles=10, deep=3, nwin=2, before=2, after=5, span=2),
      '10f deep3 x3win -2+5 rest 1line': dict(nfiles=10, deep=3, nwin=3, before=2, after=5, span=2),
      '10f deep3 x3win -3+8': dict(nfiles=10, deep=3, nwin=3, before=3, after=8, span=3),
      '10f deep3 x4win -2+5': dict(nfiles=10, deep=3, nwin=4, before=2, after=5, span=2),
      '8f deep5 x3win -2+5': dict(nfiles=8, deep=5, nwin=3, before=2, after=5, span=2),
      '6f deep2 x4win -3+8': dict(nfiles=6, deep=2, nwin=4, before=3, after=8, span=3),
      '10f deep1 x6win -2+5': dict(nfiles=10, deep=1, nwin=6, before=2, after=5, span=2),
    }
    for name, cfg in cfgs.items():
        by = run(res, cfg)
        print(f"{name:34s} " + ' | '.join(f"{k}: {v['shown']}/{v['n']} {v['bytes']//v['n']}B" for k, v in by.items() if k in ('ALL','code','docs','question','agent','ident')))
