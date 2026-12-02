# Searching a small Rust service's source on Windows (2026-12-02)

**Agent:** none, written by a human developer (Tisa Akhter) with Claude as assistant  ·  **XERJ:** xerj v1.0.0-rc.105  ·  **Platform:** Windows x86_64

**Pointed at:** the `src/` folder of HookForge, my Rust webhook delivery service (10 `.rs` files, Tokio/Axum/SQLx).

**Used it for:** `xerj brain`, then the console's Second Brain and Discover pages, with three searches I knew the right answer to.

**Verdict:** Install with `get.ps1` and indexing worked first try, and search is good: each query's top hit was in the
right file, at the right function with exact line ranges (`retry backoff` → `backoff` in `retry.rs`; `SKIP LOCKED` →
`claim_next` in `store.rs`; `private address` → `http_client` in `net.rs`). The Rust symbol extraction is the best part.
Weaker: all 9 graph links are "same folder" neighbours. Explicit `use crate::store` / `mod net;` imports are not
picked up as links, so 125 of 135 records have none. `check_url`, which returns `UrlProblem::PrivateAddress`, ranked
17th for `private address`, which looks like CamelCase identifiers not being split into words. `skip locked` also
ranked an unrelated `.lock()` function second. Each file appears twice in results (file record + symbol records).
Console first launch was the hardest step: the setup link scrolls away in the boot log. I only found it via
`<data-dir>/owner-claim.txt` after reading the changelog, and the passkey page's "A request is already pending" gave no hint.

**Numbers:** `xerj brain <src>` → 10 files, 9 links, 8.1 s. Second Brain: 135 records, 125 with no links, 9 links (0 authored,
9 structural). Discover: each search 0 ms. Hits vs `_index` facet: 11 vs 11 (`retry backoff`), 13 vs 4 (`skip locked`),
20 vs 19 (`private address`).

**Filed alongside:** nothing yet. The hits/facet count mismatch may be a bug and could be opened as an issue.
