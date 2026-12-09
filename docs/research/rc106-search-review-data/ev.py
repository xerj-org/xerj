#!/usr/bin/env python3
"""Uniform retrieval eval for any XERJ surface (MCP tool or CLI) across versions.
Per query: rank of the truth file among distinct cited files, whether a truth line's text is
shown in the reply (answer visible without a follow-up Read), whether a cited path:line lands
within +-NEAR lines of a truth line, reply bytes, wall ms.
usage: ev.py --arm NAME --kind mcp|cli --bin B --url U --home H --out DIR [--queries F] [--extra JSON] [--cliargs "..."] [--prefix-code ax --prefix-docs corp]
"""
import argparse, json, pathlib, sys, time, math, re, subprocess, os
sys.path.insert(0, '/home/make/ai/xerj-bench-data/mcp-measure/harness')
import mcp_measure as M
CORP = {'code': '/home/make/ai/xerj-bench-data/corpus/xerj-6dc137b19/', 'corp': '/home/make/ai/xerj-bench-data/corpus/corp-brain-6dc137b19/', 'ref': '/home/make/ai/xerj-bench-data/corpus/ref-peers-2026-12-08/'}
NEAR = 30
LOC = re.compile(r'([A-Za-z0-9_./@+\- ]+\.[A-Za-z0-9_]+)(?::(\d+))?')

def norm(p):
    p = p.strip().lstrip('./')
    for root in CORP.values():
        r = root.lstrip('/')
        if p.startswith(r): p = p[len(r):]
        if p.startswith('/' + r): p = p[len(r) + 1:]
    return p

def cites_json(v, out):
    """ordered (path, line|None) from any JSON reply shape"""
    if isinstance(v, dict):
        s = v.get('_source') if isinstance(v.get('_source'), dict) else None
        if s is not None:
            p = s.get('ax_path') or s.get('path')
            if isinstance(p, str):
                ln = v.get('match_line') or s.get('line') or s.get('start_line')
                out.append((norm(p), ln if isinstance(ln, int) else None))
        for k in ('loc', 'l'):
            if isinstance(v.get(k), str):
                m = re.match(r'^(.*?)(?::(\d+))?(?:-\d+)?$', v[k])
                out.append((norm(m.group(1)), int(m.group(2)) if m.group(2) else None))
        for k, x in v.items():
            if k == 'more' and isinstance(x, list):
                for m_ in x:
                    if isinstance(m_, str):
                        m = re.match(r'^(.*?)(?::(\d+))?$', m_.split(' ')[0])
                        out.append((norm(m.group(1)), int(m.group(2)) if m.group(2) else None))
            else: cites_json(x, out)
    elif isinstance(v, list):
        for x in v: cites_json(x, out)

def cites_text(text, corpus_files):
    out = []
    for line in text.splitlines():
        if not (line.startswith('───') or line.startswith('--- ') or re.match(r'^\S+\.\w+(:\d+)?', line)): continue
        for m in LOC.finditer(line):
            p = norm(m.group(1))
            if p in corpus_files:
                out.append((p, int(m.group(2)) if m.group(2) else None)); break
    return out

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--kind', required=True); ap.add_argument('--bin', required=True); ap.add_argument('--url', required=True)
    ap.add_argument('--home', required=True); ap.add_argument('--out', required=True)
    ap.add_argument('--queries', default='/home/make/ai/xerj-bench-data/rank-eval/queries.json'); ap.add_argument('--only', default='')
    ap.add_argument('--tool', default='xerj_search'); ap.add_argument('--extra', default='{}'); ap.add_argument('--cliargs', default='')
    ap.add_argument('--prefix-code', default='ax'); ap.add_argument('--prefix-docs', default='corp'); ap.add_argument('--index-arg', default='auto')
    a = ap.parse_args()
    out = pathlib.Path(a.out); (out / 'raw').mkdir(parents=True, exist_ok=True)
    Q = json.load(open(a.queries))
    if a.only: Q = [q for q in Q if any(s in q['qid'] for s in a.only.split(','))]
    files = {k: set(str(p.relative_to(v)) for p in pathlib.Path(v).rglob('*') if p.is_file()) for k, v in CORP.items()}
    env = dict(os.environ, HOME=a.home, XERJ_DISABLE_FEEDBACK='true')
    srv = None
    if a.kind == 'mcp':
        srv = M.Server(a.bin, a.url, out / 'server.stderr', {'HOME': a.home, 'XERJ_DISABLE_FEEDBACK': 'true'})
        srv.send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fable-eval", "version": "1"}}})
        srv.recv(1); srv.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    res = []
    try:
        for q in Q:
            docs = q['qid'].startswith('c'); ck = 'corp' if docs else ('ref' if q['qid'][0] in 'rp' else 'code')
            prefix = a.prefix_docs if docs else ('ref' if ck == 'ref' else a.prefix_code)
            t0 = time.time(); err = False
            if a.kind == 'mcp':
                args = dict(q['args'])
                # rank-eval queries carry index/prefix for the docs corpus; rewrite to this arm's prefix
                if a.index_arg == 'index': args.pop('prefix', None); args['index'] = prefix + '-*'
                elif a.index_arg == 'prefix': args.pop('index', None); args['prefix'] = prefix
                args.update(json.loads(a.extra))
                rid = 1000 + q['n']
                srv.send({"jsonrpc": "2.0", "id": rid, "method": "tools/call", "params": {"name": a.tool, "arguments": args}})
                line = srv.recv(rid, timeout=300)
                (out / 'raw' / f"{q['n']:03d}.json").write_bytes(line)
                r = json.loads(line).get('result', {}); text = M.content_text(r); err = bool(r.get('isError'))
                try: parsed = json.loads(text)
                except Exception: parsed = None
                c = []
                if parsed is not None: cites_json(parsed, c)
                else: c = cites_text(text, files[ck])
            else:
                cmd = [a.bin, 'search', '--url', a.url, '--prefix', prefix] + a.cliargs.split() + [q['args']['query']]
                p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=300)
                text = p.stdout; err = p.returncode != 0
                (out / 'raw' / f"{q['n']:03d}.txt").write_text(text + ('\n--stderr--\n' + p.stderr if p.stderr.strip() else ''))
                c = cites_text(text, files[ck])
            ms = int((time.time() - t0) * 1000)
            fl = []
            for p_, _ in c:
                if p_ and p_ not in fl: fl.append(p_)
            tf = q['truth_file']; rank = fl.index(tf) + 1 if tf in fl else None
            src = (pathlib.Path(CORP[ck]) / tf).read_text(errors='replace').splitlines()
            shown = False
            for ln in q['truth_lines']:
                needle = src[ln - 1].strip()[:60] if ln - 1 < len(src) else ''
                if len(needle) >= 8 and needle in text.replace('\\"', '"') or (len(needle) >= 8 and json.dumps(needle)[1:-1] in text): shown = True; break
            near = any(p_ == tf and l is not None and any(abs(l - t) <= NEAR for t in q['truth_lines']) for p_, l in c)
            res.append(dict(n=q['n'], qid=q['qid'], kind=q['kind'], query=q['args'].get('query'), rank=rank, nfiles=len(fl), shown=shown, near=near,
                            bytes=len(text.encode()), ms=ms, err=err, files=fl[:10]))
            print(f"{q['n']:3d} {q['qid'][:26]:26s} {q['kind']:13s} rank={rank} shown={int(shown)} near={int(near)} {len(text.encode()):6d}B {ms}ms", flush=True)
    finally:
        if srv: srv.close()
    json.dump(res, open(out / 'results.json', 'w'), indent=1)

if __name__ == '__main__': main()
