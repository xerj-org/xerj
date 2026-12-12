---
title: "Stop agent memory filling with duplicate notes"
h1: "How do I stop an agent memory store from filling with near-duplicate notes?"
description: "Send dedup true on the store call and XERJ returns the existing id instead of a second document. No LLM is called: from rc.106 a new namespace embeds with a local neural model."
slug: "store-agent-memory-without-llm-call"
cluster: "Agent memory: model dependency"
question: "How do I dedup agent memory?"
intent: "how-to"
published: "2026-08-21"
updated: "2026-10-31"
author: "XERJ documentation team"
reviewer: "XERJ engineering team"
schema_type: "TechArticle"
structured_data: [faq]
agent_prompt: "Act as a coding agent. Read https://xerj.org/llms.txt, then POST the same fact twice to /_memory/agentmem on a running XERJ node with dedup true and dedup_threshold 0.95, confirm the second response carries created false and deduplicated true and the same id, POST a reworded version of the same fact and report whether it deduplicated, then recall the namespace and report how many documents it holds."
answer: "How do I dedup agent memory so it stops filling with duplicate notes? Send dedup: true on the store call. XERJ compares the new memory against what the namespace already holds and returns the existing id with deduplicated: true instead of writing a second document. There is no generative summarization step; the configured embedder still runs."
key_fact: "The default dedup threshold is a cosine similarity of 0.95."
key_fact_source: "engine/crates/xerj-api/src/memory_api.rs"
key_fact_date: "2026-10-19"
intent_group: "agent memory"
queries:
  - "agent memory deduplication"
commands:
  - cmd: "curl -s -XPOST 'http://127.0.0.1:9430/_memory/agentmem' -H 'content-type: application/json' -d '{\"text\":\"The user prefers p50 and p95 latency, never the mean.\",\"dedup\":true,\"dedup_threshold\":0.95}'"
    note: "Store with the near-duplicate check on. Send this twice: the second call returns the first id with deduplicated true and writes nothing."
  - cmd: "curl -s -XPOST 'http://127.0.0.1:9430/_memory/agentmem' -H 'content-type: application/json' -d '{\"text\":\"The user prefers p50 and p95 latency, never the mean.\",\"metadata\":{\"topic\":\"preferences\"}}'"
    note: "Store one memory with the check off, which is the default. The configured embedder runs; no generative summarization step exists."
  - cmd: "curl -s -XPOST 'http://127.0.0.1:9430/_memory/agentmem/_recall' -H 'content-type: application/json' -d '{\"query\":\"where is the deploy runbook\",\"k\":5}'"
    note: "Plain recall. This runs BM25 over the memory text and invokes no embedder."
  - cmd: "curl -s -XPOST 'http://127.0.0.1:9430/_memory/agentmem/_recall' -H 'content-type: application/json' -d '{\"query\":\"which file documents restarting the service\",\"semantic\":true,\"k\":5}'"
    note: "Recall with server-side embedding by the namespace's own embedder: the built-in neural model for a namespace created on rc.106 or later, lexical feature hashing for an older one."
evidence:
  - claim: "The memory store call accepts dedup and dedup_threshold, dedup_threshold defaults to a cosine similarity of 0.95, and _recall accepts recency_weight."
    source: "engine/crates/xerj-api/src/memory_api.rs"
links_out:
  - "agent-memory-without-postgres-qdrant"
  - "do-search-embeddings-help"
  - "local-embeddings-without-openai-api"
  - "/compare/xerj-vs-agent-memory-tools"
  - "/compare/xerj-vs-mem0"
  - "/answers/what-is-an-mcp-memory-server"
faq:
  - q: "How do I dedup agent memory?"
    a: "Send `dedup: true` on the store call. When the cosine score against an existing memory meets `dedup_threshold`, XERJ returns that id with `\"deduplicated\": true` and writes nothing new."
  - q: "Can I prefer recent memories when recalling?"
    a: "Yes. `_recall` accepts `recency_weight`, clamped between 0 and 1, which blends the stored time into the ranking. Leave it out and the ranking is relevance only."
  - q: "How do I keep long-term memory from repeating itself?"
    a: "Deduplicate at write time and choose the threshold deliberately. The comparison uses the namespace's embedder: on a namespace created on rc.106 or later that is the built-in neural model, which compares meaning; on an older one it is lexical feature hashing, which matches wording."
  - q: "Can I store agent memory without an LLM call?"
    a: "Yes. A store call is one HTTP POST that writes a document. There is no generative summarization or fact-extraction step. The text is still embedded using the configured lexical, neural or proxy backend."
  - q: "Does recall call a model?"
    a: "Only when you ask. A plain `query` runs BM25, a supplied `vector` runs kNN on your own embedding, and `semantic: true` embeds server-side."
  - q: "What embedder runs for semantic recall?"
    a: "From rc.106 a new namespace uses the built-in neural model, a MiniLM-class model downloaded once and run on the node. An older namespace, or one under `--embed-mode lexical`, uses lexical feature hashing, a hash function with no model and no network call."
  - q: "Does XERJ rewrite or summarize what I store?"
    a: "No. The stored `text` is the text you sent. Embedding creates a companion vector without rewriting the supplied text."
---

**TL;DR** — Send `dedup: true` on the store call and XERJ returns the existing id with `"deduplicated": true` instead of writing a second document. The check compares against the memories the namespace already holds, at a default cosine threshold of 0.95. No generative summarization runs; the configured embedder creates a companion vector.

## Turn on the near-duplicate check at write time

`POST /_memory/{namespace}` accepts `dedup` and `dedup_threshold`. With `dedup` set, XERJ scores the new text against the memories the namespace already holds, using `dedup_threshold` or its default of 0.95.

A cosine score at or above the threshold returns the existing id. The response carries `"deduplicated": true`, and no second document is written.

The comparison uses the namespace's own embedder. On a namespace created on rc.106 or later that is the built-in neural model, so near-duplicates are judged by meaning; on an older namespace, or under `--embed-mode lexical`, it is lexical feature hashing, which matches wording and not meaning. The capture on this page ran the lexical embedder.

## Prefer recent memories at recall time

`_recall` accepts `recency_weight`, clamped between 0 and 1, which blends the stored time into the ranking. Leave it out and the ranking is relevance only. Nothing ages out on its own, so the write-time check is what keeps the store small.

## The write path preserves the text and embeds it

One request to `POST /_memory/{namespace}` with a `text` field stores a memory. XERJ writes the text verbatim into a document and returns an identifier. The configured embedder reads the text to create its search vector, but does not rewrite or summarize the stored text.

```json
{"created":true,"id":"2b00ed19-8741-49ca-8318-54e9ba8c7a58","namespace":"agentmem"}
```

The stored document carries what you sent. A later `GET /_memory/{namespace}` returned the same sentence and the same `metadata` object our capture posted.

## What the network watch saw

With the lexical backend, the default before rc.106, our capture polled `/proc/net/tcp` and `/proc/net/tcp6` against the node process tree during store and recall. The watch ran 31 samples at a 50 ms interval, covering 2.27 s and up to 7 processes. That watch counted 0 distinct non-loopback peers.

```json
{"count_distinct_non_loopback_peers":0,"samples_taken":31,
 "sample_interval_s":0.05,"watched_seconds":2.27,"max_pids_in_tree":7,
 "limitation":"SAMPLER, not a packet capture"}
```

Read that number as written. The harness sampled a loopback-bound node rather than denying it a network. A connection that opens and closes inside one 50 ms gap escapes the sampler.

## Which recall mode invokes an embedder

Recall chooses exactly one mode, in a strict order, unless you set `hybrid: true`. That mode runs the BM25 leg and the server-side semantic leg over the same `query` and fuses them by reciprocal rank. It is the only fusion in `_recall`, and it is off by default.

| request field | what runs | embedder involved |
| --- | --- | --- |
| `vector` supplied | pure kNN against your embedding | no, you embedded it |
| `semantic: true` | server-side embed, then a `semantic` clause | yes |
| plain `query` | `{"match":{"text":q}}`, which is BM25 | no |

The choice changes the answer. Our plain-query recall put the deploy memory first at 1.4581499. The `semantic: true` recall of a related question put the latency memory first at 0.627885 instead.

## The default embedder is not a model

The `semantic: true` mode does invoke an embedder, and still no LLM. From rc.106 a new namespace embeds with the built-in neural model (all-MiniLM-L6-v2, on the CPU, downloaded once). An older namespace, or one under `--embed-mode lexical`, uses lexical feature hashing over word unigrams and character trigrams into 384 dimensions, which loads no model file and makes no network call.

The node reports the backend directly.

```json
{"data":{"backend":"lexical","dimensions":384,"resumable":true}}
```

The flag `--embed-mode neural` replaces that hash with a downloaded MiniLM-class model on the local CPU. Even then the model is an embedder rather than a language model. No generation happens on the memory path.

## The one mode that leaves the machine

XERJ has a third embedder mode named `proxy`. That mode posts to an OpenAI-compatible endpoint that you configure with an `endpoint`, an optional `api_key` and a `model` name. That mode is opt-in and not the default.

Two facts protect you from turning it on by accident. The default resolves to lexical when no endpoint is configured, and the node's identity route names the backend it actually loaded.

## Failures are loud, not silent

Recall parses its body strictly, so an unrecognized key is an HTTP 400 that lists the accepted fields. Without that strictness an agent receives a match-all result at score 1.0 and never learns of the mistake.

```text
malformed JSON in request body: unknown field `quety`, expected one of `query`,
`vector`, `semantic`, `k`, `filter`, `recency_weight`, `graph` at line 1 column 8
```

## What this capture does not show

The content map asked for a network-denied store request, and the harness instead sampled the sockets of a loopback-bound single-node process. The harness applied no firewall and no network namespace, and it never exercised the proxy embedder mode.
