# LeanT — Lean-Compatible Evidence Wire Grammar

**LeanT** ([https://leant.org](https://leant.org) · canonical spec: [https://leant.org/spec](https://leant.org/spec)) is XERJ's default token-efficient wire format for `xerj search`, `xerj def`, `xerj prefetch`, `xerj batch-search`, and MCP `xerj_search` / `xerj_def` / `xerj_references` / `xerj_batch_search`. It replaces MEATL's quoted `p="...\n..."` attribute (which corrupted 47.5% of escaped newlines across BPE tokenizers) with **1-space-indented verbatim blocks** and **`in <dir>/` path prefix factoring**.

> **Rename note:** Formerly named `LEANE`; renamed to **LeanT** in `v1.0.0-rc.108`. The wire syntax is unchanged, and legacy CLI flags (`--leane`, `--leane-passage`) and MCP format values (`format: "leane"`, `format: "leane_passage"`) remain accepted as aliases.

## Wire Grammar (Tool → Agent)

Every line in a LeanT wire response is one of:

```text
ctx <dir>/ : <note>
in <dir>/
ok <loc>[,<l2>,<l3>] [: <kind>] [#<score>] [weak] [archived] [| <notes>]
 <verbatim passage line 1>
 <verbatim passage line 2>
no "<query>" : <reason>
weak [<path> : ]<reason> [| fix: <command>]
mode <note>
```

### Rules
1. **Folder context (`ctx <dir>/ : <note>`):** Optional deduplicated directory note from `.xerj-context` (nearest file up to the indexed project root, trimmed, control characters stripped, capped to 200 chars). Emitted once per unique directory prefix; omitted completely when no `.xerj-context` exists.
2. **Directory factoring (`in <dir>/`):** Emitted when two or more consecutive hits share the same parent directory. Bare filenames (containing no `/`) under `ok` resolve relative to the active `in <dir>/`; any `<loc>` containing `/` is always root-relative. `in .` resets to root before a bare root-level filename.
3. **Sibling lines (`:20,131,214`):** Additional matched line numbers in the same file are comma-appended directly to `<path:line>`.
4. **Verbatim passages (` <line>`):** Lines starting with a single ASCII space immediately following an `ok` line belong to that hit's passage — zero quoting, zero `\n` escaping, zero BPE token corruption. Weak hits (score below half the page's top score) keep their header and a quarter of their passage budget. A passage too long for its budget is cut around the line the header cites, so that line is always shown; ` …` marks a cut.
5. **Honest abstention (`no`):** Zero-hit searches emit `no "<query>" : <reason>` (e.g. `zero-hits`, `no-index`, `scope-empty`, `corpus-mismatch`).
6. **Freshness / caveats (`weak`):** Stale-index notices emit `weak index-stale | fix: <command>` or per-path `weak <path> : index-stale [| fix: <command>]` when a local definition check detects drift inside the mtime grace window.
7. **Numbered lines (`N: <line>`):** `xerj prefetch` reads the ranked files from disk and prints their best-matching lines as `N: text`, where N is the real line number (common indentation removed, lines cut at 200 characters with `…`). An `ok` line with none below it is a file that also matched.

### Example

```text
in src/indexer/
ok log_merge_policy.rs:20,131,214 : struct
 pub struct LogMergePolicy {
     pub min_merge_size: usize,
 }
ok mod.rs:50 : type
 pub type Policy = LogMergePolicy;
```

## Optional Verification Extensions (Agent → Agent Audits)

For security audits, invariant checks, and cross-agent verification handoffs (opt-in, not emitted by default retrieval), agents may pair LeanT wire locators with Lean-style typed propositions:

```text
req <name> : <predicate> @ <path:line> by <witness>
inv <name> : <predicate> @ <path:line> by <witness>
flow <name> : <kind> := <src> -[<via>]-> <sink> by <witness>
```

Allowed witnesses: `by ast`, `by schema`, `by test:<name>`, `by proof:<ref>`, `by manual`, or `sorry` / `by sorry` when unverified. Never emit `by test:<name>` unless the named test was actually verified to exist and pass on the current tree; otherwise mark `sorry`.

## Flags & Backwards Compatibility

- LeanT with verbatim passages (default): `--leant-passage` (CLI) or `format: "leant_passage"` (MCP); legacy aliases `--leane-passage` / `format: "leane_passage"` remain accepted.
- LeanT locators only: `--leant` (CLI) or `format: "leant"` (MCP); legacy aliases `--leane` / `format: "leane"` remain accepted.
- Legacy prose output: `--text` / `--prose` (CLI) or `format: "compact"` (MCP).
- Legacy MEATL output: `--meatl` / `--meatl-passage` (CLI) or `format: "meatl"` / `"meatl_passage"` (MCP).
- Raw engine JSON: `--json` (CLI) or `format: "json"` (MCP).
- Canonical specification: [https://leant.org](https://leant.org) · [https://leant.org/spec](https://leant.org/spec).
