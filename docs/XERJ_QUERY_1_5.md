# XERJ Query-1.5: the capabilities

> **Release binaries only, not in the public build.** `/_facts`, `--facts-model-dir`
> and the `xerj_facts_ask` MCP tool are in the published release binaries (rc.101
> and later; Query-1.5 from rc.106), which are built from a private tree that adds
> the proprietary model crates (`xerj-infer`, `xerj-serve`, `xerj-exec`). This
> repository's source does not contain them: a node built from `main` has no
> `/_facts` route, no `--facts-model-dir` flag and no `xerj_facts_ask` tool.
> Everything below describes the release binaries.

XERJ Query-1.5 is the facts model of the rc.106 model bundle. It takes the place
of [XERJ Query-1](./XERJ_QUERY_1.md) over the same `/_facts` API and the same facts:
it writes a small program over the facts you stored, the engine executes it, and the
answer carries the program, the facts it used and the span each one quotes. Three
things are new. It reads every fact in the namespace, three independently trained
copies answer each question and vote, and a trained decline decides which answers
are served. It does better than Query-1 on most of our tests and worse on some
(section 7 lists both). It is off by default; everything on this page applies to a
node started with `xerj --facts-model-dir <DIR>` and the rc.106 bundle, and every
request and response below was run with that bundle before it was written down.
Query-1 stays one download away (section 8). Setup:
[MODEL_QUICKSTART.md](./MODEL_QUICKSTART.md); the full contract:
[FACTS_API.md](./FACTS_API.md).

## 1. Prompt to program, as in Query-1

The model reads the question and emits a few program steps from the same set
Query-1 uses: `LOOKUP`, `CHAIN`, `LT/GT/EQ/NOT`, `PICK_LT/PICK_GT`, `RETURN`. It
never writes the answer itself; the answer is what the engine computes from the
stored facts the steps point at.

```sh
curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "Who is taller, Ana Bel or Bo Chen?"}' | jq '{final_status, final_answer, program, final_evidence_ids}'
# -> {"final_status": "ANSWER", "final_answer": "Bo Chen",
#     "program": [["LOOKUP",0,null],["LOOKUP",1,null],["PICK_GT",null,null],["RETURN",null,null]],
#     "final_evidence_ids": ["f1", "f2"]}
```

The `hr` namespace is written in section 5.

## 2. It reads every fact in the namespace

Query-1 reads a numbered listing of candidate facts that a linker picks for the
question. Query-1.5 reads every visible fact of the snapshot it answers at: each
fact forward, from subject to value, and each text-valued fact also backwards, from
value to subject. A `LOOKUP` pointer is a position in that entry table: the forward
entries in fact-id order, then the backward ones (marked `"in"`).

```sh
curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "How tall is Ana Bel?"}' | jq '{final_answer, program, final_evidence_ids}'
# -> {"final_answer": "170 cm", "program": [["LOOKUP",0,null],["RETURN",null,null]],
#     "final_evidence_ids": ["f1"]}

# a backward entry: the value names the subject (the team namespace of section 6)
curl -s localhost:9200/_facts/team/_ask -H 'content-type: application/json' \
  -d '{"question": "Who has office Munich?"}' | jq '{final_answer, program, final_evidence_ids}'
# -> {"final_answer": "Di Eve", "program": [["LOOKUP",5,"in"],["RETURN",null,null]],
#     "final_evidence_ids": ["f2"]}
```

The entry table of a snapshot is built on the first question after a write or a
restart, and kept for the next questions: up to 32 snapshots and 128 MiB of tables
(`XERJ_Q15_TABLE_CACHE`, `XERJ_Q15_TABLE_CACHE_MB`). The `query15` block of the
response says how many entries there were and whether the table was cached. On a
large namespace that first question is slow ("What it does not do", below). The
`linker` and `manifest` request fields are accepted and do not apply.

## 3. Three copies vote

Three independently trained copies of the model answer each question over the same
entry table. An answer, or a `CONFLICT`, that two or three of them give is served,
with the evidence and program of one of them. When no two agree on one, the first
copy that said `UNKNOWN` is served; when none did, the answer is `UNKNOWN` with
`reason_code: "NO_AGREEMENT"`. The `ensemble` block shows every copy:

```sh
curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "How tall is Ana Bel?"}' \
  | jq -c '.ensemble | {n_agree, from, members: [.members[] | {seed, status, answer}]}'
# -> {"n_agree":3,"from":"47","members":[{"seed":"47","status":"ANSWER","answer":"170 cm"},
#     {"seed":"29","status":"ANSWER","answer":"170 cm"},{"seed":"11","status":"ANSWER","answer":"170 cm"}]}
```

## 4. A trained decline decides what is served

After the vote, a trained decline scores the answer from the model's own signals
and serves it only when the score reaches the bundle's threshold (`tau`, 0.313 in
the rc.106 bundle). Below it, `final_status` is `UNKNOWN`, `final_answer` is null,
there are no citations, and `reason_code` is `DECLINED`. A raw `UNKNOWN` or
`CONFLICT` is served as it is, with no answer and no citations (`RAW_UNKNOWN`,
`RAW_CONFLICT`), as Query-1 serves them.

```sh
curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "How tall is Ana Bel?"}' | jq -c '.decline | {policy, accepted, tau, mode, version}'
# -> {"policy":"q15_decline_v1","accepted":true,"tau":0.31299301981925964,"mode":"head","version":"v1.1"}

# a fact that was never written
curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "What is Ana Bel'"'"'s salary?"}' | jq '{final_status, final_answer, reason: .reason_code}'
# -> {"final_status": "UNKNOWN", "final_answer": null, "reason": "RAW_UNKNOWN"}

# two heights for Bo Chen (182 cm and 175 cm), neither superseding the other
curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "How tall is Bo Chen?"}' | jq '{final_status, final_answer, final_evidence_ids}'
# -> {"final_status": "CONFLICT", "final_answer": null, "final_evidence_ids": []}
```

All three are HTTP 200: a factual outcome, not an error. Read `final_status` and
`final_answer`; the plain `status` / `answer` / `evidence_ids` are the program's own
result before the decline, which `decline.raw_*` repeats.

Compared with Query-1, on a real-user test (298 questions that three AI writers
wrote over 13 sources published 1-8 Dec 2026, after the model was frozen; judged
blind; served answers): 13 wrong answers against 47, 58 of 59 unanswerable
questions declined against 50 of 59, and 70 right outcomes against 60 (a right
outcome is a right answer, or a decline of an unanswerable question). The decline is
strict on this data: it held back 32 right answers to stop 44 wrong ones.

## 5. Facts are a versioned store you control, as before

Writes, edits, revisions and withdrawals are the store's, not the model's, and work
as they did under Query-1:

```sh
# write (revision 1 -> 4)
curl -s localhost:9200/_facts/hr/_bulk -H 'content-type: application/json' -d '{
  "documents": [{"doc_id": "d1", "version": "v1", "text": "Ana Bel is 170 cm tall."},
                {"doc_id": "d2", "version": "v1", "text": "Bo Chen is 182 cm tall."}],
  "facts": [{"fact_id": "f1", "subject": "Ana Bel", "subject_id": "emp:1", "relation": "height", "kind": "number",
             "value": "170", "unit": "cm", "doc_id": "d1", "version": "v1", "start": 11, "end": 14, "quote": "170"},
            {"fact_id": "f2", "subject": "Bo Chen", "subject_id": "emp:2", "relation": "height", "kind": "number",
             "value": "182", "unit": "cm", "doc_id": "d2", "version": "v1", "start": 11, "end": 14, "quote": "182"}]
}' | jq '.committed'
# -> {"from_rev": 1, "to_rev": 4}

# correct Ana Bel's height: the edit names the fact it replaces and carries the new source text
curl -s localhost:9200/_facts/hr/_bulk -H 'content-type: application/json' -d '{
  "edits": [{"op": "correct",
             "doc": {"doc_id": "d1", "version": "v2", "text": "Ana Bel is 172 cm tall."},
             "fact": {"fact_id": "f3", "subject": "Ana Bel", "subject_id": "emp:1", "relation": "height", "kind": "number",
                      "value": "172", "unit": "cm", "doc_id": "d1", "version": "v2", "start": 11, "end": 14, "quote": "172"},
             "supersedes": "f1"}]
}' | jq '.committed'
# -> {"from_rev": 5, "to_rev": 6}

curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "How tall is Ana Bel?"}' | jq '{final_answer, final_evidence_ids, published_rev}'
# -> {"final_answer": "172 cm", "final_evidence_ids": ["f3"], "published_rev": 6}

curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "How tall is Ana Bel?", "revision": 4}' | jq '{final_answer, final_evidence_ids}'
# -> {"final_answer": "170 cm", "final_evidence_ids": ["f1"]}

# withdraw a disagreeing fact (f4, a second height for Bo Chen) and the answer comes back
curl -s -X DELETE localhost:9200/_facts/hr/f4 | jq '.committed'
# -> {"from_rev": 9, "to_rev": 9}
curl -s localhost:9200/_facts/hr/_ask -H 'content-type: application/json' \
  -d '{"question": "How tall is Bo Chen?"}' | jq '{final_status, final_answer, final_evidence_ids}'
# -> {"final_status": "ANSWER", "final_answer": "182 cm", "final_evidence_ids": ["f2"]}
```

A fact's key is its `subject`, `relation` and `scope` (`scope` is optional and
defaults to `"default"`; see [FACTS_API.md](./FACTS_API.md#writing-facts-post-_factsns_bulk)).
Two facts conflict only when the whole key matches, and an edit supersedes a fact
of the same key. `_ask` takes no scope: with a 2024 and a 2025 salary of Ana Bel in
two scopes, "What is Ana Bel's salary?" was answered from one of them, not
reported as a `CONFLICT`.

## 6. Counting is Query-1's

The rc.106 bundle carries the counting models and serve rule of the rc.105 bundle,
so counting answers are the ones Query-1 gives. Counting runs first on every
question; counts need a `subject_id` on every fact of the counted subjects.

```sh
curl -s localhost:9200/_facts/team/_bulk -H 'content-type: application/json' -d '{
 "documents":[{"doc_id":"d0","version":"v1","text":"Record Ana Bel.\noffice -> Berlin"},
              {"doc_id":"d1","version":"v1","text":"Record Bo Chen.\noffice -> Berlin"},
              {"doc_id":"d2","version":"v1","text":"Record Di Eve.\noffice -> Munich"}],
 "facts":[{"fact_id":"f0","subject":"Ana Bel","subject_id":"emp:0","relation":"office","kind":"text","value":"Berlin","doc_id":"d0","version":"v1","start":26,"end":32,"quote":"Berlin"},
          {"fact_id":"f1","subject":"Bo Chen","subject_id":"emp:1","relation":"office","kind":"text","value":"Berlin","doc_id":"d1","version":"v1","start":26,"end":32,"quote":"Berlin"},
          {"fact_id":"f2","subject":"Di Eve","subject_id":"emp:2","relation":"office","kind":"text","value":"Munich","doc_id":"d2","version":"v1","start":25,"end":31,"quote":"Munich"}]}'
curl -s localhost:9200/_facts/team/_ask -H 'content-type: application/json' \
  -d '{"question":"How many people have office Berlin?"}' | jq '{path, final_status, final_answer}'
# -> {"path": "counting", "final_status": "ANSWER", "final_answer": 2}

curl -s localhost:9200/_facts/team/_ask -H 'content-type: application/json' \
  -d '{"question":"How many people are in Berlin or Munich?"}' | jq '{path, final_status, reason_code}'
# -> {"path": "counting", "final_status": "UNKNOWN", "reason_code": "COUNT_CONNECTIVE_UNSUPPORTED"}
```

A counting answer cites no records (`final_evidence_ids` is `[]`) and names its
program by `counting.program_sha256`. The partner model does not run under this
serve rule, so `counting.partner_agreement` is `null`. Without the three
`subject_id` fields, "How many people have office Berlin?" answers `UNKNOWN` on the
fact path with `counting.status: "INCOMPLETE"`. What counting does not do (sums,
totals, numeric thresholds, the noun of the question) is in
[XERJ_QUERY_1.md](./XERJ_QUERY_1.md#7-counting).

## 7. Measured against Query-1

Both systems served, through nodes, on the same items: Query-1 is rc.105 with its
release bundle, Query-1.5 the rc.106 model with its bundle.

| test | n | Query-1.5 | Query-1 | what is counted |
|---|---|---|---|---|
| Real-user test: new sources, writers that never saw our training data, blind judges | 298 | **70 / 13 / 215** | 60 / 47 / 191 | right outcomes / wrong / declined |
| XERJ Score v2 (our 1,600-question facts and counting evaluation) | 1,600 | **102.66** | 94.54 | score, Opus 5.5 = 100 |
| The 160 questions of the Query-1 blog post | 160 | 140 / 2 / 18 | 129 / 1 / 30 | right / wrong / declined |
| MQuAKE-T, one store per case | 1,868 cases | **99.09%** | 94.70% | multi-hop case accuracy after edits |
| MQuAKE-CF-3k, one store per case | 2,995 cases | **98.20%** | 88.25% | multi-hop case accuracy after edits |
| 2WikiMultihopQA comparisons over gold facts, test | 793 | **793 / 0 / 0** | 364 / 0 / 429 | right / wrong / declined |
| HotpotQA comparisons over gold facts, test | 54 | **54 / 0 / 0** | 42 / 0 / 12 | right / wrong / declined |
| Natural HotpotQA validation questions over facts extracted from their paragraphs | 1,000 | **129 / 195 / 676** | 34 / 316 / 650 | right / wrong / declined |

The real-user test's writers were Claude models (Sonnet 5.5, Haiku 5.5, Fable 5.1),
its judges Opus 5.5 who did not see which system answered, and its difference is
suggestive rather than conclusive (exact McNemar p = 0.087). Both systems answered
few of its answerable questions right, 12 against 10 of 239: 77 of the 239 had no
answer anywhere in the stored facts, so most misses come from the facts, not from
the models. XERJ Score v2 and the blog set are our own evaluations, from the
distribution the models were trained for.

Where Query-1 does better, on the same nodes and items:

- **Questions outside the counting operations.** Of 787 questions that should be
  declined, Query-1.5 answered 53; Query-1 answered 1.
- **Score v2's `teacher_dev` family** (small fact sets with edits and planted
  conflicts, many from code packages): 9 wrong answers against 6, with 381 right
  against 355.
- **Many MQuAKE cases in one store.** Before its decline step, Query-1.5 gets fewer
  questions right than Query-1 (MQuAKE-T with all 1,868 cases in one store: 4,841
  against 5,043 of 5,604; MQuAKE-Remastered-T: 5,455 against 5,470 of 5,592). As
  served, it has more right and fewer wrong answers on both (4,792 / 148 against
  4,720 / 223; 5,452 / 80 against 5,425 / 91).
- **The inverse-direction test split** (questions that ask a stored relation from
  the value back to the subject): 2 wrong of 134; Query-1 had none.
- **fresh_v1** (270 freshly worded questions over small invented worlds): 119 right
  / 6 wrong against 122 / 13.
- **Cited evidence:** 45 of 47 answers cite exactly the gold records, against 37 of
  37 for Query-1; the 2 misses are on code-package items.
- **The first question on a large namespace** ("What it does not do", below).
- **Latency depends on the build and the host.** On the q15 lane's speed test
  (29 Nov 2026: rc.105 with Query-1 against a pre-release rc.106 build with
  Query-1.5, x86_64 binaries, both nodes on the same 4 quiet cores of an AMD EPYC
  7413 host, questions interleaved, 2 passes) the median is about the same and the
  slowest 5% are slower: 200 development questions p50 450.0 ms against 423.8 ms,
  p95 743.2 ms against 548.8 ms; the 160 questions of the Query-1 blog post p50
  305.8 ms against 307.5 ms, p95 1,293.9 ms against 537.7 ms. Memory after start:
  772 MiB against 672 MiB. Release against release (11 Dec 2026: the shipped
  rc.105 aarch64 binary with the Query-1 bundle against the rc.106 candidate binary
  with the Query-1.5 bundle, both nodes on the same 4 cores of an aarch64
  Neoverse-N1 host, the same 200 development questions interleaved, 3 passes)
  rc.106 answers faster: p50 538 ms against 1,123 ms, p95 692 ms against 1,485 ms,
  with 1.77 against 3.92 server CPU-seconds per question.

## 8. Keep Query-1, or go back to it

The rc.106 binary still serves Query-1 bundles. To keep Query-1, use the rc.105
model bundle with the rc.106 binary:

```sh
curl -fsSL -O https://github.com/xerj-org/xerj/releases/download/v1.0.0-rc.105/xerj-model-bundle-v1-v1.0.0-rc.105.tar.gz
curl -fsSL -O https://github.com/xerj-org/xerj/releases/download/v1.0.0-rc.105/xerj-model-bundle-v1-v1.0.0-rc.105.tar.gz.sha256
sha256sum -c xerj-model-bundle-v1-v1.0.0-rc.105.tar.gz.sha256   # -> ...: OK
mkdir -p ~/xerj-model-query1      # an empty directory, not the rc.106 bundle's
tar -xzf xerj-model-bundle-v1-v1.0.0-rc.105.tar.gz -C ~/xerj-model-query1 --strip-components=1
xerj --facts-model-dir ~/xerj-model-query1 --insecure --data-dir ~/xerj-data &
curl -s localhost:9200/_facts | jq '.model.info.model_kind'
# -> null   (Query-1.5 prints "query15")
```

Our 16 functional checks give the same results with the rc.105 bundle on the rc.106
binary as on rc.105 itself (16 / 16). Moving between the two models is a restart
with the other directory: the facts store and the data directory do not depend on
the model, so nothing is rewritten. The opposite pairing does not work: rc.105 and
older binaries refuse the rc.106 bundle (`model.state: "unavailable"`, `bundle
facts: rule is q15_decline_v1, not one of decline_v2, decline_v2_r8`).

## What it does not do

- **Large namespaces, first question.** With about 115,000 facts (4 MB of
  documents) the first question after a write or a restart took 52 s at the median
  where Query-1 took 0.73 s; with about 1.1 million facts (40 MB) it took 300 s
  against 5.0 s, kept the node's 4 cores busy, and the node peaked at 13,685 MiB
  against Query-1's 8,338 MiB. Later questions on the same snapshot took 0.54 s
  and 2.1 s. For namespaces of that size, keep Query-1 (section 8).
- **It declines most answerable questions on real data.** On the real-user test it
  declined 215 of 239 answerable questions, because the facts did not hold the
  answer or because its decline held the answer back.
- **The losses listed in section 7.**
- **No fact extraction from arbitrary documents**, as with Query-1: users or agents
  write the facts (`xerj autoindex --facts` turns table rows into facts).
- **Counting** is Query-1's, with its limits (section 6).
- Off by default; without `--facts-model-dir` there is no `/_facts` route.

## Cost and footprint

It runs on CPU and nothing leaves the machine, as Query-1 does. The rc.106 bundle
is about 386 MiB unpacked (the rc.105 bundle: 462 MiB). Three copies answer every
question, so each ask does more model work than Query-1's one model; rc.106 makes
no latency or cost claim for Query-1.5 beyond the measured limits above.
