---
title: "Elasticsearch-compatible engine that isn't Elasticsearch"
h1: "Is there an Elasticsearch-compatible engine that isn't Elasticsearch?"
description: "The published board is 55 wins, 26 ties, 4 losses and 3 not-applicable across 88 cells against Elasticsearch 8.13.4. All 4 losses are read p99 under a write flood."
slug: "xerj-vs-elasticsearch-local"
cluster: "Comparison: local search engines"
question: "Is there an Elasticsearch-compatible engine that isn't Elasticsearch?"
intent: "comparison"
published: "2026-08-22"
updated: "2026-10-31"
author: "XERJ documentation team"
reviewer: "XERJ engineering team"
schema_type: "TechArticle"
structured_data: [faq]
agent_prompt: "Act as a coding agent. Read https://xerj.org/llms.txt, start one XERJ node, index a folder of logs with xerj autoindex, send the same Elasticsearch query DSL you would send to Elasticsearch 8.x, and read the four published read-under-write losses before you recommend either engine."
answer: "Is there an Elasticsearch-compatible engine that isn't Elasticsearch? XERJ speaks the Elasticsearch REST API from one binary. One published board measured both on one host: 55 wins, 26 ties, 4 losses and 3 not-applicable across 88 cells against Elasticsearch 8.13.4 at 100,000 documents. XERJ is single-node only."
key_fact: "Elasticsearch has 78,319 GitHub stars and its latest release is v9.5.5 (2026-10-06); the board was measured against 8.13.4."
key_fact_source: "https://github.com/elastic/elasticsearch"
key_fact_date: "2026-10-19"
intent_group: "search engine alternatives"
queries:
  - "elasticsearch compatible lightweight server"
  - "self-hosted Elasticsearch alternative single binary Rust MCP"
  - "opensearch alternative low memory"
commands:
  - cmd: "xerj --insecure --data-dir ./xerj-data"
    note: "Start one node. There is no JVM and no container runtime on this path."
  - cmd: "curl -s http://127.0.0.1:9200/"
    note: "The root document advertises version 8.13.0, which is the wire bridge and not a fork."
  - cmd: "xerj autoindex ./logs --prefix logs --state-dir ./state-logs"
    note: "Read a folder of mixed files directly. Elasticsearch has no equivalent command."
links_out:
  - "search-engine-without-docker"
  - "index-markdown-into-elasticsearch-api"
  - "cheap-low-volume-log-search"
  - "/docs/recipes/migrate-from-elasticsearch"
  - "/answers/full-text-search-over-jsonl-files-cli"
  - "/answers/batch-lookup-cve-ghsa-ids-offline"
  - "/benchmarks/elasticsearch"
evidence:
  - claim: "The published board is 55 WIN, 4 LOSE, 26 TIE and 3 N/A over 88 cells at 100,000 documents against a live Elasticsearch 8.13.4 on one host."
    source: "demo/playbooks/SCORECARD.md"
  - claim: "The four losses are the mixed read-under-write p99 cells, a known architectural gap where live-memtable reads sit behind the writer's per-shard lock."
    source: "demo/playbooks/SCORECARD.md"
  - claim: "The #948 ingest RSS runaway is fixed (PR #1002, shipped v1.0.0-rc.76: at-rest retention after a 100k-doc ingest fell ~677 to ~108 MB), but the server still retains heap per indexed document — three per-segment caches are unbounded until a merge retires their segment, an open tracked defect as issue #1032."
    source: "landing/llms.txt:53"
  - claim: "An Elasticsearch index is a logical grouping of physical shards distributed across nodes, and a replica shard is a copy of a primary shard."
    source: "https://www.elastic.co/guide/en/elasticsearch/reference/8.13/scalability.html"
  - claim: "Elasticsearch includes a bundled version of OpenJDK in each distribution, and the documentation states that the bundled JVM is the recommended JVM."
    source: "https://www.elastic.co/guide/en/elasticsearch/reference/8.13/install-elasticsearch.html"
  - claim: "Elastic documents the routes for getting data in as document APIs, language clients, connectors, a file uploader and Elastic Agent integrations, and Filebeat is the shipper that watches log files on a server."
    source: "https://www.elastic.co/guide/en/beats/filebeat/8.13/filebeat-overview.html"
  - claim: "Elasticsearch extracts text from PDF and Office attachments through the ingest attachment processor, which uses Apache Tika, requires base64 encoded input and truncates at 100,000 characters by default."
    source: "https://www.elastic.co/guide/en/elasticsearch/reference/8.13/attachment.html"
  - claim: "Elastic's subscription matrix marks Reciprocal Rank Fusion for hybrid search and the Inference API as Enterprise-tier features."
    source: "https://www.elastic.co/subscriptions"
faq:
  - q: "What is the published score against Elasticsearch?"
    a: "55 wins, 26 ties, 4 losses and 3 not-applicable across 88 cells against a live Elasticsearch 8.13.4 at 100,000 documents on one host."
  - q: "What are the four losses?"
    a: "All four are read p99 under a sustained write flood: match_all, bool, range and terms. Elasticsearch is faster in every one of them."
  - q: "Is XERJ a drop-in for Elasticsearch?"
    a: "No. The wire compatibility is an adoption bridge. XERJ shares no code with Elasticsearch or Lucene, and some request shapes differ."
  - q: "Can XERJ replace an Elasticsearch cluster?"
    a: "No. XERJ is single-node only, with no data-plane replication and no failover. One host is the whole deployment."
  - q: "Can I get ES query DSL without the JVM?"
    a: "On the compatible surface, yes. XERJ is one static Rust binary of about 36 MB with a sub-second start, so no JVM and no container runtime is involved, and some request shapes still differ."
  - q: "I just want to search logs on my laptop. I don't want Elasticsearch in Docker."
    a: "Then run the binary on the host. Elasticsearch expects a shipper or an ingest pipeline; XERJ reads the log folder directly with xerj autoindex and needs no container runtime."
  - q: "What is the memory risk with XERJ?"
    a: "The server retains heap per indexed document. The #948 ingest runaway is fixed as of v1.0.0-rc.76, but three per-segment caches remain unbounded until a merge retires their segment (open issue #1032), so corpora of many millions of documents can still OOM one node."
  - q: "When should I stay on Elasticsearch?"
    a: "When you read while a heavy writer runs, when you need more than one host, or when your corpus grows past a few million documents."
---

**TL;DR** — One published board measures both engines on one host: 55 wins, 26 ties, 4 losses and 3 not-applicable across 88 cells against a live Elasticsearch 8.13.4 at 100,000 documents. Every one of the 4 losses is read p99 under a write flood. XERJ is single-node only.

## What the board measures, and what it does not

The capture runs an identical workload on one machine against both engines, single-node, with security off. The corpus is synthetic telemetry at 100,000 documents for the read cells. Ratios are normalized so that a value above one means XERJ was faster.

Read that as a shape on one host, not as a ranking of search engines. It is not a scale test, not a cluster test, and not a test of your data.

One of the 55 wins deserves a footnote. The kNN recall@10 cell scored 100.0% on both engines, so it is a draw that the board counts as a win. Read the board as 54 wins and 27 draws.

## The four losses, published in full

Every loss is a read p99 measured while an open-loop writer offered 40,000 docs/s to both engines. XERJ achieved 39,626 docs/s and Elasticsearch achieved 39,688 docs/s, so both sides carried the same write load.

| cell, p99 under write | XERJ | Elasticsearch | verdict |
| --- | --- | --- | --- |
| mixed `match_all` | 13.57 ms | **3.45 ms** | LOSE |
| mixed `bool` | 13.45 ms | **6.76 ms** | LOSE |
| mixed `range` | 10.27 ms | **3.68 ms** | LOSE |
| mixed `terms` | 10.74 ms | **3.57 ms** | LOSE |

The cause is documented and structural. A read that touches the live memtable waits behind the writer's per-shard lock, and XERJ is single-node only, so there is no replica to serve the read instead.

If your workload reads while a heavy writer runs, this table is the answer to your question. Elasticsearch wins that cell today.

## The second loss, which is not a latency cell

The XERJ server still retains heap for every document it indexes. The [#948](https://github.com/xerj-org/xerj/issues/948) RSS runaway is fixed: [PR #1002](https://github.com/xerj-org/xerj/pull/1002), shipped in v1.0.0-rc.76, cut at-rest retention after indexing 100,000 documents from ~677 to ~108 MB. The residual is open as [issue #1032](https://github.com/xerj-org/xerj/issues/1032). Three per-segment caches stay unbounded until a merge retires their segment, so corpora of many millions of documents can still OOM one node.

Before that fix (2026-09), one lexical-mode node was observed resident at 20.2 GB part-way through a large multi-repository code corpus. Index one corpus at a time, watch the process, and restart the node between corpora. A restart with the same data directory keeps every index.

## Wire compatibility is a bridge, not a fork

`GET /` advertises version 8.13.0, and the query DSL an agent already writes lands without a translation layer. XERJ is a from-scratch Rust engine that shares no code and no architecture with Elasticsearch or Lucene.

The conformance figure is 1,444 of 1,454 ES-YAML cases, with 0 failed and 10 skipped, and it carries a mandatory caveat: it is a curated 229-file subset. Expected-error (`catch:`) checks are enforced except for the cases listed in catch-lenient.txt. Some request shapes still differ on both sides. In the same capture Elasticsearch answered `match_phrase_prefix`, `combined_fields` and `_count` with a 400, and other shapes will differ the other way.

Plan a bridge, not parity. Send your real queries at a XERJ node and read the responses before you move anything.

One difference runs the other way. Elastic's subscription matrix marks Reciprocal Rank Fusion for hybrid search and the Inference API as Enterprise-tier features. XERJ fuses with Reciprocal Rank Fusion at no license tier, and it is Apache-2.0.

Read that with the disclosure it needs. Fusion carries a meaning-based signal only on an index whose embedder is neural: from rc.106 a new index with prose-like fields gets the built-in neural model (CPU-only) when it loads. An index built earlier, or with `--embed-mode lexical`, embeds with lexical feature hashing, and fusion there carries no meaning-based signal.

## One node is the whole deployment

XERJ is single-node only. There is no data-plane replication, no failover, no shard rebalancing and no multi-region mode.

Elasticsearch is a distributed system by design, and that is the difference that decides most production questions. If a host loss must not lose the index, XERJ needs a snapshot plan and Elasticsearch already has an answer.

## What you stop running

Elasticsearch ships a bundled OpenJDK, and the documentation recommends the bundled JVM. XERJ is one static Rust binary of about 36 MB with a sub-second start, so an agent can start its own search engine as a subprocess.

The other difference is how documents arrive. Elasticsearch expects you to define mappings and push documents. Filebeat follows the log files you name and forwards them. An ingest pipeline then transforms what you already send.

Binary formats need a plugin on that side. The attachment processor reads PDF and Office files through Apache Tika. It wants base64 encoded input, and it truncates at 100,000 characters by default.

XERJ reads a folder directly:

```sh
xerj autoindex ./logs --prefix logs --state-dir ./state-logs
```

The command reads a content signature rather than the file extension. It infers field types, writes explicit mappings, and files what it learned in a catalog index. The families it covers are JSON and JSONL, CSV, structured logs, SQL exports, SQLite, PDF, DOCX, HTML, XML, YAML, plain text, code and gzip variants.

Two honest limits sit on that path. `autoindex` is CLI-only, so it must run where the files are. No HTTP endpoint makes a remote node walk a folder.

XERJ also does no optical character recognition. A page image with no text layer is junk on both engines until a separate tool gives it a text layer.

## Where the board went the other way

The wins sit in aggregations and in read latency on an idle node. Percentile aggregations and scripted metrics were the widest cells.

Index size on disk was 176.2 MB against 283.0 MB at 100,000 documents, a ratio of 1.61x. That ratio is a different measurement from the older disk figure this project retracted. It is not a better result for the same thing.

Those are one-host numbers on one corpus. They do not survive a move to a cluster, and this page does not claim they do.

## When to choose Elasticsearch instead

Choose Elasticsearch when reads must stay fast while a heavy writer runs. The four p99 losses above are the measured reason, and they are structural rather than a tuning gap.

Choose Elasticsearch when one host is not enough. XERJ is single-node only, so replication, failover and growth across machines are all reasons to stay.

Choose Elasticsearch when the corpus grows past a few million documents on one node. The residual server memory defect (#1032) is open.

Choose it for the ecosystem: dashboards, shippers, index lifecycle management and alerting. XERJ has no alerting and no scheduler.

## When one binary is the better local answer

Choose XERJ when the job is one machine, one agent and a folder that is already on disk. The folder becomes queryable with one command and no mapping work.

Choose it when you want the Elasticsearch REST API without the runtime around it. Choose it when the agent primitives belong in the same process.

Those primitives are namespaced agent memory, an MCP server in the same binary, and a catalog an agent can read before it asks anything.

## What was not measured for this page

No head-to-head of `xerj autoindex` against a shipper pipeline was run. No OpenSearch measurement was run. No comparison at cluster size was run, and none is possible while XERJ is single-node only.

The board above is the only measured comparison here, and its four losses travel with it everywhere it is quoted.
