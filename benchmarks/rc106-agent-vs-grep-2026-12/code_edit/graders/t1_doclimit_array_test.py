#!/usr/bin/env python3
"""t1: add a unit test, beside the existing per-document size-limit tests, proving
that an already-parsed JSON value made of a huge array of tiny elements trips
the ceiling. Graded by mutation: the new test(s) must pass on the real code and
at least one must FAIL when array elements stop being charged/walked."""
import os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-common/src/document_limit.rs"
ALLOWED = [F]
IMPL_LINE = "if charge(accounted, 1) || exceeds(item, accounted) {"
MUTANT_LINE = "if false && (charge(accounted, 1) || exceeds(item, accounted)) {"

def test_names(src):
    return re.findall(r"#\[test\]\s*(?:#\[[^\]]*\]\s*)*fn\s+([A-Za-z_][A-Za-z0-9_]*)", src)

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
src = g.read(tree, F) or ""
new = sorted(set(test_names(g.strip_comments(src))) - set(test_names(g.master(F))))
checks.append(g.check("at least one new #[test] fn in document_limit.rs", bool(new), ", ".join(new)))
checks.append(g.check("implementation of the walk is unchanged (only tests added)",
                      src.count(IMPL_LINE) == 1 and
                      g.fn_body(src, "exceeds") == g.fn_body(g.master(F), "exceeds") and
                      g.fn_body(src, "charge") == g.fn_body(g.master(F), "charge")))
calls = any("json_value_exceeds_indexed_document_limit" in (g.fn_body(src, n) or "") for n in new)
checks.append(g.check("a new test calls json_value_exceeds_indexed_document_limit", calls, required=False))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("common") as m:
        m.overlay(tree, [F])
        rc, out, secs = m.cargo(["test", "-p", "xerj-common", "--lib", "--", "document_limit::"])
        ran = [n for n in new if re.search(rf"test (\S*::)?{n} \.\.\. ok", out)]
        checks.append(g.check("cargo test -p xerj-common --lib document_limit:: passes on the real code",
                              rc == 0 and len(ran) == len(new), f"{secs}s rc={rc} passed-new={ran} " + g.tail(out)))
        killed = []
        if rc == 0:
            m.write(F, m.text(F).replace(IMPL_LINE, MUTANT_LINE, 1))
            for n in new:
                rc2, out2, secs2 = m.cargo(["test", "-p", "xerj-common", "--lib", "--", n])
                if rc2 != 0 and re.search(rf"test (\S*::)?{n} \.\.\. FAILED", out2):
                    killed.append(n)
        checks.append(g.check("mutant (array elements not walked) is caught by a new test", bool(killed),
                              f"killed by: {killed}" if killed else "no new test failed on the mutant"))
else:
    checks.append(g.check("cargo test document_limit", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
