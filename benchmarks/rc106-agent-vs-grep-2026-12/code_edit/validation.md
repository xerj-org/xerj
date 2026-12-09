# code_edit suite: grader validation

Run: 2026-12-08, `python3 code_edit/validate.py` (aarch64, shared host, cargo -j 8, offline).
Each case copies the read-only master corpus (`xerj-6dc137b19`) to
`/home/user/ai/xerj-bench-data/scratch-code-edit/v-<id>-<case>`, applies the plant (if any), applies the case's
patch, runs the grader, and deletes the copy.

Cases: **a-untouched** = plant only (expect fail), **b-reference** = plant + `reference/<id>.patch` (expect pass),
**b-alt** = plant + `alt/<id>.patch`, a differently written correct solution (expect pass; tests leniency),
**c-wrong / c-overreach** = plant + `wrong/<id>*.patch`, a plausible wrong or partial solution (expect fail).

Result: 29/29 cases as expected (exit 0).

| task | case | expected | got | ok | grader s | first failed required check |
|---|---|---|---|---|---|---|
| k1_hub_pull_lock_wait | a-untouched | False | False | yes | 0.1 | env var name appears in xerj-hub code (not only a comment) |
| k1_hub_pull_lock_wait | b-reference | True | True | yes | 0.6 | - |
| k1_hub_pull_lock_wait | c-wrong | False | False | yes | 0.1 | the pull's lock wait uses the configured value, not the bare 60 s const |
| k2_brain_boot_timeout | a-untouched | False | False | yes | 0.1 | env var name appears in xerj-server code (not only a comment) |
| k2_brain_boot_timeout | b-reference | True | True | yes | 1.0 | - |
| k2_brain_boot_timeout | b-alt | True | True | yes | 0.8 | - |
| k2_brain_boot_timeout | c-wrong | False | False | yes | 0.1 | wait_ready's deadline uses the configured timeout |
| b1_memory_next_cursor | a-untouched | False | False | yes | 0.1 | planted line is gone |
| b1_memory_next_cursor | b-reference | True | True | yes | 0.7 | - |
| b1_memory_next_cursor | b-alt | True | True | yes | 2.6 | - |
| b1_memory_next_cursor | c-wrong | False | False | yes | 0.1 | planted line is gone |
| b2_match_line_tiebreak | a-untouched | False | False | yes | 3.2 | cargo test -p xerj-common --lib xccode::passage:: (module tests + hidden test) |
| b2_match_line_tiebreak | b-reference | True | True | yes | 2.2 | - |
| b2_match_line_tiebreak | b-alt | True | True | yes | 2.6 | - |
| b2_match_line_tiebreak | c-wrong | False | False | yes | 2.5 | cargo test -p xerj-common --lib xccode::passage:: (module tests + hidden test) |
| r1_mcp_http_port | a-untouched | False | False | yes | 0.1 | http.rs DEFAULT_BIND is 127.0.0.1:9440 |
| r1_mcp_http_port | b-reference | True | True | yes | 2.0 | - |
| r1_mcp_http_port | c-wrong | False | False | yes | 0.1 | mcp lib.rs help/usage text no longer states 9330 (the --bind example may keep it) |
| r1_mcp_http_port | c-overreach | False | False | yes | 0.2 | unrelated 9330 occurrences untouched |
| r2_rename_stale_resume_reason | a-untouched | False | False | yes | 0.3 | no `stale-resume-plan` left anywhere |
| r2_rename_stale_resume_reason | b-reference | True | True | yes | 2.5 | - |
| r2_rename_stale_resume_reason | b-alt | True | True | yes | 2.7 | - |
| r2_rename_stale_resume_reason | c-wrong | False | False | yes | 0.5 | no `stale-resume-plan` left anywhere |
| t1_doclimit_array_test | a-untouched | False | False | yes | 0.1 | at least one new #[test] fn in document_limit.rs |
| t1_doclimit_array_test | b-reference | True | True | yes | 5.4 | - |
| t1_doclimit_array_test | c-wrong | False | False | yes | 5.1 | mutant (array elements not walked) is caught by a new test |
| e1_sketch_zero_bits | a-untouched | False | False | yes | 14.4 | cargo test -p xerj-hub --lib sketch:: (module tests + hidden zero-bit test) |
| e1_sketch_zero_bits | b-reference | True | True | yes | 12.6 | - |
| e1_sketch_zero_bits | c-wrong | False | False | yes | 13.2 | cargo test -p xerj-hub --lib sketch:: (module tests + hidden zero-bit test) |

## What the wrong solutions are

| task | wrong patch | why it must fail |
|---|---|---|
| k1 | helper `pull_lock_wait()` reads the env var, but the pull still passes the bare `PULL_LOCK_WAIT` const | knob never applied |
| k2 | env var applied to the poll *sleep* inside `wait_ready`, deadline still `+ BOOT_TIMEOUT` | wrong knob |
| b1 | changes the `next` cursor's `from` value, leaves the planted `<=` | symptom remains |
| b2 | edits the existing test's expectation to the buggy answer | hidden tie-break test fails |
| r1 (wrong) | only `DEFAULT_BIND` and `MCP_HTTP_PORT` changed; help text and init test strings still say 9330 | partial |
| r1 (overreach) | reference + rewrites 9330 in a workflow script's scratch-port range and `0.9330` in DECIDE_MODEL.md | unrelated edits |
| r2 | renamed in lib.rs and cli.rs only; progress.rs, tests and docs left | partial |
| t1 | new test only asserts a 1000-null array is under the limit | mutant (array elements not walked) survives |
| e1 | guard on `k_hashes == 0` instead of `m_bits == 0` | hidden zero-bit test still panics |

## Plant effect (from the a-untouched cases)

- b2: the plant makes 2 existing tests fail (`multi_term_picks_the_best_score_then_the_earliest_line`,
  `match_lines_are_capped_and_keep_the_best_line`) plus the hidden test: 21 passed, 3 failed.
- e1: the hidden test panics with "attempt to calculate the remainder with a divisor of zero" in `probe`.
- b1: no runtime check (xerj-api needs a live node); graded structurally plus `cargo check -p xerj-server`.

## Grader runtime (measured)

- Diff/structural part: 0.1-0.5 s per run (1,634 files walked and compared against master).
- Compile/test part runs only when the structural checks pass, in a grader-owned warm mirror under
  `/home/user/ai/xerj-bench-data/grader-ws/{hub,server,common}` (flock-serialised; restored from master after each use):
  - `cargo check -p xerj-hub` (k1, r1, r2): 0.5-2.7 s warm; 44 s for the first ever run (mirror creation, cold).
  - `cargo check -p xerj-server` (k2, b1): 0.7-2.6 s warm; 94 s cold.
  - `cargo test -p xerj-common --lib` (b2, t1; t1 runs the mutant too): 2-6 s warm; 13.6 s cold.
  - `cargo test -p xerj-hub --lib` (e1): 12-14 s warm; 133 s cold.
- Measured once beforehand, cold, own target dir: `cargo check -p xerj-common` 6.7 s, `-p xerj-hub` 34 s,
  `-p xerj-server` 64 s (all < 2 min, so compile checks were kept).
- Sanity check: an overlaid type error in xerj-autoindex/src/init.rs made the hub mirror's check fail
  (rc 101, 1.6 s), and the next run, restored, passed (1.8 s). So the mirror never reuses another run's artifacts.

## Decisions that keep the graders lenient

- Env-var knobs: any helper fn, local, inline read, function parameter or LazyLock passes. The env var name is given in
  the task text, so naming conventions cannot fail a run.
- The b1 fix can be written as any strict comparison (`<`, `>`, `!=`). The b2 fix can be any code that passes the module
  tests and the hidden test.
- r1: 9330s inside http.rs unit tests (arbitrary loopback addresses) may change or stay, and so may the `--bind wants`
  example.
- r2: up to 12 non-rename changed lines are allowed (reflowed help text, or renaming the `STALE_RESUME_PLAN_REASON`
  const; b-alt covers the const rename).
- e1: `contains()` may return true or false for a zero-bit sketch; the only requirement is that it does not panic.
- rustfmt: a parse error is a required failure, formatting drift is informational only.
- Ignored in the diff: `target/`, `.git/`, `*.orig`, `*.rej`, `*.bak`, editor swap files, `engine/Cargo.lock`.
