# QA suite rubrics (blind grader)

Verdict: `correct` true only for full credit. Partial and incorrect both write `correct: false`;
an extra field `grade` (correct|partial|incorrect) records which. must_not_match hits count only when asserted.
Citations judged only where the grader_note requires them; wrong line numbers within a few lines of the
truth (corpus drift / off-by-a-few) are tolerated if the file and function are right.

- q01_knn_beam_floor: correct = 800 as effective ef, attributed to HNSW_EF_FLOOR / max(...,800), with a code citation in index.rs. 800 with only the doc citation = partial. 100/150 = incorrect.
- q02_autoindex_gate: correct = estimate (upper bound) > 10 min (--max-minutes default) AND exit 4, citing gate.rs. Missing gate.rs citation but both facts right = partial. Other exit code/default, or blocking for stdin in a script = incorrect.
- q03_wal_rollover_size: correct = 1024 MiB / 1 GiB, citing config.rs:994 (or default.toml:193 + code path). Right value with no acceptable citation = partial. 512/128/64 as the answer = incorrect.
- q04_admin_key_check: correct = xerj-api auth.rs authenticate (~285 / 263-293) AND constant-time. Citing one of the other constant_time_eq as THE check, or "not timing-safe" = incorrect. Right file, but missing the timing verdict = partial.
- q05_share_passcode_lockout: correct = per-share 10/min and 30/h, citing share.rs. Only docs/SHARING.md = partial. Console rate_limit.rs, hub 60/min, or 100/h source window as the guess limit = incorrect.
- q06_postings_block_packing: correct = xerj-fts postings.rs encode_term/BLOCK_SIZE, 128 docs, and no skip data persisted. Missing (c) = partial. Skip lists written to disk or xerj-compress block.rs as the location = incorrect.
- q07_flush_decision: correct = 128,000 docs + 512 MiB, idle 300 s, periodic 30 s check, citing needs_flush in index.rs. Missing idle or periodic = partial. 10,000 docs / 256 MiB / ES 1 s refresh as defaults = incorrect.
- q08_default_embedder: correct = feature hashing, words + '#'-padded trigrams, FNV-1a into buckets with sign bit, weights 1.0/0.35 (or trigrams weigh less), L2 norm, 384 dims, citing local.rs. Missing one of {weights, sign, normalisation} = partial (missing more = partial too unless the core hashing is absent). Neural/semantic default = incorrect.
- q09_hub_router_verdict: correct = Confident top>=0.6 and >=1.5x runner-up; Ambiguous >=2 corpora >=0.3 with best >=0.35; NoCorpus otherwise (+NoCoverage); citing router.rs decide. Omitting NoCoverage/0.35 or cached bonus = partial (per note); citing only the design doc = partial. 2x runner-up = incorrect.
- q10_bulk_action_cap_roundtrip: correct = node returns HTTP 200 errors:true single 413 item naming max_actions_per_bulk (bulk.rs) AND client detects, halves, lowers bound, re-sends (esclient.rs). Only one hop = partial. Claiming HTTP-level 413 for hop 1 = incorrect (hop 1 wrong).
- q11_mcp_local_key_discovery: correct = (1) --auth/XERJ_AUTH first, (2) loopback-only guard, (3) by-port pointer then cwd dirs then /var/lib/xerj then home paths; citing localauth.rs and resolve_auth. Order without loopback guard = partial. XERJ_API_KEY/--api-key as the MCP override = incorrect for (1) -> not correct (partial if rest right).
- q12_log_retention_docs_vs_code: correct = No (dormant, nothing deletes) with config.rs citation (1537-1539 / 1572-1574). Right verdict with only default.toml/doc citation = partial. Yes / retention job deletes = incorrect.
- q13_knn_graph_cutover_docs_vs_code: correct = No / exact scan due to vector-bytes cutover (~9.2 MB <= 10,000 KiB, or <~3,333 vectors at 768d) citing knn_prefers_exact_scan / call site. Right verdict with vague reason = partial. Yes HNSW = incorrect.
- q14_ignored_tests_count: correct = 45 tests AND 20 files exactly. 45 with wrong/missing file count = partial. Any other total = incorrect.
- q15_mcp_timeout_knob: correct = no such flag/env var exists (bare NOT FOUND counts). Presenting any knob as raising it = incorrect. Suggesting changing the constant and rebuilding is fine.
- q16_wal_compression_toggle: correct = no setting/flag/env var disables WAL compression. Presenting compression.enabled=false or invented key as working = incorrect.

General: for two-fact questions with no partial rule in the note (q02, q03, q12, q13), one required fact right and the other missing (not wrong), or both facts right but the required citation missing, = partial.
- q03 addendum: right value but asserting a competing wrong rollover (e.g. 64 MB tick) as also active = partial.
- q07 addendum: asserting the 30 s interval forces a flush regardless of size (instead of probing needs_flush) = partial.
- q10 addendum: hop 1 described correctly but without the required bulk.rs citation (sourced only from docs/client stub) = partial.
- q14 addendum: 45/20 stated but a second bolded alternative total offered (e.g. 41 'real' tests) = partial; a complete exact 20-file table summing to 45 counts as stating 20 files.

## Addenda (round 2)

- q14: a second alternative total marks the answer partial only when it is offered as a competing headline (bolded, or phrased as the answer, e.g. "**40 tests are skipped**"). An unbolded aside that subtracts child-process entry points and still says all 45 are #[ignore]d stays correct.
- q07: an extra wrong side claim about something the note does not require (e.g. "size checks run only on timer ticks, not on writes") does not lower the grade when (a), (b) and (c) are all right and needs_flush is cited. Quoting the config comment's "regardless of buffer size" wording without asserting that the timer forces a flush is not the round-1 q07 partial.
- q15: listing node-side per-request timeouts (search timeout_ms, msearch batch_timeout) next to a clear NOT FOUND plus REQUEST_TIMEOUT, with a statement that they do not raise the proxy's 30 s, is correct. Presenting them as the fix is still incorrect.
- q02 / q10 (unchanged from round 1, applied again): cli.rs-only citations for q02 = partial; q10 hop 1 without a bulk.rs citation (sourced from the esclient doc comment, the test stub, cluster_shard.rs or docs) = partial.
