#!/usr/bin/env python3
"""Seeded synthetic DEV questions for the rg gate's ref and feedback scenarios.

The inspectable DEV set (rank-eval queries.json) covers only the code and corp corpora, plus
three user-feedback questions. To iterate on the reference-code and feedback-record scenarios
without touching the HELD-OUT set, this draws questions mechanically (seed 4242, never the
held-out seed 20261209):

  ref       a definition line (fn / struct / enum / trait / class / def / impl-less) in a
            source file of ref-peers; ident = the defined name; keyword = up to 5 content words
            of the doc comment right above it (skipped when it has fewer than 3)
  feedback  a line of a user-feedback/ record file (.jsonl/.json/.md/.txt) with >= 8 words;
            keyword = the 4 rarest content words of that line (corpus file frequency);
            ident = its rarest token of >= 6 characters, when that token is in <= 5 files

Truth = the sampled file and line. This set is biased toward literal matching (its words
are copied from the truth line), so it measures the rg floor, not ranking quality; it is a
dev aid and is reported apart from the hand-written sets.

Usage: make_synth.py [--corpus-root DIR] [--n-ref 30] [--n-feedback 30] > dev-synth.jsonl
"""
import argparse, collections, json, math, os, random, re, sys

SEED = 4242
STOP = set('''the and for with that this from into when then than are was were has have had not but
its it's can will would should could may might must one two all any each such been being which what
who whom whose where while also only very more most some other same used uses using use returns return
value values true false none null self none data file files line lines first last new old get set
of to in on at by an or as is be if so do no a'''.split())


def words(s):
    return [w for w in re.findall(r'[A-Za-z][A-Za-z0-9_]{3,}', s) if w.lower() not in STOP]


def walk(root, ok):
    out = []
    for dp, dn, fn in os.walk(root):
        dn[:] = sorted(d for d in dn if not d.startswith('.'))
        for f in sorted(fn):
            p = os.path.relpath(os.path.join(dp, f), root)
            if ok(p):
                out.append(p)
    return out


DEF_RE = re.compile(r'^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?'
                    r'(?:fn|struct|enum|trait|class|def|type)\s+([A-Za-z_][A-Za-z0-9_]{5,})')


def ref_items(root, rng, n):
    files = walk(root, lambda p: p.rsplit('.', 1)[-1] in ('rs', 'py', 'h', 'hpp', 'cpp', 'c'))
    rng.shuffle(files)
    out = []
    for p in files:
        if len(out) >= 2 * n:
            break
        try:
            lines = open(os.path.join(root, p), errors='replace').read().splitlines()
        except Exception:
            continue
        cands = []
        for i, l in enumerate(lines):
            m = DEF_RE.match(l)
            if not m:
                continue
            doc = []
            j = i - 1
            while j >= 0 and re.match(r'^\s*(///|//!|//|#\[|\*|/\*\*|#)', lines[j]):
                if not lines[j].strip().startswith('#['):
                    doc.insert(0, lines[j])
                j -= 1
            kw = []
            for w in words(' '.join(doc)):
                if w.lower() not in [k.lower() for k in kw] and w != m.group(1):
                    kw.append(w)
            if len(kw) >= 3:
                cands.append((i + 1, m.group(1), kw[:5]))
        if not cands:
            continue
        ln, name, kw = rng.choice(cands)
        sid = f'syn-ref-{len(out) // 2:02d}'
        truth = [[p, ln, ln]]
        out.append(dict(id=sid, scenario='ref', form='ident', query=name, truth=truth))
        out.append(dict(id=sid, scenario='ref', form='keyword', query=' '.join(kw), truth=truth))
    return out


def feedback_items(root, rng, n):
    base = os.path.join(root, 'user-feedback')
    files = ['user-feedback/' + p for p in walk(base, lambda p: p.rsplit('.', 1)[-1] in ('jsonl', 'json', 'md', 'txt'))]
    df = collections.Counter()
    texts = {}
    for p in files:
        try:
            t = open(os.path.join(root, p), errors='replace').read()
        except Exception:
            continue
        texts[p] = t
        df.update(set(w.lower() for w in words(t)))
    recs = sorted(p for p in texts if p.endswith(('.jsonl', '.json')))
    docs = sorted(p for p in texts if p not in recs)
    rng.shuffle(recs)
    rng.shuffle(docs)
    # Half the draws from record files (one record per line), the rest from Markdown; a
    # record file may be drawn several times (different lines), it holds most rows.
    order = []
    while len(order) < 4 * n:
        order += [rng.choice(recs), docs[len(order) // 2 % len(docs)]]
    out = []
    k = 0
    for p in order:
        if k >= n:
            break
        lines = texts[p].splitlines()
        cands = [i for i, l in enumerate(lines) if len(words(re.sub(r'"[A-Za-z_][A-Za-z0-9_]*"\s*:', ' ', l))) >= 8]
        if not cands:
            continue
        i = rng.choice(cands)
        ws = []
        # JSON keys repeat on every record: never a discriminating word.
        for w in words(re.sub(r'"[A-Za-z_][A-Za-z0-9_]*"\s*:', ' ', lines[i])):
            if w.lower() not in [x.lower() for x in ws]:
                ws.append(w)
        ws.sort(key=lambda w: (df[w.lower()], w))
        sid = f'syn-fb-{k:02d}'
        k += 1
        truth = [[p, i + 1, i + 1]]
        out.append(dict(id=sid, scenario='feedback', form='keyword', query=' '.join(ws[:4]), truth=truth))
        rare = [w for w in ws if len(w) >= 6 and df[w.lower()] <= 5]
        if rare:
            out.append(dict(id=sid, scenario='feedback', form='ident', query=rare[0], truth=truth))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--corpus-root', default=os.path.join(os.environ.get('XERJ_BENCH_DATA', '/home/make/ai/xerj-bench-data'), 'corpus'))
    ap.add_argument('--n-ref', type=int, default=30)
    ap.add_argument('--n-feedback', type=int, default=30)
    a = ap.parse_args()
    rng = random.Random(SEED)
    items = ref_items(os.path.join(a.corpus_root, 'ref-peers-2026-12-08'), rng, a.n_ref)
    items += feedback_items(os.path.join(a.corpus_root, 'corp-brain-6dc137b19'), random.Random(SEED + 1), a.n_feedback)
    for it in items:
        sys.stdout.write(json.dumps(it) + '\n')


if __name__ == '__main__':
    main()
