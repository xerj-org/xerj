# questions.jsonl verification log (2026-12-08)

Corpus: /home/user/ai/xerj-bench-data/corpus/xerj-6dc137b19. Blind answers (written before the truth fields were read): questions.blind_answers.jsonl. Every truth_lines entry and every file:line cited in truth_fact/grader_note was re-read against the corpus.

- q01_knn_beam_floor: agree, kept unchanged. ef = max(nc or 1.5k, k, HNSW_EF_FLOOR=800), index.rs:20765-20768, 51292.
- q02_autoindex_gate: agree, kept unchanged. Upper estimate > --max-minutes (default 10) means exit 4, gate.rs:44/48/112-119.
- q03_wal_rollover_size: agree, kept unchanged. 1024 MiB (config.rs:994); confirmed IndexStoreConfig::default (128 MiB) is test-only and rotate_if_large has no callers.
- q04_admin_key_check: agree, kept unchanged. auth.rs:285 constant_time_eq (418-427); length leaks only.
- q05_share_passcode_lockout: agree, kept unchanged. SHARE_PER_MINUTE 10 / SHARE_PER_HOUR 30, share.rs:190-191, charged at 1286-1290 before the passcode check.
- q06_postings_block_packing: agree, kept unchanged. BLOCK_SIZE 128 (postings.rs:89), skip table computed but discarded (`_skip` at xerj-fts index.rs:1886).
- q07_flush_decision: agree, kept unchanged. 128,000 docs / 512 MiB, idle 300 s, 30 s probe; needs_flush lines 33561-33607 verified.
- q08_default_embedder: fixed (ask). Anchored the ask to "this codebase, embedding.mode left at its default", because rc.106 changed auto to neural and the old wording had two defensible answers depending on version. Added the make_embedder resolution (index.rs:49918-49968) to truth_fact and a scope line to grader_note. Algorithm truth was already correct.
- q09_hub_router_verdict: fixed (truth/grader clarification). Thresholds were correct. Added the route_ranked precedence (named slugs 302-313, identity_route 314-319 / 504-604, apply_coverage 333-350) so an answer that mentions those is not marked down. Scoring requirements are unchanged.
- q10_bulk_action_cap_roundtrip: fixed (truth wording). The synthetic item's internal action is "bulk", but the HTTP body renders it under the "index" key (es_compat.rs:26121-26127). truth_fact said `{action "bulk"}`, which a grader could hold against a correct answer. Both hops otherwise verified.
- q11_mcp_local_key_discovery: agree, kept unchanged. --auth > XERJ_AUTH > loopback-only discovery, by-port pointer first (localauth.rs:251-265, 283-311).
- q12_log_retention_docs_vs_code: agree, kept unchanged. logs.retention_days is dormant (config.rs:1537-1540); confirmed no `xerj_logs::` reference anywhere outside the crate.
- q13_knn_graph_cutover_docs_vs_code: fixed (ask). Changed "about 3,000 docs" to "exactly 3,000 docs" with default server settings. The cutover is 3,333 vectors at 768 dims, so "about" left room for "it depends". Truth unchanged: 9,216,000 B <= 10,240,000 B means the exact scan.
- q14_ignored_tests_count: agree, kept unchanged. Re-counted independently: rg and grep both give 45 attributes in 20 files (28 bare, 17 with a reason). Each of the 45 checked to sit on a test fn. The 8 other hits are doc comments (53 raw).
- q15_mcp_timeout_knob: agree, kept unchanged. REQUEST_TIMEOUT 30 s is hard-coded (xerj-mcp lib.rs:147). Searched every XERJ_*TIMEOUT* name in engine/ and docs/: only AUTOSTART, FLUSH, FLUSH_ADMIT and SHUTDOWN exist, none of them the proxy timeout. The help text has no timeout flag.
- q16_wal_compression_toggle: agree, kept unchanged. LZ4 is unconditional in wal.rs (628-636, WAL_LZ4_MIN 753-754/841-849). No XERJ_WAL*/COMPRESS env var and no wal_compress key in engine/ or docs/. StorageConfig and CompressionConfig are deny_unknown_fields.

Dropped: none. Kept: 16 (12 unchanged, 4 with fixes).
