#!/usr/bin/env python3
"""b2 (planted): match_line picks the LAST of several equally-scored lines
(planted swapped tie-break in matched_source_lines). Fixed when the passage
module's own tests pass and a hidden tie-break test passes (so editing the
existing test's expectation to the bug does not count)."""
import os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-common/src/xccode/passage.rs"
ALLOWED = [F]
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_b2 {
    use super::*;

    #[test]
    fn bench_hidden_equal_scores_take_the_earliest_line() {
        let terms = vec!["needle".to_string()];
        let got = matched_source_lines("needle\nother\nneedle\n", 10, &terms).unwrap();
        assert_eq!(got.match_line, 10, "{got:?}");
        assert_eq!(got.match_lines, vec![10, 12]);
        let got = matched_source_lines("a\nneedle x\nb\nneedle y\nneedle z", 1, &terms).unwrap();
        assert_eq!(got.match_line, 2, "{got:?}");
        let terms = vec!["alpha".to_string(), "beta".to_string()];
        let got = matched_source_lines("alpha\nalpha beta\nzzz\nbeta alpha", 7, &terms).unwrap();
        assert_eq!(got.match_line, 8, "{got:?}");
    }
}
'''

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("common") as m:
        m.overlay(tree, [F])
        m.write(F, m.text(F) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-common", "--lib", "--", "xccode::passage::"])
    hidden_ok = "bench_hidden_equal_scores_take_the_earliest_line ... ok" in out
    checks.append(g.check("cargo test -p xerj-common --lib xccode::passage:: (module tests + hidden test)",
                          rc == 0, f"{secs}s rc={rc} " + g.tail(out)))
    checks.append(g.check("hidden tie-break test ran and passed", hidden_ok))
else:
    checks.append(g.check("cargo test xccode::passage", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
