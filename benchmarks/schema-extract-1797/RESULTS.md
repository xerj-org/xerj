# Benchmark Results — Schema Extraction with Evidence (`#1797` & `#1790`)

Measured live against a local XERJ node over HTTP (`POST /v1/extract` and `POST /v1/chat/completions`) on the 40 messy vendor/hosting-provider pages in [`dataset.jsonl`](./dataset.jsonl) using [`schema.json`](./schema.json).

## Headline Metrics

| Metric | Measured Value |
|---|---|
| Dataset size | 40 vendor pages (200 total field cells: 174 present, 26 intentionally absent) |
| Field-level Precision | **99.41%** |
| Field-level Recall | **96.55%** |
| Field-level F1 | **97.96%** |
| Overall Exact-Match Accuracy | **97.00%** |
| True-Negative / Not-Found Rate (absent fields) | **100.00%** (26/26) |
| Hallucination Rate (false positives on absent fields) | **0.00%** |
| Schema Violations (`/v1/extract`) | **0 / 40** (0.00%) |
| Schema Violations (`/v1/chat/completions`, `strict: true`) | **0 / 40** (0.00%) |
| Verbatim Byte-Span Citation Fidelity | **100.00%** (169/169) |
| Latency (`/v1/extract`, local HTTP loopback) | mean **4.39 ms**, p50 **3.70 ms**, p95 **5.76 ms**, p99 **23.14 ms** |
| Latency (`/v1/chat/completions`, local HTTP loopback) | mean **3.81 ms**, p50 **3.67 ms**, p95 **4.55 ms** |
| External LLM / API Cost per Call | **$0.00** (in-process deterministic CPU extraction, zero outbound egress) |
| Build Profile | `debug` |

## Per-Field Breakdown

| Field | TP | FP | FN | TN | Precision | Recall | F1 | Accuracy | Not-Found Rate (Absent) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `apply_link` | 33 | 0 | 1 | 6 | 100.0% | 97.1% | 98.5% | 97.5% | 100.0% |
| `contact_email` | 35 | 0 | 1 | 4 | 100.0% | 97.2% | 98.6% | 97.5% | 100.0% |
| `payment_terms` | 33 | 0 | 1 | 6 | 100.0% | 97.1% | 98.5% | 97.5% | 100.0% |
| `starting_price_usd` | 34 | 1 | 2 | 4 | 97.1% | 94.4% | 95.8% | 95.0% | 100.0% |
| `sla_uptime_pct` | 33 | 0 | 1 | 6 | 100.0% | 97.1% | 98.5% | 97.5% | 100.0% |

## Honesty & Scope Notes

- Extraction runs 100% deterministically in-process over caller-supplied text (or local XERJ index hits) with **no generative LLM** and **no outbound HTTP requests**.
- Every `"found"` field is verified against the exact UTF-8 byte slice `&text[start..end] == source_passage` before emission.
- Pages with intentionally absent fields include realistic decoys (privacy/legal URLs, `noreply@` footers, `100% NVMe` marketing percentages, `$50 minimum payout` vs monthly pricing, `Invite-only` / `No SLA offered` / `Contact sales` notices).

## Reproduce

```bash
# Start a local XERJ node (e.g. on :9200), then run:
python3 benchmarks/schema-extract-1797/eval.py --url http://127.0.0.1:9200 --check-openai
```
