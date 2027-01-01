# AgentQuery-Bench Open Harness (`xerj bench agent`, #1787)

This directory contains the self-contained open harness and curated task suite
for **`xerj bench agent`** — a zero-API-key, reproducible A/B benchmark that
runs the exact same repo-grounded retrieval tasks twice against any local
repository:

- **Arm A (XERJ):** queries a local or configured XERJ node through the same
  `xerj def` / `xerj search` query pipeline and compact [LeanT](../../../tools/xerj-code/LEANT.md) ([spec](https://leant.org/spec)) rendering used by
  coding agents (auto-indexing the target repo into a temporary prefix if not
  already indexed).
- **Arm B (`rg` / `grep`):** runs `rg` (or `grep -rn` fallback when `rg` is not
  installed) against the same repository for the exact same tasks.

Both arms are scored identically on:
1. **Payload bytes & estimated tokens (`bytes / 4`)**
2. **Command calls / turns**
3. **Wall-clock latency (p50 and p95, in ms)**
4. **Hit accuracy** (expected `file:line` within ±3 lines for definitions;
   expected file found for references/searches; zero false positives for
   negative controls)
5. **Full reference coverage** (share of reference tasks that found every
   expected file)
6. **Mean reference file recall** (average of each reference task's fraction
   of expected files found, with equal weight per task)

For example, finding 1 of 2 files on one reference task and 3 of 3 on another
gives 2/2 hits, 1/2 full coverage (50%) and 75% mean file recall. Both new
metrics count errors and misses as zero and exclude tasks without expected
files. They do not affect hit accuracy or head-to-head results.

The `reference_coverage` block in `results.json` and its two rows in
`SUMMARY.md` appear only when at least one reference task lists expected
files. The offline verifier recomputes coverage from the returned files,
including for older reports that omit this block.

All per-task wins, ties, and losses are recorded verbatim in `results.json` and
`SUMMARY.md`. Losses are never filtered or suppressed.

## Quick start on any local repository

Start a local XERJ node (offline lexical mode requires no model download):

```sh
xerj --insecure --embed-mode lexical --data-dir /tmp/xerj-bench-data &
```

Run `xerj bench agent` on any repository (auto-generates a deterministic
repo-grounded task set when `--tasks` is omitted):

```sh
xerj bench agent /path/to/any-repo \
  --url http://127.0.0.1:9200 \
  --out benchmarks/agentquery-bench/local-run
```

## Reproducing the curated `xerj-rc108-run`

The curated 18-task suite in [`tasks.json`](./tasks.json) targets
`engine/crates/xerj-autoindex/src` (6 definitions, 4 cross-file references,
6 code/error searches, and 2 negative controls):

```sh
xerj bench agent engine/crates/xerj-autoindex/src \
  --tasks benchmarks/agentquery-bench/harness/tasks.json \
  --url http://127.0.0.1:9200 \
  --out benchmarks/agentquery-bench/harness/xerj-rc108-run
```

Verify the saved output offline (stdlib-only Python 3):

```sh
python3 benchmarks/agentquery-bench/harness/verify.py \
  --results benchmarks/agentquery-bench/harness/xerj-rc108-run/results.json \
  --tasks benchmarks/agentquery-bench/harness/tasks.json
```

## Task file schema

`--tasks` accepts JSON (`{"tasks": [...]}` or `[...]`), JSONL (one task object
per line), or TOML (`[[tasks]]`):

```json
{
  "id": "def-bulk-admission",
  "kind": "definition",
  "query": "BulkAdmission",
  "grep_pattern": "BulkAdmission",
  "expected_files": ["esclient.rs"],
  "expected_locations": ["esclient.rs:471"],
  "description": "Locate struct BulkAdmission."
}
```

Valid `kind` values: `definition`, `reference`, `search`, `negative`.
