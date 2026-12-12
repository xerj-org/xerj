# The `/_facts` API: asking a question and reading a verified answer

> **Release binaries only, not in the public build.** `/_facts`, `--facts-model-dir`
> and the `xerj_facts_ask` MCP tool are in the published release binaries (rc.101
> and later), which are built from a private tree that adds the proprietary model
> crates (`xerj-infer`, `xerj-serve`, `xerj-exec`). This repository's source does
> not contain them: a node built from `main` has no `/_facts` route, no
> `--facts-model-dir` flag and no `xerj_facts_ask` tool. Everything below describes
> the release binaries.

The capabilities overview, one verified example per capability:
[XERJ_QUERY_1_5.md](./XERJ_QUERY_1_5.md) for XERJ Query-1.5, the model of the
rc.106 bundle, and [XERJ_QUERY_1.md](./XERJ_QUERY_1.md) for XERJ Query-1. This page
is the contract.

What this file is: the request/response reference for the `/_facts` endpoints —
the facts store, the exact executor, and the learned compiler the engine serves.
Last updated: 2026-12-09 (rc.106). If this document and the engine
disagree, the release binary wins (its facts handler and `xerj-serve` are
not in this repository); the [CHANGELOG](../CHANGELOG.md) carries the
release summary. Companion docs: [MODEL_BUNDLE.md](./MODEL_BUNDLE.md) (what the
model directory is and how roles are served) and
[MODEL_QUICKSTART.md](./MODEL_QUICKSTART.md) (get the model and serve it).

`/_facts` is the surface of XERJ's facts model, the model that answers over a facts
namespace: **XERJ Query-1.5** in the rc.106 bundle, **XERJ Query-1** in the
rc.101-rc.105 bundles. The rc.106 binary serves either
([MODEL_BUNDLE.md](./MODEL_BUNDLE.md)); requests are the same for both, and where a
response differs this page says so ([Query-1.5 responses](#query-15-responses)).
It is compiled into the default build from rc.101 and is **off until
the server is started with `--facts-model-dir <DIR>`** (`XERJ_FACTS_MODEL_DIR` is
the environment equivalent; the flag wins when both are given). On a node started
without it, every path and method under `/_facts` answers
`404 xerj_query_not_enabled`, with a reason that names the flag; no model loads
and no facts thread starts, so the node is the same node rc.100 was.

```sh
xerj --facts-model-dir ~/xerj-model --insecure --data-dir ~/xerj-data
```

Verify: `curl -s localhost:9200/_facts | jq '.model.state'` prints `"loaded"`
(while the model is still loading it is not yet `loaded`; a node without the
flag answers 404 `xerj_query_not_enabled`).

## The surface

```text
GET    /_facts                          readable namespaces, residency, compiler status, _ask limits
GET    /_facts/{ns}[?fingerprint=true]  namespace status (revision, published, epochs, records, cleanup_pending)
DELETE /_facts/{ns}                     drop the namespace (index + projection)
POST   /_facts/{ns}/_world              one memory-world-v1 batch (documents, facts, edits)
POST   /_facts/{ns}/_bulk               {documents?, facts?, edits?}: the same as one batch
GET    /_facts/{ns}/{fact_id}[?revision] one fact and its visibility at a committed revision (no model)
DELETE /_facts/{ns}/{fact_id}           withdraw a fact (history stays readable)
POST   /_facts/{ns}/_lookup             {subject, relation, scope?, revision?} -> VALUE | UNKNOWN | CONFLICT (no model)
POST   /_facts/{ns}/_ask                {question, revision?, ...} -> a verified answer + evidence + program
```

`_lookup`, `_world`, `_bulk`, and `GET .../{fact_id}` use **no model** — they are
the deterministic store. Only `_ask` runs the model.

## Writing facts: `POST /_facts/{ns}/_bulk`

`_ask` answers **only over the `facts[]` you wrote**. A document is the source
text a fact quotes from; a namespace holding documents and no facts answers
`UNKNOWN` to every question (measured on rc.101: 17 of 17 asks). One batch is
all-or-nothing: one refused entry refuses the whole batch with
`400 facts_contract_error` (the store's own message in `reason`) and nothing
commits.

Copy-paste example — one document, one fact of each kind:

```json
{
  "documents": [{"doc_id": "d1", "version": "v1",
                 "text": "Ana Bel is 170 cm tall. She started on 2019-08-13 in Berlin. Active: yes."}],
  "facts": [
    {"fact_id": "f1", "subject": "Ana Bel", "subject_id": "emp:1", "relation": "height",     "kind": "number",  "value": "170", "unit": "cm",
     "doc_id": "d1", "version": "v1", "start": 11, "end": 14, "quote": "170"},
    {"fact_id": "f2", "subject": "Ana Bel", "subject_id": "emp:1", "relation": "start date", "kind": "date",    "value": "2019-08-13",
     "doc_id": "d1", "version": "v1", "start": 39, "end": 49, "quote": "2019-08-13"},
    {"fact_id": "f3", "subject": "Ana Bel", "subject_id": "emp:1", "relation": "office",     "kind": "text",    "value": "Berlin",
     "doc_id": "d1", "version": "v1", "start": 53, "end": 59, "quote": "Berlin"},
    {"fact_id": "f4", "subject": "Ana Bel", "subject_id": "emp:1", "relation": "active",     "kind": "boolean", "value": true,
     "doc_id": "d1", "version": "v1", "start": 69, "end": 72, "quote": "yes"}
  ]
}
```

Success: `{"namespace":"demo","committed":{"from_rev":1,"to_rev":5},"records_indexed":5, ...}`.

Document fields: `doc_id` (string), `version` (**a string** — `"version": 1`
is refused with `invalid type: integer, expected a string`), `text` (the exact
Unicode text the facts quote from).

Fact fields, every one required unless marked optional:

| field | rule (the refusal text is the store's own) |
|---|---|
| `fact_id` | non-empty string, unique in the namespace; a second write of the same id is `Fact identity cannot be overwritten` (correct a fact through `_world` `edits`, below) |
| `subject`, `relation` | the key `_lookup` and the model match on — write them the way a question would name them (`"Ana Bel"`, `"start date"`) |
| `subject_id` | optional for lookups, **required for counting**: one stable id per subject (`"emp:1"`), the same on every fact about that subject; a count over subjects that lack it is `INCOMPLETE` → `UNKNOWN` |
| `scope` | optional, a non-empty string; `"default"` when absent. With `subject` and `relation` it makes the fact's key: two facts disagree (`CONFLICT`) only when the whole key matches, an edit can supersede only a fact of the same key (else `Supersession cannot retract a different fact key`), and `_lookup` reads one scope (its `scope`, default `"default"`). `_ask` takes no scope: a question over facts that differ only in scope is answered from one of them, not as a `CONFLICT`. An empty string is `Fact identifiers and writer version must be nonempty`. The evidence of an answer and `GET .../{fact_id}` show it |
| `kind` | exactly one of `text`, `date`, `number`, `boolean`; anything else (`string`, `int`, `entity`, `bool`, …) is `Unsupported value kind` |
| `value` | `text` / `number`: a non-empty **string** (`"170"`, not `170`); `date`: `YYYY-MM-DD` exactly (else `Dates must have exact YYYY-MM-DD precision`); `boolean`: JSON `true` / `false` |
| `unit` | optional, `number` only (`"cm"`); a `boolean` fact takes no unit (`Boolean requires a bool and no unit`) |
| `doc_id`, `version` | the source document — in this batch or already committed; else `Fact must reference an available source version` |
| `start`, `end`, `quote` | a half-open code-point span into that document's `text`; `quote` must equal `text[start:end]` byte-for-byte, else `Quote does not equal the referenced source span` |

A missing field is refused by name (`world: missing field \`fact_id\``). Facts
that are not quotes of a stored document cannot be written: put the sentence in
a document first, then quote it.

`_world` additionally takes `base_documents` / `base_facts` and an `edits` array
(`{"op": "correct", "doc": {...}, "fact": {...}, "supersedes": "<fact_id>"}`, where
the new fact has the superseded one's `subject`, `relation` and `scope`, or
`{"op": "withdraw_document", "doc_id, "version"}`). A commit returns the new
revision (`committed.to_rev`); `GET /_facts/{ns}` reports `revision` and
`published_rev`. A batch over the node's configured
`limits.max_actions_per_bulk` (server config, 50,000 by default; not reported by
`GET /_facts`) is refused before any write (`413 facts_batch_too_large`).

## Asking: `POST /_facts/{ns}/_ask`

Request body:

| field | required | notes |
|---|---|---|
| `question` | yes | at most 4096 bytes |
| `revision` | no | ask at a committed revision — see "Revision and phase" below |
| `item_id` | no | at most 256 bytes; **salts manifest order only, it does not select a point in history** |
| `linker` | no | one of: `casefold_v3` (Query-1; Query-1.5 accepts it and reads every fact, so it does not apply) |
| `manifest` | no | one of: `relation_aware`, `reference` (Query-1; accepted and not applied by Query-1.5) |
| `verify` | no | one of: `served` (default), `bindings`, `bindings_path`, `bindings_all`, `decline_v2`; under Query-1.5 the name is echoed in `verify.option` and the bundle's rule decides what is served |
| `explain` | no | include extra per-step detail (Query-1.5: one record per decision, and the decline's inputs) |
| `wait_for_ms` | no | how long to wait for a projection that is rebuilding |
| `timeout_ms` | no | this request's deadline; it can only shorten the node's |

### The response, and the raw -> verified split

The answer carries two layers. **Read the `final_*` fields.** The plain
`status` / `answer` / `evidence_ids` are the *unchecked* program's output and are
not to be relied on.

```jsonc
{
  "model": "...", "linker": "casefold_v3", "question": "...", "item_id": null,

  // RAW — the program the model wrote and what it computed, unchecked:
  "status": "ANSWER",                 // ANSWER | UNKNOWN | CONFLICT | UNSUPPORTED
  "answer": "...",
  "evidence_ids": ["f1"],
  "program": [["LOOKUP", 0]],         // stack-v5: [op, pointer, "in"|null]
  "trace": [{"step": 0, "op": "LOOKUP", "pointer": 0, "fact_id": "f1",
             "result": "...", "illegal": false, "inverse": false}],

  // VERIFIED — what the node will stand behind:
  "final_status": "ANSWER",           // ANSWER | CONFLICT | UNKNOWN | UNSUPPORTED
  "final_answer": "...",
  "final_evidence_ids": ["f1"],

  "verify": {"applies": true, "veto": false, "reason": "", "rule": "..."},
  "path": "facts",                    // which side answered: "facts" or "counting"

  // present only under the default verify rule (decline_v2):
  "reason_code": null,
  "decline": {"policy": "decline_v2", "stage": "P3+D2+D2b", "accepted": true,
              "reason_code": null, "policy_code": null, "detail": null,
              "final_status": "ANSWER", "final_answer": "...",
              "final_evidence_ids": ["f1"]},

  "timings_us": {"link": 0.0, "manifest": 0.0, "model": 0.0, "executor": 0.0,
                 "verify": 0.0, "total": 0.0},
  "latency_ms": 0.0, "namespace": "...", "handler_ms": 0.0
}
```

- **`status` / `answer` / `evidence_ids`** — the raw program, before any check.
- **`final_status` / `final_answer` / `final_evidence_ids`** — after the verify
  rule and, on a counting question, after partner agreement. This is the answer.
- **`verify`** — `served` (default; the `verify_v5` rule) runs *after* the
  episode, so it changes no decision, program, or raw answer: only `verify`,
  `final_status`, and `final_answer`. A veto turns a raw `ANSWER` into a
  `final_status` of `UNKNOWN`.
- **`decline`** (default rule `decline_v2`) — the calibrated accept/decline
  decision. `accepted: false` sets `final_status` to a decline (`UNSUPPORTED`,
  or `UNKNOWN`/`CONFLICT` passed through with its reason; a *counting* question's
  decline is always `UNSUPPORTED`). A repair, when one happened, is logged under
  `decline.repair` (`D2R_REPAIRED`) with the program and answer it replaced.
- A raw `UNKNOWN` / `CONFLICT` is a **factual** outcome, not an error. Every
  operational problem is an HTTP error instead (below).

### Query-1.5 responses

With a Query-1.5 role (the rc.106 bundle; `model.info.model_kind` is `"query15"`)
the request is the same and the response keeps the fields above. What differs
(checked with the rc.106 bundle):

- **What is served.** Three copies of the model answer and vote; the bundle's
  rule then decides. Under `q15_decline_v1` an `ANSWER` is served when the trained
  decline's score `s` reaches `tau`; otherwise `final_status` is `UNKNOWN`,
  `final_answer` null, `final_evidence_ids` `[]` and `reason_code` `DECLINED`.
  When no two copies agree on an answer (or a `CONFLICT`) and none said `UNKNOWN`,
  the answer is `UNKNOWN` with `reason_code` `NO_AGREEMENT`. Under both Query-1.5
  rules a raw `UNKNOWN` or `CONFLICT` is served as itself with no answer, no
  citations and `reason_code` `RAW_UNKNOWN` / `RAW_CONFLICT`, as Query-1 serves
  them; under `q15_raw` an `ANSWER` is served as the program computed it.
  `status`, `answer` and `evidence_ids` are always the program's own.
- **`decline`** keeps the shape of Query-1's decline object and adds the score:

  | field | meaning |
  |---|---|
  | `policy`, `stage` | `q15_decline_v1`, `trained head` |
  | `accepted` | true when the answer is served |
  | `p`, `s` | the score compared with `tau` |
  | `p_head` | the trained decline's estimate that the program's answer is right |
  | `p_role`, `role_logit` | a second check for comparison programs; null when the bundle's `mode` does not use it (the rc.106 bundle's `mode` is `head`) |
  | `tau`, `mode`, `version` | the threshold (0.31299301981925964 in the rc.106 bundle), how the score is formed, and the decline's version |
  | `reason_code`, `policy_code`, `detail` | why it was declined (`DECLINED`, `NO_AGREEMENT`, `RAW_UNKNOWN`, `RAW_CONFLICT`), or null; `detail` states the comparison with `tau` |
  | `raw_status`, `raw_answer`, `raw_evidence_ids` | the program's own result before the decline |
  | `final_status`, `final_answer`, `final_evidence_ids` | as at the top level |

  With `explain: true` it also carries the inputs the decline read (`features`,
  and `plan` / `comparison` when they apply). Query-1's repairs
  (`decline.repair`, `D2R_REPAIRED`) are not part of Query-1.5.
- **`ensemble`**: every copy's `seed`, `status`, `answer`, `evidence_ids`,
  `program` (as text, `"LOOKUP -> Ana Bel | height | 170 cm"`) and `decisions`;
  then `n_agree` (how many copies gave the served answer; 0 without agreement),
  `n_same_program`, `group` (the agreeing seeds) and `from` (the copy whose
  evidence and program are served). `timings_us.model` adds up the copies.
- **`program`**: a `LOOKUP` pointer is a position in the namespace's entry table
  (forward entries in fact-id order, then the inverse entries of text-valued
  facts, marked `"in"`), not a position in a candidate listing; a `CHAIN` pointer
  is a slot of the hop listing, as before. `trace[].fact_id` names the record
  either way.
- **`query15`**: `entries` (the entry table's size), `table` (`"cached"` when the
  snapshot's table was already built), `table_ms`, `table_kb` and `lines_read`.
  The table of a snapshot is built on the first ask after a write or a restart
  and kept for up to 32 snapshots and 128 MiB (`XERJ_Q15_TABLE_CACHE`,
  `XERJ_Q15_TABLE_CACHE_MB`); on a large namespace that first ask is slow
  ([XERJ_QUERY_1_5.md](./XERJ_QUERY_1_5.md#what-it-does-not-do)).
- **`linker`** reads `none` and **`question_used`** is the question as asked;
  `linker` and `manifest` in the request do not apply. A `verify` name in the
  request is echoed in `verify.option`, and `verify.rule` names the bundle's rule.
- **`explain: true`** adds `explain`, one record per decision (`t`, `op`,
  `op_probs`, `pointer`, `top`, `read`, `result`, ...), in place of Query-1's
  per-step detail.

### The counting cascade

When the question routes to counting, the answer is served only if **all** of
these hold; otherwise the fact path answers under `decline_v2` and `path` is
`"facts"`:

1. the question **routed** to counting (`router_v3`);
2. its **hard checks** passed (`guard_v3`);
3. the served counting model reported `status: "ANSWER"` with a non-empty
   `program_sha256`;
4. under counting signal `A` (the rc.101 bundle), **only then** the partner model
   runs, and the answer is served iff it produced the **same program hash**. Under
   signal `H` (the rc.102-rc.106 bundles) the partner model does not run and
   `partner_agreement` is `null`.

**What this means for facts you wrote yourself.** Counting engages only on facts that carry **`subject_id`**: a plain "how many
<subjects> have <relation> <value>" compiles to a distinct count over
`subject_id`, and one counted subject without an id makes the result
`INCOMPLETE`, which the node reports as `final_status: "UNKNOWN"` with
`path: "facts"` (never a guess). Give every subject one stable id and put it on
every fact about that subject. The scope on rc.101 is set counts (optionally
"how many distinct <field>"); sums, totals and numeric thresholds ("more than
20 devices") are declined (`FIELD_UNUSED` / `NO_PROGRAM`) and answer `UNKNOWN`.
Why a count was not served is in `counting.status` and `counting.notes.declines`
of the `path: "facts"` response.

**What a count is, and what it is not.** A counting answer tallies the members
of the matched set: the program binds the value ("Berlin"), finds the subjects
holding that relation, counts the distinct `subject_id`s and returns the integer.
It cites no records — `final_evidence_ids` is `[]` on every counting answer by
design; `counting.program_sha256` names the program that ran, and the program
itself is not in the response. **The noun in your question is not checked
against the store.** "How many devices do the Berlin offices have in total?",
asked of a namespace that holds `office = Berlin` facts for three people and no
`devices` relation, is served as `path: "counting"`, `final_answer: 3`,
`partner_agreement: true` — a verified count of people, not of devices
(measured on rc.101; the same program sha as "How many people have office
Berlin?"). The verifier declines a named relation only when that relation
exists in the store (`FIELD_UNUSED`); a noun the store has never seen matches
nothing and passes. Sums and totals are not in the op-set. Ask set-count
questions whose noun is the member type ("how many people have office Berlin"),
and do not read a count as a quantity.

A count that is served, end to end (three people, two in Berlin):

```sh
curl -s localhost:9200/_facts/team/_bulk -H 'content-type: application/json' -d '{
 "documents":[{"doc_id":"d0","version":"v1","text":"Record Ana Bel.\noffice -> Berlin"},
              {"doc_id":"d1","version":"v1","text":"Record Bo Chen.\noffice -> Berlin"},
              {"doc_id":"d2","version":"v1","text":"Record Di Eve.\noffice -> Munich"}],
 "facts":[{"fact_id":"f0","subject":"Ana Bel","subject_id":"emp:0","relation":"office","kind":"text","value":"Berlin","doc_id":"d0","version":"v1","start":26,"end":32,"quote":"Berlin"},
          {"fact_id":"f1","subject":"Bo Chen","subject_id":"emp:1","relation":"office","kind":"text","value":"Berlin","doc_id":"d1","version":"v1","start":26,"end":32,"quote":"Berlin"},
          {"fact_id":"f2","subject":"Di Eve","subject_id":"emp:2","relation":"office","kind":"text","value":"Munich","doc_id":"d2","version":"v1","start":25,"end":31,"quote":"Munich"}]}'
curl -s localhost:9200/_facts/team/_ask -H 'content-type: application/json' \
  -d '{"question":"How many people have office Berlin?"}' | jq '{path, final_status, final_answer, agree: .counting.partner_agreement}'
# -> {"path": "counting", "final_status": "ANSWER", "final_answer": 2, "agree": null}
#    (the rc.106 bundle; the rc.101 bundle, signal A, answered "agree": true)
```

Without the three `subject_id` fields the same request answers
`{"path": "facts", "final_status": "UNKNOWN"}` with
`counting.status: "INCOMPLETE"` (measured on rc.101, and with the rc.106 bundle).

The response carries a counting block recording `routed`, `hard_ok`, `status`,
`program_sha256`, `partner_agreement` (true / false / null when the partner did
not run), and `notes`. Under signal `A` a failed partner counts as no agreement —
nothing is served from a single model — and `partner_agreement` tells you whether
two independently-seeded models wrote the same program for this count. Under
signal `H` a count is served on its hard checks, and `partner_agreement` is
`null`.

### Revision and phase — a serving-contract note

The engine **does not resolve a point in history from `item_id`.** `item_id`
only salts manifest ordering. To read a namespace as it was *before* an edit, you
must pass the committed `revision` on `_ask` (and on `_lookup` and
`GET .../{fact_id}`). Asking without a `revision` answers at the head.

Worked shape: write a fact `f1` (`170 cm`), then a `correct` edit superseding it
with `f2` (`171 cm`) at revision `R`. At the head, `f1` reads `visible: false`
and an `_ask` returns `171`. `GET /_facts/{ns}/f1?revision=<R-1>` still reads
`170`, and `_ask` with `"revision": <R-1>` answers `170`. A historical ("before")
question that is asked at the head will be answered from post-edit state — that
is correct behaviour, not a defect: name the revision.

## `GET /_facts` and `GET /_facts/{ns}`

`GET /_facts` answers (rc.101, measured; the shape is the same on rc.106):

```json
{"namespaces": [...], "loaded": [...], "max_resident_namespaces": N, "evictions": N,
 "model": {"state": "loaded", "info": {...}, "counting": {"state": "ready"}},
 "ask_limits": {"max_concurrent": null, "running": null, "max_queued": null,
                "waiting": null, "deadline_ms": null, "config_error": null}}
```

Namespaces listed are the ones the caller may read (one it cannot read is simply
not listed, so the list reveals nothing a 403 would not), each `ready`
(projection in memory) or `cold` (rebuilt on first access).

`model.state` is `not_configured` (no model directory), `not_loaded`, `loaded`,
or `unavailable` (the model directory is missing or failed a load check;
`model.error` names the file, the response is still HTTP 200, and `_ask`
answers `503 MODEL_UNAVAILABLE` until the node restarts with a working
`--facts-model-dir`).
With `--facts-model-dir` the node starts loading the model in the background at
boot (`XERJ_FACTS_PRELOAD`, on by default), so the first status calls say
`not_loaded`: measured 3.5 s from boot to `loaded` on a laptop-class x86_64 with
the rc.101 bundle.
Poll while the state is `not_loaded`, and stop on anything else: `unavailable`
never becomes `loaded`. The loop in
[MODEL_QUICKSTART.md](./MODEL_QUICKSTART.md) does this. Wait for `loaded`
before timing anything. `XERJ_FACTS_PRELOAD=0` skips the
preload: the state stays `not_loaded` until the first `_ask`, which then pays
the load (3.4 s measured with the rc.101 bundle) and answers; later asks run at the
usual latency.
`model.counting.state` is `ready` when the bundle carries a healthy counting
role; a plain facts export reports `COUNTING_OFF`. `model.info.model_kind` is
`"query15"` for a Query-1.5 role and null for Query-1; a Query-1.5 role also
reports its `ensemble` members and its `decline` (`format`, `version`, `mode`,
`tau`).

`ask_limits` mirrors the admission bounds (null = unbounded). The write-batch cap
`limits.max_actions_per_bulk` is server configuration and is not reported here.

`GET /_facts/{ns}` reports `revision`, `published_rev`, `epochs`, `records`,
`documents`, `visible_at_head` and `cleanup_pending`; `?fingerprint=true` adds a
content fingerprint.

## Errors — every operational problem is an HTTP error, never a factual UNKNOWN

| status | code | meaning |
|---|---|---|
| 404 | `xerj_query_not_enabled` | the node was started without `--facts-model-dir` (every `/_facts` path; start the server with the flag) |
| 503 | `MODEL_UNAVAILABLE` | no usable model directory (`retryable: false` until the node restarts) |
| 503 | `ENRICHMENT_PENDING` | the namespace's projection is rebuilding; `retryable: true` + `Retry-After`, the retry finds it |
| 503 | `NAMESPACE_RECOVERING` | a cleanup the engine refused, or residue past the committed head; look at the namespace |
| 503 | `COMMIT_OUTCOME_UNKNOWN` | an epoch write failed mid-commit |
| 503 | `FACTS_CONFIG_INVALID` | the node's `_ask` limits could not be read |
| 504 | `ASK_DEADLINE` | no answer within the deadline (`stage` is `queue` or the compiler); nothing was answered |
| 429 | `ASK_QUEUE_FULL` | every ask slot busy and the wait line is full; nothing ran, retry later |
| 409 | `REVISION_NOT_COMMITTED` | asked at a revision that is not committed |
| 403 | — | this key cannot read the namespace |
| 501 | `FACTS_CLUSTER_UNSUPPORTED` | `/_facts` is single-node only; `cluster.enabled = true` refuses every route |
| 400 | `facts_bad_request` | question too long, unknown `linker`/`manifest`/`verify`, malformed body |
| 400 | `facts_contract_error` | a write batch the store refused (with the store's own message); nothing committed |
| 413 | `facts_batch_too_large` | more entries than `limits.max_actions_per_bulk`; nothing written |
| 404 | `index_not_found_exception` | `no facts namespace [x]`: `_ask` / `_lookup` on a namespace nothing was ever written to |

**Two different `_ask` routes.** `POST /_facts/{ns}/_ask` is this API: a question
over facts, answered by the facts model (XERJ Query-1.5 with the rc.106 bundle). `POST /_ask` (no `/_facts`) is the
rule-based query planner for `_search` (`{index, prompt}` in, a validated query
DSL out); a free-text question sent there answers `422 unresolved_phrase`
naming the phrase it could not ground. If you see `unresolved_phrase`, you called
the planner, not the facts model.

The admission bounds (`XERJ_FACTS_MAX_CONCURRENT_ASKS`,
`XERJ_FACTS_MAX_QUEUED_ASKS`, `XERJ_FACTS_ASK_DEADLINE_MS`) are all off unless
configured.

## Over MCP

`xerj_facts_ask` is a thin, read-only MCP proxy of `POST /_facts/{ns}/_ask`. It
carries the question and the optional fields and hands back the engine's response
verbatim — same contract as the HTTP call, so anything you can do here you can do
over MCP, and vice versa. `xerj mcp` lists the tool only when the node it proxies
answers `GET /_facts` (that is, a node started with `--facts-model-dir`); on a
default node the tool list is the published schema, without it.
`XERJ_MCP_FACTS=on|off` on the `xerj mcp` process decides instead of probing. A
client that calls the tool by name on a default node gets the node's
`404 xerj_query_not_enabled` back as the tool error.
