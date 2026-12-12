"""Category 3: Coding — AST Bugs, Long-File Deepening, Noise Sponges & Filename Boost.

Validates all 4 live-confirmed AST bugs + H2H coding friction points on a deterministic
throwaway node + synthetic repo:
1. AST Bug 1: `symbol_passage` on chunked `code@<start>` section (>1,000-line file, `deep_section_rescorer`).
2. AST Bug 2: compact `xerj_def` line numbers with leading `#[derive]` / `@trace_call` attributes.
3. AST Bug 3: MCP `xerj_def` `lang: "rs"` alias parity with `lang: "rust"`.
4. AST Bug 4: `xerj def --brief --kind struct ResponseCacheConfig` flag parsing + no JSONL false hits.
5. `xerj def` does not append a noisy sibling file outline right below the exact match.
6. Long-file `xerj prefetch` on `folding_long.rs` surfaces BOTH production impl (`fold_barred_l`) AND test (`ascii_folding_polish_barred_l_preserves_case_unit_test`) + file-extent cue.
7. Manifest/noise-sponge suppression: `"neon-bench-repo benchmark build hnsw"` puts `benches/all.rs` top-3 above `dissections.json`, `english_words.txt`, `Cargo.toml`, `README.md`.
"""

from __future__ import annotations

import json
import re
import shutil
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, http_json, mcp_stdio_calls, run_cli
from fixtures import build_coding_repo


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
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-ast-"))
    try:
        repo = build_coding_repo(tmp / "repo")
        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ai = run_cli(
                xerj_bin,
                ["autoindex", str(repo), "--url", node.url, "--prefix", "astbench", "--no-graph", "--yes"],
                timeout=60.0,
            )
            assert ai["rc"] in (0, 3), f"autoindex failed: rc={ai['rc']} {ai['stderr']}"
            metrics["autoindex_ms"] = ai["ms"]

            # --- Check 1: AST Bug 1 (`code@<start>` section symbol lookup / passage past line 1000) ---
            # Test via `xerj search` + direct inspection of `code@*` doc and `xerj def`
            r_deep_def = run_cli(xerj_bin, ["def", "--url", node.url, "--prefix", "astbench", "deep_section_rescorer"])
            r_deep_search = run_cli(xerj_bin, ["search", "--url", node.url, "--prefix", "astbench", "deep_section_rescorer"])
            # Also check via `xerj code` / `xerj_code_search` style passage using local git repo if needed,
            # and check `deep_section_rescorer_sentinel_line` visibility!
            has_sentinel = "deep_section_rescorer_sentinel_line" in r_deep_search["stdout"] or "fn deep_section_rescorer" in r_deep_def["stdout"]
            # Check raw ES doc for code@* section + symbol_passage behavior via `xerj corpus` on synthetic git repo
            # Make `repo` a tiny local git repo and run `xerj code` to directly exercise `xccode/passage.rs::symbol_passage`!
            import subprocess
            subprocess.run(["git", "init", "-q"], cwd=str(repo), check=True)
            subprocess.run(["git", "config", "user.email", "bench@example.com"], cwd=str(repo), check=True)
            subprocess.run(["git", "config", "user.name", "Bench"], cwd=str(repo), check=True)
            subprocess.run(["git", "add", "."], cwd=str(repo), check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=str(repo), check=True)
            head_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=str(repo), text=True).strip()
            cdef = tmp / "corpus.json"
            cdef.write_text(
                json.dumps({
                    "corpus": "neon-ast-test",
                    "prefix": "neoncode",
                    "repos": [{"repo": "neon-bench-repo", "url": str(repo), "sha": head_sha, "licence": "Apache-2.0"}],
                }),
                encoding="utf-8",
            )
            c_env = {"XERJ_CODE_HOME": str(tmp / "code-home")}
            run_cli(xerj_bin, ["corpus", "add", "--from", str(cdef)], extra_env=c_env)
            run_cli(xerj_bin, ["corpus", "index", "neon-ast-test", "--url", node.url], extra_env=c_env, timeout=60.0)
            r_code = run_cli(
                xerj_bin,
                ["code", "neon-ast-test", "deep_section_rescorer", "--url", node.url],
                extra_env=c_env,
                timeout=30.0,
            )
            sym_passage_bug = "[no symbol match" in r_code["stdout"] or "deep_section_rescorer_sentinel_line" not in r_code["stdout"]
            checks.append({
                "name": "ast_bug1_symbol_passage_on_chunked_section",
                "passed": not sym_passage_bug,
                "observed": f"no_symbol_match={'[no symbol match' in r_code['stdout']}, sentinel_shown={'deep_section_rescorer_sentinel_line' in r_code['stdout']}",
                "target": "symbol_passage subtracts (start_line - 1) on code@<start> sections and shows deep_section_rescorer body",
            })

            # --- Check 2 & 3: MCP xerj_def compact attribute line numbers + lang:"rs" alias parity ---
            replies = mcp_stdio_calls(
                xerj_bin,
                node.url,
                [
                    {"method": "tools/call", "params": {"name": "xerj_def", "arguments": {"symbol": "ResponseCacheConfig", "prefix": "astbench"}}},
                    {"method": "tools/call", "params": {"name": "xerj_def", "arguments": {"symbol": "refill_bucket", "prefix": "astbench"}}},
                    {"method": "tools/call", "params": {"name": "xerj_def", "arguments": {"symbol": "ResponseCacheConfig", "prefix": "astbench", "lang": "rs"}}},
                    {"method": "tools/call", "params": {"name": "xerj_def", "arguments": {"symbol": "ResponseCacheConfig", "prefix": "astbench", "lang": "rust"}}},
                ],
            )
            t_rust_def = _mcp_tool_text(replies, 2)
            t_py_def = _mcp_tool_text(replies, 3)
            t_lang_rs = _mcp_tool_text(replies, 4)
            t_lang_rust = _mcp_tool_text(replies, 5)

            # In src/cache.rs: line 4 is #[derive(...)], line 5 is #[allow(...)], line 6 is `pub struct ResponseCacheConfig`
            # Bug shows `6: #[derive(Debug, Clone)]` and `8: pub struct ResponseCacheConfig`!
            rust_attr_shifted = bool(re.search(r"6:\s*#\[derive", t_rust_def))
            rust_struct_exact = bool(re.search(r"6:\s*pub struct ResponseCacheConfig", t_rust_def))
            # In src/limiter.py: line 8 is @trace_call, line 9 is `def refill_bucket`
            py_attr_shifted = bool(re.search(r"9:\s*@trace_call", t_py_def))
            checks.append({
                "name": "ast_bug2_compact_def_attribute_line_numbers",
                "passed": rust_struct_exact and (not rust_attr_shifted) and (not py_attr_shifted),
                "observed": f"rust_struct_at_6={rust_struct_exact}, rust_attr_shifted={rust_attr_shifted}, py_attr_shifted={py_attr_shifted}",
                "target": "leading #[derive]/@decorator lines keep their true earlier line numbers matching loc",
            })

            rs_hits = "ResponseCacheConfig" in t_lang_rs
            rust_hits = "ResponseCacheConfig" in t_lang_rust
            checks.append({
                "name": "ast_bug3_mcp_def_lang_alias_parity",
                "passed": rs_hits and rust_hits,
                "observed": f"lang='rs' matched={rs_hits}, lang='rust' matched={rust_hits}",
                "target": "MCP xerj_def normalizes lang='rs' -> 'rust' identically to CLI",
            })

            # --- Check 4: `xerj def --brief --kind struct ResponseCacheConfig` ---
            r_brief = run_cli(
                xerj_bin,
                ["def", "--brief", "--url", node.url, "--prefix", "astbench", "--kind", "struct", "ResponseCacheConfig"],
                cwd=repo,
            )
            brief_ok = (
                r_brief["rc"] == 0
                and "src/cache.rs" in r_brief["stdout"]
                and "struct ResponseCacheConfig" in r_brief["stdout"]
                and "dissections.json" not in r_brief["stdout"]
                and ".log" not in r_brief["stdout"]
            )
            checks.append({
                "name": "ast_bug4_def_brief_flags_and_no_noise_files",
                "passed": brief_ok,
                "observed": f"rc={r_brief['rc']}, out={r_brief['stdout'].strip()[:160]!r}",
                "target": "rc=0, parses --kind struct, returns src/cache.rs with no .json/.log false hits",
            })

            # --- Check 5: `xerj def` does not emit noisy sibling-outline duplicate ---
            r_def_cli = run_cli(xerj_bin, ["def", "--url", node.url, "--prefix", "astbench", "NeonAsciiFolder"])
            has_sibling_dump = "helper_pad_a_1" in r_def_cli["stdout"] and "helper_pad_a_5" in r_def_cli["stdout"]
            checks.append({
                "name": "def_cli_no_noisy_sibling_outline_dump",
                "passed": ("NeonAsciiFolder" in r_def_cli["stdout"]) and (not has_sibling_dump),
                "observed": f"found={'NeonAsciiFolder' in r_def_cli['stdout']}, noisy_sibling_dump={has_sibling_dump}",
                "target": "exact symbol definition without dumping unrelated sibling defs",
            })

            # --- Check 6: Long-file `xerj prefetch` shows BOTH prod impl AND test + file extent ---
            r_long = run_cli(
                xerj_bin,
                [
                    "prefetch", "--url", node.url, "--prefix", "astbench", "--",
                    "how does NeonAsciiFolder handle Polish barred L and how does the unit test check case preservation",
                ],
                cwd=repo,
            )
            has_prod = "fold_barred_l" in r_long["stdout"]
            has_test = "ascii_folding_polish_barred_l_preserves_case_unit_test" in r_long["stdout"]
            has_extent = bool(re.search(r"\bof \d+\s+lines\b|/\d+\s+lines", r_long["stdout"]))
            checks.append({
                "name": "long_file_deepen_shows_prod_and_test_with_extent",
                "passed": has_prod and has_test and has_extent,
                "observed": f"has_prod={has_prod}, has_test={has_test}, has_file_extent_cue={has_extent}",
                "target": "shows BOTH prod impl + test section + file total-lines extent cue",
            })

            # --- Check 7: Noise-sponge demotion on project + topic query ---
            r_noise = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "astbench", "--", "neon-bench-repo benchmark build hnsw"],
                cwd=repo,
            )
            out_n = r_noise["stdout"]
            idx_bench = out_n.find("benches/all.rs")
            idx_sponge = min(
                [p for p in (out_n.find("dissections.json"), out_n.find("english_words.txt"), out_n.find("2026-04-15_cargo_test_full.log")) if p >= 0]
                or [10**9]
            )
            checks.append({
                "name": "coding_prefetch_ranks_bench_above_noise_sponges",
                "passed": idx_bench >= 0 and idx_bench < idx_sponge,
                "observed": f"benches/all.rs pos={idx_bench}, first_sponge_pos={idx_sponge if idx_sponge < 10**9 else -1}",
                "target": "benches/all.rs shown and ranked ahead of dissections.json / english_words.txt / .log",
            })

            # --- Check 8 (rc.105 feedback): Partial identifier search & def (camelCase prefix + snake_case suffix) ---
            r_p_camel = run_cli(xerj_bin, ["def", "--url", node.url, "--prefix", "astbench", "ResponseCache"])
            r_p_snake = run_cli(xerj_bin, ["def", "--url", node.url, "--prefix", "astbench", "cache_watermark"])
            camel_ok = "ResponseCacheConfig" in r_p_camel["stdout"]
            snake_ok = "enforce_cache_watermark" in r_p_snake["stdout"]
            checks.append({
                "name": "partial_identifier_camel_and_snake_match",
                "passed": camel_ok and snake_ok,
                "observed": f"camel_prefix_found={camel_ok}, snake_suffix_found={snake_ok}",
                "target": "partial camelCase ('ResponseCache') and snake_case ('cache_watermark') resolve full symbols",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "coding_ast", "metrics": metrics, "checks": checks}
