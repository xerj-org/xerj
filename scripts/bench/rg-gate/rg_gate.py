#!/usr/bin/env python3
"""rg gate: XERJ's agent-facing search must never be worse than an agent's first rg call.

What it runs, per question set (DEV and/or HELD-OUT) and per query form:

  arms
    mcp       one `xerj_search` tools/call through `xerj mcp` (stdio JSON-RPC, one server)
    cli       `xerj search --prefix P -- QUERY`         (text reply)
    prefetch  `xerj prefetch --prefix P QUERY`          (text reply; 6000 B / 10 files / 4 s
                                                         defaults, fail-open = empty reply)
    rg        an agent's realistic first call, replayed on the same corpus folder:
                ident   -> `rg -n -F IDENT .`  (content: every path:line:text), files ranked by
                           match count
                keyword -> `rg -c -i -F -e TERM .` per term (terms = words >= 3 chars), shown
                           as a files-with-matches list (the Grep tool default), files ranked by
                           distinct terms matched, then matches
              rg cannot take a sentence, so natural-language forms are XERJ-only (reported,
              not gated).
  metrics (per set x scenario x arm, over the kw+ident forms; like-for-like with rg)
    top1/top3/top10  a truth file among the first k distinct files of the reply
    mrr10            MRR@10 over distinct files
    rg3in10          (informational) share of queries whose rg top-3 files are all in the
                     XERJ reply's top 10
    line             a truth line is cited within +-3 lines (path:N, or a numbered "N: text"
                     line under the path) or its text is shown under its path
    bytes            UTF-8 bytes of the reply text an agent reads (rg: uncapped stdout)
    ms               wall time per call (p50 / p95)

  gate (exit 1 when any cell fails; failing cells print first)
    for every set, scenario (code, corp, ref, feedback, ALL) and XERJ arm, against rg:
      top10_xerj >= top10_rg - TOL_TOP10     (TOL_TOP10 = 0.0)
      top1_xerj  >= top1_rg  - TOL_TOP1      (TOL_TOP1  = 0.0)
      line_xerj  >= line_rg  - TOL_LINE      (TOL_LINE  = 0.0)
      bytes_xerj <= bytes_rg * BYTES_RATIO   (BYTES_RATIO = 1.0, mean bytes)
    Zero tolerance on purpose: with n = 20 one question is 0.05, and "never worse than rg"
    is the product requirement, so a single lost question fails the gate.

Held-out hygiene: for a set marked held-out (--heldout) only per-scenario aggregates are
printed or written; question text, truths and per-question rows never leave this process.

Usage
  rg_gate.py --bin XERJ --url http://127.0.0.1:19260 [--dev Q.json] [--heldout H.jsonl]
             [--synth S.jsonl] [--arms mcp,cli,prefetch,rg] [--out DIR] [--home DIR]
             [--prefix code=ax,corp=corp,feedback=corp,ref=ref] [--corpus-root DIR]
  rg_gate.py --rescore DIR     (re-print tables and the gate verdict of a finished run)
"""
from __future__ import annotations

import argparse
import collections
import concurrent.futures as cf
import hashlib
import json
import math
import os
import pathlib
import queue
import re
import shutil
import subprocess
import sys
import threading
import time

TOL_TOP10 = 0.0
TOL_TOP1 = 0.0
TOL_LINE = 0.0
BYTES_RATIO = 1.0
LINE_TOL = 3  # truth line counted as shown when cited within +-3 lines
GATED = ('top10', 'top1', 'line', 'bytes')
SCENARIOS = ('code', 'corp', 'ref', 'feedback')
XERJ_ARMS = ('mcp', 'cli', 'prefetch')
CORPUS_DIRS = {'code': 'xerj-6dc137b19', 'corp': 'corp-brain-6dc137b19',
               'feedback': 'corp-brain-6dc137b19', 'ref': 'ref-peers-2026-12-08'}
DEFAULT_BENCH = os.environ.get('XERJ_BENCH_DATA', '/home/make/ai/xerj-bench-data')
RG = os.environ.get('RG') or shutil.which('rg') or 'rg'


# --------------------------------------------------------------------------- question sets

def sha256(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def load_heldout(path):
    """heldout.jsonl: {id, scenario, queries:{natural,keyword,ident}, truth:[{path,lines}]}."""
    items = []
    for line in pathlib.Path(path).read_text().splitlines():
        if not line.strip():
            continue
        q = json.loads(line)
        truth = [(t['path'], int(t['lines'][0]), int(t['lines'][1])) for t in q['truth']]
        for form in ('natural', 'keyword', 'ident'):
            text = (q.get('queries') or {}).get(form)
            if text:
                items.append(dict(id=q['id'], scenario=q['scenario'], form=form, query=text, truth=truth))
    return items


def load_dev(path):
    """rank-eval queries.json: {qid, kind, args.query, truth_file, truth_lines}.

    kind question -> natural, ident -> ident, agent / agent_written -> keyword.
    Scenario: qid q* = code corpus; c* = corp corpus, user-feedback/ truths = feedback."""
    items = []
    for q in json.loads(pathlib.Path(path).read_text()):
        form = {'question': 'natural', 'ident': 'ident'}.get(q['kind'], 'keyword')
        tf = q['truth_file']
        sc = 'code' if q['qid'].startswith('q') else ('feedback' if tf.startswith('user-feedback/') else 'corp')
        truth = [(tf, int(ln), int(ln)) for ln in q['truth_lines']]
        items.append(dict(id=f"{q['qid']}#{q['n']}", scenario=sc, form=form, query=q['args']['query'], truth=truth))
    return items


def load_synth(path):
    """dev-synth.jsonl written by make_synth.py: one row per query form."""
    items = []
    for line in pathlib.Path(path).read_text().splitlines():
        if line.strip():
            q = json.loads(line)
            q['truth'] = [tuple(t) for t in q['truth']]
            items.append(q)
    return items


# --------------------------------------------------------------------------- reply parsing

LOC_RE = re.compile(r'^(?P<path>[^\s:][^:\n]*?):(?P<line>\d+)(?:-\d+)?$')
NUM_RE = re.compile(r'^\s*(\d+): ?(.*)$')


def norm(p, root):
    p = p.strip()
    r = root.rstrip('/') + '/'
    if p.startswith(r):
        p = p[len(r):]
    elif p.startswith(r.lstrip('/')):
        p = p[len(r) - 1:]
    return p[2:] if p.startswith('./') else p


def split_loc(loc):
    """'path:12' -> ('path', 12); 'path' -> ('path', None)."""
    m = LOC_RE.match(loc.strip())
    if m:
        return m.group('path'), int(m.group('line'))
    return loc.strip(), None


class Reply:
    """What an agent can read off a reply: files in order, and per file the cited lines and
    the text shown under that file."""

    def __init__(self):
        self.files: list[str] = []
        self.cited: dict[str, set] = collections.defaultdict(set)
        self.shown: dict[str, list] = collections.defaultdict(list)

    def add_file(self, path):
        if path and path not in self.files:
            self.files.append(path)

    def add(self, path, line=None, text=None):
        if not path:
            return
        self.add_file(path)
        if line:
            self.cited[path].add(int(line))
        if text:
            self.shown[path].append(text)


ANSWER_HEAD_RE = re.compile(r'^─── (?P<loc>\S+)(?P<rest>.*)$')
ALSO_IN_HEAD_RE = re.compile(r'\(also ((?::\d+ ?)+)\)')


def parse_answer(text, root):
    """The rc.106 main text answer (MCP `xerj_search`, `xerj prefetch` after its label, and
    `xerj search`): blocks headed `─── path:line [kind] (also :N :M)` with the passage under
    them (indented in `xerj search`; a file the rg floor added shows `N: text` lines), then
    `also: path:line path:line` (files past the passages) and a count line."""
    r = Reply()
    cur = None
    for l in text.splitlines():
        m = ANSWER_HEAD_RE.match(l.strip())
        if m:
            p, ln = split_loc(m.group('loc'))
            cur = norm(p, root)
            r.add(cur, ln)
            a = ALSO_IN_HEAD_RE.search(m.group('rest'))
            if a:
                for n in re.findall(r':(\d+)', a.group(1)):
                    r.add(cur, int(n))
            continue
        if l.startswith('also: '):
            cur = None
            for loc in l[len('also: '):].split():
                p, ln = split_loc(loc)
                r.add(norm(p, root), ln)
            continue
        if cur is None or not l.strip() or l.strip() == '…':
            continue
        if re.match(r'^\d+ (file|result|definition)', l):
            cur = None
            continue
        n = NUM_RE.match(l)
        if n:
            r.add(cur, int(n.group(1)), n.group(2))
        else:
            r.add(cur, text=l.strip())
    return r


def parse_mcp(text, root):
    r = Reply()
    try:
        v = json.loads(text)
    except Exception:
        # rc.106 main answers a plain query in text (#3873).
        return parse_answer(text, root)
    if not isinstance(v, dict):
        return r
    hits = v.get('hits')
    if isinstance(hits, dict):  # verbose engine shape
        for h in hits.get('hits', []):
            s = h.get('_source') or {}
            p = s.get('ax_path') or s.get('path') or s.get('file')
            if not isinstance(p, str):
                continue
            p = norm(p, root)
            r.add(p, h.get('match_line') or s.get('line') or s.get('start_line'))
            for ln in h.get('match_lines') or []:
                r.add(p, ln)
            r.add(p, text=json.dumps(h, ensure_ascii=False))
        return r
    for h in hits or []:
        if not isinstance(h, dict):
            continue
        loc = h.get('loc')
        if not isinstance(loc, str):
            continue
        p, ln = split_loc(loc)
        p = norm(p, root)
        r.add(p, ln)
        for a in h.get('also') or []:
            if isinstance(a, int):
                r.add(p, a)
        lines = h.get('lines')
        if isinstance(lines, str):
            for l in lines.splitlines():
                m = NUM_RE.match(l)
                if m:
                    r.add(p, int(m.group(1)), m.group(2))
        for k in ('text', 'def'):
            if isinstance(h.get(k), str):
                r.add(p, text=h[k])
    for m in v.get('more') or []:
        if isinstance(m, str):
            p, ln = split_loc(m)
            r.add(norm(p, root), ln)
    return r


def parse_text(text, root):
    """`xerj search` / `xerj prefetch` text: a label, then blocks `HEADER\\n  N: text...`
    (HEADER = `path:line  (def)` or `path  (def)`), then `Other candidates (path:line):`
    with `  path:line  text` rows."""
    r = Reply()
    cur = None
    other = False
    for i, l in enumerate(text.splitlines()):
        if i == 0 or not l.strip():
            continue
        if l.startswith('Other candidates'):
            other = True
            cur = None
            continue
        if l.startswith('[record '):
            cur = None
            continue
        if not l.startswith(' '):
            head = re.split(r'\s{2,}', l.strip(), maxsplit=1)
            p, ln = split_loc(head[0])
            cur = norm(p, root)
            r.add(cur, ln, head[1] if len(head) > 1 else None)
            continue
        if other:
            head = re.split(r'\s{2,}', l.strip(), maxsplit=1)
            p, ln = split_loc(head[0])
            if ln is not None or '/' in p or '.' in p:
                p = norm(p, root)
                r.add(p, ln, head[1] if len(head) > 1 else None)
            continue
        m = NUM_RE.match(l)
        if cur and m:
            r.add(cur, int(m.group(1)), m.group(2))
        elif cur:
            r.add(cur, text=l.strip())
    return r


def parse_rg_content(text, root):
    r = Reply()
    for l in text.splitlines():
        m = re.match(r'^(.+?):(\d+):(.*)$', l)
        if m:
            r.add(norm(m.group(1), root), int(m.group(2)), m.group(3))
    return r


# --------------------------------------------------------------------------- scoring

_SRC_CACHE: dict = {}


def src_lines(root, path):
    key = (root, path)
    if key not in _SRC_CACHE:
        try:
            _SRC_CACHE[key] = (pathlib.Path(root) / path).read_text(errors='replace').splitlines()
        except Exception:
            _SRC_CACHE[key] = []
    return _SRC_CACHE[key]


def score(item, reply: Reply, root, nbytes, ms, err):
    files = reply.files
    truth_paths = [t[0] for t in item['truth']]
    ranks = [files.index(p) + 1 for p in truth_paths if p in files]
    rank = min(ranks) if ranks else None
    line = False
    for path, a, b in item['truth']:
        cited = reply.cited.get(path, ())
        if any(a - LINE_TOL <= c <= b + LINE_TOL for c in cited):
            line = True
            break
        shown = reply.shown.get(path)
        if shown:
            src = src_lines(root, path)
            blob = '\n'.join(shown)
            for ln in range(a, b + 1):
                needle = (src[ln - 1] if 0 < ln <= len(src) else '').strip()[:60]
                if len(needle) >= 8 and needle in blob:
                    line = True
                    break
        if line:
            break
    return dict(rank=rank, line=line, bytes=nbytes, ms=ms, err=bool(err), files=files[:10])


# --------------------------------------------------------------------------- arms

class Mcp:
    def __init__(self, binary, url, env, stderr_path):
        self.err = open(stderr_path, 'w')
        self.p = subprocess.Popen([binary, 'mcp'], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=self.err, env=env)
        self.q: queue.Queue = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self.rid = 1
        self.call('initialize', {"protocolVersion": "2025-06-18", "capabilities": {},
                                 "clientInfo": {"name": "rg-gate", "version": "1"}})
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _read(self):
        for line in self.p.stdout:
            self.q.put(line)
        self.q.put(None)

    def _send(self, msg):
        self.p.stdin.write((json.dumps(msg) + '\n').encode())
        self.p.stdin.flush()

    def call(self, method, params, timeout=300):
        self.rid += 1
        rid = self.rid
        self._send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        deadline = time.time() + timeout
        while True:
            line = self.q.get(timeout=max(0.1, deadline - time.time()))
            if line is None:
                raise RuntimeError('xerj mcp exited')
            try:
                obj = json.loads(line)
            except Exception:
                continue
            if obj.get('id') == rid:
                return obj

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=20)
        except Exception:
            self.p.kill()
        self.err.close()


def run_mcp(items, a, env, out, roots):
    srv = Mcp(a.bin, a.url, env, out / 'mcp.stderr')
    res = []
    try:
        for it in items:
            t0 = time.time()
            err = False
            try:
                obj = srv.call('tools/call', {"name": "xerj_search",
                                              "arguments": {"query": it['query'], "prefix": a.prefixes[it['scenario']]}})
                result = obj.get('result') or {}
                text = '\n'.join(c.get('text', '') for c in result.get('content') or [] if c.get('type') == 'text')
                err = bool(result.get('isError'))
            except Exception as e:  # a timeout is a miss, not a crash
                text, err = '', True
                print(f'  mcp error: {e}', file=sys.stderr)
            ms = int((time.time() - t0) * 1000)
            root = roots[it['scenario']]
            res.append(score(it, parse_mcp(text, root), root, len(text.encode()), ms, err))
            if a.raw is not None:
                a.raw.append(('mcp', it, text))
    finally:
        srv.close()
    return res


def run_cmd_arm(items, a, env, kind, roots):
    res = []
    for it in items:
        cmd = [a.bin, kind, '--url', a.url, '--prefix', a.prefixes[it['scenario']]]
        cmd += ['--', it['query']] if kind == 'search' else [it['query']]
        t0 = time.time()
        try:
            p = subprocess.run(cmd, capture_output=True, text=True, env=env, timeout=120)
            text, err = p.stdout, (p.returncode not in (0, 1))
        except subprocess.TimeoutExpired:
            text, err = '', True
        ms = int((time.time() - t0) * 1000)
        text = text.rstrip('\n')
        root = roots[it['scenario']]
        parse = parse_answer if '\n─── ' in '\n' + text else parse_text
        res.append(score(it, parse(text, root), root, len(text.encode()), ms, err))
        if a.raw is not None:
            a.raw.append((kind, it, text))
    return res


def rg_out(args, root):
    p = subprocess.run([RG, '--no-messages'] + args + ['.'], capture_output=True, text=True, cwd=root)
    return p.stdout


def run_rg(items, a, roots):
    res = []
    for it in items:
        root = roots[it['scenario']]
        t0 = time.time()
        if it['form'] == 'ident':
            counts = collections.Counter()
            for l in rg_out(['-c', '-F', '-e', it['query']], root).splitlines():
                f, _, c = l.rpartition(':')
                counts[norm(f, root)] += int(c)
            shown = rg_out(['-n', '-F', '-e', it['query']], root)
            shown = '\n'.join(norm(l, root) for l in shown.splitlines())
            reply = parse_rg_content(shown, root)
            reply.files = [f for f, _ in sorted(counts.items(), key=lambda x: (-x[1], x[0]))]
        elif it['form'] == 'keyword':
            terms = [t for t in re.findall(r'[\w.#:/-]+', it['query']) if len(t) >= 3]
            hits = collections.defaultdict(dict)
            for t in terms:
                for l in rg_out(['-c', '-i', '-F', '-e', t], root).splitlines():
                    f, _, c = l.rpartition(':')
                    hits[norm(f, root)][t] = int(c)
            files = [f for f, _ in sorted(hits.items(), key=lambda x: (-len(x[1]), -sum(x[1].values()), x[0]))]
            shown = '\n'.join(files)
            reply = Reply()
            reply.files = files
        else:
            res.append(None)
            continue
        ms = int((time.time() - t0) * 1000)
        res.append(score(it, reply, root, len(shown.encode()), ms, False))
    return res


# --------------------------------------------------------------------------- aggregation + gate

def agg(rows):
    rows = [r for r in rows if r is not None]
    n = len(rows)
    if not n:
        return None
    t = lambda k: sum(1 for r in rows if r['rank'] and r['rank'] <= k) / n
    ms = sorted(r['ms'] for r in rows)
    return dict(n=n, top1=round(t(1), 3), top3=round(t(3), 3), top10=round(t(10), 3),
                mrr10=round(sum(1 / r['rank'] for r in rows if r['rank'] and r['rank'] <= 10) / n, 3),
                line=round(sum(r['line'] for r in rows) / n, 3),
                bytes=round(sum(r['bytes'] for r in rows) / n),
                ms_p50=ms[n // 2], ms_p95=ms[min(n - 1, int(n * 0.95))], err=sum(r['err'] for r in rows),
                rg3_in10=(round(sum(r['rg3_in10'] for r in rows if 'rg3_in10' in r) / n, 3)
                          if any('rg3_in10' in r for r in rows) else None))


def mark_rg_overlap(rows_by_arm):
    """Informational: does a XERJ reply's top 10 hold every file of rg's top 3?"""
    rg = rows_by_arm.get('rg')
    if not rg:
        return
    for arm, rows in rows_by_arm.items():
        if arm == 'rg':
            continue
        for r, g in zip(rows, rg):
            if r is not None and g is not None:
                r['rg3_in10'] = all(f in r['files'] for f in g['files'][:3])


def summarize(rows_by_arm, items):
    """{(scenario, arm, forms): agg}; forms = 'kw+ident' (gated) or 'natural'."""
    S = {}
    for arm, rows in rows_by_arm.items():
        for sc in ('ALL',) + SCENARIOS:
            for forms in ('kw+ident', 'natural'):
                want = ('keyword', 'ident') if forms == 'kw+ident' else ('natural',)
                sel = [r for r, it in zip(rows, items)
                       if it['form'] in want and (sc == 'ALL' or it['scenario'] == sc)]
                g = agg(sel)
                if g:
                    S[f'{sc}|{arm}|{forms}'] = g
    return S


def gate(S):
    cells = []
    for key, g in S.items():
        sc, arm, forms = key.split('|')
        if arm == 'rg' or forms != 'kw+ident':
            continue
        base = S.get(f'{sc}|rg|kw+ident')
        if not base:
            continue
        for m in GATED:
            if m == 'bytes':
                ok = g['bytes'] <= base['bytes'] * BYTES_RATIO
            else:
                tol = {'top10': TOL_TOP10, 'top1': TOL_TOP1, 'line': TOL_LINE}[m]
                ok = g[m] + 1e-9 >= base[m] - tol
            cells.append(dict(scenario=sc, arm=arm, metric=m, xerj=g[m], rg=base[m], ok=ok, n=g['n']))
    return cells


def show(name, S, cells):
    print(f'\n== {name}: per scenario x arm (kw+ident forms unless marked natural)')
    print(f"{'scenario':9s} {'arm':9s} {'forms':9s} {'n':>4s} {'top1':>6s} {'top3':>6s} {'top10':>6s} "
          f"{'mrr10':>6s} {'line':>6s} {'bytes':>7s} {'p50ms':>6s} {'p95ms':>6s} err {'rg3in10':>7s}")
    for key, g in S.items():
        sc, arm, forms = key.split('|')
        print(f"{sc:9s} {arm:9s} {forms:9s} {g['n']:4d} {g['top1']:6.3f} {g['top3']:6.3f} {g['top10']:6.3f} "
              f"{g['mrr10']:6.3f} {g['line']:6.3f} {g['bytes']:7d} {g['ms_p50']:6d} {g['ms_p95']:6d} {g['err']:3d} "
              f"{'' if g.get('rg3_in10') is None else format(g['rg3_in10'], '.3f'):>7s}")
    lose = [c for c in cells if not c['ok']]
    print(f'\n== {name}: gate cells (XERJ arm vs rg; tolerances top10/top1/line -{TOL_TOP10}/-{TOL_TOP1}/-{TOL_LINE}, '
          f'bytes <= {BYTES_RATIO}x rg) — {len(lose)} losing of {len(cells)}')
    for c in sorted(cells, key=lambda c: (c['ok'], c['scenario'], c['arm'], c['metric'])):
        print(f"  {'LOSE' if not c['ok'] else 'ok  '} {c['scenario']:9s} {c['arm']:9s} {c['metric']:6s} "
              f"xerj {c['xerj']:>8} rg {c['rg']:>8}  (n={c['n']})")
    return lose


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--bin', default=os.environ.get('XERJ_BIN'))
    ap.add_argument('--url', default=os.environ.get('XERJ_URL', 'http://127.0.0.1:19260'))
    ap.add_argument('--home', default=os.environ.get('HOME'))
    ap.add_argument('--dev', default=None, help='rank-eval queries.json (inspectable dev set)')
    ap.add_argument('--synth', default=None, help='dev-synth.jsonl (make_synth.py)')
    ap.add_argument('--heldout', default=None, help='heldout.jsonl (aggregates only)')
    ap.add_argument('--corpus-root', default=os.path.join(DEFAULT_BENCH, 'corpus'))
    ap.add_argument('--prefix', default='code=ax,corp=corp,feedback=corp,ref=ref')
    ap.add_argument('--arms', default='mcp,cli,prefetch,rg')
    ap.add_argument('--only-scenario', default='')
    ap.add_argument('--out', default=None)
    ap.add_argument('--rescore', default=None)
    a = ap.parse_args()

    if a.rescore:
        any_lose = False
        for f in sorted(pathlib.Path(a.rescore).glob('*.summary.json')):
            d = json.loads(f.read_text())
            any_lose |= bool(show(d['set'], d['summary'], d['cells']))
        sys.exit(1 if any_lose else 0)

    a.prefixes = dict(kv.split('=') for kv in a.prefix.split(','))
    roots = {sc: os.path.join(a.corpus_root, d) for sc, d in CORPUS_DIRS.items()}
    arms = [x for x in a.arms.split(',') if x]
    if any(x in XERJ_ARMS for x in arms) and not a.bin:
        ap.error('--bin (or XERJ_BIN) is required for the XERJ arms')
    env = dict(os.environ, XERJ_URL=a.url, XERJ_NO_AUTOSTART='1', HOME=a.home or os.environ.get('HOME', ''))
    out = pathlib.Path(a.out or f"rg-gate-{time.strftime('%Y%m%d-%H%M%S')}")
    out.mkdir(parents=True, exist_ok=True)

    sets = []
    if a.dev:
        sets.append(('dev', load_dev(a.dev), False, a.dev))
    if a.synth:
        sets.append(('dev-synth', load_synth(a.synth), False, a.synth))
    if a.heldout:
        sets.append(('heldout', load_heldout(a.heldout), True, a.heldout))
    if not sets:
        ap.error('give at least one of --dev, --synth, --heldout')

    any_lose = False
    for name, items, held, path in sets:
        if a.only_scenario:
            items = [it for it in items if it['scenario'] in a.only_scenario.split(',')]
        a.raw = None if held else []
        t0 = time.time()
        rows = {}
        with cf.ThreadPoolExecutor(max_workers=4) as ex:
            futs = {}
            if 'mcp' in arms:
                futs['mcp'] = ex.submit(run_mcp, items, a, env, out, roots)
            if 'cli' in arms:
                futs['cli'] = ex.submit(run_cmd_arm, items, a, env, 'search', roots)
            if 'prefetch' in arms:
                futs['prefetch'] = ex.submit(run_cmd_arm, items, a, env, 'prefetch', roots)
            if 'rg' in arms:
                futs['rg'] = ex.submit(run_rg, items, a, roots)
            for k, f in futs.items():
                rows[k] = f.result()
        mark_rg_overlap(rows)
        S = summarize(rows, items)
        cells = gate(S)
        meta = dict(set=name, path=path, sha256=sha256(path), bin=a.bin, url=a.url, prefixes=a.prefixes,
                    arms=arms, n_items=len(items), wall_s=round(time.time() - t0, 1),
                    when=time.strftime('%Y-%m-%dT%H:%M:%S'),
                    tolerances=dict(top10=TOL_TOP10, top1=TOL_TOP1, line=TOL_LINE, bytes_ratio=BYTES_RATIO))
        (out / f'{name}.summary.json').write_text(json.dumps(dict(meta, summary=S, cells=cells), indent=1))
        if not held:
            per = [dict(id=it['id'], scenario=it['scenario'], form=it['form'], query=it['query'],
                        **{arm: rows[arm][i] for arm in rows}) for i, it in enumerate(items)]
            (out / f'{name}.rows.json').write_text(json.dumps(per, indent=1))
            with open(out / f'{name}.raw.jsonl', 'w') as fh:
                for arm, it, text in a.raw:
                    fh.write(json.dumps(dict(arm=arm, id=it['id'], text=text)) + '\n')
        print(f"\n[{name}] {len(items)} query forms, sha256 {meta['sha256'][:12]}…, wall {meta['wall_s']} s")
        any_lose |= bool(show(name, S, cells))
    print(f"\nrg gate: {'FAIL' if any_lose else 'PASS'} (results in {out})")
    sys.exit(1 if any_lose else 0)


if __name__ == '__main__':
    main()
