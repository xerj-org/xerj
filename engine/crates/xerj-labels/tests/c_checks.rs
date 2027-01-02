//! Every structural check on small functions: code that should fire it and code that should not.
//! Against the FreeBSD rules.

mod c_common;
use c_common::{body, rules, Snippet};
use xerj_labels::c::parse_file;

/// Each case says whether `feature` is expected on the first function of the snippet.
fn fires(feature: &str, cases: &[(bool, Snippet)]) {
    assert!(
        cases.iter().any(|c| c.0) && cases.iter().any(|c| !c.0),
        "{feature}: both outcomes need a case"
    );
    for (i, (want, snippet)) in cases.iter().enumerate() {
        let source = snippet.source();
        let facts = parse_file(source.as_bytes(), "x.c", rules(), false);
        let found = &facts.functions[0].features;
        assert_eq!(
            found.iter().any(|f| f == feature),
            *want,
            "{feature} case {i}: found {found:?} in\n{source}"
        );
    }
}

#[test]
fn copyin_len_unchecked() {
    fires("copyin_len_unchecked", &[
        (true, body("char b[64]; int error;\nerror = copyin(uap->buf, b, uap->len);\nreturn (error);")),
        (false, body("char b[64]; int error;\nif (uap->len > sizeof(b)) return (EINVAL);\nerror = copyin(uap->buf, b, uap->len);\nreturn (error);")),
        (false, body("char *b; int error;\nb = malloc(uap->len, M_TEMP, M_WAITOK);\nerror = copyin(uap->buf, b, uap->len);\nreturn (error);")),
        (false, body("char b[64];\nreturn (copyin(uap->buf, b, sizeof(b)));")),
        (false, body("return (copyin(u, k, len));").args("const void *u, void *k, size_t len")),
        (false, body("char b[64]; size_t n;\nn = min(uap->len, sizeof(b));\nreturn (copyin(uap->buf, b, n));")),
    ]);
}

#[test]
fn malloc_mul_unchecked() {
    fires("malloc_mul_unchecked", &[
        (true, body("int *p;\np = malloc(n * sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);").args("int n")),
        (false, body("int *p;\nif (n > 100) return (EINVAL);\np = malloc(n * sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);").args("int n")),
        (false, body("int *p;\np = mallocarray(n, sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);").args("int n")),
        (false, body("int *p;\np = malloc(16 * sizeof(*p), M_TEMP, M_WAITOK);\nreturn (0);").args("int n")),
    ]);
}

#[test]
fn alloc_size_tainted() {
    fires("alloc_size_tainted", &[
        (true, body("struct req r; char *p;\nif (copyin(uap->r, &r, sizeof(r))) return (EFAULT);\np = malloc(r.len, M_TEMP, M_WAITOK);\nreturn (0);")),
        (false, body("struct req r; char *p;\nif (copyin(uap->r, &r, sizeof(r))) return (EFAULT);\nif (r.len > 4096) return (E2BIG);\np = malloc(r.len, M_TEMP, M_WAITOK);\nreturn (0);")),
        (false, body("char *p;\np = malloc(sc->len, M_TEMP, M_WAITOK);\nreturn (0);").args("struct softc *sc")),
    ]);
}

#[test]
fn memcpy_len_tainted() {
    fires("memcpy_len_tainted", &[
        (true, body("struct hdr *h; char b[32];\nh = mtod(m, struct hdr *);\nmemcpy(b, h + 1, ntohs(h->len));\nreturn (0);").args("struct mbuf *m")),
        (false, body("struct hdr *h; char b[32]; int l;\nh = mtod(m, struct hdr *);\nl = ntohs(h->len);\nif (l > sizeof(b)) return (0);\nmemcpy(b, h + 1, l);\nreturn (0);").args("struct mbuf *m")),
        (false, body("char b[32];\nmemcpy(b, p, sizeof(b));\nreturn (0);").args("char *p")),
    ]);
}

#[test]
fn index_tainted() {
    fires("index_tainted", &[
        (true, body("struct req *r = (struct req *)data;\nreturn (sc_table[r->idx].v);").args("struct cdev *dev, u_long cmd, caddr_t data, int f")),
        (false, body("struct req *r = (struct req *)data;\nif (r->idx >= NTAB) return (EINVAL);\nreturn (sc_table[r->idx].v);").args("struct cdev *dev, u_long cmd, caddr_t data, int f")),
        (false, body("return (sc_table[uap->idx % NTAB].v);")),
    ]);
}

#[test]
fn signed_len_check() {
    fires("signed_len_check", &[
        (true, body("int len; char b[64];\nlen = uap->len;\nif (len > 64) return (EINVAL);\nreturn (copyin(uap->buf, b, len));")),
        (false, body("int len; char b[64];\nlen = uap->len;\nif (len < 0 || len > 64) return (EINVAL);\nreturn (copyin(uap->buf, b, len));")),
        (false, body("u_int len; char b[64];\nlen = uap->len;\nif (len > 64) return (EINVAL);\nreturn (copyin(uap->buf, b, len));")),
        (false, body("int len; char b[64];\nlen = uap->len;\nif (len > sizeof(b)) return (EINVAL);\nreturn (copyin(uap->buf, b, len));")),
    ]);
}

#[test]
fn kassert_only_bound() {
    fires(
        "kassert_only_bound",
        &[
            (
                true,
                body("KASSERT(i < 8, (\"bad %d\", i));\nreturn (tab[i]);").args("int i"),
            ),
            (
                false,
                body("KASSERT(i < 8, (\"bad %d\", i));\nif (i >= 8) return (0);\nreturn (tab[i]);")
                    .args("int i"),
            ),
            (false, body("return (tab[i]);").args("int i")),
        ],
    );
}

#[test]
fn malloc_nozero_copyout() {
    fires("malloc_nozero_copyout", &[
        (true, body("struct o *p; int e;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK);\np->a = 1;\ne = copyout(p, uap->o, sizeof(*p));\nfree(p, M_TEMP);\nreturn (e);")),
        (false, body("struct o *p; int e;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK | M_ZERO);\np->a = 1;\ne = copyout(p, uap->o, sizeof(*p));\nfree(p, M_TEMP);\nreturn (e);")),
        (false, body("struct o *p; int e;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK);\nbzero(p, sizeof(*p));\ne = copyout(p, uap->o, sizeof(*p));\nreturn (e);")),
    ]);
}

#[test]
fn struct_stack_copyout_no_bzero() {
    fires("struct_stack_copyout_no_bzero", &[
        (true, body("struct o s;\ns.a = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));")),
        (false, body("struct o s;\nbzero(&s, sizeof(s));\ns.a = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));")),
        (false, body("struct o s = { 0 };\ns.a = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));")),
        (false, body("struct o s;\nfill(&s);\nreturn (copyout(&s, uap->o, sizeof(s)));")),
        (false, body("struct o s, t;\ns = t;\nreturn (copyout(&s, uap->o, sizeof(s)));")),
        (false, body("struct timeval s;\ns.tv_sec = 1;\nreturn (copyout(&s, uap->o, sizeof(s)));")),
    ]);
}

#[test]
fn drop_relock() {
    fires("drop_relock", &[
        (true, body("mtx_lock(&sc->mtx);\nx(sc);\nmtx_unlock(&sc->mtx);\ny(sc);\nmtx_lock(&sc->mtx);\nz(sc);\nmtx_unlock(&sc->mtx);\nreturn (0);").args("struct softc *sc")),
        (true, body("VOP_UNLOCK(vp);\ny(vp);\nvn_lock(vp, LK_EXCLUSIVE | LK_RETRY);\nreturn (0);").args("struct vnode *vp")),
        (false, body("mtx_lock(&sc->mtx);\nx(sc);\nmtx_unlock(&sc->mtx);\nreturn (0);").args("struct softc *sc")),
        (false, body("mtx_unlock(&a->mtx);\nmtx_lock(&b->mtx);\nreturn (0);").args("struct softc *a, struct softc *b")),
        (false, body("if (x) {\nPROC_UNLOCK(p);\nreturn (1);\n}\nPROC_LOCK(p);\nreturn (0);").args("struct proc *p, int x")),
    ]);
}

#[test]
fn free_then_use() {
    fires(
        "free_then_use",
        &[
            (
                true,
                body("free(p, M_TEMP);\nreturn (p->x);").args("struct o *p"),
            ),
            (
                true,
                body("if (e) {\nfree(p, M_TEMP);\n}\nfree(p, M_TEMP);\nreturn (0);")
                    .args("struct o *p, int e"),
            ),
            (
                false,
                body("free(p, M_TEMP);\np = NULL;\nreturn (0);").args("struct o *p"),
            ),
            (
                false,
                body("if (e) {\nfree(p, M_TEMP);\nreturn (1);\n}\nreturn (p->x);")
                    .args("struct o *p, int e"),
            ),
            (
                false,
                body("if (e) {\nfree(p, M_TEMP);\n} else {\np->x = 1;\n}\nreturn (0);")
                    .args("struct o *p, int e"),
            ),
            (
                false,
                body("free(p, M_TEMP);\nreturn (sizeof(*p));").args("struct o *p"),
            ),
            (
                false,
                body("if (e) {\nfree(p, M_TEMP);\nBAIL(1);\n}\nreturn (p->x);\nout:\nreturn (0);")
                    .args("struct o *p, int e")
                    .before("#define\tBAIL(x) do { error = (x); goto out; } while (0)\n"),
            ),
        ],
    );
}

#[test]
fn release_then_use() {
    fires(
        "release_then_use",
        &[
            (
                true,
                body("vrele(vp);\nreturn (vp->v_type);").args("struct vnode *vp"),
            ),
            (
                false,
                body("int t;\nt = vp->v_type;\nvrele(vp);\nreturn (t);").args("struct vnode *vp"),
            ),
        ],
    );
}

#[test]
fn refcount_acquire_no_check() {
    fires("refcount_acquire_no_check", &[
        (true, body("struct o *o;\no = tab->first;\nrefcount_acquire(&o->refs);\nreturn (0);").args("struct t *tab")),
        (false, body("struct o *o;\nmtx_lock(&tab->mtx);\no = tab->first;\nrefcount_acquire(&o->refs);\nmtx_unlock(&tab->mtx);\nreturn (0);").args("struct t *tab")),
        (false, body("refcount_acquire(&o->refs);\nreturn (0);").args("struct o *o")),
    ]);
}

#[test]
fn double_fetch() {
    fires("double_fetch", &[
        (true, body("struct h h; char *b; int e;\ne = copyin(uap->p, &h, sizeof(h));\nif (e) return (e);\ne = copyin(uap->p, buf, 64);\nreturn (e);")),
        (false, body("struct h h; int e;\nif (uap->v)\ne = copyin(uap->p, &h, sizeof(h));\nelse\ne = copyin(uap->p, &g, sizeof(g));\nreturn (e);")),
        (false, body("int e;\nif (v)\nreturn (copyin(u, &h, sizeof(h)));\ne = copyin(u, &g, sizeof(g));\nreturn (e);").args("void *u, int v")),
        (false, body("int e;\ne = copyin(u, &h, sizeof(h));\nu += sizeof(h);\ne = copyin(u, &g, sizeof(g));\nreturn (e);").args("char *u")),
    ]);
}

#[test]
fn unlock_missing_on_error() {
    fires("unlock_missing_on_error", &[
        (true, body("int error;\nmtx_lock(&sc->mtx);\nif (sc->dead) {\nerror = ENXIO;\nreturn (error);\n}\nmtx_unlock(&sc->mtx);\nreturn (0);").args("struct softc *sc")),
        (false, body("mtx_lock(&sc->mtx);\nif (sc->dead) {\nmtx_unlock(&sc->mtx);\nreturn (ENXIO);\n}\nmtx_unlock(&sc->mtx);\nreturn (0);").args("struct softc *sc")),
        (false, body("mtx_unlock(&sc->mtx);\nx();\nmtx_lock(&sc->mtx);\nif (sc->dead)\nreturn (ENXIO);\nmtx_unlock(&sc->mtx);\nreturn (0);").args("struct softc *sc")),
        (false, body("if (sc->dead)\nreturn (ENXIO);\nmtx_lock(&sc->mtx);\nmtx_unlock(&sc->mtx);\nreturn (0);").args("struct softc *sc")),
    ]);
}

#[test]
fn loop_user_bound() {
    fires("loop_user_bound", &[
        (true, body("int i;\nfor (i = 0; i < uap->n; i++)\nx(i);\nreturn (0);")),
        (false, body("int i;\nif (uap->n > 16) return (EINVAL);\nfor (i = 0; i < uap->n; i++)\nx(i);\nreturn (0);")),
        (false, body("int i;\nfor (i = 0; i < NMAX; i++)\nx(i);\nreturn (0);")),
    ]);
}

#[test]
fn mbuf_stale_ptr() {
    fires("mbuf_stale_ptr", &[
        (true, body("struct ip *ip;\nip = mtod(m, struct ip *);\nm = m_pullup(m, 40);\nif (m == NULL) return (0);\nreturn (ip->ip_len);").args("struct mbuf *m")),
        (false, body("struct ip *ip;\nip = mtod(m, struct ip *);\nm = m_pullup(m, 40);\nif (m == NULL) return (0);\nip = mtod(m, struct ip *);\nreturn (ip->ip_len);").args("struct mbuf *m")),
    ]);
}

#[test]
fn mbuf_pullup_unchecked() {
    fires(
        "mbuf_pullup_unchecked",
        &[
            (
                true,
                body("m = m_pullup(m, 40);\nreturn (m->m_len);").args("struct mbuf *m"),
            ),
            (
                false,
                body("m = m_pullup(m, 40);\nif (m == NULL)\nreturn (0);\nreturn (m->m_len);")
                    .args("struct mbuf *m"),
            ),
            (
                false,
                body("if ((m = m_pullup(m, 40)) == NULL)\nreturn (0);\nreturn (m->m_len);")
                    .args("struct mbuf *m"),
            ),
            (
                false,
                body("M_PREPEND(m, 4, M_WAITOK);\nreturn (m->m_len);").args("struct mbuf *m"),
            ),
        ],
    );
}

#[test]
fn nowait_unchecked() {
    fires("nowait_unchecked", &[
        (true, body("struct o *p;\np = malloc(sizeof(*p), M_TEMP, M_NOWAIT);\np->a = 1;\nreturn (0);").args("void")),
        (false, body("struct o *p;\np = malloc(sizeof(*p), M_TEMP, M_NOWAIT);\nif (p == NULL) return (ENOMEM);\np->a = 1;\nreturn (0);").args("void")),
        (false, body("struct o *p;\np = malloc(sizeof(*p), M_TEMP, M_WAITOK);\np->a = 1;\nreturn (0);").args("void")),
    ]);
}

#[test]
fn copy_return_ignored() {
    fires(
        "copy_return_ignored",
        &[
            (true, body("copyout(&x, uap->p, 4);\nreturn (0);")),
            (false, body("(void)copyout(&x, uap->p, 4);\nreturn (0);")),
            (false, body("return (copyout(&x, uap->p, 4));")),
        ],
    );
}

#[test]
fn sleepable_under_mutex() {
    fires("sleepable_under_mutex", &[
        (true, body("int e;\nmtx_lock(&sc->mtx);\ne = copyin(u, &sc->x, 4);\nmtx_unlock(&sc->mtx);\nreturn (e);").args("struct softc *sc, void *u")),
        (true, body("void *p;\nPROC_LOCK(p1);\np = malloc(8, M_TEMP, M_WAITOK);\nPROC_UNLOCK(p1);\nreturn (0);").args("struct proc *p1")),
        (false, body("void *p;\nPROC_LOCK(p1);\np = malloc(8, M_TEMP, M_NOWAIT);\nPROC_UNLOCK(p1);\nreturn (0);").args("struct proc *p1")),
        (false, body("int e;\nmtx_lock(&sc->mtx);\nmtx_unlock(&sc->mtx);\ne = copyin(u, &sc->x, 4);\nreturn (e);").args("struct softc *sc, void *u")),
        (false, body("int e;\nsx_xlock(&sc->sx);\ne = copyin(u, &sc->x, 4);\nsx_xunlock(&sc->sx);\nreturn (e);").args("struct softc *sc, void *u")),
    ]);
}

#[test]
fn strcpy_to_fixed() {
    fires(
        "strcpy_to_fixed",
        &[
            (
                true,
                body("char b[16];\nstrcpy(b, s);\nreturn (0);").args("const char *s"),
            ),
            (
                true,
                body("char b[16];\nsprintf(b, \"%s\", s);\nreturn (0);").args("const char *s"),
            ),
            (
                false,
                body("char b[16];\nstrcpy(b, \"abc\");\nreturn (0);").args("const char *s"),
            ),
            (
                false,
                body("char b[16];\nstrlcpy(b, s, sizeof(b));\nreturn (0);").args("const char *s"),
            ),
        ],
    );
}

#[test]
fn priv_check_present() {
    fires(
        "priv_check_present",
        &[
            (true, body("return (priv_check(td, PRIV_NET_BPF));")),
            (false, body("return (0);")),
        ],
    );
}

#[test]
fn no_priv_check() {
    fires(
        "no_priv_check",
        &[
            (true, body("return (kern_foo(td, uap->x));").name("sys_foo")),
            (
                false,
                body("int e;\ne = priv_check(td, PRIV_DRIVER);\nreturn (e);").name("sys_foo"),
            ),
            (false, body("return (0);").args("int x").name("helper")),
        ],
    );
}

#[test]
fn every_feature_of_the_rules_has_cases() {
    let here = include_str!("c_checks.rs");
    let raw = c_common::raw_rules();
    for name in raw["features"].as_object().unwrap().keys() {
        assert!(
            here.contains(&format!("fires(\n        \"{name}\""))
                || here.contains(&format!("fires(\"{name}\"")),
            "{name}"
        );
    }
}
