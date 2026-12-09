# code_edit2 suite: grader validation

Run: 2026-12-08, `python3 code_edit2/validate.py` (aarch64, shared host, cargo -j 8, offline). Wall time for all 43 cases: 7 m 34 s.
Each case copies the read-only master corpus (`xerj-6dc137b19`) to
`/home/user/ai/xerj-bench-data/scratch-code-edit2/v-<id>-<case>`, applies the plant (if any) and then the case's
patch, runs the grader, and deletes the copy.

Cases:
- **a-untouched**: plant only (m-tasks: the master tree). Expect fail.
- **b-reference**: `reference/<id>.patch`. Expect pass.
- **b-alt**: `alt/<id>.patch`, a differently written correct solution. Expect pass.
- **c-<name>**: `wrong/<id>_<name>.patch`. Each one is a decoy-location fix, a partial fix, or a plausible wrong fix. Expect fail.

Result: **43/43 cases as expected** (8 untouched fail, 8 references pass, 8 alts pass, 19 wrong fail).

Grader runtimes (warm mirrors):
- h1, h2, h3: 2–7 s.
- d1: 0.1–5 s.
- m2: about 18–20 s.
- m4: about 25 s.
- m1: 40–60 s (two crates, two mirrors).
- m3: 45–100 s. The first xerj-mcp rebuild after another task touched the hub mirror is the slow one; reruns take 12–20 s.
- Cases rejected by a structural check fail in under 1 s.

Caveat: in m1, m4 and part of d1, every wrong case is rejected by a structural check before the hidden runtime test runs. The runtime test was still checked: it passes on the reference and alt, and it encodes the documented behaviour. It just never ran on a wrong case in this table.

| task | case | expected | got | ok | grader s | first failed required check |
|---|---|---|---|---|---|---|
| h1_fold_barred_l | a-untouched | False | False | yes | 6.6 | cargo test -p xerj-fts --lib analyzer:: (module tests + hidden tests) |
| h1_fold_barred_l | b-reference | True | True | yes | 2.8 | - |
| h1_fold_barred_l | b-alt | True | True | yes | 2.6 | - |
| h1_fold_barred_l | c-decoy_normalizer | False | False | yes | 4.4 | cargo test -p xerj-fts --lib analyzer:: (module tests + hidden tests) |
| h1_fold_barred_l | c-unreachable_arm | False | False | yes | 4.3 | cargo test -p xerj-fts --lib analyzer:: (module tests + hidden tests) |
| h2_sq8_upper_bound | a-untouched | False | False | yes | 4.5 | cargo test -p xerj-vector --lib sq8_codes:: quantizer:: (module tests + hidden tests) |
| h2_sq8_upper_bound | b-reference | True | True | yes | 4.9 | - |
| h2_sq8_upper_bound | b-alt | True | True | yes | 4.6 | - |
| h2_sq8_upper_bound | c-decoy_query_codec | False | False | yes | 4.0 | cargo test -p xerj-vector --lib sq8_codes:: quantizer:: (module tests + hidden tests) |
| h2_sq8_upper_bound | c-decoy_scalar8quantizer | False | False | yes | 3.8 | cargo test -p xerj-vector --lib sq8_codes:: quantizer:: (module tests + hidden tests) |
| h3_week_rounding | a-untouched | False | False | yes | 2.5 | cargo test -p xerj-query --lib dates:: (module tests + hidden tests) |
| h3_week_rounding | b-reference | True | True | yes | 2.2 | - |
| h3_week_rounding | b-alt | True | True | yes | 3.1 | - |
| h3_week_rounding | c-decoy_index_names | False | False | yes | 3.3 | cargo test -p xerj-query --lib dates:: (module tests + hidden tests) |
| h3_week_rounding | c-sunday_off_by_one | False | False | yes | 2.4 | cargo test -p xerj-query --lib dates:: (module tests + hidden tests) |
| d1_stop_budget_docs | a-untouched | False | False | yes | 0.1 | no 86400-second stop budget left in xerj-server (help or code) |
| d1_stop_budget_docs | b-reference | True | True | yes | 5.0 | - |
| d1_stop_budget_docs | b-alt | True | True | yes | 1.5 | - |
| d1_stop_budget_docs | c-cap_only | False | False | yes | 0.1 | no 86400-second stop budget left in xerj-server (help or code) |
| d1_stop_budget_docs | c-rewrite_docs | False | False | yes | 0.2 | docs/LOCAL_NODE.md still states the documented numbers (the page is right) |
| d1_stop_budget_docs | c-tests_left_drifted | False | False | yes | 0.7 | the file's own budget tests pass against the fixed code (no drifted assertions left) |
| d1_stop_budget_docs | c-wrong_range | False | False | yes | 0.9 | standalone rustc --test: hidden stop-budget tests |
| m1_source_lag_threshold | a-untouched | False | False | yes | 0.1 | connector: the lagging decision no longer compares against the fixed constant |
| m1_source_lag_threshold | b-reference | True | True | yes | 61.9 | - |
| m1_source_lag_threshold | b-alt | True | True | yes | 41.0 | - |
| m1_source_lag_threshold | c-never_applied | False | False | yes | 0.4 | connector: the lagging decision no longer compares against the fixed constant |
| m1_source_lag_threshold | c-sources_crate_only | False | False | yes | 0.2 | REST: GET /_xerj/sources echoes the option |
| m2_archive_size_units | a-untouched | False | False | yes | 0.1 | docs/SOURCES.md says the byte caps take size suffixes |
| m2_archive_size_units | b-reference | True | True | yes | 17.9 | - |
| m2_archive_size_units | b-alt | True | True | yes | 20.0 | - |
| m2_archive_size_units | c-no_docs | False | False | yes | 0.1 | docs/SOURCES.md says the byte caps take size suffixes |
| m2_archive_size_units | c-total_cap_only | False | False | yes | 18.3 | cargo test -p xerj-autoindex --lib archive:: (module tests + hidden env test, 1 thread) |
| m3_mcp_memory_validity | a-untouched | False | False | yes | 0.1 | docs/recipes/agentic-memory.md documents validity over MCP |
| m3_mcp_memory_validity | b-reference | True | True | yes | 102.2 | - |
| m3_mcp_memory_validity | b-alt | True | True | yes | 45.0 | - |
| m3_mcp_memory_validity | c-numbers_as_strings | False | False | yes | 13.8 | cargo test -p xerj-mcp --lib memory (existing memory tests + hidden test) |
| m3_mcp_memory_validity | c-unchecked | False | False | yes | 11.5 | cargo test -p xerj-mcp --lib memory (existing memory tests + hidden test) |
| m4_node_start_wait | a-untouched | False | False | yes | 0.3 | hub: ensure_node honours the autostart wait |
| m4_node_start_wait | b-reference | True | True | yes | 25.1 | - |
| m4_node_start_wait | b-alt | True | True | yes | 25.1 | - |
| m4_node_start_wait | c-decoy_service | False | False | yes | 0.4 | hub: ensure_node honours the autostart wait |
| m4_node_start_wait | c-hub_only | False | False | yes | 0.4 | brain: the server boot wait honours the autostart wait |
| m4_node_start_wait | c-pulled_path_missed | False | False | yes | 0.4 | hub: resolve_pulled_node honours the autostart wait |

## What each wrong case is

| task | wrong case | what it does | why it must fail |
|---|---|---|---|
| h1 | decoy_normalizer | adds ł/Ł to `xerj-common` normalizer.rs fold table | that table serves keyword normalizers, not the full-text analyzer path |
| h1 | unreachable_arm | adds `'Ł' \| 'ł'` to the Latin-1 match in `push_ascii_fold` | the Latin Extended-A range arm is matched first, so the arm is dead |
| h2 | decoy_query_codec | changes the zero-scale branch of `Sq8Params::encode_into` (query codec) | the incremental code store's codebook never widens upward |
| h2 | decoy_scalar8quantizer | changes `Scalar8Quantizer::encode_dim` (a different SQ8 type) | same, the type is not on the int8_flat write path |
| h3 | decoy_index_names | adds a `w` unit to `xerj-api` es_compat index-name date math | range queries resolve through `xerj-query` dates.rs |
| h3 | sunday_off_by_one | `num_days_from_sunday() - 1` | wrong on Sunday (underflow/previous week) |
| d1 | cap_only | adds the 10 s cap, leaves the 86 400 s range | the range is part of the docs contract |
| d1 | rewrite_docs | rewrites LOCAL_NODE.md to match the code | the task says the docs are the contract |
| d1 | wrong_range | cap + range 36 000 | hidden test refuses 3601 |
| d1 | tests_left_drifted | code fixed, unit tests still assert 86401 / 200 s | the file's own tests are run standalone against the fixed code |
| m1 | sources_crate_only | spec + connector + CLI, no REST echo / MCP / docs | the setting must be reachable from every surface |
| m1 | never_applied | everything plumbed, connector still compares against the 30 s constant | the setting has no effect |
| m2 | total_cap_only | only the total cap parses suffixes | hidden test sets both |
| m2 | no_docs | code right, docs unchanged | docs are part of the task |
| m3 | unchecked | forwards the three keys with the generic copier (no type check) | `valid_to: true` etc. must be refused before sending |
| m3 | numbers_as_strings | uses the existing instant helper, which stringifies epoch-ms numbers | values must be passed through unchanged (number stays number) |
| m4 | decoy_service | touches `xerj-common` service.rs (the CLI/MCP path that already honours the variable) | neither the hub nor brain changes |
| m4 | hub_only | hub fixed, brain untouched | brain must honour it too |
| m4 | pulled_path_missed | `ensure_node` fixed, `resolve_pulled_node` still fixed 60 s | the pulled-pack path also starts the node |

## How the alt solutions differ from the references (leniency)

- h1 alt: a separate `0x0142 =>` arm instead of restoring the range.
- h2 alt: `!(min..=max).contains(&x)` instead of the two comparisons.
- h3 alt: ISO week + `NaiveDate::from_isoywd_opt(.., Weekday::Mon)` instead of `num_days_from_monday`.
- d1 alt: a named cap const and `std::cmp::min`, and the test asserts against the const.
- m1 alt: `Option<u64>` field skipped when unset, with an accessor that falls back to 30 s. The REST echo prints the effective value. The grader accepts both "serialized default 30" and "not serialized, with a fallback to 30/LAG_SECS found in code".
- m2 alt: a hand-written suffix parser in archive.rs, K/KB/M/MB/G/GB only, instead of reusing `budget::parse_byte_size`. The hidden test therefore does not require `B`, `KiB/MiB/GiB` or a decimal.
- m3 alt: inline `match` validation in each builder, a schema helper fn, `"type": ["number","string"]` schemas, and `#![recursion_limit = "512"]`. The reference uses a `copy_instant` helper reusing `opt_instant`'s check and limit 256. Either a raised limit or a restructured catalogue is accepted: the grader only compiles and runs.
- m4 alt: no xerj-common change. Each crate reads `AUTOSTART_TIMEOUT_ENV` itself, and brain falls back to its 120 s only when the variable is unset. The reference adds `localnode::start_timeout_or(default)` and uses it in both crates. It also extends the hub's start-lock wait to `boot + 30 s`. That part is not graded.

## Grading method notes

- Every cargo run happens in a warm, file-locked mirror (`grader-ws/{common,hub,server}`), with `-j 8`, `--offline`, and one crate or test filter only. No workspace build.
- Hidden tests are appended to the target file inside the mirror, so editing or deleting the repo's own tests cannot make a case pass.
- `xerj-server`'s test target does not build on this aarch64 host (gemm-f16 inline asm). d1 therefore lifts the pure items of `shutdown.rs` into a standalone `rustc --test` binary. That binary includes the file's two budget tests when they compile standalone, and d1 also runs `cargo check -p xerj-server`. h3 and m4 use `cargo check -p xerj-server` for server-side edits.
- The m3 trap is real, not planted. The MCP tool catalogue is one `json!` literal at the default macro recursion limit, so adding the three properties fails to compile with "recursion limit reached". A solution must notice this and raise `#![recursion_limit]` or restructure the literal. m1 adds only one property and stays under the limit.
- Docs checks look only at lines the run added (difflib against master), with lenient regexes: any suffix example or "suffix" for m2; "MCP" or a tool name plus a param for m3; "hub" and "brain" for m4; the key or flag for m1. d1 is the reverse: the docs must still carry "range 1-3600" and "(at most 10 s)".
- rustfmt cleanliness of changed `.rs` files is a required check, as in code_edit.

## Difficulty: rg queries a careful human needs to find every edit site

Each count is the minimum number of distinct queries for someone who knows Rust but not this codebase, starting from the task text alone. "files" is the number of files each query matches in engine/ + docs/ (*.rs, *.md) at 6dc137b19. Every task text was checked: none of its backticked or snake_case tokens occur in the corpus except the user-visible command `xerj connect`.

**h1_fold_barred_l: 3 queries, 1 edit site (plus the test in the same file).**
1. `rg -l 'asciifolding|ascii_folding'` → 4 files. The analyzer and the normalizer both look plausible. This is the decoy fork.
2. `rg -n 'fn push_ascii_fold'` → 1 file (analyzer.rs). To see that it covers U+0141 but not U+0142 you must read the range table. The comment still lists "Ł".
3. `rg -n '0x0139|0x0141|0x0142'` → 1 file, which confirms the range arm. Anyone who starts from "keyword normalizer works" and greps `fold_to_ascii` lands in xerj-common (2 files), the decoy.

**h2_sq8_upper_bound: 4 queries, 1 edit site; the symptom is at query time, the cause at write time.**
1. `rg -l int8_flat` → 5 files (mapping parse, engine, vector). This leads to the quantized store choice.
2. `rg -n 'Sq8CodeStore'` → 5 files. You must work out that the code store, not `Sq8Params` or `Scalar8Quantizer` (both in quantizer.rs, both "SQ8"), keeps the incremental codebook.
3. `rg -n 'fn upsert' engine/crates/xerj-vector/src/sq8_codes.rs`, then read the widening logic.
4. `rg -n 'mins\[d\]|maxs\[d\]'` → 2 files, to check the codebook update and the re-encode loop. The symptom ("same score") points at scoring, which is correct. Reasoning, not search, closes the gap.

**h3_week_rounding: 4 queries, 1 edit site, two decoys.**
1. `rg -n '\|\|/'` → 2 files. Range date-math parsing is in xerj-query dates.rs. es_compat index-name math looks similar.
2. `rg -n 'fn round_naive|fn apply_date_math'` → 2 files.
3. `rg -n 'num_days_from_(sunday|monday)'` → 3 files: dates.rs (planted, sunday), xerj-engine aggs.rs (histogram, monday) and painless.rs. You have to tell which one the range path uses.
4. `rg -n "'w'"` inside xerj-query, to find the unit arm. A bare `"w"` search matches 49 files.

**d1_stop_budget_docs: 3 queries, 1 code file but 4 drifted spots (cap, range, 2 test expectations), plus a docs contract to read.**
1. Find the contract: `rg -n 'shutdown-timeout|SHUTDOWN_TIMEOUT' docs engine` → 4 files: LOCAL_NODE.md, main.rs help, shutdown.rs, tests/shutdown_signals.rs. The task text gives no flag or variable name, so the first query has to be guessed from "stop budget" (`rg -il 'graceful stop|stop budget'`).
2. `rg -n 'in_flight_deadline|budget / 3'` → 2 files.
3. `rg -n 'MAX_SHUTDOWN|86_400'`, then re-read the module's tests, which assert the drifted values.

**m1_source_lag_threshold: 7 queries, 8 files in 3 crates + docs.**
1. `rg -n 'Lagging'` → 2 files: the status enum and the connector decision.
2. `rg -n 'LAG_SECS'` → 2 files: the constant and its single use.
3. `rg -n 'poll_secs'` → 4 files. This is the template for a per-source option: spec field, default fn, validate, CLI.
4. `rg -n 'SourceSpec \{' engine/crates/xerj-sources` finds the struct literals in tests (spec.rs, worker.rs) that stop compiling.
5. `rg -n '"--poll-secs"'` for the CLI parse arm and help.
6. `rg -n 'watermark_column' engine/crates/xerj-api` for the REST echo list in `body_for`. Also read `changed_source` so the new key does not trigger a re-snapshot.
7. `rg -n 'snapshot_limit|"index_prefix"' engine/crates/xerj-mcp` → the MCP pass-through key list and the `xerj_sources` schema. Its list already omits two spec keys, so it cannot be found by mirroring poll_secs.

Plus the docs page (LIVE_SOURCES.md), found with query 1 in docs.

**m2_archive_size_units: 3 queries, 2 files (code + docs).**
1. Find the archive limits without their names: `rg -n 'XERJ_ARCHIVE' ` → 2 files (archive.rs, SOURCES.md). Getting there takes a guess such as `rg -il 'zip.?bomb'` first: 6 files, including hub pack.rs and the epub/opc extractors, which have their own unrelated caps.
2. `rg -n 'max-index-size'` → 3 files, which leads to the flag.
3. `rg -n 'fn parse_byte_size'` → 3 files: the parser to reuse and its units, powers of 1024.

The search is easy. The difficulty is matching the flag's exact units and keeping the fallback for junk values.

**m3_mcp_memory_validity: 4 queries, 2 files, plus a compile trap.**
1. Find what HTTP supports: `rg -n 'valid_from|valid_to'` → 2 files (memory_api.rs, the recipe).
2. `rg -n '"as_of"' engine/crates/xerj-api/src/memory_api.rs`. A bare `as_of` matches 17 files: graph `as_of`, facts revisions and others.
3. `rg -n 'fn build_memory_(store|recall)'` → 1 file (xerj-mcp lib.rs).
4. `rg -n '"xerj_memory_store"|"xerj_memory_recall"' engine/crates/xerj-mcp/src/lib.rs`, for the schema blocks in the 800-line `tool_specs_with` literal.

Then the recursion-limit compile error has to be diagnosed. Search does not help with that.

**m4_node_start_wait: 5 queries, 4 files in 3 crates + docs.**
1. Find the existing setting from "how long a client waits for a node it started": `rg -n 'AUTOSTART' engine/crates/xerj-common docs` → localnode.rs and LOCAL_NODE.md.
2. `rg -n 'start_timeout\('` → 4 files. This shows who honours it already: service.rs and main.rs, the decoy and CLI paths.
3. `rg -n 'did not report a healthy|did not become ready'` → 4 files. The two give-up messages lead to the hub and brain waits.
4. `rg -n 'NODE_BOOT_TIMEOUT'` → its two uses (ensure_node, resolve_pulled_node). Missing the second is a graded failure.
5. `rg -n 'BOOT_TIMEOUT' engine/crates/xerj-server/src/brain.rs` → the deadline and the message.

Summary: 33 queries in total, 3–7 per task (median 4). In code_edit v1 the task texts named the identifier, so one query sufficed for most tasks. In this suite, at least one query per task must be inferred from product language (or from a give-up message the agent has to imagine). Four tasks have a decoy that a single query lands on first: h1, h2, h3 and m4.
