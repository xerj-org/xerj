#!/usr/bin/env python3
"""Build `benchmarks/trace-evidence-1789/sample_session.jsonl` from real files
at immutable commit `8ad1b5cd96197b0c3379c38a73e2160f6947d474` in this repo.

Every citation's `file_sha256`, `byte_start`, `byte_end`, `line_start`,
`line_end`, `span_sha256`, and `evidence_receipt_sha256` (RFC 8785 JCS) is
computed directly from `git show <PIN>:<file>` bytes and verified by running:

    xerj trace benchmarks/trace-evidence-1789/sample_session.jsonl --repo .
"""

import hashlib
import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT_DIR = Path(__file__).resolve().parent
PIN = "8ad1b5cd96197b0c3379c38a73e2160f6947d474"
SESSION_ID = "xerj-rc108-trace-1789"


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def jcs(obj) -> bytes:
    """RFC 8785 JCS canonical JSON (exact for ASCII keys, ints, bools, strings, null)."""
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def git_show(rel_path: str) -> bytes:
    return subprocess.check_output(["git", "-C", str(ROOT), "show", f"{PIN}:{rel_path}"])


def pin_line(corpus: str, rel_path: str, line_no: int, excerpt: str) -> dict:
    raw = git_show(rel_path)
    text = raw.decode("utf-8")
    lines = text.splitlines(keepends=True)
    byte_line_start = sum(len(l.encode("utf-8")) for l in lines[: line_no - 1])
    line_str = lines[line_no - 1]
    col = line_str.find(excerpt)
    assert col >= 0, f"{excerpt!r} not found on {rel_path}:{line_no} ({line_str!r})"
    byte_start = byte_line_start + len(line_str[:col].encode("utf-8"))
    byte_end = byte_start + len(excerpt.encode("utf-8"))
    assert raw[byte_start:byte_end] == excerpt.encode("utf-8")
    return {
        "corpus": corpus,
        "repository": "xerj-org/xerj",
        "commit": PIN,
        "file": rel_path,
        "file_sha256": sha256_hex(raw),
        "byte_start": byte_start,
        "byte_end": byte_end,
        "line_start": line_no,
        "line_end": line_no,
        "span_sha256": sha256_hex(raw[byte_start:byte_end]),
    }


def make_receipt(tool_call_id: str, question: str, shown_answer: str, claims: list, citations: list, gaps: list) -> dict:
    entry = {
        "tool_call_id": tool_call_id,
        "question": question,
        "shown_answer": shown_answer,
        "claims": claims,
        "citations": citations,
        "confidence": None,
        "p_min": 0.8,
        "coverage_gaps": gaps,
        "abstain": True,
        "escalate": True,
    }
    payload = {
        "report_version": "xerj-trace-evidence/v1",
        "session_id": SESSION_ID,
        "entries": [entry],
    }
    digest = sha256_hex(jcs(payload))
    return {
        "report_version": "xerj-trace-evidence/v1",
        "session_id": SESSION_ID,
        "entries": [entry],
        "evidence_receipt_sha256": digest,
    }


def main():
    lines = []

    def push(obj):
        lines.append(json.dumps(obj, ensure_ascii=False))

    push({
        "type": "user",
        "sessionId": SESSION_ID,
        "message": {
            "role": "user",
            "content": "Audit calibration bins, PAVA isotonic struct, PinnedCitation schema, trace exit codes, and ask_folder default_prefix in xerj.",
        },
    })

    # 1. Local MCP xerj_def (format: json + evidence_receipt)
    f1 = "engine/crates/xerj-common/src/calibration.rs"
    ex1 = "pub const CALIBRATION_BINS: usize = 10;"
    c1 = pin_line("ax", f1, 57, ex1)
    resp1 = {
        "took": 1,
        "_xerj": {
            "prefix": "ax",
            "corpus_pin": {"kind": "git_commit", "pin": PIN, "repository": "xerj-org/xerj"},
        },
        "hits": {
            "total": {"value": 1, "relation": "eq"},
            "hits": [{
                "_index": "ax-code",
                "_score": 16.4,
                "_source": {"ax_path": f1, "line": 57, "kind": "const", "code": ex1},
            }],
        },
    }
    shown1 = json.dumps(resp1)
    r1 = make_receipt(
        "toolu_1789_01",
        "CALIBRATION_BINS",
        shown1,
        [{"id": "hit-0", "text": ex1, "evidence_indices": [0]}],
        [c1],
        ["question-specific coverage not assessed"],
    )
    push({
        "type": "assistant",
        "sessionId": SESSION_ID,
        "message": {"role": "assistant", "content": [{
            "type": "tool_use",
            "id": "toolu_1789_01",
            "name": "mcp__xerj__xerj_def",
            "input": {"symbol": "CALIBRATION_BINS", "format": "json"},
        }]},
    })
    push({
        "type": "user",
        "sessionId": SESSION_ID,
        "message": {"role": "user", "content": [{
            "type": "tool_result",
            "tool_use_id": "toolu_1789_01",
            "content": [{"type": "text", "text": shown1}],
        }]},
        "toolUseResult": {
            "content": [{"type": "text", "text": shown1}],
            "structuredContent": {"evidence_receipt": r1},
            "isError": False,
        },
    })

    # 2. Local MCP xerj_search (2 hits in calibration.rs + pinned byte spans)
    ex2a = "pub struct IsotonicCalibration {"
    ex2b = "pub fn fit(pairs: &[CalibrationPair]) -> Self {"
    c2a = pin_line("ax", f1, 167, ex2a)
    c2b = pin_line("ax", f1, 179, ex2b)
    resp2 = {
        "took": 2,
        "_xerj": {
            "prefix": "ax",
            "corpus_pin": {"kind": "git_commit", "pin": PIN, "repository": "xerj-org/xerj"},
        },
        "hits": {
            "total": {"value": 2, "relation": "eq"},
            "hits": [
                {
                    "_index": "ax-code",
                    "_score": 14.2,
                    "_source": {"ax_path": f1, "line": 167, "kind": "struct", "code": ex2a},
                },
                {
                    "_index": "ax-code",
                    "_score": 11.8,
                    "_source": {"ax_path": f1, "line": 179, "kind": "function", "code": ex2b},
                },
            ],
        },
    }
    shown2 = json.dumps(resp2)
    r2 = make_receipt(
        "toolu_1789_02",
        "IsotonicCalibration fit PAVA",
        shown2,
        [
            {"id": "hit-0", "text": ex2a, "evidence_indices": [0]},
            {"id": "hit-1", "text": ex2b, "evidence_indices": [1]},
        ],
        [c2a, c2b],
        ["question-specific coverage not assessed"],
    )
    push({
        "type": "assistant",
        "sessionId": SESSION_ID,
        "message": {"role": "assistant", "content": [{
            "type": "tool_use",
            "id": "toolu_1789_02",
            "name": "mcp__xerj__xerj_search",
            "input": {"query": "IsotonicCalibration fit PAVA", "format": "json"},
        }]},
    })
    push({
        "type": "user",
        "sessionId": SESSION_ID,
        "message": {"role": "user", "content": [{
            "type": "tool_result",
            "tool_use_id": "toolu_1789_02",
            "content": [{"type": "text", "text": shown2}],
        }]},
        "toolUseResult": {
            "content": [{"type": "text", "text": shown2}],
            "structuredContent": {"evidence_receipt": r2},
            "isError": False,
        },
    })

    # 3. Hub MCP xerj_hub_def (hub Answer + byte-exact PinnedCitation receipt)
    f3 = "engine/crates/xerj-common/src/hub_evidence.rs"
    ex3 = "pub struct PinnedCitation {"
    c3 = pin_line("xerj", f3, 64, ex3)
    ans3 = {
        "corpus": "xerj",
        "pin_sha": PIN,
        "pin_date": "2026-12-13",
        "age_days": 0,
        "licence_spdx": "Apache-2.0",
        "licence_class": "adapt-with-attribution",
        "answered_from": "local_pack",
        "mode": "def",
        "hits": [{
            "file": f3,
            "line": 64,
            "kind": "struct",
            "text": ex3,
            "value": None,
            "score": 18.0,
            "licence_warning": None,
        }],
        "truncated": False,
        "warnings": [],
    }
    shown3 = f"xerj  pin 2026-12-13 (0 days old)  Apache-2.0  {f3}:64\n{ex3}\nanswered from: local pack"
    r3 = make_receipt(
        "toolu_1789_03",
        "PinnedCitation",
        shown3,
        [{"id": "hit-0", "text": ex3, "evidence_indices": [0]}],
        [c3],
        ["question-specific coverage not assessed"],
    )
    structured3 = dict(ans3)
    structured3["evidence_receipt"] = r3
    push({
        "type": "assistant",
        "sessionId": SESSION_ID,
        "message": {"role": "assistant", "content": [{
            "type": "tool_use",
            "id": "toolu_1789_03",
            "name": "mcp__xerj__xerj_hub_def",
            "input": {"slug": "xerj", "symbol": "PinnedCitation"},
        }]},
    })
    push({
        "type": "user",
        "sessionId": SESSION_ID,
        "message": {"role": "user", "content": [{
            "type": "tool_result",
            "tool_use_id": "toolu_1789_03",
            "content": [{"type": "text", "text": shown3}],
        }]},
        "toolUseResult": {
            "content": [{"type": "text", "text": shown3}],
            "structuredContent": structured3,
            "isError": False,
        },
    })

    # 4. Local CLI `xerj search --json` via Bash covering two files (ask_folder.rs + trace.rs)
    f4a = "engine/crates/xerj-server/src/ask_folder.rs"
    ex4a = "pub fn default_prefix(root: &Path) -> String {"
    f4b = "engine/crates/xerj-hub/src/trace.rs"
    ex4b = "pub const EXIT_VERIFY_FAILED: i32 = 3;"
    c4a = pin_line("ax", f4a, 211, ex4a)
    c4b = pin_line("ax", f4b, 49, ex4b)
    resp4 = {
        "took": 1,
        "_xerj": {
            "prefix": "ax",
            "corpus_pin": {"kind": "git_commit", "pin": PIN, "repository": "xerj-org/xerj"},
        },
        "hits": {
            "total": {"value": 2, "relation": "eq"},
            "hits": [
                {
                    "_index": "ax-code",
                    "_score": 15.1,
                    "_source": {"ax_path": f4a, "line": 211, "kind": "function", "code": ex4a},
                },
                {
                    "_index": "ax-code",
                    "_score": 12.7,
                    "_source": {"ax_path": f4b, "line": 49, "kind": "const", "code": ex4b},
                },
            ],
        },
    }
    shown4 = json.dumps(resp4)
    r4 = make_receipt(
        "toolu_1789_04",
        "xerj search --json \"default_prefix EXIT_VERIFY_FAILED\"",
        shown4,
        [
            {"id": "hit-0", "text": ex4a, "evidence_indices": [0]},
            {"id": "hit-1", "text": ex4b, "evidence_indices": [1]},
        ],
        [c4a, c4b],
        ["question-specific coverage not assessed"],
    )
    push({
        "type": "assistant",
        "sessionId": SESSION_ID,
        "message": {"role": "assistant", "content": [{
            "type": "tool_use",
            "id": "toolu_1789_04",
            "name": "Bash",
            "input": {"command": "xerj search --json \"default_prefix EXIT_VERIFY_FAILED\""},
        }]},
    })
    push({
        "type": "user",
        "sessionId": SESSION_ID,
        "message": {"role": "user", "content": [{
            "type": "tool_result",
            "tool_use_id": "toolu_1789_04",
            "content": shown4,
        }]},
        "toolUseResult": {
            "structuredContent": {"evidence_receipt": r4},
            "isError": False,
        },
    })

    out_path = OUT_DIR / "sample_session.jsonl"
    out_path.write_text("\n".join(lines) + "\n")
    print(f"wrote {out_path} ({len(lines)} lines, pin {PIN})")


if __name__ == "__main__":
    main()
