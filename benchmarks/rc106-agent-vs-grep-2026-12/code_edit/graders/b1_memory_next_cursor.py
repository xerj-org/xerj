#!/usr/bin/env python3
"""b1 (planted): GET /_memory/{ns} keeps returning a `next` cursor on the last
page (planted `<=` in the list handler). Fixed when the `next` condition in
`list` is strict again, `list_namespaces` is left correct, and xerj-server
still type-checks."""
import os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-api/src/memory_api.rs"
ALLOWED = [F, "engine/crates/xerj-api/tests/*"]
PLANTED = "let next = if (from as u64) + (entries.len() as u64) <= count {"

def next_condition(body):
    m = re.search(r"let\s+next\s*=\s*(.*?)\{", body, re.S)
    return m.group(1).strip() if m else None

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
src = g.strip_comments(g.read(tree, F) or "")
body = g.fn_body(src, "list") or ""
cond = next_condition(body)
checks.append(g.check("planted line is gone", PLANTED not in (g.read(tree, F) or "")))
strict = cond is not None and "<=" not in cond and ">=" not in cond and re.search(r"[<>]|!=", cond) is not None
checks.append(g.check("list(): `next` is emitted only when entries remain (strict comparison)", strict,
                      f"condition: {cond!r}"))
ns_body = g.fn_body(src, "list_namespaces") or ""
ns_cond = next_condition(ns_body)
checks.append(g.check("list_namespaces(): its correct `next` condition is untouched or still strict",
                      ns_cond is not None and "<=" not in ns_cond and ">=" not in ns_cond, f"condition: {ns_cond!r}"))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("server") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        rc, out, secs = m.cargo(["check", "-p", "xerj-server"])
    checks.append(g.check("cargo check -p xerj-server", rc == 0, f"{secs}s rc={rc} " + (g.tail(out) if rc else "")))
else:
    checks.append(g.check("cargo check -p xerj-server", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
