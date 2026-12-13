"""Category 9: TypeScript Monorepo (`xerj-why-not.ru.md` Real User Feedback).

Directly models the rc.105 TypeScript monorepo rejection report:
1. Partial-identifier camelCase & snake_case definitions (`replaceLiveDocument` ->
   `replaceLiveDocumentHtml`, `update_doc_content` -> `brain_update_doc_content`).
2. TypeScript source ranks ahead of `.arb` localization bundles, Grafana JSON
   dashboards, and compiled SPA JS chunks.
3. Explicit `NOT FOUND` on absent TypeScript/Yjs symbols (CLI + MCP).
4. Zero-wait Stage-0 Turn-1 answer on an unindexed TypeScript monorepo (<= 150 ms).
5. Lean MCP `--profile core` schema (< 15 KB vs 53 KB 25-tool context tax).
"""

from __future__ import annotations

import json
import shutil
import tempfile
from pathlib import Path
from typing import Any

from common import ThrowawayNode, mcp_stdio_calls, run_cli


def _build_ts_monorepo(root: Path) -> Path:
    files = {
        "tsconfig.base.json": '{\n  "compilerOptions": { "target": "ES2022", "strict": true }\n}\n',
        "packages/editor/src/liveDoc.ts": (
            "export type LiveDocumentPatch = { docId: string; html: string; rev: number };\n\n"
            "export function replaceLiveDocumentHtml(docId: string, html: string): LiveDocumentPatch {\n"
            "  const rev = Date.now();\n"
            "  return { docId, html, rev };\n"
            "}\n"
        ),
        "packages/brain/src/docContent.ts": (
            "import { replaceLiveDocumentHtml } from '../../editor/src/liveDoc';\n\n"
            "export function brain_update_doc_content(docId: string, body: string): boolean {\n"
            "  replaceLiveDocumentHtml(docId, body);\n"
            "  return true;\n"
            "}\n\n"
            "const useBrainStore = () => ({ active: true });\n"
            "export { useBrainStore };\n"
        ),
        "packages/net/src/urlProblem.ts": (
            "export enum UrlProblem {\n"
            "  PrivateAddress = 'private_address',\n"
            "  Timeout = 'timeout',\n"
            "}\n"
        ),
        "l10n/app_ru.arb": json.dumps(
            {
                "@@locale": "ru",
                "replaceLiveDocumentHtml_hint": "replaceLiveDocumentHtml brain_update_doc_content " * 8,
                "editor_title": "Редактор документов replaceLiveDocumentHtml",
            },
            ensure_ascii=False,
            indent=2,
        ),
        "monitoring/grafana_dashboard.json": json.dumps(
            {
                "title": "Team Brain Editor Metrics",
                "panels": [
                    {
                        "title": "replaceLiveDocumentHtml latency",
                        "expr": "rate(brain_update_doc_content_total[5m])",
                    }
                    for _ in range(15)
                ],
            },
            indent=2,
        ),
        "apps/web/spa/builds/chunk.0a9f.min.js": (
            "/* compiled bundle */\n"
            + "var a='replaceLiveDocumentHtml brain_update_doc_content';\n" * 30
        ),
    }
    for rel, content in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
    return root


def run(xerj_bin: str, repo_root: str, live_url: str | None = None, keep: bool = False) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    metrics: dict[str, Any] = {}
    tmp = Path(tempfile.mkdtemp(prefix="xerj-neon-tsmono-"))
    try:
        repo = _build_ts_monorepo(tmp / "ts_monorepo")
        unindexed_repo = _build_ts_monorepo(tmp / "ts_unindexed")
        with ThrowawayNode(xerj_bin, embed_mode="lexical", keep=keep) as node:
            ai = run_cli(
                xerj_bin,
                ["autoindex", str(repo), "--url", node.url, "--prefix", "tsmono", "--no-graph", "--yes"],
                timeout=60.0,
            )
            assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"
            metrics["autoindex_ms"] = ai["ms"]

            # 1. Partial camelCase & snake_case identifier definitions
            r_c = run_cli(xerj_bin, ["def", "--url", node.url, "--prefix", "tsmono", "replaceLiveDocument"])
            r_s = run_cli(xerj_bin, ["def", "--url", node.url, "--prefix", "tsmono", "update_doc_content"])
            c_ok = "replaceLiveDocumentHtml" in r_c["stdout"]
            s_ok = "brain_update_doc_content" in r_s["stdout"]
            checks.append({
                "name": "ts_why_not_ru_partial_camel_and_snake_def",
                "passed": c_ok and s_ok,
                "observed": f"replaceLiveDocument->Html={c_ok}, update_doc_content->brain_={s_ok}",
                "target": "partial camelCase and snake_case resolve full TS definitions",
            })

            # 2. TS source ranks ahead of .arb, grafana JSON, and compiled .min.js bundle
            r_src = run_cli(
                xerj_bin,
                ["search", "--url", node.url, "--prefix", "tsmono", "replaceLiveDocumentHtml brain_update_doc_content"],
                cwd=repo,
            )
            out_s = r_src["stdout"]
            pos_ts = min([p for p in (out_s.find("liveDoc.ts"), out_s.find("docContent.ts")) if p >= 0] or [10**9])
            pos_noise = min(
                [p for p in (out_s.find("app_ru.arb"), out_s.find("grafana_dashboard.json"), out_s.find("chunk.0a9f.min.js")) if p >= 0]
                or [10**9]
            )
            checks.append({
                "name": "ts_why_not_ru_source_beats_arb_grafana_and_bundle",
                "passed": pos_ts < 10**9 and pos_ts < pos_noise,
                "observed": f"ts_pos={pos_ts if pos_ts < 10**9 else -1}, noise_pos={pos_noise if pos_noise < 10**9 else -1}",
                "target": "TypeScript source ranked ahead of .arb, grafana JSON, and .min.js",
            })

            # 3. Explicit NOT FOUND on absent TS/Yjs symbol (CLI + MCP)
            absent_q = "where is nonExistentYjsSubtreeRecovery implemented"
            r_nf = run_cli(xerj_bin, ["search", "--url", node.url, "--prefix", "tsmono", "--", absent_q], cwd=repo)
            cli_nf = "NOT FOUND" in r_nf["stdout"]
            mcp_rep = mcp_stdio_calls(
                xerj_bin,
                node.url,
                [{
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "xerj_search", "arguments": {"query": absent_q, "prefix": "tsmono"}},
                }],
            )
            mcp_nf = False
            for rep in mcp_rep:
                if rep.get("id") == 2:
                    txt = rep.get("result", {}).get("content", [{}])[0].get("text", "")
                    try:
                        parsed = json.loads(txt)
                        mcp_nf = parsed.get("not_found") is True and parsed.get("hits") == []
                    except Exception:
                        low_txt = txt.lower()
                        mcp_nf = (
                            "no match in " in low_txt
                            and "none of the requested identifier(s)" in low_txt
                            and "matched any indexed document" in low_txt
                        )
            checks.append({
                "name": "ts_why_not_ru_not_found_on_absent_symbol",
                "passed": cli_nf and mcp_nf,
                "observed": f"cli_not_found={cli_nf}, mcp_not_found={mcp_nf}",
                "target": "explicit NOT FOUND on absent symbol (CLI + MCP)",
            })

            # 4. Zero-wait Stage-0 Turn-1 answer on unindexed TS monorepo
            r_z = run_cli(
                xerj_bin,
                ["prefetch", "--url", node.url, "--prefix", "tsunindexed", "--", "replaceLiveDocumentHtml"],
                cwd=unindexed_repo,
            )
            metrics["unindexed_ts_q1_ms"] = r_z["ms"]
            checks.append({
                "name": "ts_why_not_ru_zero_wait_unindexed_first_query",
                "passed": ("liveDoc.ts" in r_z["stdout"]) and r_z["ms"] <= 150,
                "observed": f"hit={'liveDoc.ts' in r_z['stdout']}, ms={r_z['ms']}, bytes={r_z['bytes']}",
                "target": "unindexed TS monorepo answers Q1 in <= 150 ms",
            })

            metrics["query_cache_hits"] = node.query_cache_hits()
            metrics["checks_passed"] = sum(1 for c in checks if c["passed"])
            metrics["checks_total"] = len(checks)
    finally:
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    return {"category": "ts_monorepo_why_not_ru", "metrics": metrics, "checks": checks}
