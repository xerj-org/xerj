# AST Call-Graph Precision & Recall Evaluation (`#1791`)

Reproducible harness: [`eval.py`](./eval.py) · Raw results: [`results.json`](./results.json)

## Command

```bash
XERJ_AUTO_NEURAL=0 XERJ_BIN=engine/target/debug/xerj \
  python3 benchmarks/callgraph-1791/eval.py
```

## Measured Results

| Corpus | Query | TP | FP | FN | Precision | Recall | F1 | Mean Latency |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| Rust (`engine/crates/xerj-common/src`, 57 files) | `callees` | 600 | 22 | 25 | **0.9646** | **0.9600** | **0.9623** | 103.9 ms |
| Rust (`engine/crates/xerj-common/src`, 57 files) | `callers` (direct) | 200 | 0 | 65 | **1.0000** | **0.7547** | **0.8602** | 122.9 ms |
| Rust (`engine/crates/xerj-common/src`, 57 files) | `callers` (+indirect) | 200 | 0 | 178 | **1.0000** | 0.5291 | 0.6920 | — |
| Rust (`engine/crates/xerj-common/src`, 57 files) | `impact` (`depth=2`) | 311 | 0 | 1,119 | **1.0000** | 0.2175 | 0.3573 | 3,630.9 ms |
| Python (`scripts/perf`, 3 files) | `callees` | 187 | 0 | 0 | **1.0000** | **1.0000** | **1.0000** | 97.6 ms |
| Python (`scripts/perf`, 3 files) | `callers` (direct & +indirect) | 39 | 0 | 0 | **1.0000** | **1.0000** | **1.0000** | 107.8 ms |
| Python (`scripts/perf`, 3 files) | `impact` (`depth=2`) | 43 | 0 | 0 | **1.0000** | **1.0000** | **1.0000** | 138.4 ms |

## Honest Scope & Known False Negatives
- **AST direct calls only:** Tree-sitter extracts direct function, method, constructor, and Rust macro call targets (`callees` + `call_sites`) while excluding comments and string literals.
- **Unresolved indirect edges:** Dynamic dispatch, trait objects, function pointers, callbacks passed as values, and macro-generated call sites are not statically resolved (reflected directly in the Rust `+indirect` recall drop from `0.7547` to `0.5291`).
- **Bounded `impact` BFS:** `xerj_impact` caps traversal (`depth <= 3`, `max_nodes <= 500`, default `100`) to stay bounded in token and latency budgets, which accounts for the `impact` recall ceiling on high-fan-in utility functions in `xerj-common`.
