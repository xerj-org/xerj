"""Category 12: Reference Coding & Corpus Hub End-to-End Agentic Workflow.

Tests the full reference-coding loop an AI agent executes in a real harness:
1. `xerj hub sync` fetches and verifies the signed hub.xerj.org catalogue (>= 100 corpora).
2. `xerj hub find` evaluates candidate repos for a project domain with SPDX licence,
   licence_class (`adapt-with-attribution` vs `approach-only`), pin_date, and ask_for.
3. `xerj hub find` abstains cleanly (`routing: no_coverage`, exit 1) on an uncovered domain.
4. MCP `xerj_hub_find` serves the same discovery from the cached catalogue over stdio JSON-RPC.
5. `xerj corpus add` + `xerj corpus index` clones two peer repos (Apache-2.0 vs GPL-3.0),
   pins 40-char SHAs, and detects both licences accurately in `corpus.json`.
6. `xerj code` returns grounded `file:line` passages — permissive Apache-2.0 without a
   do-not-copy warning, and GPL-3.0 WITH the `adapt the APPROACH, do not copy` banner.
7. `xerj code` returns honest no-match guidance on an absent symbol, and MCP
   `xerj_code_search` returns the grounded passage over stdio JSON-RPC.
8. Staleness refusal: a >30-day-old `indexed_at` stamp is refused with the reindex command,
   and `--stale-ok` is the explicit override.
"""

from __future__ import annotations

import datetime
import json
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, mcp_stdio_calls, run_cli


APACHE_LICENSE = """\
                                 Apache License
                           Version 2.0, January 2004
                        http://www.apache.org/licenses/

   TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION
"""

GPL_LICENSE = """\
                    GNU GENERAL PUBLIC LICENSE
                       Version 3, 29 June 2007

 Copyright (C) 2007 Free Software Foundation, Inc. <https://fsf.org/>
 Everyone is permitted to copy and distribute verbatim copies
 of this license document, but changing it is not allowed.
"""

WAL_RS = """\
//! Write-ahead log rotation and durability helpers.

use std::fs::File;
use std::io;

pub struct WalSegment {
    pub id: u64,
    pub bytes_written: usize,
    pub max_bytes: usize,
}

/// Rotate the active WAL segment, fsync the closed file, and advance the sequence id.
pub fn rotate_wal_segment(seg: &mut WalSegment, file: &File) -> io::Result<u64> {
    if seg.bytes_written >= seg.max_bytes {
        file.sync_all()?;
        seg.id += 1;
        seg.bytes_written = 0;
    }
    Ok(seg.id)
}
"""

RING_RS = """\
//! Fixed-capacity ring buffer for bounded telemetry queues.

pub struct RingBuffer<T> {
    buf: Vec<Option<T>>,
    head: usize,
    cap: usize,
}

/// Push an item into the ring buffer, overwriting the oldest slot when full.
pub fn ring_buffer_push<T>(rb: &mut RingBuffer<T>, item: T) -> usize {
    let idx = rb.head % rb.cap;
    rb.buf[idx] = Some(item);
    rb.head = rb.head.wrapping_add(1);
    idx
}
"""


def _init_git_repo(repo_dir: Path, files: dict[str, str]) -> str:
    repo_dir.mkdir(parents=True, exist_ok=True)
    for rel, content in files.items():
        p = repo_dir / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
    subprocess.run(["git", "init", "-q"], cwd=str(repo_dir), check=True)
    subprocess.run(["git", "config", "user.email", "refbench@example.com"], cwd=str(repo_dir), check=True)
    subprocess.run(["git", "config", "user.name", "RefBench"], cwd=str(repo_dir), check=True)
    subprocess.run(["git", "add", "."], cwd=str(repo_dir), check=True)
    subprocess.run(["git", "commit", "-q", "-m", "initial commit"], cwd=str(repo_dir), check=True)
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=str(repo_dir), text=True).strip()


def _mcp_tool_text(replies: list[dict[str, Any]], call_id: int) -> str:
    for r in replies:
        if r.get("id") == call_id:
            content = r.get("result", {}).get("content", [])
            if content and isinstance(content, list):
                return str(content[0].get("text", ""))
            return json.dumps(r)
    return ""


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-refcode-"))
    try:
        hub_home = tmp / "hub-home"
        code_home = tmp / "code-home"
        hub_env = {"XERJ_HUB_HOME": str(hub_home)}
        code_env = {"XERJ_CODE_HOME": str(code_home), "XERJ_HUB_HOME": str(hub_home)}

        # --- Check 1: `xerj hub sync` refreshes and verifies signed hub.xerj.org catalogue ---
        r_sync = run_cli(xerj_bin, ["hub", "sync"], extra_env=hub_env, timeout=30.0)
        cat_path = hub_home / "catalogue.json"
        corpora_count = 0
        if cat_path.exists():
            try:
                corpora_count = len(json.loads(cat_path.read_text(encoding="utf-8")).get("corpora", []))
            except Exception:
                corpora_count = 0
        metrics["hub_sync_ms"] = r_sync["ms"]
        metrics["hub_corpora_count"] = corpora_count
        checks.append({
            "name": "hub_sync_signed_catalogue",
            "passed": r_sync["rc"] == 0 and corpora_count >= 100,
            "observed": f"rc={r_sync['rc']}, corpora={corpora_count}, ms={r_sync['ms']}",
            "target": "rc=0, signed catalogue with >= 100 corpora",
        })

        # --- Check 2: `xerj hub find` evaluates repos with licence_spdx + licence_class ---
        r_find = run_cli(
            xerj_bin,
            ["hub", "find", "rust full text search inverted index", "--k", "5", "--json"],
            extra_env=hub_env,
            timeout=15.0,
        )
        find_obj: dict[str, Any] = {}
        try:
            find_obj = json.loads(r_find["stdout"])
        except Exception:
            pass
        corpora_hits = find_obj.get("corpora", [])
        top_slug = corpora_hits[0].get("slug", "") if corpora_hits else ""
        has_eval_fields = bool(
            corpora_hits
            and all(
                c.get("licence_spdx") and c.get("licence_class") and c.get("pin_date") and c.get("ask_for")
                for c in corpora_hits[:3]
            )
        )
        metrics["hub_find_ms"] = r_find["ms"]
        checks.append({
            "name": "hub_find_evaluates_repos_with_licence_and_class",
            "passed": r_find["rc"] == 0 and find_obj.get("routing") == "confident" and top_slug == "xerj-search" and has_eval_fields,
            "observed": f"rc={r_find['rc']}, routing={find_obj.get('routing')}, top={top_slug}, eval_fields={has_eval_fields}",
            "target": "rc=0, routing=confident, top=xerj-search with licence_spdx/licence_class/pin_date/ask_for",
        })

        # --- Check 3: `xerj hub find` abstains cleanly on uncovered domain ---
        r_miss = run_cli(
            xerj_bin,
            ["hub", "find", "quantum flux capacitor hyperdrive telemetry", "--k", "3"],
            extra_env=hub_env,
            timeout=15.0,
        )
        miss_out = r_miss["stdout"] + "\n" + r_miss["stderr"]
        checks.append({
            "name": "hub_find_abstains_on_uncovered_topic",
            "passed": r_miss["rc"] == 1 and "no_coverage" in miss_out and "xerj autoindex" in miss_out,
            "observed": f"rc={r_miss['rc']}, has_no_coverage={'no_coverage' in miss_out}",
            "target": "rc=1, routing: no_coverage + points to xerj autoindex",
        })

        # --- Check 4 & 5-8: Spin up throwaway node for MCP hub_find + local reference corpus ---
        repo_apache = tmp / "repos" / "peer-apache"
        repo_gpl = tmp / "repos" / "peer-gpl"
        sha_apache = _init_git_repo(repo_apache, {"LICENSE": APACHE_LICENSE, "src/wal.rs": WAL_RS})
        sha_gpl = _init_git_repo(repo_gpl, {"LICENSE": GPL_LICENSE, "src/ring.rs": RING_RS})

        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            # --- Check 4: MCP `xerj_hub_find` offline discovery ---
            mcp_hub_replies = mcp_stdio_calls(
                xerj_bin,
                node.url,
                [
                    {
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "tools/call",
                        "params": {
                            "name": "xerj_hub_find",
                            "arguments": {"question": "rust full text search inverted index", "k": 3},
                        },
                    }
                ],
                extra_env=code_env,
            )
            hub_mcp_text = _mcp_tool_text(mcp_hub_replies, 10)
            checks.append({
                "name": "mcp_hub_find_works_offline_from_synced_catalogue",
                "passed": "xerj-search" in hub_mcp_text and ("MIT" in hub_mcp_text or "Apache" in hub_mcp_text),
                "observed": f"len={len(hub_mcp_text)}, has_xerj_search={'xerj-search' in hub_mcp_text}",
                "target": "MCP xerj_hub_find returns xerj-search + licence metadata",
            })

            # --- Check 5: `xerj corpus add` + `xerj corpus index` licence detection ---
            r_add = run_cli(
                xerj_bin,
                ["corpus", "add", "ref-peers", str(repo_apache), str(repo_gpl)],
                extra_env=code_env,
                timeout=30.0,
            )
            r_idx = run_cli(
                xerj_bin,
                ["corpus", "index", "ref-peers", "--url", node.url],
                extra_env=code_env,
                timeout=60.0,
            )
            cjson_path = code_home / "corpora" / "ref-peers" / "corpus.json"
            licences: dict[str, str] = {}
            shas_ok = False
            if cjson_path.exists():
                cobj = json.loads(cjson_path.read_text(encoding="utf-8"))
                for r in cobj.get("repos", []):
                    licences[r.get("repo", "")] = str(r.get("licence", ""))
                shas_ok = (
                    len(cobj.get("repos", [])) == 2
                    and all(len(str(r.get("sha", ""))) == 40 for r in cobj.get("repos", []))
                )
            apache_ok = "apache" in licences.get("peer-apache", "").lower()
            gpl_ok = "gpl" in licences.get("peer-gpl", "").lower()
            metrics["corpus_index_ms"] = r_idx["ms"]
            checks.append({
                "name": "corpus_add_and_index_detects_apache_vs_gpl_licences",
                "passed": r_add["rc"] == 0 and r_idx["rc"] in (0, 3) and shas_ok and apache_ok and gpl_ok,
                "observed": f"add_rc={r_add['rc']}, idx_rc={r_idx['rc']}, licences={licences}, shas_40={shas_ok}",
                "target": "add=0, index=0|3, 40-char SHAs, Apache-2.0 + GPL-3.0 detected",
            })

            # --- Check 6: `xerj code` file:line passages + GPL do-not-copy banner ---
            r_apache = run_cli(
                xerj_bin,
                ["code", "ref-peers", "rotate_wal_segment fsync", "--url", node.url],
                extra_env=code_env,
                timeout=15.0,
            )
            r_gpl = run_cli(
                xerj_bin,
                ["code", "ref-peers", "ring_buffer_push", "--url", node.url],
                extra_env=code_env,
                timeout=15.0,
            )
            apache_out = r_apache["stdout"]
            gpl_out = r_gpl["stdout"]
            apache_hit = "wal.rs" in apache_out and "rotate_wal_segment" in apache_out and "do not copy" not in apache_out.lower()
            gpl_hit = "ring.rs" in gpl_out and "ring_buffer_push" in gpl_out and "do not copy" in gpl_out.lower()
            metrics["xerj_code_ms"] = r_apache["ms"]
            checks.append({
                "name": "xerj_code_returns_file_line_and_licence_banner_on_gpl_only",
                "passed": r_apache["rc"] == 0 and r_gpl["rc"] == 0 and apache_hit and gpl_hit,
                "observed": f"apache_hit={apache_hit}, gpl_hit_with_banner={gpl_hit}, ms={r_apache['ms']}",
                "target": "Apache-2.0 passage with no warning; GPL-3.0 passage WITH do-not-copy banner",
            })

            # --- Check 7: Honest no-match + MCP `xerj_code_search` ---
            r_nomatch = run_cli(
                xerj_bin,
                ["code", "ref-peers", "nonexistent_quantum_flux_symbol_xyz", "--url", node.url],
                extra_env=code_env,
                timeout=15.0,
            )
            nomatch_out = (r_nomatch["stdout"] + "\n" + r_nomatch["stderr"]).lower()
            nomatch_honest = (
                "wal.rs" not in nomatch_out
                and "ring.rs" not in nomatch_out
                and (
                    "no match" in nomatch_out
                    or "0 hits" in nomatch_out
                    or "nothing matched" in nomatch_out
                    or "no hits" in nomatch_out
                    or "no passage" in nomatch_out
                    or "0 results" in nomatch_out
                    or "0/" in nomatch_out
                    or "not found" in nomatch_out
                    or "didn't match" in nomatch_out
                    or "did not match" in nomatch_out
                )
            )

            mcp_code_replies = mcp_stdio_calls(
                xerj_bin,
                node.url,
                [
                    {
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": {
                            "name": "xerj_code_search",
                            "arguments": {"corpus": "ref-peers", "query": "rotate_wal_segment"},
                        },
                    }
                ],
                extra_env=code_env,
            )
            mcp_code_text = _mcp_tool_text(mcp_code_replies, 2)
            mcp_code_ok = "wal.rs" in mcp_code_text and "rotate_wal_segment" in mcp_code_text
            checks.append({
                "name": "xerj_code_honest_no_match_and_mcp_code_search",
                "passed": nomatch_honest and mcp_code_ok,
                "observed": f"nomatch_honest={nomatch_honest} (out={nomatch_out[:120]!r}), mcp_code_ok={mcp_code_ok}",
                "target": "Honest no-match without fake hits + MCP xerj_code_search returns wal.rs",
            })

            # --- Check 8: 30-day staleness refusal + `--stale-ok` override ---
            state_path = code_home / "state" / "ref-peers.json"
            stale_refused = False
            stale_ok_passed = False
            if state_path.exists():
                st = json.loads(state_path.read_text(encoding="utf-8"))
                old_ts = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=35)).strftime("%Y-%m-%dT%H:%M:%SZ")
                for key in ("indexed_at", "built_at", "updated_at"):
                    if key in st:
                        st[key] = old_ts
                if "indexed_at" not in st:
                    st["indexed_at"] = old_ts
                state_path.write_text(json.dumps(st), encoding="utf-8")

                r_stale = run_cli(
                    xerj_bin,
                    ["code", "ref-peers", "rotate_wal_segment", "--url", node.url],
                    extra_env=code_env,
                    timeout=15.0,
                )
                stale_msg = (r_stale["stdout"] + "\n" + r_stale["stderr"]).lower()
                stale_refused = r_stale["rc"] != 0 and ("stale" in stale_msg or "old" in stale_msg) and "corpus index" in stale_msg

                r_override = run_cli(
                    xerj_bin,
                    ["code", "ref-peers", "rotate_wal_segment", "--stale-ok", "--url", node.url],
                    extra_env=code_env,
                    timeout=15.0,
                )
                stale_ok_passed = r_override["rc"] == 0 and "rotate_wal_segment" in r_override["stdout"]

            checks.append({
                "name": "xerj_code_refuses_stale_corpus_and_stale_ok_overrides",
                "passed": stale_refused and stale_ok_passed,
                "observed": f"stale_refused={stale_refused}, stale_ok_passed={stale_ok_passed}",
                "target": "35-day-old corpus refused with reindex hint; --stale-ok succeeds",
            })

    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {
        "category": "reference_coding",
        "checks": checks,
        "metrics": metrics,
    }
