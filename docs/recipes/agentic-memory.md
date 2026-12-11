# Give an AI agent long-term memory with XERJ

**Use case:** your agent learns things during a session — user preferences, project
facts, decisions — and needs to *remember* them on a later turn to answer well.
The usual answer is to bolt a separate vector database next to your search stack.
XERJ folds that job into the engine you already run: a namespaced, offline
**agent-memory API** (`/_memory/{ns}`) that stores text + an embedding + metadata
and recalls the most relevant memories by **vector similarity** or **plain text**,
with metadata filtering, forgetting, and query-level namespace isolation — a
recall in one namespace never reads another's index. What that does and does not
guarantee *between callers* is a trust boundary, stated in
[Isolation](#isolation-what-a-namespace-does-and-does-not-guarantee) below.

This recipe builds a tiny simulated coding-assistant agent (no LLM required) that:

1. **stores** what it learns as memories (`POST /_memory/{ns}`),
2. **recalls** the right memory to answer a new question — semantically (kNN) and
   lexically (BM25),
3. does a **metadata-filtered** recall ("only surface team *preferences*"),
4. **forgets** a memory that is no longer true, and
5. proves **query-level namespace isolation**: a recall issued in namespace `B`
   never reads namespace `A`'s backing index.

Everything below was run end-to-end against a live XERJ. No pip installs — the
example is Python 3 stdlib only.

---

## Why this replaces a bolt-on vector DB

A memory namespace is just a reserved XERJ index (`.xerj-memory-{ns}`) under the
hood, so recall reuses the same `dense_vector`/HNSW kNN, BM25, and metadata-filter
paths that serve the rest of the engine. That means:

- **One system to run and back up.** No second datastore, no sync job keeping a
  vector index consistent with your source of truth.
- **kNN *and* BM25 in the same store.** Recall by embedding similarity, by keyword,
  or filter both by metadata — no glue code.
- **Namespaces are separate physical indices.** Each agent (or tenant, or user)
  gets its own backing index; a recall in namespace `A` literally cannot read
  namespace `B`'s index. That is query-level isolation — it becomes privacy
  between *callers* only with auth on and per-agent scoped keys; see
  [Isolation](#isolation-what-a-namespace-does-and-does-not-guarantee).
- **Offline and zero-config.** You supply the vectors (from your own model); XERJ
  never phones out to embed.

## Isolation: what a namespace does and does not guarantee

A namespace is a reserved index — `.xerj-memory-{ns}` — and the isolation lives
there, at the query level. Two different promises are easy to confuse here:

- **Always true, by construction:** a recall in namespace `A` touches only the
  `.xerj-memory-A` index. There is no query you can write in one namespace that
  reads another's data.
- **Not automatic:** nothing stops *another caller* from naming namespace `A`
  themselves. On the `--insecure` node this recipe boots, every caller is a
  superuser — anyone who can reach the port can list, recall and delete every
  namespace. The same is true for any client holding the admin key, and for a
  scoped key granted `names: ["*"]`, which deliberately reaches the reserved
  namespace.

Privacy between callers exists only on an auth-enabled node where each agent
holds its own scoped API key (`POST /_security/api_key`, role names limited to
`.xerj-memory-{ns}`): a namespace is exactly as private as the scoped key that
can reach it. The enforcement details are in
[`docs/SECURITY_MODEL.md`](../SECURITY_MODEL.md) (§ "The reserved
`.xerj-memory-*` namespace"), and the operator-facing walkthrough is
[private agent-memory namespaces](https://xerj.org/answers/private-agent-memory-namespaces).

---

## The memory API, in four calls

| Verb + path | What it does | Body / result |
|---|---|---|
| `POST /_memory/{ns}` | store a memory | `{text, vector?, metadata?, id?, valid_from?, valid_to?}` → `{id, namespace, created}` |
| `POST /_memory/{ns}/_recall` | recall top-k | `{vector? \| query?, semantic?, hybrid?, fusion?, k?, filter?, recency_weight?, as_of?}` → `{hits:[{id,text,metadata,score}]}` |
| `GET /_memory/{ns}` | list recent (bounded) | → `{count, entries:[…]}` |
| `DELETE /_memory/{ns}/{id}` | forget one | → `{id, forgotten}` |
| `DELETE /_memory/{ns}` | drop the namespace | → `{namespace, dropped}` |

`_recall` picks the path from the body: a `vector` runs kNN; `semantic: true`
embeds `query` on the server and runs kNN; otherwise `query` runs BM25 over the
text. `hybrid: true` runs the BM25 and the server-side semantic leg over the same
`query` and fuses them by reciprocal rank (`fusion: "linear"` for a normalised
score sum) — the `hybrid` query type without leaving `/_memory`. It is off by
default, and `vector` or `semantic: true` beside it is a 400.
`filter` is a normal ES query clause applied as a `bool` filter, so it narrows
without affecting the score. Recall of an unknown namespace returns `{"hits": []}` —
that is how isolation stays clean.

### Storing a memory (raw wire)

```bash
curl -XPOST localhost:9200/_memory/agent-ada -H 'content-type: application/json' -d '{
  "text": "The team prefers Rust over Go for new backend services.",
  "vector": [0.12, 0.0, 0.34],
  "metadata": {"kind": "preference", "topic": "language"},
  "id": "demo-1"
}'
```
```json
{"created":true,"id":"demo-1","namespace":"agent-ada"}
```

### Recalling by vector, filtered to preferences (raw wire)

```bash
curl -XPOST localhost:9200/_memory/agent-ada/_recall -H 'content-type: application/json' -d '{
  "vector": [0.12, 0.0, 0.34],
  "k": 2,
  "filter": {"term": {"metadata.kind": "preference"}}
}'
```
```json
{"hits":[{"id":"demo-1",
          "metadata":{"kind":"preference","topic":"language"},
          "score":1.0,
          "text":"The team prefers Rust over Go for new backend services."}],
 "namespace":"agent-ada"}
```

Note `metadata.kind` filters straight out of the box — nested metadata subfields
are queryable with a normal `term` clause, no explicit mapping needed.

### What was true when the agent acted: as-of recall

A memory can carry a validity window, `valid_from` (inclusive) to `valid_to`
(exclusive). Send each bound as epoch-ms or RFC3339; the response always gives
epoch-ms. Two more timestamps are kept as well: `stored_at`, when this version
was written, and `recorded_at`, when the fact was first recorded. `_recall`
takes a top-level `as_of` (default: now) and returns only the memories valid at
that instant. A memory stored without bounds is valid at every instant, so a
namespace that never uses validity behaves exactly as before.

To retract a fact, store the same `id` again with `valid_to`. Bounds the
request leaves out are copied from the stored version, and `recorded_at` stays
the same. The fact is then still visible to any `as_of` before the retraction.

```bash
U=localhost:9200
curl -XPOST $U/_memory/agent-ops -H 'content-type: application/json' -d '{
  "id": "deploy-target", "text": "Production deploys go to the eu-west-1 cluster.",
  "valid_from": "2026-03-01T00:00:00Z"}'
curl -XPOST $U/_memory/agent-ops -H 'content-type: application/json' -d '{
  "id": "deploy-target-v2", "text": "Production deploys go to the eu-central-1 cluster.",
  "valid_from": "2026-09-15T00:00:00Z"}'
# retract the first fact on the day the second one starts
curl -XPOST $U/_memory/agent-ops -H 'content-type: application/json' -d '{
  "id": "deploy-target", "text": "Production deploys go to the eu-west-1 cluster.",
  "valid_to": "2026-09-15T00:00:00Z"}'

curl -XPOST $U/_memory/agent-ops/_recall -H 'content-type: application/json' -d '{
  "query": "where do production deploys go", "as_of": "2026-06-01T00:00:00Z"}'
```
```json
{"hits":[{"id":"deploy-target","text":"Production deploys go to the eu-west-1 cluster.",
          "metadata":null,"score":0.4005943,
          "valid_from":1772323200000,"valid_to":1789430400000,"recorded_at":1795227559672}],
 "namespace":"agent-ops","as_of":1780272000000}
```

The same recall with no `as_of` returns only `deploy-target-v2`. With
`"as_of": "2026-01-01T00:00:00Z"`, before either window opens, it returns
`{"hits": []}`. (Output above is from a run on a local node, 2026-11-20.)

`as_of` narrows every recall mode (`vector`, `semantic`, `hybrid`, BM25) and
combines with `filter`. It is also the default for `graph.as_of`. A bad value is
a 400, and so is a window whose `valid_to` is not later than its `valid_from`.
Writing or reading validity needs the same namespace privilege as any other
store or recall.

---

## The full agent

The script below is the whole example. The one thing to understand about it: it
carries a **tiny self-contained "embedder"** (deterministic hashed character
trigrams) so the demo needs no model download and cosine similarity is meaningful.

> **Honesty check.** That toy embedder is *lexical*, not neural: it rewards shared
> character n-grams (so `service`/`services`, `prefer`/`prefers` land near each
> other), but it does not know that "car" ≈ "automobile". For real semantic recall
> you pass vectors from your own model (OpenAI/Cohere/a local model) — the store and
> recall calls are byte-for-byte the same. XERJ's own `semantic_text` embedding
> depends on the memory index: from rc.106 a new one gets the built-in neural
> model when the node can load it, and an index built earlier, or on an offline
> node, stays lexical. The memory API also takes *your* vectors, so quality can
> be your choice.

```python
#!/usr/bin/env python3
"""Long-term memory for an AI agent, backed by XERJ's /_memory API."""

import os
import json
import math
import re
import urllib.request
from urllib.error import HTTPError

# Server URL: read XERJ_URL (or the legacy BASE alias); default to the stock
# XERJ port 9200. No un-overridable hardcoded port -- point this at any node.
BASE = os.environ.get("XERJ_URL") or os.environ.get("BASE") or "http://localhost:9200"
DIM = 96  # embedding dimensionality for the toy hashing embedder


# Tiny self-contained "embedder": deterministic hashed character trigrams.
# NOT neural -- real synonymy needs real embeddings. In production you pass
# vectors from your own model; XERJ stores and kNN-searches them the same way.
def embed(text: str) -> list[float]:
    s = " " + re.sub(r"[^a-z0-9]+", " ", text.lower()) + " "
    vec = [0.0] * DIM
    for i in range(len(s) - 2):
        h = 0
        for ch in s[i:i + 3]:  # hash each character trigram into a bucket
            h = (h * 131 + ord(ch)) & 0xFFFFFFFF
        vec[h % DIM] += 1.0
    norm = math.sqrt(sum(v * v for v in vec)) or 1.0
    return [round(v / norm, 6) for v in vec]


def _req(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(BASE + path, data=data, method=method,
                                 headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req) as r:
            return json.loads(r.read() or b"{}")
    except HTTPError as e:
        return json.loads(e.read() or b"{}")


def remember(ns, text, metadata, mem_id):
    return _req("POST", f"/_memory/{ns}",
                {"text": text, "vector": embed(text), "metadata": metadata, "id": mem_id})

def recall_vec(ns, query, k=3, filt=None):          # semantic (kNN)
    body = {"vector": embed(query), "k": k}
    if filt:
        body["filter"] = filt
    return _req("POST", f"/_memory/{ns}/_recall", body)["hits"]

def recall_text(ns, query, k=3):                    # lexical (BM25)
    return _req("POST", f"/_memory/{ns}/_recall", {"query": query, "k": k})["hits"]

def forget(ns, mem_id):
    return _req("DELETE", f"/_memory/{ns}/{mem_id}")

def drop(ns):
    return _req("DELETE", f"/_memory/{ns}")

def show(label, hits):
    print(f"\n{label}")
    for h in hits:
        kind = (h.get("metadata") or {}).get("kind", "-")
        print(f"  [{h['score']:.3f}] ({kind:10}) {h['text']}")


# Quantified recall quality: probe questions each labeled with the one memory
# that answers them, scored by recall@1 / recall@3 -- MEASURED, not eyeballed.
PROBES = [
    ("What language should we choose for a new backend service?", "ada-1"),
    ("Which region is production deployed in?",                   "ada-2"),
    ("Are we using tabs or spaces, and what line width?",         "ada-3"),
    ("Which service owns the Postgres ledger database?",          "ada-4"),
    ("What has to pass in CI before a deploy?",                   "ada-5"),
    ("What do we use for tracing?",                               "ada-6"),
]

def evaluate_recall(ns, recall_fn):
    at1 = at3 = 0
    for question, want in PROBES:
        ids = [h["id"] for h in recall_fn(ns, question, k=3)]
        at1 += ids[:1] == [want]
        at3 += want in ids[:3]
    n = len(PROBES)
    return at1 / n, at3 / n


def main():
    ADA, BILLING = "agent-ada", "agent-billing"
    drop(ADA); drop(BILLING)  # clean slate for a repeatable demo

    print("== Storing what the agent learned this session ==")
    facts = [
        ("The team prefers Rust over Go for new backend services.",
         {"kind": "preference", "topic": "language"}),
        ("Production runs on AWS in us-east-1; staging is us-west-2.",
         {"kind": "fact", "topic": "infra"}),
        ("The team prefers tabs over spaces and a 100-column line limit.",
         {"kind": "preference", "topic": "style"}),
        ("The payments service owns the Postgres 'ledger' database.",
         {"kind": "fact", "topic": "ownership"}),
        ("Deploys are gated on the full integration suite passing in CI.",
         {"kind": "fact", "topic": "process"}),
        ("The team prefers OpenTelemetry for tracing, not vendor SDKs.",
         {"kind": "preference", "topic": "observability"}),
    ]
    for i, (text, md) in enumerate(facts, 1):
        r = remember(ADA, text, md, f"ada-{i}")
        print(f"  stored {r['id']:8} created={r['created']}")

    remember(BILLING, "Invoices over $10k require CFO approval.", {"kind": "policy"}, "bill-1")

    q1 = "What programming language should I use for a new backend service?"
    show(f'== Semantic recall for: "{q1}"', recall_vec(ADA, q1, k=3))

    q2 = "Which region is production deployed in?"
    show(f'== Lexical (BM25) recall for: "{q2}"', recall_text(ADA, q2, k=3))

    q3 = "How should I set up the new service?"
    show(f'== Preference-only recall for: "{q3}"',
         recall_vec(ADA, q3, k=5, filt={"term": {"metadata.kind": "preference"}}))

    # Measured recall quality (all 6 memories still present, before the forget).
    v1, v3 = evaluate_recall(ADA, recall_vec)   # semantic (kNN over the vectors)
    b1, b3 = evaluate_recall(ADA, recall_text)  # lexical  (BM25 over the text)
    n = len(PROBES)
    print(f"\n== Recall quality over {n} labeled probe questions ==")
    print(f"  semantic (kNN):  recall@1 = {v1*100:5.1f}%  ({round(v1*n)}/{n})"
          f"   recall@3 = {v3*100:5.1f}%  ({round(v3*n)}/{n})")
    print(f"  lexical  (BM25): recall@1 = {b1*100:5.1f}%  ({round(b1*n)}/{n})"
          f"   recall@3 = {b3*100:5.1f}%  ({round(b3*n)}/{n})")

    print("\n== Namespace isolation ==")
    leak = recall_vec(BILLING, q1, k=3)
    billing_texts = [h["text"] for h in leak]
    print(f"  agent-billing recall for a coding question -> {billing_texts}")
    assert all("Rust" not in t and "AWS" not in t for t in billing_texts)
    print("  OK: agent-billing only ever sees its own namespace.")

    print("\n== Forgetting a memory that is no longer true ==")
    show("  before forget:", recall_vec(ADA, "what do we use for tracing", k=3))
    print("  forget ->", forget(ADA, "ada-6"))
    after = recall_vec(ADA, "what do we use for tracing", k=3)
    show("  after forget:", after)
    assert all(h["id"] != "ada-6" for h in after)
    print("  OK: the retracted memory is gone.")

    # Correctness checks so a green run really means it worked.
    assert "Rust" in recall_vec(ADA, q1, k=1)[0]["text"]
    assert "us-east-1" in recall_text(ADA, q2, k=1)[0]["text"]
    prefs = recall_vec(ADA, q3, k=5, filt={"term": {"metadata.kind": "preference"}})
    assert prefs and all((h["metadata"] or {}).get("kind") == "preference" for h in prefs)
    print("\nAll assertions passed.")


if __name__ == "__main__":
    main()
```

---

## Reproduce it yourself

Start XERJ (single node, `--insecure` — no TLS, no auth, every caller a superuser, so
this demo is for a dev machine) on its default port and run the script.
Nothing to install — the client is Python 3 **stdlib only**.

```bash
# 1. boot XERJ on the default port 9200
./engine/target/release/xerj --insecure --data-dir /tmp/xerj-mem &

# 2. run the agent (defaults to http://localhost:9200)
python3 docs/examples/agentic-memory/agent_memory.py

# Point it at a different node/port with XERJ_URL if you like:
#   XERJ_URL=http://localhost:9481 python3 docs/examples/agentic-memory/agent_memory.py
```

**What a customer should see.** The client exits `0` and prints `All assertions
passed.`. The recall-quality line is the headline number, and it is
**deterministic** — the toy embedder and BM25 are fixed functions of this
corpus, so the values below reproduce exactly, run to run:

- **Semantic (kNN):** recall@1 = **83.3% (5/6)**, recall@3 = **100% (6/6)**
- **Lexical (BM25):** recall@1 = **100% (6/6)**, recall@3 = **100% (6/6)**

The single semantic recall@1 miss is honest and instructive: on *"Which region
is production deployed in?"* the toy trigram embedder scores *"**Deploys** are
gated on CI…"* (0.790) a hair above the correct *"**Production** runs on AWS…"*
(0.780) — shared `deploy`/`Deploys` character trigrams. The right memory is still
in the top 3, and **BM25 recalls it first (6/6)**, which is exactly why the recipe
offers both recall paths.

### Real output

```text
== Storing what the agent learned this session ==
  stored ada-1    created=True
  stored ada-2    created=True
  stored ada-3    created=True
  stored ada-4    created=True
  stored ada-5    created=True
  stored ada-6    created=True

== Semantic recall for: "What programming language should I use for a new backend service?"
  [0.779] (preference) The team prefers Rust over Go for new backend services.
  [0.741] (fact      ) The payments service owns the Postgres 'ledger' database.
  [0.731] (preference) The team prefers tabs over spaces and a 100-column line limit.

== Lexical (BM25) recall for: "Which region is production deployed in?"
  [3.746] (fact      ) Production runs on AWS in us-east-1; staging is us-west-2.
  [1.010] (fact      ) Deploys are gated on the full integration suite passing in CI.

== Preference-only recall for: "How should I set up the new service?"
  [0.765] (preference) The team prefers Rust over Go for new backend services.
  [0.692] (preference) The team prefers tabs over spaces and a 100-column line limit.
  [0.666] (preference) The team prefers OpenTelemetry for tracing, not vendor SDKs.

== Recall quality over 6 labeled probe questions ==
  semantic (kNN):  recall@1 =  83.3%  (5/6)   recall@3 = 100.0%  (6/6)
  lexical  (BM25): recall@1 = 100.0%  (6/6)   recall@3 = 100.0%  (6/6)

== Namespace isolation ==
  agent-billing recall for a coding question -> ['Invoices over $10k require CFO approval.']
  OK: agent-billing only ever sees its own namespace.

== Forgetting a memory that is no longer true ==

  before forget:
  [0.755] (preference) The team prefers OpenTelemetry for tracing, not vendor SDKs.
  [0.692] (fact      ) Production runs on AWS in us-east-1; staging is us-west-2.
  [0.683] (preference) The team prefers Rust over Go for new backend services.
  forget -> {'forgotten': True, 'id': 'ada-6', 'namespace': 'agent-ada'}

  after forget:
  [0.692] (fact      ) Production runs on AWS in us-east-1; staging is us-west-2.
  [0.683] (preference) The team prefers Rust over Go for new backend services.
  [0.661] (preference) The team prefers tabs over spaces and a 100-column line limit.
  OK: the retracted memory is gone.

All assertions passed.
```

Read the run top to bottom:

- **Semantic recall** put the Rust preference on top for a question that never
  says "Rust" or "prefer" — trigram overlap on *backend / service / new* pulled it
  up over unrelated facts.
- **BM25 recall** answered the region question exactly, no vectors involved.
- **Preference-only recall** returned three memories, *all* `kind:"preference"` —
  the `metadata.kind` filter did its job.
- **Recall quality** over the 6 labeled probes is measured, not asserted by hand:
  BM25 recall@1 = 6/6, semantic recall@1 = 5/6, both recall@3 = 6/6 — a real number
  this run computed and printed.
- **Isolation** held: `agent-billing`, asked a coding question, only saw its own
  single finance memory.
- **Forgetting** removed `ada-6` (the tracing preference); the follow-up recall no
  longer surfaces it.

---

## Notes, limits, and going to production

- **Bring your own embeddings.** The memory API stores whatever vector you pass and
  kNN-searches it with cosine similarity. Swap the toy `embed()` for a call to your
  model's embeddings endpoint and everything else is unchanged. Keep the vector
  dimension consistent within a namespace — the backing index's `dense_vector`
  field is sized from the first stored vector.
- **Vector *or* text.** A memory needs at least `text` or a `vector`. Text is always
  BM25-indexed; a vector additionally enables kNN recall. Recall with `vector` uses
  kNN; without it, `query` uses BM25.
- **Recency (opt-in).** Recall is pure relevance by default. Pass `recency_weight`
  in `[0, 1]` on `_recall` to blend recency: the engine over-fetches candidates and
  re-ranks by `(1 - w) * norm_relevance + w * norm_recency` (both min-max normalized
  across the candidate set), so `w = 1` surfaces the newest memory, `w = 0` is exactly
  the default relevance order. Verified: two same-vector memories tie on relevance;
  with `recency_weight: 1.0` the newer one is returned first. Useful when an agent's
  latest observation should win ties.
- **Isolation is structural at the query level, not a filter — and not a
  caller boundary by itself.** Namespaces are separate physical indices, so
  there is no query you can write in one namespace that reads another. Use one
  namespace per agent/tenant/user, and if those callers must not read each
  other, give each its own scoped API key on an auth-enabled node — see
  [Isolation](#isolation-what-a-namespace-does-and-does-not-guarantee).
- **`GET /_memory/{ns}`** lists up to 100 most-recent entries for debugging/audit;
  it is bounded and recent-first, not a full export.
- **Wire-compatible.** Because a namespace is a real index, you can inspect or
  operate on it with the standard ES-compatible surface if you ever need to — the
  memory API is a thin, honest adapter over the same machinery.

### Before you trust a recall number

The recall@1 and recall@3 above come from six hand-labelled probes. That is a
smoke test. Before you use a recall number to choose an embedder, a chunking
scheme or a recall path for your own agent, apply these field lessons. They
were contributed by Chunxiao Wang (Assay /
[nautilus-compass](https://github.com/chunxiaoxx/nautilus-compass)) in
[#1138](https://github.com/xerj-org/xerj/issues/1138), from a production
agent-memory system, and are written up with their measurements in
[Six eval scars from a production agent-memory system](https://xerj.org/blog/eval-scars-from-agent-memory).

- **Probe with situations, not questions.** An agent recalls from memory using
  its current state ("deploy failed again with 401"), not an information need
  ("how do 401s work?"). This recipe's probes are questions. Add probes taken
  from your own agent's transcripts.
- **Score on your own memories.** In their runs, slicing memories by topic
  instead of by token window moved recall@1 by double digits, a bigger effect
  than moving from dense-only to hybrid retrieval. Their own data also ranked
  two embedding models in the opposite order to their MTEB scores. Freeze a
  sample of your own memories and probes, and compare candidates on that
  sample.
- **If every probe scores zero, check the harness first.** A masking bug that
  drops the gold item from the candidate pool turns an eval into a constant
  zero, or a constant pass. In this recipe, the equivalent check is that each
  probe's expected id was stored in the namespace you recall from.
- **Small n needs a baseline and an interval.** With six probes, 5/6 against
  6/6 is a single probe. Report counts next to percentages. Compute what a
  trivial strategy scores, for example `recency_weight: 1.0` (always the
  newest memory). Below about 100 probes, give a confidence interval.
- **Compare recall paths on the same probes.** kNN against BM25 on one probe
  set is a paired comparison. Count the probes where the two disagree
  (McNemar) instead of comparing two percentages.
- **Freeze the criteria before the run.** Write down the metric, the
  threshold and the artifact that will prove each claim before you run
  anything. Criteria may tighten mid-run but must not loosen.

The same team donated a corpus of real multi-session agent trajectories, with
the failure turns kept, to the corpus hub as
[`agent-session-trajectories`](https://github.com/xerj-org/xerj/releases/tag/pack-agent-session-trajectories-2026-10-09).
It is a starting point for testing recall on agent history instead of
reference docs.
