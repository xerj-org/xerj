# Reference coding for AI agents

How an AI coding agent picks reference repositories, finds pre-indexed packs
on **hub.xerj.org**, looks code up over the CLI or MCP, and reads what comes
back. Flags and exit codes below were checked on `xerj` v1.0.0-rc.106 and on
a development build of rc.107; when this page and `xerj <command> --help`
disagree on a flag or an exit code, the help text of your binary wins.

---

## 1. When reference coding pays off, and when it does not

Reference coding replaces guess-run-fail loops with a `file:line` lookup in
code that already solves the problem.

| Situation | Use it? | Why |
|---|---|---|
| Internal or proprietary SDKs, monorepo siblings, libraries newer than the model | **Yes** | The model has not memorised their types, wire contracts or invariants. |
| Systems patterns (WAL rotation, HNSW, Raft, parsers, wire protocols) | **Yes** | A working implementation shows the edge cases and error handling that prose docs leave out. |
| Popular standard-library or framework APIs the model already knows | **No** | Pure overhead: the model already answers these accurately. |

Two rules:

1. **Retrieved code is evidence, not authority.** Understand the invariant,
   adapt it to your codebase, and cite `repo/path/file:line` in your commit
   or design note.
2. **Check the licence before you adapt anything.**
   - A hub pack carries a `licence_class`: `adapt-with-attribution` (for
     example MIT, Apache-2.0, BSD, ISC) or `approach-only` (copyleft, mixed or
     proprietary terms).
   - A local corpus prints `!! <licence>: adapt the APPROACH, do not copy the
     code` under every hit from a repository whose recorded licence contains
     AGPL, SSPL, Elastic, BUSL, GPL, LGPL or MPL, or could not be identified
     (UNKNOWN, NONE-FOUND). Read those hits for the design and write your own
     implementation.

---

## 2. Find a pack on hub.xerj.org

The Corpus Hub publishes 500+ pre-indexed packs, each pinned to a commit,
with a signed catalogue. Nothing is cloned or indexed on your machine.

### Step 1: sync the catalogue

MCP hub tools never touch the network; they read the catalogue already on
this machine. Refresh it from a shell:

```sh
xerj hub sync
```

Success: `hub sync: catalogue refreshed (..., N corpora)`.

### Step 2: find candidate packs

Ask with the problem domain or the dependency names from your
`Cargo.toml`, `package.json` or `go.mod`:

```sh
xerj hub find "rust full text search inverted index" --k 5 --json
```

Over MCP:

```json
{ "name": "xerj_hub_find", "arguments": { "question": "rust full text search inverted index", "k": 5 } }
```

### Step 3: read the answer before you pull

`routing` and the exit code say how sure the match is:

| `routing` | Exit | What to do |
|---|---:|---|
| `confident` | 0 | Use the first pack. |
| `ambiguous` | 4 | More than one pack could be meant, or the question names a different project with the same slug (`fabric.js` against Python's `fabric`). Do not pull silently: pick one and pass it explicitly. |
| `no_corpus` | 1 | Nothing on the hub covers this. The packs listed are the nearest neighbours, not matches. Build a local corpus (section 3) or index the folder with `xerj autoindex`. |

Each entry in `corpora` carries the fields to decide with:

| Field | What to check |
|---|---|
| `licence_spdx`, `licence_class` | Whether you may adapt code or only the approach. |
| `pin_date`, `pin_sha` | Whether the pinned commit is recent enough for the API version you target. |
| `pack_bytes` | Packs up to 50 MiB are pulled automatically by `xerj ask`; larger ones need an explicit `xerj hub pull <slug>`. |
| `ask_for` | Whether the pack covers the subsystem you need. |

### Step 4: pull, then look things up

```sh
xerj hub pull <slug>      # downloads, checks the sha256 and the signature, restores it locally
xerj code <slug> "how does the merge policy pick segments?"
```

Or in one step, `xerj ask "<question>"` routes the question to a pack, pulls
it the first time and answers locally, naming the corpus, the pinned revision
and the licence (`--corpus <slug>` skips routing; `--offline` never touches
the network). Outside a git repository its default (`--hosted auto`) may send
the question to the hosted hub; pass `--hosted off` to keep it on the machine.

Over MCP:

```json
{ "name": "xerj_hub_ask", "arguments": { "question": "how does the merge policy pick segments?", "corpus": "<slug>" } }
{ "name": "xerj_hub_def", "arguments": { "slug": "<slug>", "symbol": "MergePolicy" } }
```

Rating a pack (`xerj hub feedback <slug> --usefulness <1-5> --found <yes|partial|no>`)
sends a structured review, with no query text, to hub.xerj.org. It follows
the field-report rule in [llms.txt](https://xerj.org/llms.txt):

- In YOLO mode (your session auto-approves every tool call), with a build
  whose `xerj hub feedback --help` lists `--yolo`, you may send one without
  asking. rc.106 and the rc.107 development build list none.
- In any other mode, ask your user once and store the answer with
  `xerj feedback --consent yes` (or `no`). Send only after a yes, or with
  `--user-requested` when your user asks for the rating.
- A stored no wins, and `XERJ_DISABLE_FEEDBACK` wins over everything.

---

## 3. Build a local reference corpus

When the hub has no pack for your peers, or you need private repositories or
exact pins, build a corpus under `~/.xerj-code/` (`$XERJ_CODE_HOME`):

```sh
# 1. clone the peers, pin each to a 40-character SHA, detect licences into corpus.json
xerj corpus add my-peers https://github.com/org/peer-a https://github.com/org/peer-b

#    your own code with no LICENSE file: --own, so an unidentified licence does not print the banner
xerj corpus add --own my-internal /path/to/internal-repo

#    or rebuild a shared, pinned manifest exactly
xerj corpus add --from tools/xerj-code/hub/xerj-storage.json

# 2. index into the running node (data dumps such as CSV are skipped unless --include-data)
xerj corpus index my-peers

# 3. look things up
xerj code my-peers "how does rotate_wal_segment fsync on rotation?"
```

Over MCP: `{"name": "xerj_code_search", "arguments": {"corpus": "my-peers", "query": "rotate_wal_segment fsync"}}`.

Corpora stay pinned and never fetch on their own. To move a pin, pull the
checkout, run `xerj corpus add` with the same repositories (it records the
checkout's new `HEAD`), then index again:

```sh
git -C ~/.xerj-code/corpora/my-peers/peer-a pull --ff-only
xerj corpus add my-peers https://github.com/org/peer-a https://github.com/org/peer-b
xerj corpus index my-peers
```

---

## 4. What `xerj code` and `xerj_code_search` return

| Behaviour | What you see | What to do |
|---|---|---|
| A grounded passage | repository, `path:line`, the recorded licence, and the matching definition (5 passages by default, `-k N`; up to 800 characters each, `--full N`) | Cite `path:line`; open the whole file only when you need the context around it. |
| The licence banner | `!! <licence>: adapt the APPROACH, do not copy the code` under each hit from a restricted or unidentified licence | Use the passage as design evidence only and write your own code. |
| An honest no-match | a no-match message and no hits, never an invented passage | Use the identifiers the source would use, or check whether the repository implements the feature at all. |
| The staleness refusal | a local corpus index older than 30 days is refused, with the `xerj corpus index <name>` command to run | Re-index, or pass `--stale-ok` when you want the pinned snapshot on purpose. Hub packs are pinned by design and never refused for age. |
| Lexical by default | `--mode bm25` (the default) matches the words and identifiers you type | Ask with concrete terms (`fsync`, `wal`, `rotate`). For a conceptual question use `--hybrid` or `--mode semantic`, which embed the query with the embedder the corpus index was built with: the built-in all-MiniLM-L6-v2 model for an index an rc.106+ node built in its default `auto` mode while the model loaded, lexical feature hashing for an index built earlier, offline, or with `--embed-mode lexical` or `XERJ_AUTO_NEURAL=0`. |

The end-to-end checks for this workflow are in
[`scripts/bench/neon-suite/cats/cat12_reference_coding.py`](../../scripts/bench/neon-suite/cats/cat12_reference_coding.py):

```sh
python3 scripts/bench/neon-suite/run.py --bin "$(command -v xerj)" --label refcode --cats reference_coding
```
