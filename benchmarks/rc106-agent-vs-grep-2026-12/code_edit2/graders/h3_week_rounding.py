#!/usr/bin/env python3
"""h3 (planted, decoy, symptom far from cause): range filters whose bound is
rounded to the week (`now/w`, `<date>||/w`) start the week on Sunday instead
of Monday. Plant: xerj-query/src/dates.rs round_naive computes the days back
to the week start with num_days_from_sunday (and its comment was reworded).

Decoys: the index-name date-math resolver in xerj-api/src/es_compat.rs
(apply_date_math_tail / round_date_down, which has no week unit at all and
is not on the query path), and the weekly date_histogram bucketing in
xerj-engine/src/aggs.rs (correct, Monday-based).

Fixed when the xerj-query dates module tests pass plus hidden tests: every
weekday of a week, at several times of day, rounds down to Monday 00:00 and
up to Sunday 23:59:59.999 (UTC), through both apply_date_math and an anchored
range bound (`<date>||/w`), including with a non-UTC time_zone."""
import os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-query/src/dates.rs"
ALLOWED = ["engine/crates/xerj-query/*", "engine/crates/xerj-api/*", "engine/crates/xerj-engine/*",
           "docs/*"]
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_h3 {
    use super::*;

    fn ms(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, s)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    #[test]
    fn bench_hidden_weeks_start_on_monday() {
        // 2026-12-07 is a Monday; the week runs to Sunday 2026-12-13.
        let monday = ms(2026, 12, 7, 0, 0, 0);
        let sunday_end = ms(2026, 12, 14, 0, 0, 0) - 1;
        for day in 7..=13 {
            for (h, mi, s) in [(0, 0, 0), (9, 30, 5), (23, 59, 59)] {
                let base = ms(2026, 12, day, h, mi, s);
                assert_eq!(
                    apply_date_math(base, "/w", false).unwrap(),
                    monday,
                    "round down from 2026-12-{day} {h}:{mi}:{s}"
                );
                assert_eq!(
                    apply_date_math(base, "/w", true).unwrap(),
                    sunday_end,
                    "round up from 2026-12-{day} {h}:{mi}:{s}"
                );
            }
        }
        // Across a month and a year boundary: Thu 2026-01-01 -> Mon 2025-12-29.
        assert_eq!(
            apply_date_math(ms(2026, 1, 1, 12, 0, 0), "/w", false).unwrap(),
            ms(2025, 12, 29, 0, 0, 0)
        );
        // Math then rounding: Sunday minus one week, rounded down.
        assert_eq!(
            apply_date_math(ms(2026, 12, 13, 8, 0, 0), "-1w/w", false).unwrap(),
            ms(2026, 11, 30, 0, 0, 0)
        );
    }

    #[test]
    fn bench_hidden_range_bounds_round_weeks_to_monday() {
        let down = resolve_date_bound_str("2026-12-13||/w", false, None).unwrap();
        assert_eq!(down.as_deref(), Some("2026-12-07T00:00:00.000Z"));
        let up = resolve_date_bound_str("2026-12-13||/w", true, None).unwrap();
        assert_eq!(up.as_deref(), Some("2026-12-13T23:59:59.999Z"));
        let down = resolve_date_bound_str("2026-12-07T05:00:00Z||/w", false, None).unwrap();
        assert_eq!(down.as_deref(), Some("2026-12-07T00:00:00.000Z"));
        // In a time zone, the week starts on local Monday midnight.
        let tz = TimeZone::parse("+02:00").unwrap();
        let down =
            resolve_date_bound_str_in("2026-12-13T10:00:00||/w", false, None, Some(&tz)).unwrap();
        assert_eq!(down.as_deref(), Some("2026-12-06T22:00:00.000Z"));
    }
}
'''

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
checks.append(g.check("query date math (xerj-query dates.rs) was changed", F in changes,
                      "changed" if F in changes else "dates.rs untouched", required=False))
compiled_elsewhere = [p for p in changes if p.endswith(".rs") and not p.startswith("engine/crates/xerj-query/")]
checks.append(g.check("no Rust edits outside xerj-query (the query path's date math lives there)",
                      not compiled_elsewhere, ", ".join(compiled_elsewhere) or "none", required=False))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("common") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/crates/xerj-query/")])
        m.write(F, m.text(F) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-query", "--lib", "--", "dates::"])
    hidden_ok = ("bench_hidden_weeks_start_on_monday ... ok" in out
                 and "bench_hidden_range_bounds_round_weeks_to_monday ... ok" in out)
    checks.append(g.check("cargo test -p xerj-query --lib dates:: (module tests + hidden tests)",
                          rc == 0, f"{secs}s rc={rc} " + g.tail(out)))
    checks.append(g.check("hidden week-rounding tests ran and passed", hidden_ok))
    if compiled_elsewhere and rc == 0:
        with g.Mirror("server") as m:
            m.overlay(tree, [p for p in changes if p.startswith("engine/")])
            rc2, out2, secs2 = m.cargo(["check", "-p", "xerj-server"])
        checks.append(g.check("cargo check -p xerj-server (Rust edited outside xerj-query)", rc2 == 0,
                              f"{secs2}s rc={rc2} " + (g.tail(out2) if rc2 else "")))
else:
    checks.append(g.check("cargo test xerj-query dates::", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
