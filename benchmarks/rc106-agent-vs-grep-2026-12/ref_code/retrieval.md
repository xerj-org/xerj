# ref_code: offline retrieval check (no LLM)

Run: `python3 -I retrieval.py retrieval_rows.json` then `python3 -I summarize_retrieval.py retrieval_rows.json`
(2026-12-08, after both nodes held ref-* = 170344 docs). For each of the 10 tasks, two query forms:
`asked` = the full task text as the agent sees it; `short` = the task's `retrieval_query` (4-8 code words,
what an agent would plausibly type). Tools, top 3 distinct files:

* `code`   = `xerj code refpeers "<q>" -k 3 --meatl` (CLI reference-coding path, corpus `refpeers`)
* `search` = MCP `xerj_search {"prefix":"ref","query":q,"size":3}` via `xerj mcp` (what the agent arm calls; `ref-*` indices)
* `mcode`  = MCP `xerj_code_search {"corpus":"refpeers","query":q,"k":3}`

Metrics: strict = the primary truth file (tasks.jsonl truth_file; ports: the peer file holding the ported function)
in top 3; any = primary or an accepted alternative file holding part of the fact (list in summarize_retrieval.py);
repo = any top-3 file in the right repo.

**rc106 `code`/`mcode` are 0 because the `refpeers` corpus is not indexed on rc106** (its neural corpus index was
stopped; see corpus.txt) - that row measures nothing about rc106 ranking. rc106 `search` uses the neural embedder
(the `ref-*` indices were built with backend neural), rc105 `search` is BM25 + lexical (reply hint `embed_mode: lexical`).

## Summary

| node | kind | form | tool | strict | any | repo |
|---|---|---|---|---|---|---|
| rc105 | ref_port | asked | code | 0/4 | 0/4 | 2/4 |
| rc105 | ref_port | asked | mcode | 0/4 | 0/4 | 2/4 |
| rc105 | ref_port | asked | search | 0/4 | 0/4 | 1/4 |
| rc105 | ref_port | short | code | 0/4 | 1/4 | 4/4 |
| rc105 | ref_port | short | mcode | 0/4 | 1/4 | 4/4 |
| rc105 | ref_port | short | search | 1/4 | 2/4 | 2/4 |
| rc105 | ref_qa | asked | code | 2/6 | 2/6 | 5/6 |
| rc105 | ref_qa | asked | mcode | 2/6 | 2/6 | 5/6 |
| rc105 | ref_qa | asked | search | 2/6 | 2/6 | 5/6 |
| rc105 | ref_qa | short | code | 2/6 | 3/6 | 6/6 |
| rc105 | ref_qa | short | mcode | 2/6 | 3/6 | 6/6 |
| rc105 | ref_qa | short | search | 3/6 | 4/6 | 6/6 |
| rc106 | ref_port | asked | code | 0/4 | 0/4 | 0/4 |
| rc106 | ref_port | asked | mcode | 0/4 | 0/4 | 0/4 |
| rc106 | ref_port | asked | search | 1/4 | 2/4 | 3/4 |
| rc106 | ref_port | short | code | 0/4 | 0/4 | 0/4 |
| rc106 | ref_port | short | mcode | 0/4 | 0/4 | 0/4 |
| rc106 | ref_port | short | search | 4/4 | 4/4 | 4/4 |
| rc106 | ref_qa | asked | code | 0/6 | 0/6 | 0/6 |
| rc106 | ref_qa | asked | mcode | 0/6 | 0/6 | 0/6 |
| rc106 | ref_qa | asked | search | 4/6 | 4/6 | 5/6 |
| rc106 | ref_qa | short | code | 0/6 | 0/6 | 0/6 |
| rc106 | ref_qa | short | mcode | 0/6 | 0/6 | 0/6 |
| rc106 | ref_qa | short | search | 3/6 | 3/6 | 5/6 |

Latency per call (s, wall incl. process spawn for `code`; host load avg ~40 during the run):

| node | code median/max | xerj_search median/max | xerj_code_search median/max |
|---|---|---|---|
| rc105 | 0.13/0.32 | 0.03/0.45 | 0.07/0.15 |
| rc106 | 0.05/0.19 | 3.84/6.26 | 0.0/0.0 |

## Reading

* ref_qa, the question as asked: rc105 finds the truth file in top 3 for 2/6 with all three tools (r5 tantivy,
  r6 redb); rc106 `xerj_search` 4/6 (adds r2 redb commit, r4 lsm-tree cache). r1 (fjall journal, truth
  worker_pool.rs) and r3 (usearch defaults, truth utilities/types.hpp) miss on every tool and node: usearch's
  many large headers and bindings fill the top 3 for generic words like "default", "connectivity", "flush".
* Short code-word queries: rc105 `xerj_search` 3/6 strict (4/6 any), rc106 3/6; on the ports rc106
  `xerj_search` gets 4/4 vs rc105 1/4 strict.
* Right-repo rate is high (5-6/6 on ref_qa), so an agent that opens the repo it was told about and greps
  the directory still lands near the answer. The tasks name the repo, so plain grep is not starved either.
* The full task text is a bad query on both nodes (ports asked: 0-1/4 strict).
* rc106 `xerj_search` costs a median 3.8 s per call vs 0.03 s on rc105 (neural query embedding plus
  hybrid fusion, on a loaded host).

## Per query

| node | task | form | code s/a/r | search s/a/r | mcode s/a/r | xerj_search top-3 |
|---|---|---|---|---|---|---|
|---|---|---|---|---|---|---|
| rc105 | r1_fjall_journal_rotation | asked | -/-/- | -/-/- | -/-/- | usearch/include/usearch/dense/nvme_reshard.hpp, usearch/include/usearch/utilities/ram_buffers.hpp, usearch/include/usearch/dense/ram_index.hpp |
| rc105 | r1_fjall_journal_rotation | short | -/-/Y | -/-/Y | -/-/Y | fjall/src/keyspace/mod.rs, lsm-tree/src/table/multi_writer.rs, lsm-tree/src/memtable/mod.rs |
| rc105 | r2_redb_multiprocess_commit | asked | -/-/Y | -/-/Y | -/-/Y | usearch/include/usearch/utilities/blocking_files.hpp, redb/src/db.rs, usearch/csharp/src/Cloud.Unum.USearch/DenseIndex.cs |
| rc105 | r2_redb_multiprocess_commit | short | -/-/Y | Y/Y/Y | -/-/Y | redb/src/db.rs, redb/src/tree_store/page_store/page_manager.rs, usearch/include/usearch/utilities/blocking_files.hpp |
| rc105 | r3_usearch_default_expansion | asked | -/-/Y | -/-/Y | -/-/Y | usearch/java/cloud/unum/usearch/ShapesIndex.java, usearch/csharp/src/Cloud.Unum.USearch/DenseIndex.cs, usearch/java/cloud/unum/usearch/SequenceIndex.java |
| rc105 | r3_usearch_default_expansion | short | -/-/Y | -/-/Y | -/-/Y | usearch/include/usearch/dense/vram_apple_index.hpp, usearch/include/usearch/dense/vram_nvidia_index.hpp, usearch/include/usearch/dense/vram_amd_index.hpp |
| rc105 | r4_lsm_tree_cache | asked | -/-/Y | -/-/Y | -/-/Y | lsm-tree/src/lib.rs, redb/src/tree_store/page_store/page_manager.rs, usearch/include/usearch/utilities/types.hpp |
| rc105 | r4_lsm_tree_cache | short | -/Y/Y | -/Y/Y | -/Y/Y | lsm-tree/src/cache.rs, usearch/include/usearch/utilities/ram_shards.hpp, redb/src/tree_store/page_store/page_manager.rs |
| rc105 | r5_tantivy_jitexpr_memo | asked | Y/Y/Y | Y/Y/Y | Y/Y/Y | tantivy/src/aggregation/value_source/jitexpr_value_source/jitexpr_value_source.rs, usearch/java/cloud/unum/usearch/Types.java, usearch/rust/sequence_index.rs |
| rc105 | r5_tantivy_jitexpr_memo | short | Y/Y/Y | Y/Y/Y | Y/Y/Y | tantivy/src/aggregation/value_source/jitexpr_value_source/jitexpr_value_source.rs, tantivy/src/aggregation/value_source/jitexpr_value_source/term_resolver.rs, tantivy/src/aggregation/bucket/term_agg/mod.rs |
| rc105 | r6_redb_compaction_mode | asked | Y/Y/Y | Y/Y/Y | Y/Y/Y | redb/crates/redb-python/src/database.rs, redb/src/db.rs, usearch/java/cloud/unum/usearch/Types.java |
| rc105 | r6_redb_compaction_mode | short | Y/Y/Y | Y/Y/Y | Y/Y/Y | redb/src/tree_store/btree_pack.rs, redb/src/db.rs, tantivy/src/aggregation/bucket/multi_terms/mod.rs |
| rc105 | p1_lsm_blob_gc | asked | -/-/- | -/-/- | -/-/- | usearch/rust/types.rs, usearch/java/cloud/unum/usearch/Types.java, usearch/swift/Types.swift |
| rc105 | p1_lsm_blob_gc | short | -/Y/Y | Y/Y/Y | -/Y/Y | lsm-tree/src/config/mod.rs, lsm-tree/src/compaction/worker.rs, usearch/src_stub/lib.hpp |
| rc105 | p2_instant_distance_heuristic | asked | -/-/- | -/-/- | -/-/- | usearch/include/usearch/dense/ram_indexes.hpp, usearch/include/usearch/dense/ram_index.hpp, usearch/include/usearch/basic/ram_index.hpp |
| rc105 | p2_instant_distance_heuristic | short | -/-/Y | -/-/- | -/-/Y | usearch/include/usearch/dense/vram_index.cuh, usearch/include/usearch/dense/vram_apple_index.metal |
| rc105 | p3_fjall_backpressure | asked | -/-/Y | -/-/- | -/-/Y | usearch/csharp/src/Cloud.Unum.USearch/DenseIndex.cs, usearch/include/usearch/dense/ram_indexes.hpp, usearch/include/usearch/utilities/ram_shards.hpp |
| rc105 | p3_fjall_backpressure | short | -/-/Y | -/-/- | -/-/Y | usearch/csharp/src/Cloud.Unum.USearch/DenseIndex.cs, lsm-tree/src/tree/mod.rs, lsm-tree/src/abstract_tree.rs |
| rc105 | p4_redb_god_byte | asked | -/-/Y | -/-/Y | -/-/Y | redb/src/db.rs, usearch/java/cloud/unum/usearch/Types.java, usearch/golang/types.go |
| rc105 | p4_redb_god_byte | short | -/-/Y | -/Y/Y | -/-/Y | redb/src/db.rs, redb/src/transactions.rs, tantivy/src/schema/mod.rs |
| rc106 | r1_fjall_journal_rotation | asked | -/-/- | -/-/- | -/-/- | redb/src/tree_store/page_store/cached_file.rs, redb/src/db.rs, usearch/include/usearch/dense/ram_index.hpp |
| rc106 | r1_fjall_journal_rotation | short | -/-/- | -/-/Y | -/-/- | fjall/src/keyspace/mod.rs, fjall/src/journal/writer.rs, lsm-tree/src/memtable/mod.rs |
| rc106 | r2_redb_multiprocess_commit | asked | -/-/- | Y/Y/Y | -/-/- | redb/src/transactions.rs, redb/src/db.rs, redb/src/tree_store/page_store/page_manager.rs |
| rc106 | r2_redb_multiprocess_commit | short | -/-/- | Y/Y/Y | -/-/- | redb/src/tree_store/page_store/page_manager.rs, redb/src/db.rs, redb/src/tree_store/page_store/header.rs |
| rc106 | r3_usearch_default_expansion | asked | -/-/- | -/-/Y | -/-/- | usearch/golang/dense_index.go, usearch/zig/usearch/sequence.zig, usearch/javascript/dense_index.ts |
| rc106 | r3_usearch_default_expansion | short | -/-/- | -/-/Y | -/-/- | usearch/include/usearch/dense/vram_index.hpp, usearch/include/usearch/dense/ram_index.hpp, usearch/include/usearch/dense/vram_apple_index.hpp |
| rc106 | r4_lsm_tree_cache | asked | -/-/- | Y/Y/Y | -/-/- | lsm-tree/src/lib.rs, lsm-tree/src/tree/mod.rs, lsm-tree/src/cache.rs |
| rc106 | r4_lsm_tree_cache | short | -/-/- | -/-/- | -/-/- | usearch/include/usearch/utilities/ram_shards.hpp, usearch/include/usearch/basic/ram_indexes.hpp, usearch/include/usearch/dense/vram_amd_indexes.hpp |
| rc106 | r5_tantivy_jitexpr_memo | asked | -/-/- | Y/Y/Y | -/-/- | tantivy/src/aggregation/value_source/jitexpr_value_source/jitexpr_value_source.rs, tantivy/src/aggregation/bucket/term_agg/mod.rs, tantivy/src/aggregation/value_source/jitexpr_value_source/mod.rs |
| rc106 | r5_tantivy_jitexpr_memo | short | -/-/- | Y/Y/Y | -/-/- | tantivy/src/aggregation/value_source/jitexpr_value_source/jitexpr_value_source.rs, tantivy/src/aggregation/value_source/jitexpr_value_source/term_resolver.rs, tantivy/src/aggregation/metric/cardinality/term_ord_accumulator.rs |
| rc106 | r6_redb_compaction_mode | asked | -/-/- | Y/Y/Y | -/-/- | redb/src/db.rs, redb/src/transactions.rs, redb/crates/redb-python/src/database.rs |
| rc106 | r6_redb_compaction_mode | short | -/-/- | Y/Y/Y | -/-/- | redb/src/db.rs, redb/src/transactions.rs, redb/src/tree_store/btree_pack.rs |
| rc106 | p1_lsm_blob_gc | asked | -/-/- | -/Y/Y | -/-/- | usearch/rust/types.rs, lsm-tree/src/vlog/blob_file/mod.rs, usearch/java/cloud/unum/usearch/Types.java |
| rc106 | p1_lsm_blob_gc | short | -/-/- | Y/Y/Y | -/-/- | lsm-tree/src/config/mod.rs, lsm-tree/src/compaction/worker.rs, usearch/src_stub/lib.hpp |
| rc106 | p2_instant_distance_heuristic | asked | -/-/- | -/-/- | -/-/- | usearch/include/usearch/dense/ram_index.hpp, usearch/include/usearch/basic/ram_index.hpp, usearch/include/usearch/utilities/types.hpp |
| rc106 | p2_instant_distance_heuristic | short | -/-/- | Y/Y/Y | -/-/- | instant-distance/instant-distance/src/lib.rs, usearch/include/usearch/basic/ram_index.hpp, instant-distance/instant-distance-py/src/lib.rs |
| rc106 | p3_fjall_backpressure | asked | -/-/- | -/-/Y | -/-/- | fjall/src/db.rs, redb/src/db.rs, tantivy/src/directory/ram_directory.rs |
| rc106 | p3_fjall_backpressure | short | -/-/- | Y/Y/Y | -/-/- | lsm-tree/src/abstract_tree.rs, fjall/src/db_config.rs, fjall/src/keyspace/mod.rs |
| rc106 | p4_redb_god_byte | asked | -/-/- | Y/Y/Y | -/-/- | redb/src/db.rs, usearch/include/usearch/dense/nvme_reshard.hpp, redb/src/tree_store/page_store/header.rs |
| rc106 | p4_redb_god_byte | short | -/-/- | Y/Y/Y | -/-/- | redb/src/db.rs, redb/src/transactions.rs, redb/src/tree_store/page_store/header.rs |
