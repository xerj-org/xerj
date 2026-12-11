# Reference Coding for AI Agents

How an AI coding agent evaluates which reference repositories to use, discovers pre-indexed packs on **hub.xerj.org**, runs reference-coding lookups over CLI or MCP, and knows what to expect from the results.

---

## 1. When Reference Coding Pays Off (and When It Does Not)

Reference coding replaces guess-run-fail loops with a grounded `file:line` lookup against proven peer implementations.

| Situation | Use Reference Coding? | Why |
|---|---|---|
| Internal / proprietary SDKs, monorepo siblings, post-cutoff libraries | **Yes** | The model has not memorised the exact types, wire contracts, or invariants. |
| Complex systems patterns (WAL rotation, HNSW, Raft, parsers, ES/Postgres wire semantics) | **Yes** | Peer implementations expose edge cases and error handling that prose docs omit. |
| Popular stdlib / ubiquitous public APIs (`std::collections::HashMap`, basic React hooks) | **No** | Pure overhead; the model already knows these accurately. |

**Two binding rules:**
1. **Retrieved code is evidence, not authority.** Understand the invariant, adapt it to your codebase, and cite `repo/path/file:line` in your commit or design note. Never copy-paste blindly.
2. **Check the licence before reading or adapting.** If your project is permissive (e.g. Apache-2.0 / MIT):
   - `adapt-with-attribution` (`MIT`, `Apache-2.0`, `BSD-*`, `ISC`): safe to adapt with attribution.
   - `approach-only` (`GPL-*`, `AGPL-*`, `SSPL-*`, `BUSL-*`, `MPL-*`): read for architecture/protocol semantics only — **never** copy implementation code.

---

## 2. Checking `hub.xerj.org` for Repos Related to Your Project

The XERJ Corpus Hub (`https://hub.xerj.org`) ships **500+ signed, pre-indexed packs** verified with an ed25519 signature — no cloning or local indexing required.

### Step 1: Sync the signed catalogue once
MCP hub tools never block on the network; refresh the local catalogue in a shell once:

```sh
xerj hub sync
```

### Step 2: Discover & evaluate candidate packs for your project
Query by the **problem domain** or **dependencies** from your `Cargo.toml` / `package.json` / `go.mod`:

```sh
xerj hub find "rust full text search inverted index" --k 5 --json
```

Or over MCP:
```json
{ "name": "xerj_hub_find", "arguments": { "question": "rust full text search inverted index", "k": 5 } }
```

### Step 3: Evaluate the candidates before pulling
Every result from `xerj hub find --json` gives you the exact decision fields:

| Field | What to check |
|---|---|
| `routing` | `confident` = good match; `no_coverage` (exit `1`) = nothing on the hub covers this topic → fall back to §3 (`xerj corpus add` or `xerj autoindex`). Exit `4` = same-slug collision (e.g. `fabric.js` vs Python `fabric`) → do not pull silently. |
| `licence_spdx` & `licence_class` | Verify `adapt-with-attribution` vs `approach-only` against your project's licence. |
| `pin_date` & `pin_sha` | Check whether the pinned commit is recent enough for the API version you target. |
| `pack_bytes` | Packs `<= 50 MB` auto-pull on `xerj ask`; larger packs require explicit `xerj hub pull <slug>`. |
| `ask_for` | Confirm the pack actually covers the subsystem you need (not just a marketing site or unrelated tool). |

### Step 4: Pull, query, and rate
```sh
xerj hub pull <slug>                      # downloads, verifies sha256 + ed25519 sig, restores locally
xerj code <slug> "how does merge policy pick segments?"
# or over MCP:
# xerj_hub_ask { "corpus": "<slug>", "question": "..." }
# xerj_hub_def { "corpus": "<slug>", "symbol": "MergePolicy" }
```

After using a hub pack, rate it (no query text is sent):
```sh
xerj hub feedback <slug> --usefulness 5 --found yes
```

---

## 3. Building a Local Reference Corpus (When the Hub Does Not Have Your Peers)

When `xerj hub find` returns `no_coverage` — or you need private/internal repos or exact commit pins — build a local corpus under `~/.xerj-code/` (`$XERJ_CODE_HOME`):

```sh
# 1. Clone peers, pin 40-char SHAs, and auto-detect licences into corpus.json
xerj corpus add my-peers https://github.com/org/peer-a https://github.com/org/peer-b

#    For your own private repos (no LICENSE file), pass --own so UNKNOWN does not print a do-not-copy banner:
xerj corpus add --own my-internal /path/to/internal-repo

#    Or rebuild a team-shared pinned manifest deterministically:
xerj corpus add --from tools/xerj-code/hub/xerj-storage.json

# 2. Index into your running XERJ node (skips CSV/HDF/simulation data dumps by default)
xerj corpus index my-peers

# 3. Query via CLI or MCP
xerj code my-peers "how does rotate_wal_segment fsync on rotation?"
# MCP: xerj_code_search { "corpus": "my-peers", "query": "rotate_wal_segment fsync" }
```

### Refreshing upstream commits
Corpora stay pinned and never auto-fetch remotes. To update:
```sh
git -C ~/.xerj-code/corpora/my-peers/peer-a pull --ff-only
xerj corpus add my-peers https://github.com/org/peer-a https://github.com/org/peer-b
xerj corpus index my-peers
```

---

## 4. What to Expect from `xerj code` and `xerj_code_search`

| Behaviour | What you will see | How the agent should act |
|---|---|---|
| **Grounded passage** | Repo name, `path:start_line`, detected licence, and the matching symbol/function body (default `-k 5`, `--full 800` chars). | Cite `path:line` in your reasoning; open the full file only if the surrounding context is needed. |
| **Licence warning banner** | `!! <LICENCE>: adapt the APPROACH, do not copy the code` printed directly under hits from GPL/AGPL/SSPL/BUSL/MPL/UNKNOWN repos. | Treat the passage as architectural/protocol evidence only; write a clean-room implementation. |
| **Honest no-match** | Explicit no-match message with 0 hits — never fabricated passages. | Broaden terms (drop boilerplate words, use concrete identifier stems) or check whether the repo actually implements that feature. |
| **30-day staleness refusal** | Refuses to serve a local corpus older than 30 days and prints the exact `xerj corpus index <name>` command. | Re-index first, or pass `--stale-ok` if you intentionally want the pinned historical snapshot. (Signed Hub packs are pinned by design and are never refused for age.) |
| **Lexical vs Hybrid mode** | Default `--mode bm25` is fast, exact lexical matching (best for symbol names, error codes, structs). Use `--hybrid` for conceptual questions on a `--embed-mode neural` node. | Prefer concrete technical terms (`fsync`, `wal`, `rotate`) over conversational phrasing. |
| **Automated verification** | The end-to-end reference-coding harness lives in [`scripts/bench/neon-suite/cats/cat12_reference_coding.py`](../../scripts/bench/neon-suite/cats/cat12_reference_coding.py). | Run `python3 scripts/bench/neon-suite/run.py --bin <xerj> --label refcode --cats reference_coding` to verify all 8 checks cold. |
