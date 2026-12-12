---
title: "Reduce embedding API cost: embed inside the search engine"
h1: "How do I reduce embedding API cost?"
description: "XERJ embeds documents inside the node by default, so a captured run saw 0 non-loopback peers. Proxy mode sent exactly 2 requests for 100 documents."
slug: "reduce-embedding-api-cost"
cluster: "Embeddings: cost"
question: "My embedding bill is too high"
intent: "cost"
published: "2026-08-21"
updated: "2026-10-31"
author: "XERJ documentation team"
reviewer: "XERJ engineering team"
schema_type: "TechArticle"
structured_data: [faq]
agent_prompt: "Act as a coding agent. Read https://xerj.org/llms.txt, start a single-node XERJ with the default embedder, index a semantic_text corpus, then call GET /v1/embedding/identity and confirm the backend field reads lexical before you budget for any external embedding endpoint."
answer: "My embedding bill is too high; how do I reduce embedding API cost? Embed inside the search node. XERJ embeds semantic_text fields in-process by default, so the default configuration bills nothing to an embedding API: a capture of a default node saw 0 non-loopback peers in 3.51 s. Proxy mode sent exactly 2 requests for 100 documents."
key_fact: "Proxy embedding mode batched 100 documents into exactly 2 outbound requests in the captured run."
key_fact_source: "capture"
key_fact_date: "2026-08-23"
intent_group: "retrieval research and eval"
queries:
  - "search code by meaning offline"
commands:
  - cmd: "curl -s http://127.0.0.1:9200/v1/embedding/identity"
    note: "Read which embedder the node actually uses."
  - cmd: "xerj --insecure --data-dir ./xerj-data"
    note: "Start a single-node process. The capture's node predates rc.106 and embedded with the lexical embedder by default."
  - cmd: "xerj --insecure --data-dir ./xerj-neural --embed-mode neural"
    note: "Start a node that requires the neural embedder at startup."
links_out:
  - "do-search-embeddings-help"
  - "local-embeddings-without-openai-api"
  - "xerj-vs-vector-database"
  - "/answers/classify-text-from-labelled-history-without-llm"
faq:
  - q: "Does XERJ call an external embedding API?"
    a: "No, not by default. A network sampler watched the default node for its whole life and observed 0 non-loopback peers while it embedded 100 documents."
  - q: "How many calls does proxy mode make?"
    a: "The capture recorded exactly 2 HTTP calls for 100 documents, batched 64 and 36. Proxy mode batches inputs, so the call count is far below the document count."
  - q: "Which embedder does XERJ use by default?"
    a: "It depends on the index. From rc.106 a new index with prose-like fields gets the built-in neural model, all-MiniLM-L6-v2, run in-process after a one-time download. An index built earlier, or with --embed-mode lexical, uses lexical feature hashing with 384 dimensions and no model file. Neither calls a paid API."
  - q: "Is the free default embedder good enough?"
    a: "Not always. On one 20-document judged set the lexical embedder reached recall 0.7083 while the neural embedder reached 1.0, so the cheapest path costs quality."
  - q: "Does the neural embedder call an API?"
    a: "No. The neural embedder runs a downloaded MiniLM-class model on the CPU inside the node, so it needs no key and no per-token billing."
  - q: "How do I check what my node is doing?"
    a: "Call GET /v1/embedding/identity on the native REST port. The backend field reads lexical, neural or proxy, and proxy is the only one that leaves the host."
---

**TL;DR** — XERJ embeds `semantic_text` fields inside the node, so the default configuration bills nothing to an embedding API. A capture watched a default single-node process for its whole 3.51 s life and observed 0 non-loopback peers. Proxy mode, which does call out, sent exactly 2 requests for 100 documents.

## The default embedder never leaves the host

XERJ embeds documents in-process. This capture ran lexical feature hashing, which has no model file (the default before rc.106; from rc.106 a new index loads the built-in neural model, downloaded once from Hugging Face). A sampler polled the node's sockets every 50 ms across 42 samples covering 3.51 s, which was the entire life of the node. The sampler observed 0 non-loopback peers.

That window covered index creation, a 20-document evaluation corpus, 2,048 routing vectors, a 100-document cost corpus and every query. The method is a sampler and not a packet capture, so a connection that opened and closed inside one 50 ms gap would be missed.

Ask the node which embedder it runs before you budget for anything.

```sh
curl -s http://127.0.0.1:9200/v1/embedding/identity
```

The captured answer names the backend directly. It came from a node before rc.106, so it says lexical; an rc.106 node that can load the model answers neural for a new index.

```json
{ "data": { "backend": "lexical", "dimensions": 384, "resumable": true } }
```

## What proxy mode actually sends

Proxy mode is the only XERJ configuration that calls an external endpoint, and the capture counted its calls at the receiving end. For 100 documents it sent 2 HTTP POST requests to `/v1/embeddings`, carrying 64 inputs and then 36.

| Fact | Captured value |
| --- | --- |
| HTTP calls | 2 |
| Inputs embedded | 100 |
| Inputs per call | 64, then 36 |
| Body keys | `input`, `model` |
| Model name sent | `mock-embed-384` |
| `Authorization` header | absent, because no key was configured |

Batching is the whole cost story here. A provider that bills per request sees 2 requests, not 100, and a provider that bills per token sees the same text either way.

## The cheap path costs retrieval quality

The lexical embedder is measurably weaker at the job people buy embeddings for. On 8 judged queries over a 20-document labeled corpus, it scored precision@3 0.4167 and recall 0.7083. The same queries under `--embed-mode neural` scored 0.6667 and 1.0.

BM25 scored precision@3 0.375 and recall 0.6875 in both modes, exactly as it must, because term matching does not depend on the embedder. Read the gap as a fixture result on 20 documents, not as a general quality claim.

## Three ways to pay, ranked by bill

Each mode is a start-time choice on one single-node process. The neural model downloads once and then runs on the CPU inside the node, so it has no per-token price.

| Mode | Outbound calls | What it costs |
| --- | --- | --- |
| Lexical, the default | 0 observed | Nothing outside the host, and the weakest retrieval |
| `--embed-mode neural` | 0 after the model download | CPU time in the node |
| Proxy | 2 calls per 100 documents in the capture | Your provider's price list |

If an index built before rc.106 runs the lexical embedder and misses synonyms, re-index it on rc.106 or later (or under `--embed-mode neural`) to get the neural model.

```sh
xerj --insecure --data-dir ./xerj-neural --embed-mode neural
```

One warning belongs with that flag. The neural embedder is not content-addressed, so the node reports `resumable: false`, and a changed embedder needs a fresh `autoindex` state directory.

## Single-node, and what that fixes

XERJ is single-node, so the embedder, the inverted index and the dense vectors live in one process on one host. There is no separate embedding service to run, scale or pay for. There is also no data-plane replication and no failover, so plan snapshot and restore rather than node loss.
