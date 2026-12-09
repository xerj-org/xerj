#!/usr/bin/env python3
"""d1 (docs vs code, planted): docs/LOCAL_NODE.md "Stopping it" promises that
one SIGINT/SIGTERM gives in-flight requests and gRPC calls up to a third of
the stop budget (at most 10 s), and that the budget (`--shutdown-timeout`,
XERJ_SHUTDOWN_TIMEOUT_SECS) is 1-3600 s, default 30. The plant made
xerj-server/src/shutdown.rs drift from both promises (no 10 s cap on the
in-flight phase; budgets up to 86400 s accepted) and rewrote the unit tests to
the drifted values. `xerj --help` still says 1..3600, like the page.

xerj-server's own test target does not build on this host (gemm-f16 asm on
aarch64), so the pure items of the agent's shutdown.rs (consts,
parse_timeout_secs, resolve_timeout, ShutdownPlan and any other pure helper
fn) are lifted into a standalone file and compiled with `rustc --test` next to
the hidden tests; the agent's own two budget tests run there too (so tests left
asserting the drifted values fail). The docs must keep their numbers, and
`cargo check -p xerj-server` must pass."""
import os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-server/src/shutdown.rs"
DOC = "docs/LOCAL_NODE.md"
ALLOWED = ["engine/crates/xerj-server/*", "docs/*", "engine/docs/*", "engine/README.md"]
IMPURE = ("tokio", "libc", "xerj_", "PLAN", "FORCING", "Signals", "tracing", "error!", "warn!",
          "info!", "unsafe", "async", "spawn", "plan()", "OnceLock", "Ordering")
AGENT_TESTS = ("timeout_resolution_flag_then_env_then_default", "phases_fit_inside_the_budget")
HIDDEN = r'''
#[cfg(test)]
mod bench_hidden_d1 {
    use super::*;

    #[test]
    fn bench_hidden_budget_range_is_1_to_3600() {
        for ok in ["1", "30", "600", "3600", " 3600 "] {
            assert!(parse_timeout_secs(ok).is_ok(), "{ok} must be accepted");
        }
        for bad in ["0", "3601", "7200", "86400", "-5", "x"] {
            assert!(parse_timeout_secs(bad).is_err(), "{bad} must be refused");
            assert!(resolve_timeout(Some(bad), None).is_err(), "flag {bad}");
            assert!(resolve_timeout(None, Some(bad)).is_err(), "env {bad}");
        }
        assert_eq!(resolve_timeout(None, None).unwrap(), Duration::from_secs(30));
        assert_eq!(resolve_timeout(None, Some("3600")).unwrap(), Duration::from_secs(3600));
    }

    #[test]
    fn bench_hidden_in_flight_gets_a_third_capped_at_10s() {
        let t0 = Instant::now();
        for (budget, want) in [(3u64, 1000u64), (12, 4000), (30, 10_000), (31, 10_000),
                               (600, 10_000), (3600, 10_000)] {
            let p = ShutdownPlan { started: t0, budget: Duration::from_secs(budget) };
            assert_eq!(p.in_flight_deadline() - t0, Duration::from_millis(want), "budget {budget}");
            assert!(p.in_flight_deadline() <= p.deadline());
        }
        let p = ShutdownPlan { started: t0, budget: Duration::from_secs(30) };
        assert_eq!(p.deadline() - t0, Duration::from_secs(30));
    }
}
'''


def extract(src):
    items = g.top_level_items(src)
    keep, missing = [], []
    for name in ("parse_timeout_secs", "resolve_timeout"):
        if not any(re.match(r"(pub(\([a-z]+\))?\s+)?fn\s+" + name + r"\b", h) for _, h in items):
            missing.append(name)
    for text, head in items:
        if re.match(r"(pub(\([a-z]+\))?\s+)?const\s", head):
            keep.append(text)
        elif re.match(r"(pub(\([a-z]+\))?\s+)?(struct|impl)\s+ShutdownPlan\b", head):
            keep.append(text)
        elif re.match(r"(pub(\([a-z]+\))?\s+)?(const\s+)?fn\s", head) and not any(k in text for k in IMPURE):
            keep.append(text)
    mod = next((t for t, h in items if re.match(r"mod\s+tests\b", h)), "")
    tests = []
    for name in AGENT_TESTS:
        body = g.fn_body(mod, name) if mod else None
        if body:
            tests.append("    #[test]\n    " + body)
    return keep, tests, missing


t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]

doc = g.read(tree, DOC) or ""
doc_ok = ("range 1-3600" in doc.replace("–", "-")) and re.search(r"third of the budget\s*\(at\s+most\s*\n?\s*10\s*s\)", doc)
checks.append(g.check("docs/LOCAL_NODE.md still states the documented numbers (the page is right)",
                      bool(doc_ok), "kept" if doc_ok else "the stop-budget numbers on the page were changed"))
server_src = ""
for rel in ("engine/crates/xerj-server/src/main.rs", F):
    server_src += g.strip_comments(g.read(tree, rel) or "")
no_86400 = not re.search(r"\b86_?400\b", server_src)
checks.append(g.check("no 86400-second stop budget left in xerj-server (help or code)", no_86400))
checks += g.rustfmt_checks(tree, list(changes))

if all(c["ok"] for c in checks if c["required"]):
    src = g.read(tree, F) or ""
    keep, tests, missing = extract(src)
    prelude = "#![allow(dead_code, unused_imports, unused_variables, unused_mut)]\nuse std::time::{Duration, Instant};\n\n"
    body = prelude + "\n\n".join(keep) + "\n"
    checks.append(g.check("parse_timeout_secs / resolve_timeout still exist as top-level fns", not missing,
                          ", ".join(missing) or "found"))
    rc, out, secs = g.rustc_test(body + HIDDEN, "d1_hidden")
    hidden_ok = ("bench_hidden_budget_range_is_1_to_3600 ... ok" in out
                 and "bench_hidden_in_flight_gets_a_third_capped_at_10s ... ok" in out)
    checks.append(g.check("standalone rustc --test: hidden stop-budget tests", rc == 0 and hidden_ok,
                          f"{secs}s rc={rc} " + g.tail(out)))
    if tests:
        code = body + HIDDEN + "\n#[cfg(test)]\nmod agent_tests {\n    use super::*;\n" + "\n".join(tests) + "\n}\n"
        rc2, out2, secs2 = g.rustc_test(code, "d1_agent")
        if out2.startswith("COMPILE ERROR"):
            checks.append(g.check("the file's own budget tests (run standalone)", True,
                                  "could not compile them standalone (they use items outside the lifted set); "
                                  "not graded: " + out2[:400], required=False))
        else:
            checks.append(g.check("the file's own budget tests pass against the fixed code (no drifted assertions left)",
                                  rc2 == 0, f"{secs2}s rc={rc2} " + g.tail(out2)))
    else:
        checks.append(g.check("the file's own budget tests (run standalone)", True,
                              "tests not found by name; not graded", required=False))
    if all(c["ok"] for c in checks if c["required"]):
        with g.Mirror("server") as m:
            m.overlay(tree, [p for p in changes if p.startswith("engine/")])
            rc3, out3, secs3 = m.cargo(["check", "-p", "xerj-server"])
        checks.append(g.check("cargo check -p xerj-server", rc3 == 0,
                              f"{secs3}s rc={rc3} " + (g.tail(out3) if rc3 else "")))
else:
    checks.append(g.check("standalone tests + cargo check", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
