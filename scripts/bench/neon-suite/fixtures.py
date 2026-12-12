"""Deterministic synthetic fixtures for the Neon All-Use-Cases validation suite.

Zero external downloads, zero sealed eval sets, reproducible on any machine.
"""

from __future__ import annotations

import math
from pathlib import Path


def build_coding_repo(root: Path) -> Path:
    """Create a realistic multi-language repo with long chunked files + noise sponges."""
    (root / "src").mkdir(parents=True, exist_ok=True)
    (root / "src" / "sub").mkdir(parents=True, exist_ok=True)
    (root / "benches").mkdir(parents=True, exist_ok=True)
    (root / "docs" / "research").mkdir(parents=True, exist_ok=True)
    (root / "reports").mkdir(parents=True, exist_ok=True)
    (root / "examples").mkdir(parents=True, exist_ok=True)

    # 1. Attributed Rust structs/fns (tests compact xerj_def attribute line-shift bug!)
    (root / "src" / "cache.rs").write_text(
        """//! Bounded query cache and memory guardrails.

/// Configuration for the bounded response cache.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ResponseCacheConfig {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl Default for ResponseCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 4096,
            max_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Evicts oldest cache entries when memory pressure exceeds the watermark.
#[inline]
pub fn enforce_cache_watermark(used_bytes: usize, cfg: &ResponseCacheConfig) -> bool {
    used_bytes > cfg.max_bytes
}
""",
        encoding="utf-8",
    )

    # 2. Long (>1,250-line) Rust file that triggers autoindex `code@<start>` sectioning!
    #    - Production symbol near line 40 (with #[derive])
    #    - Second production symbol near line 620 (section 2)
    #    - Third production symbol near line 1120 (section 3, tests symbol_passage offset bug!)
    #    - Unit test module near line 1200 mentioning Polish barred L + unit test (tests deepen #[cfg(test)] trap!)
    lines: list[str] = [
        "//! Text normalization and ASCII folding pipeline.",
        "",
        "/// Folding filter that normalizes Latin Extended-A characters including Polish barred L.",
        "#[derive(Debug, Default, Clone)]",
        "pub struct NeonAsciiFolder {",
        "    pub preserve_case: bool,",
        "}",
        "",
        "impl NeonAsciiFolder {",
        "    /// Fold Latin Extended-A characters (e.g. Polish Ł/ł -> L/l when preserve_case is true).",
        "    pub fn fold_barred_l(&self, input: &str) -> String {",
        "        let mut out = String::with_capacity(input.len());",
        "        for ch in input.chars() {",
        "            match ch {",
        "                'Ł' => out.push(if self.preserve_case { 'L' } else { 'l' }),",
        "                'ł' => out.push('l'),",
        "                'Ó' => out.push(if self.preserve_case { 'O' } else { 'o' }),",
        "                'ó' => out.push('o'),",
        "                other => out.push(other),",
        "            }",
        "        }",
        "        out",
        "    }",
        "}",
        "",
    ]
    # Pad cleanly to line ~600 with benign helper stubs
    for i in range(1, 145):
        lines.extend([
            f"pub fn helper_pad_a_{i}(x: u64) -> u64 {{",
            f"    // filler normalization stage {i}",
            f"    x.wrapping_add({i})",
            "}",
        ])
    # Symbol in section 2 (~line 605)
    lines.extend([
        "/// Computes adaptive token budget for mid-file section verification.",
        "#[must_use]",
        "pub fn compute_midfile_budget(tokens: usize, cap: usize) -> usize {",
        "    tokens.min(cap)",
        "}",
        "",
    ])
    # Pad cleanly to line ~1120 (section 3 -> code@1002!)
    for i in range(1, 128):
        lines.extend([
            f"pub fn helper_pad_b_{i}(y: u64) -> u64 {{",
            f"    // filler compaction stage {i}",
            f"    y.wrapping_mul({i})",
            "}",
        ])
    # Symbol in section 3 (~line 1125) — tests symbol_passage offset bug on code@1002!
    lines.extend([
        "/// Deep-section symbol used to verify AST passage slicing past line 1000.",
        "pub fn deep_section_rescorer(score: f64, boost: f64) -> f64 {",
        "    // deep_section_rescorer_sentinel_line",
        "    (score * boost).max(0.0)",
        "}",
        "",
        "#[cfg(test)]",
        "mod tests {",
        "    use super::*;",
        "",
        "    #[test]",
        "    fn ascii_folding_polish_barred_l_preserves_case_unit_test() {",
        "        let folder = NeonAsciiFolder { preserve_case: true };",
        "        assert_eq!(folder.fold_barred_l(\"Łódź\"), \"Lodz\");",
        "        assert_eq!(folder.fold_barred_l(\"łódź\"), \"lodz\");",
        "    }",
        "}",
        "",
    ])
    (root / "src" / "folding_long.rs").write_text("\n".join(lines), encoding="utf-8")

    # 3. Many matches in one file (tests `xerj rg` silent 4-20 per-file cap!)
    many_lines = ["//! Caller table for exhaustive grep verification."]
    for i in range(1, 46):
        many_lines.append(f"pub fn caller_site_{i:02d}() -> usize {{ enforce_cache_watermark({i * 100}, &Default::default()) as usize }}")
    (root / "src" / "callers.rs").write_text("\n".join(many_lines) + "\n", encoding="utf-8")

    # 4. Python file with decorator (tests compact xerj_def decorator line shift!)
    (root / "src" / "limiter.py").write_text(
        """\"\"\"Token-bucket limiter.\"\"\"


def trace_call(fn):
    return fn


@trace_call
def refill_bucket(tokens: int, capacity: int) -> int:
    \"\"\"Refill token bucket up to capacity.\"\"\"
    return min(tokens + 10, capacity)
""",
        encoding="utf-8",
    )

    # 5. Subdir target (tests `-g '!sub/**'` glob exclusion in xerj rg!)
    (root / "src" / "sub" / "ignored_target.rs").write_text(
        "pub const GLOB_TRAP_TOKEN: &str = \"GLOB_TRAP_VALUE_IN_SUB\";\n",
        encoding="utf-8",
    )
    (root / "src" / "kept_target.rs").write_text(
        "pub const GLOB_TRAP_TOKEN: &str = \"GLOB_TRAP_VALUE_IN_ROOT\";\n",
        encoding="utf-8",
    )

    # 6. Bench file holding topic words without repo name (tests manifest/README crowding!)
    (root / "benches" / "all.rs").write_text(
        """//! Benchmark harness for HNSW graph construction and query throughput.

pub fn bench_build_hnsw_graph(n: usize) -> usize {
    // build hnsw benchmark loop
    n * 16
}
""",
        encoding="utf-8",
    )

    # 7. Realistic noise sponges (dissections.json, old .log, english_words.txt, manifests)
    (root / "README.md").write_text(
        "# neon-bench-repo\n\nOverview of neon-bench-repo. See src/cache.rs and benches/all.rs.\n",
        encoding="utf-8",
    )
    (root / "Cargo.toml").write_text(
        '[package]\nname = "neon-bench-repo"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (root / "docs" / "research" / "dissections.json").write_text(
        '{"records": [\n'
        '  {"tool": "Upstash", "text": "pricing tiers enterprise SLA cargo test commit push cache watermark"},\n'
        '  {"tool": "Weaviate", "text": "neon-bench-repo hnsw benchmark build GraphQL pricing credit policy"},\n'
        '  {"tool": "Pinecone", "text": "run cargo test commit changes enforce_cache_watermark ascii folding"}\n'
        ']}\n',
        encoding="utf-8",
    )
    (root / "reports" / "2026-04-15_cargo_test_full.log").write_text(
        "\n".join(
            [
                "error[E0308]: mismatched types expected u64 found usize",
                "running 42 tests for NeonAsciiFolder and enforce_cache_watermark",
                "test result: FAILED. enforce_cache_watermark timed out",
            ]
            * 10
        )
        + "\n",
        encoding="utf-8",
    )
    (root / "examples" / "english_words.txt").write_text(
        "\n".join([
            "benchmark", "build", "cache", "commit", "durability", "folding",
            "graph", "hnsw", "memory", "polish", "pricing", "threshold", "throttling", "watermark",
        ])
        + "\n",
        encoding="utf-8",
    )
    # Comments-only file mentioning enforce_cache_watermark (tests comment demotion in xerj rg!)
    (root / "src" / "comments_only.rs").write_text(
        "\n".join(
            [f"// Note {i}: consider calling enforce_cache_watermark later for memory safety." for i in range(1, 25)]
        )
        + "\n",
        encoding="utf-8",
    )
    return root


def build_corp_second_brain(root: Path) -> Path:
    """Create a realistic Corp Brain + Second Brain vault with wikilinks, mdlinks,
    superseding docs, nested ../README.md traps, external AGENTS.md prose mentions,
    and a noisy third-party Reddit JSONL dump.
    """
    (root / "docs" / "design").mkdir(parents=True, exist_ok=True)
    (root / "docs" / "research" / "nested").mkdir(parents=True, exist_ok=True)
    (root / "playbooks").mkdir(parents=True, exist_ok=True)
    (root / "feedback").mkdir(parents=True, exist_ok=True)

    # Root README.md and AGENTS.md (hub-poisoning trap targets for pathcite@1!)
    (root / "README.md").write_text(
        """# Atlas Search Engine

See the latest benchmark summary in [SCORECARD](./playbooks/SCORECARD.md) and the full write-up
in [Mixed Read-Under-Write Finding](./playbooks/MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md).

Architecture overview: [Architecture](./docs/architecture.md).
""",
        encoding="utf-8",
    )
    (root / "AGENTS.md").write_text(
        "# Atlas Agent Guide\n\nFollow standard test gates before submitting PRs.\n",
        encoding="utf-8",
    )

    # Nested README.md that ../README.md inside docs/research/nested/report.md SHOULD resolve to!
    (root / "docs" / "research" / "README.md").write_text(
        "# Competitor Research Index\n\nNotes on third-party tools studied in Q3.\n",
        encoding="utf-8",
    )
    (root / "docs" / "research" / "nested" / "report.md").write_text(
        """# Third-Party Tool Dissection

See overview in [research index](../README.md).
External projects like PostHog ship an `AGENTS.md` and Algolia ships a `README.md` with per-seat pricing tiers and 99.99% enterprise SLA credit policies.
""",
        encoding="utf-8",
    )

    # Superseding policies (Corp Brain freshness + Second Brain wikilink/supersedes!)
    (root / "docs" / "policy-v1.md").write_text(
        """# Retention & Compaction Policy v1 (2026-06-01)

Status: SUPERSEDED BY [[policy-v2]] (see [Policy v2](./policy-v2.md)).

## Rules
- Snapshot retention window: 7 days.
- Merge compression default: `fast` (LZ4).
- Flood stage watermark: 90%.
""",
        encoding="utf-8",
    )
    (root / "docs" / "policy-v2.md").write_text(
        """# Retention & Compaction Policy v2 (2026-12-01)

Status: CURRENT (supersedes [[policy-v1]]).

## Rules

| Setting | Value | Effective Date |
|---|---|---|
| Snapshot retention window | 30 days | 2026-12-01 |
| Merge compression default | `best` (zstd level 6) | 2026-12-01 |
| Flood stage watermark | 95% (warning 82%) | 2026-12-01 |
""",
        encoding="utf-8",
    )

    # Linked architecture + spec (multi-hop Second Brain traversal!)
    (root / "docs" / "architecture.md").write_text(
        """# Atlas Architecture

Our memory and graph subsystem follows [Brain Spec](./design/BRAIN_SPEC.md) and
compaction follows [Policy v2](./policy-v2.md).

## Sections
"""
        + "\n".join(f"\n### Note {i}\nBackground design paragraph {i} covering storage durability.\n" for i in range(1, 25))
        + "\n## Linked References\n\nSee [Console Reader](./CONSOLE_READER.md) for UI guest constraints.\n",
        encoding="utf-8",
    )
    (root / "docs" / "design" / "BRAIN_SPEC.md").write_text(
        """# Brain Spec

- Maximum traversal hops: `GRAPH_MAX_HOPS = 2`.
- Edge ID derivation: deterministic `xxh3_128("xg1\\0" src "\\0" type "\\0" dst "\\0" valid_at_ms)`.
- Guest shares are strictly read-only and exclude `autoindex-catalog`.
""",
        encoding="utf-8",
    )
    (root / "docs" / "CONSOLE_READER.md").write_text(
        """# Console Reader

Guest mode allows read-only search and 1-hop `ego` traversal only; write routes return HTTP 403.
""",
        encoding="utf-8",
    )

    # Playbooks: Older July 1 mirage finding vs Newer July 8 canonical finding + SCORECARD.md
    (root / "playbooks" / "SCORECARD.md").write_text(
        """# Head-to-Head Scorecard

Latest closed-loop result: **55 WIN / 26 TIE / 4 LOSE / 3 N/A**.
All 4 losses are mixed read-under-write p99 cells, documented in
[MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md](./MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md).
""",
        encoding="utf-8",
    )
    (root / "playbooks" / "CRITICAL_FINDING_read_perf_cache_mirage.md").write_text(
        """# CRITICAL FINDING (2026-07-01): Read-perf wins were a query-cache mirage

Historical finding from 2026-07-01: writes invalidated query_cache, causing reads to collapse to 5–137 s under sustained write.
Fixed before the 2026-07-08 mixed read-under-write re-measurement.
""",
        encoding="utf-8",
    )
    (root / "playbooks" / "MIXED_READ_UNDER_WRITE_FINDING_2026-07-08.md").write_text(
        """# Mixed Read-Under-Write Finding (2026-07-08)

Canonical analysis of the 4 remaining p99 losses (`match_all` 13.57 ms vs 3.45 ms, `term` 14.20 ms vs 3.90 ms, `bool` 16.80 ms vs 4.50 ms, `terms_agg` 21.10 ms vs 6.20 ms).
Root cause: memtable lock contention during concurrent refresh bursts.
""",
        encoding="utf-8",
    )

    # Noise sponge JSONL (simulates raw Reddit scrape matching 'pricing', 'SLA', 'credit')
    (root / "feedback" / "reddit_raw.jsonl").write_text(
        "\n".join(
            [
                '{"id":"r1","text":"My orchid pricing and enterprise SLA credit policy question on reddit"}',
                '{"id":"r2","text":"Per-seat pricing tiers 99.99% uptime SLA guarantee for Process Hacker forum"}',
                '{"id":"r3","text":"Old scorecard read under write benchmark discussion from 2024"}',
            ]
            * 15
        )
        + "\n",
        encoding="utf-8",
    )
    return root


def synthetic_memory_notes() -> list[tuple[str, str, str]]:
    """15 realistic engineering notes including a clear v1 -> v2 contradiction."""
    return [
        ("01-deploy-config-v1.md", "2026-11-10T09:00:00Z",
         "# Staging Deploy Config (Initial)\nCanonical staging ES port: 19260. Default merge compression: fast (LZ4). Default embedder: lexical.\n"),
        ("02-ci-timeouts.md", "2026-11-12T10:00:00Z",
         "# CI Timeouts\nEvery GitHub workflow job must declare timeout-minutes enforced by workflow-timeout-guard.py.\n"),
        ("03-tls-renewal.md", "2026-11-14T11:00:00Z",
         "# TLS Certificate Renewal\nMirror cert renews every Tuesday 03:00 UTC via DNS-01 token CF_STG_2026Q4. Owner: Priya Raman.\n"),
        ("04-snapshot-gc.md", "2026-11-16T12:00:00Z",
         "# Snapshot Orphan GC\nRun `xerj storage gc --index logs-prod --yes` weekly with 24h grace window. Owner: Marcus Chen.\n"),
        ("05-bulk-limits.md", "2026-11-18T13:00:00Z",
         "# Bulk Ingest Limits\nStandard client bulk cap is 8 MiB / 2,500 docs; migration window 01:00-05:00 UTC allows 12 MiB with Elena Kovacs approval.\n"),
        ("06-bench-host.md", "2026-11-20T14:00:00Z",
         "# Benchmark Host\narm64-runner-07: use -j 16 and keep data dirs on /mnt/nvme1, never /tmp tmpfs.\n"),
        ("07-security-audit.md", "2026-11-22T15:00:00Z",
         "# Security Audit\nadmin.key mode 0600, never logged; xerj share refuses --insecure with HTTP 409; MCP HTTP requires XERJ_MCP_TOKEN off loopback.\n"),
        ("08-alerts.md", "2026-11-24T16:00:00Z",
         "# Production Alerts\nDisk flood stage 95% (warning 82%); bulk p99 > 2.5 s for 5 min; memory governor > 10 trips/hour.\n"),
        ("09-escalations.md", "2026-11-26T17:00:00Z",
         "# Escalation Contacts\nWAL/Storage: Marcus Chen; HNSW/Neural: Sofia Lindholm; MCP/Hooks: Devon Park.\n"),
        ("10-release-gate.md", "2026-11-28T18:00:00Z",
         "# Release Gate\nES-YAML conformance must stay at 0 failed; mcp-schema-check.sh must pass with zero drift; no Co-Authored-By trailers.\n"),
        ("11-sdk-retries.md", "2026-11-30T19:00:00Z",
         "# SDK Retries\nSearch timeout 4000 ms; bulk timeout 60 s with 250 ms exponential backoff (max 3 retries on 429/503; never retry 400).\n"),
        ("12-incident-2291.md", "2026-12-02T20:00:00Z",
         "# Incident INC-2291\nStaging ingest stalled because /var/lib/xerj/snap-repo filled data volume to 100%; mitigated by moving snapshots to /mnt/snap2.\n"),
        ("13-s3-fencing.md", "2026-12-04T21:00:00Z",
         "# Object Storage Writer Fencing\nR2/S3 segment bundles use optimistic writer epoch fencing so stale writers abort before publishing manifests.\n"),
        ("14-query-cache-rule.md", "2026-12-06T22:00:00Z",
         "# Benchmark Cache Rule\nAlways start timed nodes with XERJ_DISABLE_QUERY_CACHE=1 and verify xerj_query_cache_hits == 0 in /v1/metrics.\n"),
        ("15-deploy-config-v2.md", "2026-12-09T18:30:00Z",
         "# Staging Deploy Config Update (Supersedes 01-deploy-config-v1.md)\nCanonical staging ES port moved to 19560. Default merge compression changed to best (zstd level 6). Default embedder changed to auto -> neural BERT.\n"),
    ]


def deterministic_unit_vec(seed: int, dim: int = 32) -> list[float]:
    """Generate a deterministic normalized vector for HNSW hydration benchmarking."""
    raw = [math.sin((seed + 1) * (d + 1) * 0.3713) + 0.5 * math.cos((seed + 3) * (d + 2) * 0.1931) for d in range(dim)]
    norm = math.sqrt(sum(v * v for v in raw)) or 1.0
    return [round(v / norm, 6) for v in raw]
