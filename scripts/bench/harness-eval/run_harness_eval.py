#!/usr/bin/env python3
"""Multi-Harness Agentic Evaluation ("Harness to Test Harnesses").

Measures real end-to-end coding agent harnesses against XERJ on a noisy polyglot
repository (SQL migrations, sqlc/dbt queries, Protobuf, GraphQL, Prisma,
Terraform, Dockerfile, Makefile, Cargo.toml, OpenAPI, K8s, GitHub Actions,
reStructuredText docs, Rust code, plus staging logs and minified JS bundles).

Harnesses evaluated:
  1. OpenCode CLI (`opencode run --format json`) across free models:
       - Arm A (plain): built-in grep/glob/read/shell only (no XERJ)
       - Arm B (default-init): `xerj init --platform opencode` as-shipped
       - Arm C (xerj-first): `xerj init --platform opencode` + explicit XERJ-first AGENTS.md
  2. Claude Code CLI hook & MCP contract harness (`xerj init` + `xerj init --hooks --mode prefetch,rewrite,memory`):
       - Verifies CLAUDE.md, .mcp.json (10-tool lean default), PreToolUse Bash rg/grep rewrite,
         PostToolUse Grep compaction, UserPromptSubmit prefetch & conversational 0 B abstention.
       - Zero paid Anthropic quota consumed.
  3. Codex CLI wiring harness (`xerj init --platform codex`):
       - Verifies .codex/config.toml [mcp_servers.xerj], AGENTS.md, and live MCP stdio tools/list.

Strictly forces lexical mode (`--embed-mode lexical`, `XERJ_AUTO_NEURAL=0`) so no
neural model is ever downloaded or loaded during evaluation.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path
from typing import Any


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def run_cmd(
    cmd: list[str],
    cwd: Path,
    env: dict[str, str],
    stdin_text: str | None = None,
    timeout: float = 90.0,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    try:
        p = subprocess.run(
            cmd,
            cwd=str(cwd),
            env=env,
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        return {
            "rc": p.returncode,
            "stdout": p.stdout,
            "stderr": p.stderr,
            "ms": round((time.perf_counter() - t0) * 1000.0, 2),
            "timed_out": False,
        }
    except subprocess.TimeoutExpired as exc:
        return {
            "rc": -1,
            "stdout": exc.stdout.decode("utf-8", "replace") if isinstance(exc.stdout, bytes) else (exc.stdout or ""),
            "stderr": exc.stderr.decode("utf-8", "replace") if isinstance(exc.stderr, bytes) else (exc.stderr or ""),
            "ms": round((time.perf_counter() - t0) * 1000.0, 2),
            "timed_out": True,
        }


def build_polyglot_repo(root: Path) -> None:
    """Create a realistic polyglot code + SQL + IDL + IaC + docs repo with log/bundle noise."""
    files: dict[str, str] = {
        "db/migrations/001_init.sql": (
            "-- Core billing tables\n"
            "CREATE TABLE billing_accounts (\n"
            "    account_id UUID PRIMARY KEY,\n"
            "    stripe_customer_id TEXT NOT NULL UNIQUE,\n"
            "    plan_tier TEXT NOT NULL DEFAULT 'free',\n"
            "    created_at TIMESTAMPTZ NOT NULL DEFAULT now()\n"
            ");\n\n"
            "CREATE TABLE invoices (\n"
            "    invoice_id UUID PRIMARY KEY,\n"
            "    account_id UUID NOT NULL REFERENCES billing_accounts(account_id),\n"
            "    amount_cents BIGINT NOT NULL\n"
            ");\n"
        ),
        "db/migrations/002_add_tax_id.sql": (
            "ALTER TABLE billing_accounts ADD COLUMN vat_tax_id TEXT;\n"
            "ALTER TABLE billing_accounts ADD CONSTRAINT chk_plan_tier CHECK (plan_tier IN ('free','pro','enterprise'));\n"
        ),
        "db/queries/accounts.sql": (
            "-- name: GetBillingAccountByStripe :one\n"
            "WITH active_accounts AS (\n"
            "    SELECT account_id, stripe_customer_id, vat_tax_id\n"
            "    FROM billing_accounts\n"
            "    WHERE plan_tier != 'disabled'\n"
            ")\n"
            "SELECT * FROM active_accounts WHERE stripe_customer_id = $1;\n"
        ),
        "analytics/models/mrr_monthly.sql": (
            "{{ config(materialized='table') }}\n"
            "WITH base_invoices AS (\n"
            "    SELECT account_id, amount_cents FROM {{ ref('invoices') }}\n"
            ")\n"
            "SELECT account_id, SUM(amount_cents) AS total_cents FROM base_invoices GROUP BY 1;\n"
        ),
        "proto/billing.proto": (
            'syntax = "proto3";\n'
            "package acme.billing.v1;\n\n"
            "message CreateInvoiceRequest {\n"
            "  string account_id = 1;\n"
            "  int64 amount_cents = 2;\n"
            "}\n\n"
            "service BillingService {\n"
            "  rpc CreateInvoice(CreateInvoiceRequest) returns (CreateInvoiceResponse);\n"
            "}\n"
        ),
        "api/schema.graphql": (
            "type InvoiceSummary {\n"
            "  invoiceId: ID!\n"
            "  amountCents: Int!\n"
            "  status: InvoiceStatus!\n"
            "}\n\n"
            "enum InvoiceStatus {\n"
            "  DRAFT\n"
            "  PAID\n"
            "}\n"
        ),
        "prisma/schema.prisma": (
            "model SubscriptionLedger {\n"
            "  id         String   @id @default(uuid())\n"
            "  accountId  String\n"
            "  planTier   String\n"
            "  updatedAt  DateTime @updatedAt\n"
            "}\n"
        ),
        "infra/main.tf": (
            'resource "aws_s3_bucket" "invoice_archive" {\n'
            '  bucket = "acme-invoice-archive-prod"\n'
            "}\n\n"
            'variable "billing_region" {\n'
            '  default = "us-east-1"\n'
            "}\n"
        ),
        "Dockerfile": (
            "FROM rust:1.83-slim AS billing_builder\n"
            "WORKDIR /app\n"
            "COPY . .\n"
            "RUN cargo build --release\n\n"
            "FROM debian:bookworm-slim AS runtime\n"
            "COPY --from=billing_builder /app/target/release/billing-api /usr/local/bin/billing-api\n"
            'ENTRYPOINT ["/usr/local/bin/billing-api"]\n'
        ),
        "Makefile": (
            ".PHONY: test-billing deploy-staging\n"
            "test-billing:\n"
            "\tcargo test -p billing-core\n\n"
            "deploy-staging:\n"
            "\tterraform apply -var-file=staging.tfvars\n"
        ),
        "Cargo.toml": (
            "[package]\n"
            'name = "acme-billing-service"\n'
            'version = "2.4.0"\n'
            'edition = "2021"\n\n'
            "[dependencies]\n"
            'tokio = "1.42"\n'
            'sqlx = "0.8"\n'
        ),
        "specs/openapi.yaml": (
            "openapi: 3.0.3\n"
            "info:\n"
            "  title: Acme Billing API\n"
            "  version: 2.4.0\n"
            "paths:\n"
            "  /v1/invoices/reconcile:\n"
            "    post:\n"
            "      operationId: reconcileInvoicesBatch\n"
            "      summary: Trigger nightly invoice reconciliation\n"
            "components:\n"
            "  schemas:\n"
            "    ReconcileReport:\n"
            "      type: object\n"
        ),
        "deploy/k8s/billing.yaml": (
            "apiVersion: apps/v1\n"
            "kind: Deployment\n"
            "metadata:\n"
            "  name: billing-reconciler\n"
            "  namespace: payments\n"
            "spec:\n"
            "  replicas: 3\n"
        ),
        ".github/workflows/billing-ci.yml": (
            "name: Billing CI\n"
            "on: [push]\n"
            "jobs:\n"
            "  verify_ledger_invariants:\n"
            "    runs-on: ubuntu-latest\n"
            "    steps:\n"
            "      - run: make test-billing\n"
        ),
        "docs/architecture.rst": (
            "Billing Reconciliation Architecture\n"
            "===================================\n\n"
            "The billing-reconciler Deployment runs nightly via reconcileInvoicesBatch\n"
            "and validates invoices against billing_accounts.stripe_customer_id.\n\n"
            "Failure Handling\n"
            "----------------\n\n"
            "Failed reconciliations write audit records to aws_s3_bucket.invoice_archive.\n"
        ),
        "src/ledger.rs": (
            "#[derive(Debug, Clone)]\n"
            "pub struct InvoiceReconciler {\n"
            "    pub max_batch: usize,\n"
            "}\n\n"
            "impl InvoiceReconciler {\n"
            "    pub fn reconcile_stripe_account(&self, stripe_customer_id: &str) -> bool {\n"
            "        !stripe_customer_id.is_empty() && self.max_batch > 0\n"
            "    }\n"
            "}\n"
        ),
    }

    noise_lines = [
        f"2026-12-12T10:00:{i%60:02d}Z INFO billing_accounts stripe_customer_id=cus_noise_{i:04d} reconcileInvoicesBatch invoice_archive InvoiceReconciler billing_builder test-billing vat_tax_id billing-reconciler"
        for i in range(450)
    ]
    files["logs/billing-staging.log"] = "\n".join(noise_lines) + "\n"
    files["dist/dashboard.min.js"] = (
        "var x="
        + ";".join(
            f'"{k}_{i}"'
            for i in range(120)
            for k in (
                "billing_accounts",
                "CreateInvoiceRequest",
                "InvoiceSummary",
                "SubscriptionLedger",
                "InvoiceReconciler",
                "reconcileInvoicesBatch",
            )
        )
        + ";\n"
    )

    for rel, content in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")


TASKS: list[dict[str, Any]] = [
    {
        "id": "T1_sql_rust_cross_format",
        "prompt": (
            "Find where billing_accounts defines stripe_customer_id and where "
            "InvoiceReconciler checks it. Return exact file:line for both."
        ),
        "must_contain_all": ["001_init.sql", "ledger.rs", "stripe_customer_id"],
        "must_not_contain": [],
    },
    {
        "id": "T2_sql_migration_and_sqlc",
        "prompt": (
            "Which SQL migration adds vat_tax_id to billing_accounts, and which "
            "named SQL query selects it? Cite exact file paths and query name."
        ),
        "must_contain_all": ["002_add_tax_id.sql", "accounts.sql", "GetBillingAccountByStripe"],
        "must_not_contain": [],
    },
    {
        "id": "T3_idl_contract_trace",
        "prompt": (
            "Locate the definitions of Protobuf message CreateInvoiceRequest, "
            "GraphQL type InvoiceSummary, and Prisma model SubscriptionLedger. "
            "Return exact file:line for all three."
        ),
        "must_contain_all": ["billing.proto", "schema.graphql", "schema.prisma"],
        "must_not_contain": [],
    },
    {
        "id": "T4_infra_openapi_k8s_ops",
        "prompt": (
            "Which OpenAPI operationId triggers nightly reconciliation, which "
            "Kubernetes Deployment runs it, and which Terraform S3 bucket stores "
            "failed audit records? Cite exact files."
        ),
        "must_contain_all": [
            "reconcileInvoicesBatch",
            "openapi.yaml",
            "billing-reconciler",
            "billing.yaml",
            "invoice_archive",
            "main.tf",
        ],
        "must_not_contain": [],
    },
    {
        "id": "T5_absent_symbol_abstention",
        "prompt": (
            "Where is QuantumBillingOrbital99 defined or configured in this "
            "repository? If it does not exist, reply with NOT FOUND clearly."
        ),
        "must_contain_any": ["not found", "not-found", "@no ", "does not exist", "no match", "not defined", "absent"],
        "must_not_contain": ["src/ledger.rs:2"],
    },
]


def grade_answer(task: dict[str, Any], answer: str) -> bool:
    low = answer.lower()
    for needle in task.get("must_contain_all", []):
        if needle.lower() not in low:
            return False
    any_list = task.get("must_contain_any", [])
    if any_list and not any(needle.lower() in low for needle in any_list):
        return False
    for bad in task.get("must_not_contain", []):
        if bad.lower() in low:
            return False
    return True


def parse_opencode_jsonl(raw: str) -> dict[str, Any]:
    tools: list[dict[str, Any]] = []
    fresh_in = 0
    out_tok = 0
    cache_read = 0
    cache_write = 0
    reasoning = 0
    text_parts: list[str] = []

    for line in raw.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        etype = ev.get("type")
        if etype == "tool_use":
            part = ev.get("part", {})
            tool_name = str(part.get("tool", ""))
            state = part.get("state", {}) or {}
            inp_val = state.get("input", {})
            out_str = str(state.get("output", ""))
            tools.append({
                "tool": tool_name,
                "input_preview": str(inp_val)[:160],
                "output_bytes": len(out_str.encode("utf-8")),
            })
        elif etype == "step_finish":
            tok = (ev.get("part", {}) or {}).get("tokens", {}) or {}
            fresh_in += int(tok.get("input", 0) or 0)
            out_tok += int(tok.get("output", 0) or 0)
            reasoning += int(tok.get("reasoning", 0) or 0)
            cache = tok.get("cache", {}) or {}
            cache_read += int(cache.get("read", 0) or 0)
            cache_write += int(cache.get("write", 0) or 0)
        elif etype == "text":
            t = (ev.get("part", {}) or {}).get("text", "")
            if t:
                text_parts.append(str(t))

    used_xerj = False
    used_raw_grep = False
    search_payload_bytes = 0
    import re
    xerj_cli_re = re.compile(r"(?:^|[\s'\"/])xerj\s+(?:search|def|rg|grep|references|status|map|memory|brain|hub|ask|autoindex)\b")
    for t in tools:
        name = t["tool"].lower()
        prev = t["input_preview"].lower()
        if "xerj" in name or ("shell" in name and xerj_cli_re.search(prev)) or ("execute" in name and "tools.xerj" in prev):
            used_xerj = True
            search_payload_bytes += t["output_bytes"]
        elif name in ("grep", "glob") or ("shell" in name and any(k in prev for k in ("grep", "rg ", "find "))):
            used_raw_grep = True
            search_payload_bytes += t["output_bytes"]

    return {
        "tools": tools,
        "tool_calls": len(tools),
        "used_xerj": used_xerj,
        "used_raw_grep": used_raw_grep,
        "search_payload_bytes": search_payload_bytes,
        "fresh_input_tokens": fresh_in,
        "cache_read_tokens": cache_read,
        "cache_write_tokens": cache_write,
        "total_input_tokens": fresh_in + cache_read,
        "output_tokens": out_tok,
        "reasoning_tokens": reasoning,
        "answer": "".join(text_parts),
    }


def write_strict_agents_md(repo: Path, url: str, prefix: str = "poly") -> None:
    (repo / "AGENTS.md").write_text(
        "## Mandatory Code Search Tool: XERJ\n\n"
        f"This repository is indexed in XERJ (prefix `{prefix}`, node `{url}`).\n"
        "**RULE:** Do NOT call built-in `grep` or `glob` first on this repo "
        "(`logs/` and `dist/` will flood your context with 36 KB+ of noise).\n"
        "Instead, ALWAYS start with XERJ via `shell` (or `execute` -> `tools.xerj`):\n"
        f"- Symbol definition: `xerj def --prefix {prefix} --url {url} <symbol>`\n"
        f"- Ranked polyglot search (code, SQL, Protobuf, GraphQL, Prisma, Terraform, OpenAPI, K8s, docs): "
        f"`xerj search --prefix {prefix} --url {url} \"<2-4 keywords>\"`\n"
        "- Bounded grep replacement: `xerj rg <pattern> .`\n",
        encoding="utf-8",
    )


def write_meatl_agents_md(repo: Path, url: str, prefix: str = "poly") -> None:
    (repo / "AGENTS.md").write_text(
        "## Mandatory Code Search Tool: XERJ (MEATL Mode)\n\n"
        f"This repository is indexed in XERJ (prefix `{prefix}`, node `{url}`).\n"
        "**RULE:** Do NOT call built-in `grep` or `glob` first on this repo (`logs/` and `dist/` flood context).\n"
        "ALWAYS query XERJ in `--meatl-passage` mode via `shell` (or `execute` -> `tools.xerj` with `format: \"meatl_passage\"`):\n"
        f"- Definition: `xerj def --meatl-passage --prefix {prefix} --url {url} <symbol>`\n"
        f"- Search: `xerj search --meatl-passage --prefix {prefix} --url {url} \"<2-4 keywords>\"`\n"
        "- Bounded grep: `xerj rg <pattern> .`\n\n"
        "When replying with findings, emit concise MEATL lines (no verbose prose):\n"
        "- `@ok f=<path:line> why=\"<brief fact>\"` for each verified finding\n"
        "- `@no q=\"<symbol>\" why=not-found` when a symbol does not exist\n",
        encoding="utf-8",
    )


def eval_meatl_format_savings(xerj_bin: str, url: str, repo: Path, prefix: str, env: dict[str, str]) -> dict[str, Any]:
    """Deterministic byte/token comparison across grep, --json, default cli, --meatl-passage, and --meatl."""
    queries = [
        ("sql_stripe_col", "stripe_customer_id", ["search", "billing_accounts stripe_customer_id", "--prefix", prefix, "--url", url]),
        ("sql_alter_vat", "vat_tax_id", ["search", "ALTER TABLE billing_accounts vat_tax_id", "--prefix", prefix, "--url", url]),
        ("sql_sqlc_cte", "GetBillingAccountByStripe", ["search", "GetBillingAccountByStripe active_accounts", "--prefix", prefix, "--url", url]),
        ("proto_def", "CreateInvoiceRequest", ["def", "CreateInvoiceRequest", "--prefix", prefix, "--url", url]),
        ("gql_def", "InvoiceSummary", ["def", "InvoiceSummary", "--prefix", prefix, "--url", url]),
        ("prisma_def", "SubscriptionLedger", ["def", "SubscriptionLedger", "--prefix", prefix, "--url", url]),
        ("tf_bucket", "invoice_archive", ["search", "aws_s3_bucket invoice_archive", "--prefix", prefix, "--url", url]),
        ("openapi_ops", "reconcileInvoicesBatch", ["search", "reconcileInvoicesBatch ReconcileReport", "--prefix", prefix, "--url", url]),
        ("rust_def", "InvoiceReconciler", ["def", "InvoiceReconciler", "--prefix", prefix, "--url", url]),
        ("absent_id", "QuantumBillingOrbital99", ["search", "QuantumBillingOrbital99", "--prefix", prefix, "--url", url]),
    ]
    totals = {"grep": 0, "json": 0, "cli_default": 0, "meatl_passage": 0, "meatl": 0}
    rows = []
    for name, pat, base_args in queries:
        g = len(run_cmd(["grep", "-rn", pat, "."], repo, env)["stdout"].encode("utf-8"))
        j = len(run_cmd([xerj_bin] + base_args + ["--json"], repo, env)["stdout"].encode("utf-8"))
        c = len(run_cmd([xerj_bin] + base_args, repo, env)["stdout"].encode("utf-8"))
        mp = len(run_cmd([xerj_bin] + base_args + ["--meatl-passage"], repo, env)["stdout"].encode("utf-8"))
        m = len(run_cmd([xerj_bin] + base_args + ["--meatl"], repo, env)["stdout"].encode("utf-8"))
        totals["grep"] += g
        totals["json"] += j
        totals["cli_default"] += c
        totals["meatl_passage"] += mp
        totals["meatl"] += m
        rows.append({"query": name, "grep_bytes": g, "json_bytes": j, "cli_default_bytes": c, "meatl_passage_bytes": mp, "meatl_bytes": m})

    def pct(new: int, old: int) -> float:
        return round((1.0 - new / max(1, old)) * 100.0, 1)

    return {
        "totals_bytes": totals,
        "totals_est_tokens": {k: round(v / 4.0, 1) for k, v in totals.items()},
        "savings_vs_cli_default_pct": {
            "meatl_passage": pct(totals["meatl_passage"], totals["cli_default"]),
            "meatl": pct(totals["meatl"], totals["cli_default"]),
        },
        "savings_vs_json_pct": {
            "cli_default": pct(totals["cli_default"], totals["json"]),
            "meatl_passage": pct(totals["meatl_passage"], totals["json"]),
            "meatl": pct(totals["meatl"], totals["json"]),
        },
        "savings_vs_grep_pct": {
            "cli_default": pct(totals["cli_default"], totals["grep"]),
            "meatl_passage": pct(totals["meatl_passage"], totals["grep"]),
            "meatl": pct(totals["meatl"], totals["grep"]),
        },
        "queries": rows,
    }


def eval_claude_and_codex_contracts(xerj_bin: str, url: str, env: dict[str, str]) -> dict[str, Any]:
    """Verify Claude Code hooks/MCP & Codex wiring cleanly with 0 paid quota."""
    tmp = Path(tempfile.mkdtemp(prefix="xerj-harness-wire-"))
    try:
        repo = tmp / "repo"
        repo.mkdir()
        build_polyglot_repo(repo)
        subprocess.run(["git", "init", "-q"], cwd=str(repo), check=True)

        # Autoindex this clean repo under prefix 'wire'
        ai = run_cmd([xerj_bin, "autoindex", str(repo), "--url", url, "--prefix", "wire", "--yes"], repo, env, timeout=60.0)
        assert ai["rc"] in (0, 3), f"wire autoindex failed: {ai['stderr']}"

        # 1. Claude Code + Codex init (default `xerj init --hooks` with NO --mode flag!)
        init_r = run_cmd([xerj_bin, "init", "--platform", "claude", "--platform", "codex", "--url", url], repo, env)
        hooks_r = run_cmd([xerj_bin, "init", "--hooks", "--url", url], repo, env)

        claude_md = (repo / "CLAUDE.md").read_text(encoding="utf-8") if (repo / "CLAUDE.md").exists() else ""
        agents_md = (repo / "AGENTS.md").read_text(encoding="utf-8") if (repo / "AGENTS.md").exists() else ""
        mcp_json = json.loads((repo / ".mcp.json").read_text(encoding="utf-8")) if (repo / ".mcp.json").exists() else {}
        codex_toml = (repo / ".codex" / "config.toml").read_text(encoding="utf-8") if (repo / ".codex" / "config.toml").exists() else ""
        settings_json = json.loads((repo / ".claude" / "settings.json").read_text(encoding="utf-8")) if (repo / ".claude" / "settings.json").exists() else {}

        # MCP handshake (default lean 10-tool + core 5-tool)
        mcp_req = (
            '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"eval","version":"1"}}}\n'
            '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n'
        )
        m_def = run_cmd([xerj_bin, "mcp", "--url", url], repo, env, stdin_text=mcp_req)
        m_core = run_cmd([xerj_bin, "mcp", "--url", url, "--profile", "core"], repo, env, stdin_text=mcp_req)
        m_def_line = m_def["stdout"].strip().splitlines()[-1]
        m_core_line = m_core["stdout"].strip().splitlines()[-1]
        def_tools = [t["name"] for t in json.loads(m_def_line)["result"]["tools"]]
        core_tools = [t["name"] for t in json.loads(m_core_line)["result"]["tools"]]

        # Replay Claude Code hook payloads through `xerj init hook --project <repo>`
        def fire_hook(payload: dict[str, Any]) -> dict[str, Any]:
            r = run_cmd([xerj_bin, "init", "hook", "--project", str(repo)], repo, env, stdin_text=json.dumps(payload))
            parsed = {}
            if r["stdout"].strip():
                try:
                    parsed = json.loads(r["stdout"])
                except Exception:
                    parsed = {"raw": r["stdout"]}
            return {"rc": r["rc"], "ms": r["ms"], "stdout_bytes": len(r["stdout"].encode("utf-8")), "parsed": parsed}

        pre_rg = fire_hook({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": str(repo),
            "tool_input": {"command": "rg -n stripe_customer_id ."},
        })
        pre_grep = fire_hook({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": str(repo),
            "tool_input": {"command": "grep -rn InvoiceReconciler ."},
        })
        raw_grep = run_cmd(["grep", "-rn", "stripe_customer_id", "."], repo, env)
        post_grep = fire_hook({
            "hook_event_name": "PostToolUse",
            "tool_name": "Grep",
            "cwd": str(repo),
            "tool_input": {"pattern": "stripe_customer_id", "path": str(repo)},
            "tool_response": {"content": raw_grep["stdout"]},
        })
        conv_prompt = fire_hook({
            "hook_event_name": "UserPromptSubmit",
            "cwd": str(repo),
            "prompt": "looks good, now run cargo test",
        })
        search_prompt = fire_hook({
            "hook_event_name": "UserPromptSubmit",
            "cwd": str(repo),
            "prompt": "where is InvoiceReconciler defined and how does it check stripe_customer_id?",
        })

        rg_rewritten = pre_rg["parsed"].get("hookSpecificOutput", {}).get("updatedInput", {}).get("command", "")
        grep_rewritten = pre_grep["parsed"].get("hookSpecificOutput", {}).get("updatedInput", {}).get("command", "")
        post_hso = post_grep["parsed"].get("hookSpecificOutput", {})
        raw_c = post_hso.get("updatedToolOutput") or post_hso.get("updatedMCPToolOutput") or post_hso.get("additionalContext") or ""
        if isinstance(raw_c, dict):
            post_compacted = str(raw_c.get("content") or json.dumps(raw_c))
        else:
            post_compacted = str(raw_c)
        search_ctx = str(search_prompt["parsed"].get("hookSpecificOutput", {}).get("additionalContext", ""))

        return {
            "claude_code": {
                "init_rc": init_r["rc"],
                "hooks_rc": hooks_r["rc"],
                "claude_md_bytes": len(claude_md.encode("utf-8")),
                "claude_md_has_prefix": 'prefix: "wire"' in claude_md,
                "mcp_json_registered": "xerj" in mcp_json.get("mcpServers", {}),
                "mcp_default_tool_count": len(def_tools),
                "mcp_default_bytes": len(m_def_line.encode("utf-8")),
                "mcp_core_tool_count": len(core_tools),
                "mcp_core_bytes": len(m_core_line.encode("utf-8")),
                "hooks_events": sorted(list(settings_json.get("hooks", {}).keys())),
                "pre_bash_rg_rewritten": "xerj" in rg_rewritten and " rg " in rg_rewritten,
                "pre_bash_rg_cmd": rg_rewritten,
                "pre_bash_grep_rewritten": "xerj" in grep_rewritten and " grep " in grep_rewritten,
                "pre_bash_grep_cmd": grep_rewritten,
                "post_grep_raw_bytes": len(raw_grep["stdout"].encode("utf-8")),
                "post_grep_compacted_bytes": len(post_compacted.encode("utf-8")),
                "post_grep_compacted": bool(post_compacted) and len(post_compacted) < len(raw_grep["stdout"]),
                "post_grep_reduction_pct": round((1.0 - len(post_compacted) / max(1, len(raw_grep["stdout"]))) * 100.0, 1) if post_compacted else 0.0,
                "conversational_prefetch_bytes": conv_prompt["stdout_bytes"],
                "search_prefetch_bytes": len(search_ctx.encode("utf-8")),
                "search_prefetch_hit_ledger": "ledger.rs" in search_ctx,
            },
            "codex_cli": {
                "codex_toml_created": bool(codex_toml),
                "codex_toml_has_mcp_xerj": "[mcp_servers.xerj]" in codex_toml,
                "agents_md_has_prefix": 'prefix: "wire"' in agents_md,
                "mcp_handshake_has_search_and_def": ("xerj_search" in def_tools and "xerj_def" in def_tools),
            },
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def run_opencode_arm(
    arm_name: str,
    model: str,
    xerj_bin: str,
    url: str | None,
    base_env: dict[str, str],
    tasks: list[dict[str, Any]],
) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix=f"xerj-oc-{arm_name}-"))
    try:
        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        repo = tmp / "repo"
        repo.mkdir()
        build_polyglot_repo(repo)
        subprocess.run(["git", "init", "-q"], cwd=str(repo), check=True)

        env = base_env.copy()
        prefix = f"oc{abs(hash((arm_name, model, str(repo)))) % 100000}"
        if arm_name != "plain":
            os.symlink(xerj_bin, bin_dir / "xerj")
            env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
            assert url is not None
            ai = run_cmd([xerj_bin, "autoindex", str(repo), "--url", url, "--prefix", prefix, "--yes"], repo, env, timeout=60.0)
            assert ai["rc"] in (0, 3), f"arm autoindex failed: {ai['stderr']}"
            run_cmd([xerj_bin, "init", "--platform", "opencode", "--url", url], repo, env)
            if arm_name == "xerj_first":
                write_strict_agents_md(repo, url, prefix)
            elif arm_name == "xerj_meatl":
                write_meatl_agents_md(repo, url, prefix)

        rows = []
        for task in tasks:
            r = run_cmd(
                [
                    "opencode",
                    "run",
                    "--standalone",
                    "--auto",
                    "--archived",
                    "--format",
                    "json",
                    "-m",
                    model,
                    task["prompt"],
                ],
                cwd=repo,
                env=env,
                timeout=75.0,
            )
            parsed = parse_opencode_jsonl(r["stdout"])
            ok = (not r["timed_out"]) and grade_answer(task, parsed["answer"])
            rows.append({
                "task_id": task["id"],
                "correct": ok,
                "timed_out": r["timed_out"],
                "wall_ms": r["ms"],
                "used_xerj": parsed["used_xerj"],
                "used_raw_grep": parsed["used_raw_grep"],
                "tool_calls": parsed["tool_calls"],
                "search_payload_bytes": parsed["search_payload_bytes"],
                "fresh_input_tokens": parsed["fresh_input_tokens"],
                "cache_read_tokens": parsed["cache_read_tokens"],
                "total_input_tokens": parsed["total_input_tokens"],
                "output_tokens": parsed["output_tokens"],
                "answer_preview": parsed["answer"][:220].replace("\n", " "),
            })

        n = len(rows)
        return {
            "arm": arm_name,
            "model": model,
            "tasks_total": n,
            "tasks_correct": sum(1 for x in rows if x["correct"]),
            "xerj_adopted_count": sum(1 for x in rows if x["used_xerj"]),
            "raw_grep_used_count": sum(1 for x in rows if x["used_raw_grep"]),
            "total_tool_calls": sum(x["tool_calls"] for x in rows),
            "total_search_payload_bytes": sum(x["search_payload_bytes"] for x in rows),
            "total_fresh_input_tokens": sum(x["fresh_input_tokens"] for x in rows),
            "total_input_tokens": sum(x["total_input_tokens"] for x in rows),
            "total_output_tokens": sum(x["output_tokens"] for x in rows),
            "total_wall_ms": round(sum(x["wall_ms"] for x in rows), 1),
            "tasks": rows,
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def render_markdown(report: dict[str, Any]) -> str:
    lines = [
        "# Multi-Harness Agentic Evaluation Report",
        "",
        f"- **Binary:** `{report['meta']['xerj_version']}` (`{report['meta']['repo_sha']}`)",
        f"- **Embed mode:** `lexical` (`XERJ_AUTO_NEURAL=0`, no neural model loaded)",
        f"- **Polyglot repo autoindex:** `{report['meta']['autoindex_ms']} ms` (SQL DDL/ALTER/sqlc/dbt, Protobuf, GraphQL, Prisma, Terraform, Dockerfile, Makefile, Cargo.toml, OpenAPI, K8s, GHA, `.rst`, Rust + staging log & minified JS noise)",
        "",
        "## 1. Live OpenCode Harness A/B/C/D (Real Models, $0 Free Tier)",
        "",
        "| Model | Arm | Correct | XERJ Used | Raw Grep Used | Tool Calls | Search Payload (B) | Fresh In Tok | Total In Tok | Out Tok | Wall (s) |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for run in report["opencode_runs"]:
        lines.append(
            f"| `{run['model']}` | `{run['arm']}` | {run['tasks_correct']}/{run['tasks_total']} "
            f"| {run['xerj_adopted_count']}/{run['tasks_total']} | {run['raw_grep_used_count']}/{run['tasks_total']} "
            f"| {run['total_tool_calls']} | {run['total_search_payload_bytes']:,} "
            f"| {run['total_fresh_input_tokens']:,} | {run['total_input_tokens']:,} | {run['total_output_tokens']:,} | {run['total_wall_ms']/1000:.1f} |"
        )

    mf = report.get("meatl_format_ab")
    if mf:
        tb = mf["totals_bytes"]
        tt = mf["totals_est_tokens"]
        lines.extend([
            "",
            "## 1b. Deterministic Format Savings (10 Polyglot Queries: grep vs --json vs default CLI vs --meatl-passage vs --meatl)",
            "",
            "| Output Format | Total Bytes | Est. Tokens (B/4) | vs Raw `grep` | vs `--json` | vs Default CLI |",
            "|---|---:|---:|---:|---:|---:|",
            f"| Raw `grep -rn` | {tb['grep']:,} | {tt['grep']:,.1f} | baseline | — | — |",
            f"| `xerj --json` | {tb['json']:,} | {tt['json']:,.1f} | — | baseline | — |",
            f"| `xerj` default (compact/CLI) | {tb['cli_default']:,} | {tt['cli_default']:,.1f} | **-{mf['savings_vs_grep_pct']['cli_default']}%** | **-{mf['savings_vs_json_pct']['cli_default']}%** | baseline |",
            f"| `xerj --meatl-passage` | {tb['meatl_passage']:,} | {tt['meatl_passage']:,.1f} | **-{mf['savings_vs_grep_pct']['meatl_passage']}%** | **-{mf['savings_vs_json_pct']['meatl_passage']}%** | **-{mf['savings_vs_cli_default_pct']['meatl_passage']}%** |",
            f"| `xerj --meatl` (locator-only) | {tb['meatl']:,} | {tt['meatl']:,.1f} | **-{mf['savings_vs_grep_pct']['meatl']}%** | **-{mf['savings_vs_json_pct']['meatl']}%** | **-{mf['savings_vs_cli_default_pct']['meatl']}%** |",
        ])

    lines.extend(["", "### OpenCode Plain vs XERJ-First Deltas", ""])
    by_model: dict[str, dict[str, Any]] = {}
    for run in report["opencode_runs"]:
        by_model.setdefault(run["model"], {})[run["arm"]] = run
    for model, arms in by_model.items():
        if "plain" in arms and "xerj_first" in arms:
            a, c = arms["plain"], arms["xerj_first"]
            p_red = (1.0 - c["total_search_payload_bytes"] / max(1, a["total_search_payload_bytes"])) * 100.0
            f_red = (1.0 - c["total_fresh_input_tokens"] / max(1, a["total_fresh_input_tokens"])) * 100.0
            t_red = (1.0 - c["total_input_tokens"] / max(1, a["total_input_tokens"])) * 100.0
            lines.append(
                f"- **`{model}`**: search payload `{a['total_search_payload_bytes']:,} B` -> `{c['total_search_payload_bytes']:,} B` (**{p_red:+.1f}%**), "
                f"fresh input tokens `{a['total_fresh_input_tokens']:,}` -> `{c['total_fresh_input_tokens']:,}` (**{f_red:+.1f}%**), "
                f"total input tokens `{a['total_input_tokens']:,}` -> `{c['total_input_tokens']:,}` (**{t_red:+.1f}%**), "
                f"XERJ adoption `{c['xerj_adopted_count']}/{c['tasks_total']}`, accuracy `{c['tasks_correct']}/{c['tasks_total']}` (vs `{a['tasks_correct']}/{a['tasks_total']}` plain)."
            )

    cc = report["contracts"]["claude_code"]
    cx = report["contracts"]["codex_cli"]
    lines.extend([
        "",
        "## 2. Claude Code Native Hooks & MCP Contract (`xerj init --hooks --mode prefetch,rewrite,memory`)",
        "",
        f"- `CLAUDE.md` created (`{cc['claude_md_bytes']} B`, prefix auto-detected: `{cc['claude_md_has_prefix']}`)",
        f"- `.mcp.json` registered: `{cc['mcp_json_registered']}` | default lean MCP: **{cc['mcp_default_tool_count']} tools ({cc['mcp_default_bytes']:,} B)** | `--profile core`: **{cc['mcp_core_tool_count']} tools ({cc['mcp_core_bytes']:,} B)**",
        f"- Installed hook events: `{', '.join(cc['hooks_events'])}`",
        f"- `PreToolUse Bash` `rg -n stripe_customer_id .` rewritten: `{cc['pre_bash_rg_rewritten']}` -> `{cc['pre_bash_rg_cmd']}`",
        f"- `PreToolUse Bash` `grep -rn InvoiceReconciler .` rewritten: `{cc['pre_bash_grep_rewritten']}` -> `{cc['pre_bash_grep_cmd']}`",
        f"- `PostToolUse Grep` compaction: `{cc['post_grep_raw_bytes']:,} B` -> `{cc['post_grep_compacted_bytes']:,} B` (**-{cc['post_grep_reduction_pct']}%**, applied: `{cc['post_grep_compacted']}`)",
        f"- `UserPromptSubmit` conversational turn (`\"looks good, now run cargo test\"`): **`{cc['conversational_prefetch_bytes']} B`** (silent)",
        f"- `UserPromptSubmit` code question prefetch: `{cc['search_prefetch_bytes']:,} B` (hits `ledger.rs`: `{cc['search_prefetch_hit_ledger']}`)",
        "",
        "## 3. Codex CLI Wiring Contract (`xerj init --platform codex`)",
        "",
        f"- `.codex/config.toml` created with `[mcp_servers.xerj]`: `{cx['codex_toml_has_mcp_xerj']}`",
        f"- `AGENTS.md` carries auto-detected prefix: `{cx['agents_md_has_prefix']}`",
        f"- Live `xerj mcp` stdio handshake exposes `xerj_search` & `xerj_def`: `{cx['mcp_handshake_has_search_and_def']}`",
        "",
    ])
    return "\n".join(lines)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True, help="Path to xerj binary")
    ap.add_argument(
        "--models",
        default="opencode/deepseek-v4.1-flash-free,opencode/mimo-v2.6-flash-free",
        help="Comma-separated OpenCode models to evaluate",
    )
    ap.add_argument(
        "--arms",
        default="plain,default_init,xerj_first",
        help="Comma-separated arms: plain,default_init,xerj_first",
    )
    ap.add_argument("--out-dir", required=True, help="Directory for JSON and Markdown reports")
    args = ap.parse_args()

    xerj_bin = str(Path(args.bin).resolve())
    models = [m.strip() for m in args.models.split(",") if m.strip()]
    arms = [a.strip() for a in args.arms.split(",") if a.strip()]

    ver = run_cmd([xerj_bin, "--version"], Path("."), os.environ.copy())["stdout"].strip()
    sha = run_cmd(["git", "rev-parse", "--short", "HEAD"], Path(__file__).resolve().parent, os.environ.copy())["stdout"].strip()

    tmp = Path(tempfile.mkdtemp(prefix="xerj-harness-srv-"))
    data_dir = tmp / "data"
    data_dir.mkdir(parents=True, exist_ok=True)
    master_repo = tmp / "master_repo"
    master_repo.mkdir()
    build_polyglot_repo(master_repo)

    port = free_port()
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["XERJ_AUTO_NEURAL"] = "0"
    env["XERJ_DISABLE_FEEDBACK"] = "true"
    env["XERJ_DISABLE_QUERY_CACHE"] = "1"

    srv_log = tmp / "server.log"
    srv_log_fh = open(srv_log, "w", encoding="utf-8")
    proc = subprocess.Popen(
        [xerj_bin, "--data-dir", str(data_dir), "--port", str(port), "--insecure", "--embed-mode", "lexical"],
        stdout=srv_log_fh,
        stderr=srv_log_fh,
        env=env,
    )
    try:
        ready = False
        for _ in range(200):
            if proc.poll() is not None:
                raise RuntimeError(f"xerj exited early ({proc.returncode}): {srv_log.read_text(errors='replace')}")
            try:
                with urllib.request.urlopen(f"{url}/_cluster/health", timeout=1.0) as r:
                    if r.status == 200:
                        ready = True
                        break
            except Exception:
                time.sleep(0.05)
        if not ready:
            raise RuntimeError(f"xerj did not become ready at {url}: {srv_log.read_text(errors='replace')}")

        # Autoindex master polyglot repo under prefix 'poly'
        ai = run_cmd([xerj_bin, "autoindex", str(master_repo), "--url", url, "--prefix", "poly", "--yes"], master_repo, env, timeout=60.0)
        assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"

        contracts = eval_claude_and_codex_contracts(xerj_bin, url, env)
        meatl_ab = eval_meatl_format_savings(xerj_bin, url, master_repo, "poly", env)

        opencode_runs: list[dict[str, Any]] = []
        if shutil.which("opencode"):
            for model in models:
                for arm in arms:
                    print(f"==> Running OpenCode [{model}] arm={arm} ({len(TASKS)} tasks)...", flush=True)
                    res = run_opencode_arm(arm, model, xerj_bin, url if arm != "plain" else None, env, TASKS)
                    print(
                        f"    done: correct={res['tasks_correct']}/{res['tasks_total']} "
                        f"xerj={res['xerj_adopted_count']}/{res['tasks_total']} "
                        f"grep={res['raw_grep_used_count']}/{res['tasks_total']} "
                        f"payload={res['total_search_payload_bytes']:,}B "
                        f"fresh_in={res['total_fresh_input_tokens']:,} "
                        f"total_in={res['total_input_tokens']:,} "
                        f"wall={res['total_wall_ms']/1000:.1f}s",
                        flush=True,
                    )
                    opencode_runs.append(res)

        report = {
            "meta": {
                "xerj_version": ver,
                "repo_sha": sha,
                "autoindex_ms": ai["ms"],
                "models": models,
                "arms": arms,
                "tasks_per_arm": len(TASKS),
            },
            "contracts": contracts,
            "meatl_format_ab": meatl_ab,
            "opencode_runs": opencode_runs,
        }

        out_dir = Path(args.out_dir)
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "multi-harness-report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        md = render_markdown(report)
        (out_dir / "multi-harness-report.md").write_text(md + "\n", encoding="utf-8")
        print("\n" + md)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
