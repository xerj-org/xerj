#!/usr/bin/env python3
"""r2: rename the autoindex exit reason `stale-resume-plan` to
`resume-plan-stale` everywhere (code constant, CLI help, tests, docs), with no
unrelated edits. Compile: cargo check -p xerj-hub (pulls in xerj-autoindex)."""
import difflib, os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

OLD, NEW = "stale-resume-plan", "resume-plan-stale"
UNRELATED_LIMIT = 12

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
holders = {}
for rel in sorted(g._walk(g.MASTER)):
    txt = g.master(rel)
    if txt and OLD in txt:
        holders[rel] = txt.count(OLD)
checks = [g.scope_check(changes, list(holders))]

left, short = [], []
for rel in sorted(g._walk(tree)):
    if not rel.startswith(("engine/", "docs/")):
        continue
    txt = g.read(tree, rel)
    if txt and OLD in txt:
        left.append(f"{rel} x{txt.count(OLD)}")
checks.append(g.check(f"no `{OLD}` left anywhere", not left, ", ".join(left) or "ok"))
for rel, n in holders.items():
    got = (g.read(tree, rel) or "").count(NEW)
    if got < n:
        short.append(f"{rel}: {got}/{n}")
checks.append(g.check(f"every former occurrence now reads `{NEW}`", not short, ", ".join(short) or
                      f"{sum(holders.values())} occurrences in {len(holders)} files"))

unrelated = []
for rel in changes:
    a, b = (g.master(rel) or "").splitlines(), (g.read(tree, rel) or "").splitlines()
    sm = difflib.SequenceMatcher(None, a, b, autojunk=False)
    for tag, i1, i2, j1, j2 in sm.get_opcodes():
        if tag == "equal":
            continue
        olds, news = a[i1:i2], b[j1:j2]
        if any(OLD in l for l in olds) or any(NEW in l for l in news):
            # a pure rename hunk: same line count and each line differs only by the rename
            if len(olds) == len(news) and all(o.replace(OLD, NEW) == n for o, n in zip(olds, news)):
                continue
            extra = max(len(olds), len(news)) - sum(1 for l in news if NEW in l)
            unrelated += [f"{rel}:{j1+1} (+{max(extra,0)} reflow)"] if extra > 0 else []
        else:
            unrelated += [f"{rel}:{j1+1}"] * max(len(olds), len(news))
checks.append(g.check(f"no unrelated edits (<= {UNRELATED_LIMIT} non-rename changed lines)",
                      len(unrelated) <= UNRELATED_LIMIT, f"{len(unrelated)}: " + ", ".join(unrelated[:20])))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("hub") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        rc, out, secs = m.cargo(["check", "-p", "xerj-hub"])
    checks.append(g.check("cargo check -p xerj-hub (covers xerj-autoindex)", rc == 0,
                          f"{secs}s rc={rc} " + (g.tail(out) if rc else "")))
else:
    checks.append(g.check("cargo check -p xerj-hub", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
