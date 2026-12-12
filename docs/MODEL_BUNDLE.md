# Model bundles: serving facts and counting from one directory

> **Release binaries only, not in the public build.** `/_facts`, `--facts-model-dir`
> and the `xerj_facts_ask` MCP tool are in the published release binaries (rc.101
> and later), which are built from a private tree that adds the proprietary model
> crates (`xerj-infer`, `xerj-serve`, `xerj-exec`). This repository's source does
> not contain them: a node built from `main` has no `/_facts` route, no
> `--facts-model-dir` flag and no `xerj_facts_ask` tool. Everything below describes
> the release binaries.

What this file is: the serving contract for the model directory that XERJ's
`/_facts` endpoint loads. Last updated 2026-12-09 (rc.106). If this
document and the engine disagree, the engine's load checks and `bundle.json` win;
the [CHANGELOG](../CHANGELOG.md) carries the release summary. The request/response
contract for `/_facts` is in [FACTS_API.md](./FACTS_API.md); a step-by-step
"get it running" is in [MODEL_QUICKSTART.md](./MODEL_QUICKSTART.md).

The facts model of the rc.106 bundle is **XERJ Query-1.5**
([XERJ_QUERY_1_5.md](./XERJ_QUERY_1_5.md)); the bundles of rc.101-rc.105 hold
**XERJ Query-1** ([XERJ_QUERY_1.md](./XERJ_QUERY_1.md)), and the rc.106 binary
serves either. A node serves answers over a facts namespace from the model
directory it is started with, and it is **opt-in**: a node started without a model
directory serves no `/_facts` route at all (every `/_facts` path answers
`404 xerj_query_not_enabled`) and loads nothing. Point the node at the model with
the start-up flag (there is no `serve` subcommand — the node is the bare `xerj`
process):

```sh
xerj --facts-model-dir /path/to/model --insecure --data-dir ~/xerj-data
```

`XERJ_FACTS_MODEL_DIR=/path/to/model` is the environment equivalent; the flag
wins when both are given, and a blank value enables nothing. Use your production
start flags in place of `--insecure`; auth and TLS are unchanged by the model
directory.

Two shapes of `/path/to/model` are accepted:

- A **plain facts export** — a single role directory of weights and a
  tokenizer. This is the long-standing shape and still works unchanged.
- A **bundle** — a directory with a `bundle.json` that names a facts role and,
  optionally, a counting pair. A directory with no `bundle.json` is treated as
  a plain facts export.

Verify which one loaded:

```sh
curl -s localhost:9200/_facts | jq '{kind: .model.info.model_kind, counting: .model.counting}'
# Query-1.5 role       -> kind "query15"; Query-1 role -> kind null
# plain export         -> counting is reported off (COUNTING_OFF)
# bundle with counting -> counting is reported on
```

## The rc.106 bundle

rc.106 ships one bundle as a release asset, `xerj-model-bundle-v1-v1.0.0-rc.106.tar.gz`,
with a `.sha256` beside it. Its top folder is `q15v2_f1a3r1_ens`; inside it the
layout is the one rc.105's bundle has (`bundle.json`, `facts/`, `counting/`), about
354 MiB to download and 386 MiB unpacked. `facts/` holds XERJ Query-1.5, served `f32` under the rule
`q15_decline_v1`: three trained copies of the model that vote, and a trained
decline. `counting/` holds rc.105's counting roles and serve settings, unchanged.
On XERJ Score v2 (credit against Opus 5.5 = 100 on our facts + counting
evaluation, served through nodes) the rc.106 bundle scores **102.66** where the
rc.105 bundle scores **94.54**; it is not better on every test, and
[XERJ_QUERY_1_5.md](./XERJ_QUERY_1_5.md#7-measured-against-query-1) lists where
Query-1 does better. The engine was checked against the reference implementation
of the model on 4,394 development questions through an x86 node: status, answer,
evidence, program, the vote and the decline decision were identical on all 4,394.
Download and verify:

```sh
curl -fsSL -O https://github.com/xerj-org/xerj/releases/download/v1.0.0-rc.106/xerj-model-bundle-v1-v1.0.0-rc.106.tar.gz
curl -fsSL -O https://github.com/xerj-org/xerj/releases/download/v1.0.0-rc.106/xerj-model-bundle-v1-v1.0.0-rc.106.tar.gz.sha256
sha256sum -c xerj-model-bundle-v1-v1.0.0-rc.106.tar.gz.sha256   # -> ...: OK
mkdir -p ~/xerj-model && tar -xzf xerj-model-bundle-v1-v1.0.0-rc.106.tar.gz -C ~/xerj-model --strip-components=1
jq -r .schema ~/xerj-model/bundle.json                           # -> xerj-model-bundle-v1
```

Unpack into an empty directory. The installer does the same with
`curl -fsSL https://xerj.org/get | sh -s -- --with-model`
(see [the install page](https://xerj.org/docs/install)).

**It needs an rc.106 binary.** rc.105 and older do not know the `q15_decline_v1`
rule and refuse the bundle: `model.state` is `unavailable` with `bundle facts: rule
is q15_decline_v1, not one of decline_v2, decline_v2_r8`, and `_ask` answers
`503 MODEL_UNAVAILABLE`.

**Query-1 bundles still load.** The rc.106 binary serves the rc.105 bundle
(`xerj-model-bundle-v1-v1.0.0-rc.105.tar.gz`, Query-1, rule `decline_v2_r8`)
exactly as rc.105 does: our 16 functional checks give the same results on both
(16 / 16). To keep Query-1, or to go back to it, point `--facts-model-dir` at that
bundle unpacked into its own directory and restart; the data directory does not
change with the model.

## Layout

```
<model dir>/
  bundle.json
  facts/              manifest.json  config.json  model.safetensors  tokenizer.json
                      (Query-1.5 adds:)  decline.json  decline.safetensors
                                         m29/  config.json  model.safetensors
                                         m11/  config.json  model.safetensors
  counting/served/    manifest.json  config.json  model.safetensors  tokenizer.json
  counting/partner/   manifest.json  config.json  model.safetensors  tokenizer.json
```

The `counting/served` and `counting/partner` roles are present only when the
bundle serves counting. A Query-1.5 facts role holds its first copy in `facts/`
itself and the other two in `m<seed>/` sub-directories, each with its own
`config.json` and `model.safetensors`. Model weights are produced by the exporter
and live outside this repository.

## `bundle.json` (schema `xerj-model-bundle-v1`)

It names the roles and how to serve them. It never carries weights, hashes, or
a training precision. The rc.106 bundle's:

```json
{"schema": "xerj-model-bundle-v1",
 "facts":    {"path": "facts", "serve": "f32", "rule": "q15_decline_v1"},
 "counting": {"served": "counting/served", "partner": "counting/partner",
              "serve": "f32", "router": "router_v3", "guard": "guard_v3",
              "verifier": "rc4", "signal": "H", "repairs": true}}
```

`facts.rule` is `decline_v2` (the rc.101 bundle) or `decline_v2_r8` (the
rc.102-rc.105 bundles) for a Query-1 role, and `q15_decline_v1` (an answer is
served when the trained decline's score reaches its `tau`, else `UNKNOWN` with
reason `DECLINED`) or `q15_raw` (the program's own result) for a Query-1.5 role.
`counting.signal` is `A` (a count is served when the partner model writes the same
program; the rc.101 bundle) or `H` (a count is served on its hard checks, and the
partner model does not run; the rc.102-rc.106 bundles).

## `manifest.json` (schema `xerj-model-role-v1`)

One inside each role directory, written by the exporter. Its hashes travel with
the weights, so a role is self-describing.

```json
{"schema": "xerj-model-role-v1", "role": "facts|counting", "stack": "v5|v5all|v6",
 "arm": "external_executor|pointer_all", "alphabet_sha256": "...", "tokenizer_sha256": "...",
 "weights_sha256": "...",
 "provenance": {"run": "...", "seed": 47, "source_precision": "fp32|fp16",
                "source_sha256": "..."}}
```

A Query-1.5 facts role (`"stack": "v5all"`, `"arm": "pointer_all"`) also lists
every copy under `ensemble` (`dir`, `weights_sha256`, `source_sha256`) and names
the decline's weights as `decline_sha256`.

## Rules

1. **Precision-neutral.** `provenance` is for people; no code reads it. A test
   greps that no Rust path branches on `source_precision`. `model.safetensors`
   may hold F32 or F16 tensors; both widen to f32 at load, and every later step,
   `w8` included, is the same path. The tensor type is not a manifest field.
   (The XERJ Query-1 model is FP16 throughout; `w8` and the int8-guard
   path are speed encodings of those same weights, not a different precision.)
2. **Directory swap.** Replace `facts/`, `counting/served/`, or
   `counting/partner/` as a whole — each with its own `manifest.json` — with no
   change to `bundle.json` or to code, as long as the new role fits the
   bundle's rule (a Query-1.5 role needs a `q15_*` rule, a Query-1 role a
   `decline_v2*` rule). Swap by renaming the directory while the node is
   stopped, then restart. There is no hot reload.
3. **Serving precision is per role**, set in `bundle.json`. `XERJ_FACTS_PRECISION`
   overrides a Query-1 facts role only; a Query-1.5 role is served `f32`. The
   default counting precision is `f32`.
4. **Load checks** (each refused with a clear error): a role's weights and
   tokenizer hashes match its manifest; every copy of a Query-1.5 role matches
   its listed hash and the first copy's shape; `served` and `partner` share one
   `stack` and one `alphabet_sha256`; every rule name is known; a Query-1.5 role
   under a Query-1 rule, a Query-1 role under a Query-1.5 rule, and
   `q15_decline_v1` without the decline files are refused, and so is a decline
   trained for other weights than the role's. A broken **facts** role leaves the
   node answering 503 for `/_facts`. A broken or absent **counting** role does
   not stop the node: facts keeps serving and only counting questions decline
   with `COUNTING_OFF`.
5. **Serve rule (the counting cascade).** A counting answer is served only when
   the question routed to counting, its hard checks passed and the executor
   reported `ANSWER` and `COMPLETE`; under signal `A` the partner model must also
   produce the same program hash (it runs only when the first conditions hold).
   Otherwise the fact path answers under the facts rule. The response records
   the outcome under a counting block (`program_sha256`, `partner_agreement`,
   which is `null` when the partner did not run); see
   [FACTS_API.md](./FACTS_API.md#the-counting-cascade).

## Query-1.5 settings

The first question after a write or a restart builds the namespace snapshot's
entry table; later questions on that snapshot reuse it. The node keeps the tables
of the most recently asked snapshots: at most `XERJ_Q15_TABLE_CACHE` of them
(default 32; `0` rebuilds on every ask) and at most `XERJ_Q15_TABLE_CACHE_MB`
MiB of tables (default 128; the most recent table always stays). On a large
namespace that first question is slow: see
[XERJ_QUERY_1_5.md](./XERJ_QUERY_1_5.md#what-it-does-not-do).
`XERJ_FACTS_THREADS` sets the threads per question as for Query-1, and the three
copies run in parallel on them; `XERJ_Q15_ENSEMBLE_PARALLEL=0` runs them one after
another (the answers are the same).

## The counting interface (for developers)

The counting lane owns `xerj_serve::counting`; the facts serve rule consumes it:

```rust
pub struct CountingOutcome {
    pub routed: bool,
    pub hard_ok: bool,
    pub program_sha256: Option<String>,
    pub status: String,
    pub answer: Option<serde_json::Value>,
    pub notes: serde_json::Value,
}
```

## What an answer carries

Read `final_status` (`ANSWER`, `CONFLICT`, `UNKNOWN`, or `UNSUPPORTED`) and
`final_answer`. The plain `status` and `answer` are the unchecked program's and
are not to be relied on. `path` says which side answered: `counting` (with
`program_sha256` and `partner_agreement`) or `facts`. Under a Query-1.5 role a
declined answer is `UNKNOWN` with `reason_code` `DECLINED`, and an answer the copies
do not agree on is `UNKNOWN` with `NO_AGREEMENT`. Operational problems are
HTTP errors, never an `UNKNOWN`: 404 `xerj_query_not_enabled` (node started
without `--facts-model-dir`), 503 `MODEL_UNAVAILABLE` (no usable model),
503 `ENRICHMENT_PENDING` (namespace rebuilding; retry), 504 `ASK_DEADLINE`,
429 `ASK_QUEUE_FULL`, 409 `REVISION_NOT_COMMITTED`, 403 (this key cannot read
the namespace). The full field-by-field contract, including the raw->verified
split and the revision/phase note, is in [FACTS_API.md](./FACTS_API.md).
