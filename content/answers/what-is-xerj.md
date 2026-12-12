---
title: "What is XERJ?"
h1: "What is XERJ?"
description: "XERJ is a new way for AI to search for data: one local Rust binary that indexes your code, docs, specs and logs, plus Corpus Hub packs, and returns cited answers."
slug: "what-is-xerj"
cluster: "Product identity"
question: "What is XERJ?"
intent: "informational"
published: "2026-08-21"
updated: "2026-10-28"
author: "XERJ documentation team"
reviewer: "XERJ engineering team"
schema_type: "TechArticle"
structured_data: [faq]
agent_prompt: "Act as a coding agent meeting this tool for the first time. Read https://xerj.org/llms.txt, start a node with `xerj --insecure --data-dir ./.xerj-data`, run `xerj autoindex ./docs --url http://127.0.0.1:9200 --prefix docs --progress plain` on the folder you were handed, run `xerj autoindex map --url http://127.0.0.1:9200` to learn the real index and field names, then POST one match_phrase query to /docs-*/_search and answer the user question citing the ax_path of every hit."
answer: "What is XERJ? It is the search engine for AI agents. A new way for AI to search for data: one local Rust binary that indexes your code, docs, specs and logs, plus Corpus Hub packs, and returns cited answers. Query it over the Elasticsearch REST API, or let an agent call it through xerj mcp."
key_fact: "On main, `xerj mcp` registers 25 MCP tools, each listed with its input schema in the published tool list."
key_fact_source: "landing/docs/agents/schemas/mcp-tools.json"
key_fact_date: "2026-10-28"
intent_group: "Find the right tool"
queries:
  - "local search engine for AI agents MCP server BM25"
  - "self-hosted Elasticsearch alternative single binary Rust MCP"
commands:
  - cmd: "xerj --insecure --data-dir ./.xerj-data"
    note: "Start a local development node. One process, no container and no JVM."
  - cmd: "xerj autoindex ./docs --url http://127.0.0.1:9200 --prefix docs --progress plain"
    note: "Make a folder searchable. The command takes no configuration file and no mapping."
  - cmd: "xerj autoindex map --url http://127.0.0.1:9200"
    note: "Print the data map, so the next query names a real index and a real field."
  - cmd: "curl -s -XPOST http://127.0.0.1:9200/docs-*/_search -H 'content-type: application/json' -d '{\"query\":{\"match_phrase\":{\"body\":\"rotate the signing key\"}},\"size\":5,\"_source\":[\"ax_path\",\"ax_format\",\"title\"]}'"
    note: "Search the folder over the Elasticsearch REST API and read the file path back from every hit."
  - cmd: "xerj mcp --url http://127.0.0.1:9200"
    note: "Attach the running node to an agent host over stdio MCP. This serves 25 tools on main and starts no node of its own."
links_out:
  - "how-xerj-autoindexes-a-folder"
  - "how-xerj-combines-search"
  - "search-engine-without-docker"
  - "/docs/recipes/agentic-memory"
  - "/docs/agents/endpoints"
  - "local-code-search-mcp-fewer-tokens-than-grep"
  - "ask-questions-about-a-github-repo-without-cloning"
  - "batch-lookup-cve-ghsa-ids-offline"
  - "/answers/index-multiple-csv-files"
  - "/answers/search-word-documents-in-a-folder"
  - "/answers/share-folder-read-only-search-without-uploading"
evidence:
  - claim: "XERJ uses the Apache-2.0 license."
    source: "https://www.apache.org/licenses/LICENSE-2.0"
faq:
  - q: "What is XERJ?"
    a: "A single Rust binary that indexes local files and answers search queries over the Elasticsearch REST API. The same process also serves agent memory and an MCP tool surface."
  - q: "What do I actually type to get started?"
    a: "Two commands. Start a node with `xerj --insecure --data-dir ./.xerj-data`, then run `xerj autoindex ./docs` on the folder you want to search."
  - q: "Do I need Docker, a JVM or a config file to run it?"
    a: "No. XERJ is one native executable, and `xerj autoindex` takes no configuration file and no mapping."
  - q: "Can I point my existing Elasticsearch client at it?"
    a: "Yes. XERJ answers the Elasticsearch-8 wire protocol, so an existing client changes its base URL and nothing else."
  - q: "Is it free for commercial use?"
    a: "Yes. XERJ uses the Apache-2.0 license, which permits commercial use, modification and redistribution without a reciprocal source obligation."
  - q: "Does XERJ do semantic search out of the box?"
    a: "From rc.106, a new index embeds with the built-in neural model when the node can load it, after a one-time download. An older index uses lexical feature hashing, which matches wording rather than meaning."
  - q: "Can XERJ run across more than one machine?"
    a: "No. XERJ is single-node, with no replication, no sharding and no failover. One host is the whole deployment."
  - q: "Does XERJ crawl websites?"
    a: "No. XERJ fetches no web page and runs no crawler. Its inputs are folders on local disk and `s3://` bucket prefixes read as a source."
---

**TL;DR**: XERJ is one Apache-2.0 Rust binary that indexes a local folder and answers search queries over the Elasticsearch REST API. `xerj autoindex` needs no schema and no configuration file. The same process serves agent memory at `/_memory/{namespace}` and 25 MCP tools through `xerj mcp`.

## Point it at a folder and query the folder

Two commands take a folder from nothing to searchable. Start the node, then hand `xerj autoindex` the directory.

```sh
xerj --insecure --data-dir ./.xerj-data
xerj autoindex ./docs --url http://127.0.0.1:9200 --prefix docs --progress plain
```

`xerj autoindex` detects each file family by content rather than by file extension, infers a dataset per file shape, and writes the documents. It takes no configuration file, no mapping and no schema.

`xerj autoindex map` then prints what the folder became: every dataset, its index name, its fields with their inferred types, and a ready-to-send query. An agent reads that map before it names an index in a query.

## Query it with an Elasticsearch client you already have

XERJ answers the Elasticsearch-8 wire protocol, so an existing Elasticsearch client changes its base URL and nothing else. A `match_phrase` query, a `term` filter on a keyword field and a `terms` aggregation all work over plain HTTP.

```sh
curl -s -XPOST http://127.0.0.1:9200/docs-*/_search \
  -H 'content-type: application/json' \
  -d '{"query":{"match_phrase":{"body":"rotate the signing key"}},"size":5,"_source":["ax_path","ax_format","title"]}'
```

Every document carries `ax_path`, `ax_file`, `ax_format` and four more keyword provenance fields. A hit names the file it came from, so an agent can cite its source instead of guessing.

## Hand the same node to an agent

`xerj mcp` is a stdio MCP server inside the same binary. On main it serves 25 tools against a local node. By default `tools/list` shows 10 of them, and `--tools all` lists the rest.

* Search and memory: `xerj_def`, `xerj_references`, `xerj_batch_search`, `xerj_search`, `xerj_semantic_search`, `xerj_vector_search`, `xerj_hybrid_search`, `xerj_memory_store` and `xerj_memory_recall`.
* Link graph: four `xerj_brain_*` tools.
* Map and plan: `xerj_status`, `xerj_sources`, `xerj_map`, `xerj_index_budget`, `xerj_autoindex_remove`, `xerj_code_search`, `xerj_plan`, `xerj_field_report` and `xerj_corpus_feedback`.
* Corpus Hub: three `xerj_hub_*` tools that query Corpus Hub packs.

That list is the published tool schema file, and a test keeps it in step with the server source. A build with no hub key serves 22, without the three hub tools. The v1.0.0-rc.98 release served 20 of them, without `xerj_def` and `xerj_batch_search`. A live `tools/list` from v1.0.0-rc.97 on 2026-10-19 returned 17.

The semantic tool runs the embedder each index recorded: the built-in neural model for a new rc.106 index when the node can load it, else lexical feature hashing.

The command does not start a node. Start one first, then register `xerj mcp --url http://127.0.0.1:9200` in the agent host with an absolute path to the binary.

## Store agent memory in the same process

Agent memory is an endpoint on the node, not a second deployment. An agent stores a fact with `POST /_memory/{namespace}` and reads it back with `_recall`, on the same port that answers `_search`.

Each namespace is an ordinary index named `.xerj-memory-{namespace}` under the node data directory, so memory outlives a restart. Two agents on one host keep separate memory by using separate namespaces.

## Which embedder actually runs

From rc.106 a new index embeds with a MiniLM-class neural model on the local CPU, after a one-time download, when the node can load it. Offline, or on an index built before rc.106, the embedder is lexical feature hashing over word unigrams and character trigrams. That one loads no model file, makes no network call, and matches wording rather than meaning.

`XERJ_AUTO_NEURAL=0` or `--embed-mode lexical` keeps lexical, and `--embed-mode neural` refuses to start without the model. `GET /<name>/_xerj_vectors` reports the backend an index runs (`"embedder":"neural"`); on rc.106, so does `GET /v1/embedding/identity?index=<name>`.

## The license and the shape of the binary

XERJ uses the Apache-2.0 license and ships as one native executable. There is no container to pull, no JVM to install and no package manager step between the download and a running node.

| property | value |
| --- | --- |
| license | Apache-2.0 |
| distribution | one native binary |
| wire protocol | Elasticsearch-8 compatible |
| default embedder | from rc.106, the built-in neural model for a new index when the node can load it; else lexical feature hashing |
| topology | single node |

## What XERJ is not

XERJ is single-node. There is no replication, no sharding and no failover, so one host is the whole deployment and a restore from a copy is the recovery plan.

XERJ has no OCR, so a PDF with no text layer produces no text. It never opens archives: a zip or tar of documents stays closed until you extract it. Mail is read rather than refused: `.eml` files and mbox mailboxes, a Google Takeout export included, are detected by content and shipped in v1.0.0-rc.75. PST, OST and Maildir stores are still not handled. It fetches no page from the web. The files must already be on local disk, or in an S3 bucket that `xerj autoindex` reads as a source.

XERJ has no graphical interface. There is no result window and no preview pane, because the intended caller is a program rather than a person at a desk.
