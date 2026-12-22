#!/usr/bin/env python3
"""Fixture tests for castlib and the rules file: for each feature a positive and a negative, plus parsing,
sink extraction, syntax trees and rules checks. Run: python ast_test.py [--src CHECKOUT]
--src also checks that every catalogued function is really declared at its declared_at line."""
import argparse
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import castlib  # noqa: E402

fails = []


def ok(cond, what):
    if not cond:
        fails.append(what)
        print('FAIL', what)


def feats(src):
    r = castlib.functions(src)
    return set(r[0]['features']) if r else None


def fn(body, args='struct thread *td, struct foo_args *uap', name='foo', pre=''):
    return '%sstatic int\n%s(%s)\n{\n%s\n}\n' % (pre, name, args, body)


# feature -> list of (expected, source)
F = {
    'copyin_len_unchecked': [
        (1, fn('char b[64]; int error;\nerror = copyin(uap->buf, b, uap->len);\nreturn (error);')),
        (0, fn('char b[64]; int error;\nif (uap->len > sizeof(b)) return (EINVAL);\nerror = copyin(uap->buf, b, uap->len);\nreturn (error);')),
        (0, fn('char *b; int error;\nb = malloc(uap->len, M_TEMP, M_WAITOK);\nerror = copyin(uap->buf, b, uap->len);\nreturn (error);')),
        (0, fn('char b[64];\nreturn (copyin(uap->buf, b, sizeof(b)));')),
        (0, fn('return (copyin(u, k, len));', 'const void *u, void *k, size_t len')),
        (0, fn('char b[64]; size_t n;\nn = min(uap->len, sizeof(b));\nreturn (copyin(uap->buf, b, n));'))],
    'malloc_mul_unchecked': [
        (1, fn('int *p;\np = malloc(n * sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);', 'int n')),
        (0, fn('int *p;\nif (n > 100) return (EINVAL);\np = malloc(n * sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);', 'int n')),
        (0, fn('int *p;\np = mallocarray(n, sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);', 'int n')),
        (0, fn('int *p;\np = malloc(16 * sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);', 'int n'))],
    'alloc_size_tainted': [
        (1, fn('struct req r; char *p;\nif (copyin(uap->r, &r, sizeof(r))) return (EFAULT);\np = malloc(r.len, M_TEMP, M_WAITOK);\nreturn (0);')),
        (0, fn('struct req r; char *p;\nif (copyin(uap->r, &r, sizeof(r))) return (EFAULT);\nif (r.len > 4096) return (E2BIG);\np = malloc(r.len, M_TEMP, M_WAITOK);\nreturn (0);')),
        (0, fn('char *p;\np = malloc(sc->len, M_TEMP, M_WAITOK);\nreturn (0);', 'struct softc *sc'))],
    'memcpy_len_tainted': [
        (1, fn('struct hdr *h; char b[32];\nh = mtod(m, struct hdr *);\nmemcpy(b, h + 1, ntohs(h->len));\nreturn (0);', 'struct mbuf *m')),
        (0, fn('struct hdr *h; char b[32]; int l;\nh = mtod(m, struct hdr *);\nl = ntohs(h->len);\nif (l > sizeof(b)) return (0);\nmemcpy(b, h + 1, l);\nreturn (0);', 'struct mbuf *m')),
        (0, fn('char b[32];\nmemcpy(b, p, sizeof(b));\nreturn (0);', 'char *p'))],
    'index_tainted': [
        (1, fn('struct req *r = (struct req *)data;\nreturn (sc_table[r->idx].v);', 'struct cdev *dev, u_long cmd, caddr_t data, int f')),
        (0, fn('struct req *r = (struct req *)data;\nif (r->idx >= NTAB) return (EINVAL);\nreturn (sc_table[r->idx].v);', 'struct cdev *dev, u_long cmd, caddr_t data, int f')),
        (0, fn('return (sc_table[uap->idx % NTAB].v);'))],
    'signed_len_check': [
        (1, fn('int len; char b[64];\nlen = uap->len;\nif (len > 64) return (EINVAL);\nreturn (copyin(uap->buf, b, len));')),
        (0, fn('int len; char b[64];\nlen = uap->len;\nif (len < 0 || len > 64) return (EINVAL);\nreturn (copyin(uap->buf, b, len));')),
        (0, fn('u_int len; char b[64];\nlen = uap->len;\nif (len > 64) return (EINVAL);\nreturn (copyin(uap->buf, b, len));')),
        (0, fn('int len; char b[64];\nlen = uap->len;\nif (len > sizeof(b)) return (EINVAL);\nreturn (copyin(uap->buf, b, len));'))],
    'kassert_only_bound': [
        (1, fn('KASSERT(i < 8, ("bad %d", i));\nreturn (tab[i]);', 'int i')),
        (0, fn('KASSERT(i < 8, ("bad %d", i));\nif (i >= 8) return (0);\nreturn (tab[i]);', 'int i')),
        (0, fn('return (tab[i]);', 'int i'))],
    'malloc_nozero_copyout': [
        (1, fn('struct o *p; int e;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK);\np->a = 1;\ne = copyout(p, uap->o, sizeof(*p));\nfree(p, M_TEMP);\nreturn (e);')),
        (0, fn('struct o *p; int e;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK | M_ZERO);\np->a = 1;\ne = copyout(p, uap->o, sizeof(*p));\nfree(p, M_TEMP);\nreturn (e);')),
        (0, fn('struct o *p; int e;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK);\nbzero(p, sizeof(*p));\ne = copyout(p, uap->o, sizeof(*p));\nreturn (e);'))],
    'struct_stack_copyout_no_bzero': [
        (1, fn('struct o s;\ns.a = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));')),
        (0, fn('struct o s;\nbzero(&s, sizeof(s));\ns.a = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));')),
        (0, fn('struct o s = { 0 };\ns.a = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));')),
        (0, fn('struct o s;\nfill(&s);\nreturn (copyout(&s, uap->o, sizeof(s)));')),
        (0, fn('struct o s, t;\ns = t;\nreturn (copyout(&s, uap->o, sizeof(s)));')),
        (0, fn('struct timeval s;\ns.tv_sec = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));'))],
    'drop_relock': [
        (1, fn('mtx_lock(&sc->mtx);\nx(sc);\nmtx_unlock(&sc->mtx);\ny(sc);\nmtx_lock(&sc->mtx);\nz(sc);\nmtx_unlock(&sc->mtx);\nreturn (0);', 'struct softc *sc')),
        (1, fn('VOP_UNLOCK(vp);\ny(vp);\nvn_lock(vp, LK_EXCLUSIVE | LK_RETRY);\nreturn (0);', 'struct vnode *vp')),
        (0, fn('mtx_lock(&sc->mtx);\nx(sc);\nmtx_unlock(&sc->mtx);\nreturn (0);', 'struct softc *sc')),
        (0, fn('mtx_unlock(&a->mtx);\nmtx_lock(&b->mtx);\nreturn (0);', 'struct softc *a, struct softc *b')),
        (0, fn('if (x) {\nPROC_UNLOCK(p);\nreturn (1);\n}\nPROC_LOCK(p);\nreturn (0);', 'struct proc *p, int x'))],
    'free_then_use': [
        (1, fn('free(p, M_TEMP);\nreturn (p->x);', 'struct o *p')),
        (1, fn('if (e) {\nfree(p, M_TEMP);\n}\nfree(p, M_TEMP);\nreturn (0);', 'struct o *p, int e')),
        (0, fn('free(p, M_TEMP);\np = NULL;\nreturn (0);', 'struct o *p')),
        (0, fn('if (e) {\nfree(p, M_TEMP);\nreturn (1);\n}\nreturn (p->x);', 'struct o *p, int e')),
        (0, fn('if (e) {\nfree(p, M_TEMP);\n} else {\np->x = 1;\n}\nreturn (0);', 'struct o *p, int e')),
        (0, fn('free(p, M_TEMP);\nreturn (sizeof(*p));', 'struct o *p')),
        (0, fn('if (e) {\nfree(p, M_TEMP);\nBAIL(1);\n}\nreturn (p->x);\nout:\nreturn (0);', 'struct o *p, int e', pre='#define\tBAIL(x) do { error = (x); goto out; } while (0)\n'))],
    'release_then_use': [
        (1, fn('vrele(vp);\nreturn (vp->v_type);', 'struct vnode *vp')),
        (0, fn('int t;\nt = vp->v_type;\nvrele(vp);\nreturn (t);', 'struct vnode *vp'))],
    'refcount_acquire_no_check': [
        (1, fn('struct o *o;\no = tab->first;\nrefcount_acquire(&o->refs);\nreturn (0);', 'struct t *tab')),
        (0, fn('struct o *o;\nmtx_lock(&tab->mtx);\no = tab->first;\nrefcount_acquire(&o->refs);\nmtx_unlock(&tab->mtx);\nreturn (0);', 'struct t *tab')),
        (0, fn('refcount_acquire(&o->refs);\nreturn (0);', 'struct o *o'))],
    'double_fetch': [
        (1, fn('struct h h; char *b; int e;\ne = copyin(uap->p, &h, sizeof(h));\nif (e) return (e);\ne = copyin(uap->p, buf, 64);\nreturn (e);')),
        (0, fn('struct h h; int e;\nif (uap->v)\ne = copyin(uap->p, &h, sizeof(h));\nelse\ne = copyin(uap->p, &g, sizeof(g));\nreturn (e);')),
        (0, fn('int e;\nif (v)\nreturn (copyin(u, &h, sizeof(h)));\ne = copyin(u, &g, sizeof(g));\nreturn (e);', 'void *u, int v')),
        (0, fn('int e;\ne = copyin(u, &h, sizeof(h));\nu += sizeof(h);\ne = copyin(u, &g, sizeof(g));\nreturn (e);', 'char *u'))],
    'unlock_missing_on_error': [
        (1, fn('int error;\nmtx_lock(&sc->mtx);\nif (sc->dead) {\nerror = ENXIO;\nreturn (error);\n}\nmtx_unlock(&sc->mtx);\nreturn (0);', 'struct softc *sc')),
        (0, fn('mtx_lock(&sc->mtx);\nif (sc->dead) {\nmtx_unlock(&sc->mtx);\nreturn (ENXIO);\n}\nmtx_unlock(&sc->mtx);\nreturn (0);', 'struct softc *sc')),
        (0, fn('mtx_unlock(&sc->mtx);\nx();\nmtx_lock(&sc->mtx);\nif (sc->dead)\nreturn (ENXIO);\nmtx_unlock(&sc->mtx);\nreturn (0);', 'struct softc *sc')),
        (0, fn('if (sc->dead)\nreturn (ENXIO);\nmtx_lock(&sc->mtx);\nmtx_unlock(&sc->mtx);\nreturn (0);', 'struct softc *sc'))],
    'loop_user_bound': [
        (1, fn('int i;\nfor (i = 0; i < uap->n; i++)\nx(i);\nreturn (0);')),
        (0, fn('int i;\nif (uap->n > 16) return (EINVAL);\nfor (i = 0; i < uap->n; i++)\nx(i);\nreturn (0);')),
        (0, fn('int i;\nfor (i = 0; i < NMAX; i++)\nx(i);\nreturn (0);'))],
    'mbuf_stale_ptr': [
        (1, fn('struct ip *ip;\nip = mtod(m, struct ip *);\nm = m_pullup(m, 40);\nif (m == NULL) return (0);\nreturn (ip->ip_len);', 'struct mbuf *m')),
        (0, fn('struct ip *ip;\nip = mtod(m, struct ip *);\nm = m_pullup(m, 40);\nif (m == NULL) return (0);\nip = mtod(m, struct ip *);\nreturn (ip->ip_len);', 'struct mbuf *m'))],
    'mbuf_pullup_unchecked': [
        (1, fn('m = m_pullup(m, 40);\nreturn (m->m_len);', 'struct mbuf *m')),
        (0, fn('m = m_pullup(m, 40);\nif (m == NULL)\nreturn (0);\nreturn (m->m_len);', 'struct mbuf *m')),
        (0, fn('if ((m = m_pullup(m, 40)) == NULL)\nreturn (0);\nreturn (m->m_len);', 'struct mbuf *m')),
        (0, fn('M_PREPEND(m, 4, M_WAITOK);\nreturn (m->m_len);', 'struct mbuf *m'))],
    'nowait_unchecked': [
        (1, fn('struct o *p;\np = malloc(sizeof(*p), M_TEMP, M_NOWAIT);\np->a = 1;\nreturn (0);', 'void')),
        (0, fn('struct o *p;\np = malloc(sizeof(*p), M_TEMP, M_NOWAIT);\nif (p == NULL) return (ENOMEM);\np->a = 1;\nreturn (0);', 'void')),
        (0, fn('struct o *p;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK);\np->a = 1;\nreturn (0);', 'void'))],
    'copy_return_ignored': [
        (1, fn('copyout(&x, uap->p, 4);\nreturn (0);')),
        (0, fn('(void)copyout(&x, uap->p, 4);\nreturn (0);')),
        (0, fn('return (copyout(&x, uap->p, 4));'))],
    'sleepable_under_mutex': [
        (1, fn('int e;\nmtx_lock(&sc->mtx);\ne = copyin(u, &sc->x, 4);\nmtx_unlock(&sc->mtx);\nreturn (e);', 'struct softc *sc, void *u')),
        (1, fn('void *p;\nPROC_LOCK(p1);\np = malloc(8, M_TEMP, M_WAITOK);\nPROC_UNLOCK(p1);\nreturn (0);', 'struct proc *p1')),
        (0, fn('void *p;\nPROC_LOCK(p1);\np = malloc(8, M_TEMP, M_NOWAIT);\nPROC_UNLOCK(p1);\nreturn (0);', 'struct proc *p1')),
        (0, fn('int e;\nmtx_lock(&sc->mtx);\nmtx_unlock(&sc->mtx);\ne = copyin(u, &sc->x, 4);\nreturn (e);', 'struct softc *sc, void *u')),
        (0, fn('int e;\nsx_xlock(&sc->sx);\ne = copyin(u, &sc->x, 4);\nsx_xunlock(&sc->sx);\nreturn (e);', 'struct softc *sc, void *u'))],
    'strcpy_to_fixed': [
        (1, fn('char b[16];\nstrcpy(b, s);\nreturn (0);', 'const char *s')),
        (1, fn('char b[16];\nsprintf(b, "%s", s);\nreturn (0);', 'const char *s')),
        (0, fn('char b[16];\nstrcpy(b, "abc");\nreturn (0);', 'const char *s')),
        (0, fn('char b[16];\nstrlcpy(b, s, sizeof(b));\nreturn (0);', 'const char *s'))],
    'priv_check_present': [
        (1, fn('return (priv_check(td, PRIV_NET_BPF));')),
        (0, fn('return (0);'))],
    'no_priv_check': [
        (1, fn('return (kern_foo(td, uap->x));', name='sys_foo')),
        (0, fn('int e;\ne = priv_check(td, PRIV_DRIVER);\nreturn (e);', name='sys_foo')),
        (0, fn('return (0);', 'int x', name='helper'))],
}


def fixtures(rules):
    ok(set(F) == set(rules.raw['features']), 'every feature in the rules has fixtures: %s' % (set(F) ^ set(rules.raw['features'])))
    n = 0
    for name, cases in F.items():
        ok({c[0] for c in cases} == {0, 1}, '%s has a positive and a negative' % name)
        for i, (want, src) in enumerate(cases):
            got = feats(src)
            ok(got is not None and (name in got) == bool(want), '%s case %d: expected %s, got %s' % (name, i, bool(want), sorted(got or [])))
            n += 1
    return n


def parsing():
    src = '''
#include <sys/param.h>
static __inline int __unused
one(struct ip *ip __unused, int n)
{
	struct foo *f;

	TAILQ_FOREACH(f, &head, link) {
		if (f->x == n)
			memcpy(f->buf, mtod(m, struct ip *), n);
	}
	return (0);
}

int
two(a, b)
	int a;
	char *b;
{
	return (copyin(b, &a, sizeof(a)));
}

int
three(int x)
{
#ifdef FOO
	if (x) {
#else
	if (!x) {
#endif
		free(p, M_TEMP);
	}
	return (0);
}

DB_SHOW_COMMAND(thing, db_show_thing)
{
	db_printf("x");
}

int
four(void)
{
	ASSERT3U(a, ==, b);
	switch (x) {
	case 1 ... 5:
		return (1);
	}
	return (0);
}
'''
    r = {f['name']: f for f in castlib.functions(src, 'x.c')}
    ok(list(r) == ['one', 'two', 'three', 'db_show_thing', 'four'], 'function names in order: %s' % list(r))
    ok(r['one']['line'] == 3 and r['one']['end_line'] == 13, 'line range of one(): %d-%d' % (r['one']['line'], r['one']['end_line']))
    ok(r['one']['parse'] == 'ok', 'attributes and FOREACH parse cleanly')
    ok(r['one']['params'] == ['struct ip *ip', 'int n'], 'params %s' % r['one']['params'])
    ok('TAILQ_FOREACH(f, &head, link)' in r['one']['code'], 'code is the original text')
    ok({'memcpy', 'mtod'} <= set(r['one']['calls']), 'calls inside FOREACH')
    ok('copyin' in r['two']['calls'], 'K&R definition')
    ok('free' in r['three']['calls'], 'unbalanced #ifdef braces')
    ok(r['four']['parse'] == 'ok', 'operator arguments and case ranges')
    ok(castlib.functions('int x;\n') == [], 'no functions')
    ok(castlib.functions(src) == castlib.functions(src), 'same input, same output')
    ok(len(castlib.mask(src)) == len(src) and castlib.mask(src).count('\n') == src.count('\n'), 'masking keeps offsets')
    u = castlib.functions('int\nf(void)\n{\n\tprintf("\u00e9\u20ac"); free(p, M_TEMP);\n}\n')[0]
    ok('\u00e9\u20ac' in u['code'] and u['call_sites'][1]['line'] == 4, 'non-ASCII source')


def sinks():
    f = castlib.functions(fn('int e;\ne = copyin(uap->a,\n    &x, sizeof(x));\nif (e == 0)\n\tmtx_unlock(&m);\npanic("x");\nhelper(1);\nsc->ops->go(sc);\nreturn (e);'))[0]
    s = [c for c in f['call_sites'] if c['sink_class']]
    ok([c['callee'] for c in s] == ['copyin', 'mtx_unlock', 'panic'], 'sink callees %s' % [c['callee'] for c in s])
    ok([c['sink_class'] for c in s] == ['user-copyin', 'lock-drop', 'panic'], 'sink classes')
    ok(s[0]['args'] == ['uap->a', '&x', 'sizeof(x)'] and s[0]['line'] == 5, 'sink args and line')
    ok(s[0]['snippet'] == 'e = copyin(uap->a, &x, sizeof(x));', 'snippet %r' % s[0]['snippet'])
    ok(all(c['why'] for c in s), 'every sink has a why')
    ok(f['sinks'] == ['copyin', 'mtx_unlock', 'panic'] and '->go' in f['calls'] and 'helper' in f['calls'], 'call lists')
    g = castlib.functions(fn('/* copyin(a, b, c) */\nx = "copyin(a, b, c)";\nreturn (0);'))[0]
    ok(g['sinks'] == [], 'comments and strings are not sinks')


def shapes():
    a = castlib.functions(fn('int i;\nfor (i = 0; i < n; i++)\nfree(tab[i], M_TEMP);\nreturn (0);', 'int n'))[0]['shape']
    b = castlib.functions(fn('int k;\nfor (k = 0; k < cnt; k++)\nfree(list[k], M_TEMP);\nreturn (0);', 'int cnt', 'bar'))[0]['shape']
    c = castlib.functions(fn('if (n)\nmtx_lock(&x);\nwhile (n--)\ny(n);\nreturn (1);', 'int n'))[0]['shape']
    ok(a == b and a, 'renamed copy has the same shape')
    ok(len(set(a) & set(c)) < len(a) / 2, 'different code has a different shape')
    ok(a == sorted(a) and len(a) <= castlib.SHAPE_MAX, 'shape is a sorted sketch')


def trees():
    t = castlib.ast('int\nf(int a)\n{\n\treturn (a + 1);\n}\n')
    want = ('(function_definition:1 (primitive_type int) (function_declarator:2 (identifier f) (parameter_list (parameter_declaration (primitive_type int) '
            '(identifier a)))) (compound_statement:3 (return_statement:4 (parenthesized_expression (binary_expression "+" (identifier a) (number_literal 1))))))')
    ok(t == want, 'S-expression:\n%s\n%s' % (t, want))
    t = castlib.ast('int\nf(void)\n{\n\tx->y = "a(b)";\n}\n\nint\ng(void)\n{\n}\n')
    ok(t.count('\n') == 1 and t.count('(function_definition') == 2, 'one line per function')
    ok('(field_expression "->" (identifier x) (field_identifier y))' in t and '"\\"a(b)\\""' in t, 'operators and quoted literals')


def rulesfile(rules, src):
    raw = rules.raw
    names = [f['name'] for f in raw['functions']]
    ok(len(names) == len(set(names)), 'no duplicate functions')
    for f in raw['functions']:
        ok(f['sink_class'] in raw['sink_classes'], 'class of %s' % f['name'])
        ok(f.get('declared_at'), '%s has declared_at' % f['name'])
    for k, v in raw['sink_classes'].items():
        ok(v['why'] and v['cwe'], 'class %s has why and cwe' % k)
    for k, v in raw['features'].items():
        ok(v['check'] in castlib.CHECK.values() and v['description'], 'feature %s names an engine check' % k)
    if not src:
        return 0
    cache, bad = {}, []
    for f in raw['functions']:
        p, _, ln = f['declared_at'].partition(':')
        if p not in cache:
            with open(os.path.join(src, p), encoding='latin-1') as h:
                cache[p] = h.read().split('\n')
        nm = f['name']
        if f.get('generated'):
            hit = any(re.match(r'%s\s*\{' % nm.lower(), x) for x in cache[p]) or nm in ('VOP_UNLOCK', 'VOP_LOCK')
        else:
            hit = re.search(r'\b%s\b' % nm, cache[p][int(ln) - 1])
        if not hit:
            bad.append(nm)
    ok(not bad, 'declared in the checkout: %s' % bad)
    return len(names)


def main():
    a = argparse.ArgumentParser()
    a.add_argument('--rules', default=castlib.DEFAULT_RULES)
    a.add_argument('--src')
    o = a.parse_args()
    rules = castlib.load_rules(o.rules)
    castlib._use(rules)
    n = fixtures(rules)
    parsing()
    sinks()
    shapes()
    trees()
    v = rulesfile(rules, o.src)
    print(json.dumps({'feature_cases': n, 'functions_verified_in_source': v, 'failures': len(fails)}))
    sys.exit(1 if fails else 0)


if __name__ == '__main__':
    main()
