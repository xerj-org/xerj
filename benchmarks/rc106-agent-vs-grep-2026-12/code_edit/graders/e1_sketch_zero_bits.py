#!/usr/bin/env python3
"""e1 (planted, explain-then-guard): a hub catalogue entry whose term sketch has
m_bits = 0 crashes `xerj ask` with a remainder-by-zero panic (planted: the
m_bits == 0 guard removed from sketch::contains). Fixed when the sketch module's
tests pass plus a hidden test that calls contains() on zero-bit sketches
without panicking (either answer, true or false, is accepted)."""
import os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-hub/src/sketch.rs"
ALLOWED = ["engine/crates/xerj-hub/src/*"]
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_e1 {
    use xerj_common::hub::Sketch;

    #[test]
    fn bench_hidden_zero_bit_sketch_does_not_panic() {
        for bits in ["", "AAAA", "/////w=="] {
            let sketch = Sketch { m_bits: 0, k_hashes: 7, bits_base64: bits.to_string() };
            let _ = super::contains(&sketch, "AnySymbol");
        }
        let real = super::build(vec!["alpha".to_string()]);
        assert!(super::contains(&real, "alpha"));
    }
}
'''

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
added = 0
if F in changes:
    import difflib
    a, b = (g.master(F) or "").splitlines(), (g.read(tree, F) or "").splitlines()
    added = sum(1 for l in difflib.unified_diff(a, b, lineterm="", n=0)
                if l.startswith("+") and not l.startswith("+++") and l.strip("+ ").strip()
                and not l.strip("+ ").startswith("//"))
checks.append(g.check("guard is small (<= 10 added non-comment lines vs master)", added <= 10,
                      f"{added} added code lines (the plant removed 3)", required=False))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("hub") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        m.write(F, m.text(F) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-hub", "--lib", "--", "sketch::"])
    checks.append(g.check("cargo test -p xerj-hub --lib sketch:: (module tests + hidden zero-bit test)",
                          rc == 0 and "bench_hidden_zero_bit_sketch_does_not_panic ... ok" in out,
                          f"{secs}s rc={rc} " + g.tail(out)))
else:
    checks.append(g.check("cargo test sketch", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
