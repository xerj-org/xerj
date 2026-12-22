#!/usr/bin/env python3
"""Extract function, sink and syntax-tree records from a C source tree.

    ast_extract.py [--src DIR] [--rules FILE] [--out DIR] [--jobs N] [--no-ast]

Writes <prefix>-func.ndjson, <prefix>-sink.ndjson, <prefix>-ast.ndjson and ast_manifest.json to --out
(prefix comes from the rules file). The same source commit, rules file and parser versions give
byte-identical files whatever --jobs is: records are in path/offset order and carry no times or
absolute paths. Every record is a review candidate, not a confirmed vulnerability.
"""
import argparse
import hashlib
import json
import os
import pickle
import re
import shutil
import subprocess
import sys
import tempfile
from collections import Counter
from importlib.metadata import version
from multiprocessing import get_context

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import castlib  # noqa: E402

CODE_MAX = 32000
G = {}


def subsystem(path, spec):
    parts = path.split('/')[1:-1]
    if not parts:
        return path.split('/')[0]
    d = spec.get(parts[0], spec.get('default', 1))
    return '/'.join(parts[:d])


def init(src, rules, tmp, want_ast):
    G.update(src=src, rules=castlib.load_rules(rules), tmp=tmp, ast=want_ast)
    ep = G['rules'].raw['entry_points']
    G['fields'] = [(re.compile(f['field']), f['kind'], re.compile(f.get('file', ''))) for f in ep['fields']]
    G['macros'] = [(re.compile(m['macro']), m['arg'], m['kind'], re.compile(m.get('name_match', ''))) for m in ep['macros']]
    G['ecalls'] = {}
    for c in ep['calls']:
        G['ecalls'].setdefault(c['callee'], []).append((c['arg'], c['kind']))
    G['sysname'] = [re.compile(x) for x in ep['syscall_name_patterns']]
    G['sysparam'] = re.compile(ep['syscall_param'])


_IDENT = re.compile(r'^&?\s*([A-Za-z_]\w*)$')


def ident(s):
    m = _IDENT.match(re.sub(r'^\([^()]*\)\s*', '', s.strip()))
    return m.group(1) if m and m.group(1) != 'NULL' else None


def phase1(job):
    i, paths = job
    meta, files = [], []
    for p in paths:
        with open(os.path.join(G['src'], p), 'rb') as f:
            data = f.read()
        fs, st, inits = castlib.parse_file(data, p, G['rules'], G['ast'])
        ent = []         # (function name, kind) registered from this file
        for fld, val in inits:
            if fld[0] == '@':
                for rx, a, kind, nm in G['macros']:
                    if rx.match(fld[1:]) and len(val) > a:
                        x = ident(val[a])
                        if x and nm.search(val[0]):
                            ent.append((x, kind))
            else:
                ent.extend((val, k) for rx, k, fr in G['fields'] if rx.match(fld) and fr.search(p))
        for r in fs:
            for fld, val in r.pop('fnptrs'):
                ent.extend((val, k) for rx, k, fr in G['fields'] if rx.match(fld) and fr.search(p) and re.match(r'^\w+$', val))
            for c in r['call_sites']:
                for a, kind in G['ecalls'].get(c['callee'], ()):
                    if len(c['args']) > a:
                        x = ident(c['args'][a])
                        if x:
                            ent.append((x, kind))
            sysc = any(x.match(r['name']) for x in G['sysname']) and any(G['sysparam'].search(q) for q in r['params'])
            meta.append((p, r['name'], r['line'], r['static'], [c for c in r['calls'] if c[0] != '-'],
                         bool(G['rules'].checks & set(r['calls'])), sysc, r['params']))
        files.append((p, len(fs), st, sorted(set(ent))))
        pickle_path = os.path.join(G['tmp'], '%05d.pkl' % i)
        with open(pickle_path, 'ab') as f:
            pickle.dump((p, fs), f)
    return i, meta, files


def dumps(o):
    return json.dumps(o, ensure_ascii=False, separators=(',', ':')).replace('\u2028', '\\u2028').replace('\u2029', '\\u2029')


def phase2(job):
    i, info = job
    raw = G['rules'].raw
    spec = raw['source']['subsystem_depth']
    fn = G['rules'].fn
    cls = raw['sink_classes']
    abs_feat = G['rules'].feature.get('check_absent')
    cnt = {'features': Counter(), 'classes': Counter(), 'parse': Counter(), 'subsystem': Counter()}
    outs = [open(os.path.join(G['tmp'], '%05d.%s' % (i, k)), 'w', encoding='utf-8', newline='\n') for k in ('func', 'sink', 'ast')]
    n = [0, 0, 0]
    k = 0
    seen = set()
    with open(os.path.join(G['tmp'], '%05d.pkl' % i), 'rb') as f:
        while True:
            try:
                p, fs = pickle.load(f)
            except EOFError:
                break
            sub = subsystem(p, spec)
            for r in fs:
                kinds, reach, depth, via, absent = info[k]
                k += 1
                _id = '%s:%d:%s' % (p, r['line'], r['name'])
                if _id in seen:
                    _id += '#%d' % r['_s']
                seen.add(_id)
                feats = [x for x in r['features'] if x != abs_feat]
                fat = [x for x in r['feature_at'] if not x.startswith('%s:' % abs_feat)]
                if absent and abs_feat:
                    feats = sorted(feats + [abs_feat])
                    fat.append('%s:%d' % (abs_feat, r['line']))
                code = r['code']
                d = {'_id': _id, 'path': p, 'subsystem': sub, 'name': r['name'], 'line': r['line'], 'end_line': r['end_line'],
                     'loc': '%s:%d' % (p, r['line']), 'signature': r['signature'], 'params': r['params'], 'code': code[:CODE_MAX], 'calls': r['calls'],
                     'sinks': r['sinks'], 'sink_classes': r['sink_classes'], 'features': feats, 'feature_at': fat, 'entry_kind': kinds,
                     'reach': reach, 'static': r['static'], 'parse': r['parse'], 'shape': r['shape']}
                if len(code) > CODE_MAX:
                    d['code_truncated'] = True
                if reach:
                    d['reach_depth'] = depth
                    d['reach_via'] = via
                    d['reach_note'] = 'name-based call graph, over-approximate, depth <= %d' % raw['entry_points']['reach_depth']
                outs[0].write(dumps(d) + '\n')
                n[0] += 1
                cnt['features'].update(feats)
                cnt['parse'][r['parse']] += 1
                cnt['subsystem'][sub] += 1
                sids = set()
                for c in r['call_sites']:
                    if not c['sink_class']:
                        continue
                    sid = '%s:%d:%d:%s' % (p, c['line'], c['col'], c['callee'])
                    if sid in sids:
                        continue
                    sids.add(sid)
                    f0 = fn.get(c['callee'], {})
                    s = {'_id': sid, 'path': p, 'subsystem': sub, 'line': c['line'], 'loc': '%s:%d' % (p, c['line']), 'func': r['name'], 'func_id': _id,
                         'callee': c['callee'], 'sink_class': c['sink_class'], 'args': c['args'], 'snippet': c['snippet'],
                         'features': c['features'], 'why': c['why'], 'cwe': f0.get('cwe') or cls[c['sink_class']]['cwe'], 'entry_kind': kinds, 'reach': reach}
                    if f0.get('safe_alternative'):
                        s['safe_alternative'] = f0['safe_alternative']
                    outs[1].write(dumps(s) + '\n')
                    n[1] += 1
                    cnt['classes'][c['sink_class']] += 1
                if 'ast' in r:
                    outs[2].write(dumps({'_id': _id, 'path': p, 'name': r['name'], 'line': r['line'], 'ast': r['ast']}) + '\n')
                    n[2] += 1
    for o in outs:
        o.close()
    os.unlink(os.path.join(G['tmp'], '%05d.pkl' % i))
    return i, n, cnt


def syscall_names(src, ep):
    names = {}
    missing = []
    for t in ep['syscall_tables']:
        f = os.path.join(src, t['path'])
        if not os.path.exists(f):
            missing.append(t['path'])
            continue
        with open(f, encoding='utf-8', errors='replace') as h:
            text = h.read()
        for m in re.finditer(r'(?m)^\d+(?:-\d+)?\s+\w+\s+([\w|]+)\s*\{(.*?)\}', text, re.S):
            flags = m.group(1).split('|')
            q = re.search(r'(\w+)\s*\(', m.group(2))
            if not q or {'UNIMPL', 'OBSOL', 'RESERVED', 'NOPROTO', 'NODEF', 'NOARGS'} & set(flags) and 'NOPROTO' in flags:
                continue
            base = q.group(1)
            comp = [ep['compat_prefixes'][x] for x in flags if x in ep['compat_prefixes']]
            for pre in comp or [x for x in t['prefixes'] if x] or ['']:
                for b in {base, base.lstrip('_')}:
                    names[pre + b] = t['path']
                    for abi in ep.get('syscall_abi_prefixes', []) if any(t['prefixes']) else []:
                        names[abi + b] = t['path']
                        names[pre + abi + b] = t['path']
    return names, missing


def reach_graph(meta, files, ep, names):
    """entry kinds, per-kind reachability and transitive presence of checks, by function name"""
    n = len(meta)
    byname, byfile = {}, {}
    for i, m in enumerate(meta):
        byfile.setdefault((m[0], m[1]), []).append(i)
        if not m[3] or m[0].endswith('.h'):
            byname.setdefault(m[1], []).append(i)
    cap = ep['max_definitions']

    def resolve(path, name):
        r = byfile.get((path, name))
        if r:
            return r
        r = byname.get(name, ())
        return r if len(r) <= cap else ()
    edges = [None] * n

    def succ(i):
        if edges[i] is None:
            p = meta[i][0]
            edges[i] = sorted({t for c in meta[i][4] for t in resolve(p, c)})
        return edges[i]
    kinds = [set() for _ in range(n)]
    for p, _, _, ent in files:
        for name, kind in ent:
            for t in resolve(p, name):
                kinds[t].add(kind)
    prx = [(re.compile(x['param']), x['kind']) for x in ep['params']]
    sysparam = re.compile(ep['syscall_param'])
    table_hit = set()
    for i, m in enumerate(meta):
        if m[1] in names and any(sysparam.search(q) for q in m[7]):
            kinds[i].add('syscall')
            table_hit.add(m[1])
        elif m[6]:
            kinds[i].add('syscall')
        for rx, k in prx:
            if any(rx.search(q) for q in m[7]):
                kinds[i].add(k)
    best = [None] * n        # (depth, kind, via index)
    reach = [set() for _ in range(n)]
    for kind in sorted({k for s in kinds for k in s}):
        front = [i for i in range(n) if kind in kinds[i]]
        prev = {i: None for i in front}
        for d in range(ep['reach_depth'] + 1):
            nxt = []
            for i in front:
                reach[i].add(kind + '-reachable')
                if best[i] is None or d < best[i][0]:
                    chain, j = [], i
                    while j is not None:
                        chain.append(meta[j][1])
                        j = prev[j]
                    best[i] = (d, '%s: %s' % (kind, ' > '.join(reversed(chain))))
                if d < ep['reach_depth']:
                    for t in succ(i):
                        if t not in prev:
                            prev[t] = i
                            nxt.append(t)
            front = sorted(nxt)
    ck = set(ep['check_kinds'])
    info = []
    for i in range(n):
        absent = False
        if kinds[i] & ck:
            level, seen, found = [i], {i}, meta[i][5]
            for _ in range(ep['check_depth']):
                if found:
                    break
                level = [t for j in level for t in succ(j) if t not in seen and not seen.add(t)]
                found = any(meta[t][5] for t in level)
            absent = not found
        b = best[i] or (None, None)
        info.append((sorted(kinds[i]), sorted(reach[i]), b[0], b[1], absent))
    return info, table_hit


def sha(path):
    h = hashlib.sha256()
    with open(path, 'rb') as f:
        for b in iter(lambda: f.read(1 << 20), b''):
            h.update(b)
    return h.hexdigest()


def main():
    a = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    a.add_argument('--src', default=os.path.expanduser('~/.xerj-sast/freebsd/src'), help='source checkout (default: %(default)s)')
    a.add_argument('--rules', default=castlib.DEFAULT_RULES)
    a.add_argument('--out', default=os.path.expanduser('~/.xerj-sast/freebsd/data'))
    a.add_argument('--jobs', type=int, default=min(8, os.cpu_count() or 1))
    a.add_argument('--no-ast', action='store_true', help='skip the syntax-tree records')
    o = a.parse_args()
    rules = castlib.load_rules(o.rules)
    raw = rules.raw
    here_req = os.path.join(os.path.dirname(os.path.abspath(o.rules)), 'requirements.txt')
    vers = {p: version(p) for p in ('tree-sitter', 'tree-sitter-c')}
    if os.path.exists(here_req):
        want = dict(x.strip().split('==') for x in open(here_req) if '==' in x)
        for k, v in vers.items():
            if want.get(k, v) != v:
                print('warning: %s %s installed, %s pinned: output may differ' % (k, v, want[k]), file=sys.stderr)
    root = os.path.join(o.src, raw['source']['root'])
    ext = tuple(raw['source']['extensions'])
    paths = sorted(os.path.relpath(os.path.join(d, f), o.src).replace(os.sep, '/') for d, _, fs in os.walk(root) for f in fs if f.endswith(ext) and
                   not os.path.islink(os.path.join(d, f)))
    if not paths:
        sys.exit('no %s files under %s' % ('/'.join(ext), root))
    os.makedirs(o.out, exist_ok=True)
    tmp = tempfile.mkdtemp(prefix='.ast_tmp_', dir=o.out)
    try:
        jobs, cur, size = [], [], 0
        for p in paths:
            cur.append(p)
            size += os.path.getsize(os.path.join(o.src, p))
            if size > 1200000:
                jobs.append(cur)
                cur, size = [], 0
        if cur:
            jobs.append(cur)
        with get_context('spawn').Pool(o.jobs, init, (o.src, o.rules, tmp, not o.no_ast)) as pool:
            metas, files = {}, {}
            for i, m, f in pool.imap_unordered(phase1, list(enumerate(jobs))):
                metas[i], files[i] = m, f
            meta = [x for i in range(len(jobs)) for x in metas[i]]
            flist = [x for i in range(len(jobs)) for x in files[i]]
            ep = raw['entry_points']
            names, missing = syscall_names(o.src, ep)
            info, hit = reach_graph(meta, flist, ep, names)
            js, k = [], 0
            for i in range(len(jobs)):
                js.append((i, info[k:k + len(metas[i])]))
                k += len(metas[i])
            total = [0, 0, 0]
            cnt = {}
            for i, n, c in pool.imap_unordered(phase2, js):
                total = [x + y for x, y in zip(total, n)]
                for key, v in c.items():
                    cnt.setdefault(key, Counter()).update(v)
        outputs = {}
        for j, kind in enumerate(('func', 'sink', 'ast')):
            if kind == 'ast' and o.no_ast:
                continue
            name = '%s-%s.ndjson' % (raw['index_prefix'], kind)
            part = os.path.join(tmp, name)
            with open(part, 'wb') as w:
                for i in range(len(jobs)):
                    q = os.path.join(tmp, '%05d.%s' % (i, kind))
                    with open(q, 'rb') as r:
                        shutil.copyfileobj(r, w, 1 << 20)
                    os.unlink(q)
            outputs[name] = {'records': total[j], 'bytes': os.path.getsize(part), 'sha256': sha(part)}
            os.replace(part, os.path.join(o.out, name))
        try:
            commit = subprocess.run(['git', '-C', o.src, 'rev-parse', 'HEAD'], capture_output=True, text=True, check=True).stdout.strip()
        except (OSError, subprocess.CalledProcessError):
            commit = None
        lost = sorted('%s:%d:%s' % (p, ln, nm) for p, _, st, _ in flist for nm, ln in st['lost'])
        man = {'stack': raw['stack'], 'commit': commit, 'rules_sha256': sha(o.rules), 'parser': vers, 'files': len(paths), 'outputs': outputs,
               'functions_expected_by_layout': sum(st['expected'] for _, _, st, _ in flist),
               'parse': dict(sorted(cnt['parse'].items())), 'functions_lost': len(lost), 'lost': lost,
               'entry_kinds': dict(sorted(Counter(k for x in info for k in x[0]).items())),
               'reach': dict(sorted(Counter(k for x in info for k in x[1]).items())),
               'syscall_table_names_matched': len(hit), 'syscall_tables_missing': missing,
               'features': dict(sorted(cnt['features'].items())), 'sink_classes': dict(sorted(cnt['classes'].items())),
               'subsystems': dict(sorted(cnt['subsystem'].items()))}
        with open(os.path.join(o.out, 'ast_manifest.json'), 'w', encoding='utf-8') as f:
            json.dump(man, f, indent=1)
            f.write('\n')
        print(json.dumps({k: v for k, v in man.items() if k not in ('lost', 'subsystems')}, indent=1))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == '__main__':
    main()
