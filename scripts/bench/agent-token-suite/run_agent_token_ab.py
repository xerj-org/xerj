#!/usr/bin/env python3
"""End-to-end Agentic Token, Native Rewrite-Hook, & Polyglot Repo A/B Benchmark.

Measures (cold, XERJ_DISABLE_QUERY_CACHE=1, lexical-only — never loads MiniLM):
1. Native `xerj init` + `xerj init --hooks --mode prefetch,rewrite,memory`:
   - Verifies CLAUDE.md creation (#3869/#3884), lean 10-tool MCP catalog (#3873),
     PreToolUse Bash rg/grep -> xerj rg rewrite (updatedInput), PostToolUse Grep
     compaction (updatedToolOutput), and 0-byte conversational prefetch abstention.
2. Polyglot Repo Knowledge Base coverage (12 real dev formats):
   - SQL (CREATE TABLE + columns + ALTER TABLE + CTE + sqlc -- name: + dbt ref),
     Protobuf, GraphQL, Prisma, Terraform/HCL, Dockerfile, Makefile, TOML,
     OpenAPI YAML, Kubernetes YAML, GitHub Actions YAML, and .rst/.adoc/Markdown docs.
3. Honest Token & Latency A/B across 10 real developer retrieval tasks:
   - Arm A: Built-in `grep -rn` / raw file reads
   - Arm B: XERJ (`xerj search` / `xerj def` / `xerj rg` / `xerj prefetch` / MCP)
   Reports exact bytes, estimated tokens (chars/4), top-hit accuracy, and wall-clock ms.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.request
from pathlib import Path
from typing import Any


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str], stdin_text: str | None = None, timeout: float = 30.0) -> dict[str, Any]:
    t0 = time.perf_counter()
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
    }


def build_polyglot_repo(root: Path) -> None:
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
            "service BillingLedgerService {\n"
            "  rpc CreateInvoice(CreateInvoiceRequest) returns (CreateInvoiceResponse);\n"
            "}\n"
        ),
        "api/schema.graphql": (
            "type InvoiceSummary {\n"
            "  id: ID!\n"
            "  stripeCustomerId: String!\n"
            "  amountCents: Int!\n"
            "}\n\n"
            "type Mutation {\n"
            "  issueManualInvoice(accountId: ID!, amountCents: Int!): InvoiceSummary!\n"
            "}\n"
        ),
        "prisma/schema.prisma": (
            "datasource db {\n  provider = \"postgresql\"\n  url = env(\"DATABASE_URL\")\n}\n\n"
            "model SubscriptionLedger {\n"
            "  id String @id @default(uuid())\n"
            "  stripeCustomerId String @unique\n"
            "  planTier String\n"
            "}\n"
        ),
        "infra/main.tf": (
            'resource "aws_s3_bucket" "invoice_archive" {\n'
            '  bucket = "acme-invoice-archive-prod"\n'
            "}\n\n"
            'variable "billing_kms_key_arn" {\n'
            "  type = string\n"
            "}\n"
        ),
        "Dockerfile": (
            "FROM rust:1.85-slim AS billing_builder\n"
            "ARG RELEASE_CHANNEL=stable\n"
            "ENV RUST_LOG=info\n"
            "WORKDIR /app\n"
            "RUN cargo build --release\n\n"
            "FROM debian:bookworm-slim AS billing_runtime\n"
            "EXPOSE 8443\n"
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

    # Add realistic noise (logs + generated bundle + fixtures) so raw grep blows up tokens
    noise_lines = [
        f"2026-12-12T10:00:{i%60:02d}Z INFO billing_accounts stripe_customer_id=cus_noise_{i:04d} reconcileInvoicesBatch invoice_archive InvoiceReconciler billing_builder test-billing"
        for i in range(450)
    ]
    files["logs/billing-staging.log"] = "\n".join(noise_lines) + "\n"
    files["dist/dashboard.min.js"] = (
        "var x="
        + ";".join(
            f'"{k}_{i}"'
            for i in range(120)
            for k in ("billing_accounts", "CreateInvoiceRequest", "InvoiceSummary", "SubscriptionLedger", "InvoiceReconciler")
        )
        + ";\n"
    )

    for rel, content in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True, help="Path to xerj binary")
    ap.add_argument("--out", required=True, help="Output JSON path")
    args = ap.parse_args()

    xerj_bin = str(Path(args.bin).resolve())
    tmp = Path(tempfile.mkdtemp(prefix="xerj-agent-ab-"))
    repo = tmp / "repo"
    data_dir = tmp / "data"
    repo.mkdir()
    build_polyglot_repo(repo)

    port = free_port()
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["XERJ_DISABLE_QUERY_CACHE"] = "1"
    env["XERJ_DISABLE_FEEDBACK"] = "true"
    env["XERJ_AUTO_NEURAL"] = "0"

    proc = subprocess.Popen(
        [xerj_bin, "--data-dir", str(data_dir), "--port", str(port), "--insecure", "--embed-mode", "lexical"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    try:
        for _ in range(150):
            try:
                with urllib.request.urlopen(f"{url}/_cluster/health", timeout=1.0) as r:
                    if r.status == 200:
                        break
            except Exception:
                time.sleep(0.03)

        # 1. Autoindex the polyglot repo
        ai = run_cmd([xerj_bin, "autoindex", str(repo), "--url", url, "--prefix", "poly", "--yes"], repo, env, timeout=60.0)
        assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"

        # 2. Native xerj init + xerj init --hooks --mode prefetch,rewrite,memory
        init_r = run_cmd([xerj_bin, "init", "--url", url], repo, env)
        hooks_r = run_cmd([xerj_bin, "init", "--hooks", "--mode", "prefetch,rewrite,memory", "--url", url], repo, env)

        claude_md_exists = (repo / "CLAUDE.md").exists()
        settings_path = repo / ".claude" / "settings.json"
        settings_json = json.loads(settings_path.read_text(encoding="utf-8")) if settings_path.exists() else {}

        # Verify lean 10-tool MCP default vs --profile core
        mcp_req = (
            '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"ab","version":"1"}}}\n'
            '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n'
        )
        mcp_def = run_cmd([xerj_bin, "mcp", "--url", url], repo, env, stdin_text=mcp_req)
        mcp_core = run_cmd([xerj_bin, "mcp", "--url", url, "--profile", "core"], repo, env, stdin_text=mcp_req)
        mcp_def_line = mcp_def["stdout"].strip().splitlines()[-1]
        mcp_core_line = mcp_core["stdout"].strip().splitlines()[-1]
        mcp_def_tools = len(json.loads(mcp_def_line)["result"]["tools"])
        mcp_core_tools = len(json.loads(mcp_core_line)["result"]["tools"])

        # Verify hook events directly through the installed Rust hook command
        pre_bash_ev = json.dumps({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": str(repo),
            "tool_input": {"command": "rg -n stripe_customer_id ."},
        })
        pre_bash_out = run_cmd(
            [xerj_bin, "init", "hook", "--project", str(repo)],
            repo,
            env,
            stdin_text=pre_bash_ev,
        )
        rewritten_cmd = ""
        try:
            rewritten_cmd = json.loads(pre_bash_out["stdout"]).get("hookSpecificOutput", {}).get("updatedInput", {}).get("command", "")
        except Exception:
            pass

        # PostToolUse Grep compaction on large noisy grep output (> 1500 B)
        raw_grep = run_cmd(["grep", "-rn", "stripe_customer_id", "."], repo, env)
        post_grep_ev = json.dumps({
            "hook_event_name": "PostToolUse",
            "tool_name": "Grep",
            "cwd": str(repo),
            "tool_input": {"pattern": "stripe_customer_id", "path": str(repo)},
            "tool_response": {"content": raw_grep["stdout"]},
        })
        post_grep_out = run_cmd(
            [xerj_bin, "init", "hook", "--project", str(repo)],
            repo,
            env,
            stdin_text=post_grep_ev,
        )
        compacted_out = ""
        try:
            hso = json.loads(post_grep_out["stdout"]).get("hookSpecificOutput", {})
            raw_c = hso.get("updatedToolOutput") or hso.get("updatedMCPToolOutput") or hso.get("additionalContext") or ""
            if isinstance(raw_c, dict):
                compacted_out = str(raw_c.get("content") or json.dumps(raw_c))
            else:
                compacted_out = str(raw_c)
        except Exception:
            pass

        # UserPromptSubmit conversational abstention (must be 0 B)
        conv_ev = json.dumps({
            "hook_event_name": "UserPromptSubmit",
            "cwd": str(repo),
            "prompt": "looks good, now run cargo test",
        })
        conv_out = run_cmd(
            [xerj_bin, "init", "hook", "--project", str(repo)],
            repo,
            env,
            stdin_text=conv_ev,
        )

        # 3. 10 Real Polyglot Developer Tasks: Arm A (raw grep -rn) vs Arm B (XERJ)
        tasks = [
            ("sql_table_column", "stripe_customer_id", ["search", "billing_accounts stripe_customer_id", "--prefix", "poly", "--url", url], "db/migrations/001_init.sql"),
            ("sql_alter_migration", "vat_tax_id", ["search", "ALTER TABLE billing_accounts vat_tax_id", "--prefix", "poly", "--url", url], "db/migrations/002_add_tax_id.sql"),
            ("sql_sqlc_and_cte", "GetBillingAccountByStripe", ["search", "GetBillingAccountByStripe active_accounts", "--prefix", "poly", "--url", url], "db/queries/accounts.sql"),
            ("protobuf_rpc", "CreateInvoiceRequest", ["def", "CreateInvoiceRequest", "--prefix", "poly", "--url", url], "proto/billing.proto"),
            ("graphql_type", "InvoiceSummary", ["def", "InvoiceSummary", "--prefix", "poly", "--url", url], "api/schema.graphql"),
            ("prisma_model", "SubscriptionLedger", ["def", "SubscriptionLedger", "--prefix", "poly", "--url", url], "prisma/schema.prisma"),
            ("terraform_resource", "invoice_archive", ["search", "aws_s3_bucket invoice_archive", "--prefix", "poly", "--url", url], "infra/main.tf"),
            ("dockerfile_and_make", "billing_builder", ["def", "billing_builder", "--prefix", "poly", "--url", url], "Dockerfile"),
            ("openapi_k8s_toml", "reconcileInvoicesBatch", ["search", "reconcileInvoicesBatch ReconcileReport", "--prefix", "poly", "--url", url], "specs/openapi.yaml"),
            ("rust_def_vs_noise", "InvoiceReconciler", ["def", "InvoiceReconciler", "--prefix", "poly", "--url", url], "src/ledger.rs"),
        ]

        task_rows = []
        total_grep_bytes = 0
        total_xerj_bytes = 0
        xerj_hits = 0
        grep_hits = 0
        for name, grep_pat, xerj_args, expected_path in tasks:
            g = run_cmd(["grep", "-rn", grep_pat, "."], repo, env)
            x = run_cmd([xerj_bin] + xerj_args, repo, env)
            g_bytes = len(g["stdout"].encode("utf-8"))
            x_bytes = len(x["stdout"].encode("utf-8"))
            g_ok = expected_path in g["stdout"]
            x_ok = expected_path in x["stdout"]
            total_grep_bytes += g_bytes
            total_xerj_bytes += x_bytes
            if g_ok:
                grep_hits += 1
            if x_ok:
                xerj_hits += 1
            task_rows.append({
                "task": name,
                "expected": expected_path,
                "grep_bytes": g_bytes,
                "grep_est_tokens": round(g_bytes / 4.0, 1),
                "grep_ms": g["ms"],
                "grep_found": g_ok,
                "xerj_bytes": x_bytes,
                "xerj_est_tokens": round(x_bytes / 4.0, 1),
                "xerj_ms": x["ms"],
                "xerj_found": x_ok,
                "savings_pct": round((1.0 - (x_bytes / max(1, g_bytes))) * 100.0, 1) if g_bytes > 0 else 0.0,
            })

        # Absent identifier abstention check
        abs_x = run_cmd([xerj_bin, "search", "QuantumBillingOrbital99", "--prefix", "poly", "--url", url], repo, env)
        absent_ok = "NOT FOUND" in abs_x["stdout"]

        report = {
            "autoindex_ms": ai["ms"],
            "init_and_hooks": {
                "init_rc": init_r["rc"],
                "hooks_rc": hooks_r["rc"],
                "claude_md_created": claude_md_exists,
                "hooks_events_installed": sorted(list(settings_json.get("hooks", {}).keys())),
                "mcp_default_tools": mcp_def_tools,
                "mcp_default_bytes": len(mcp_def_line.encode("utf-8")),
                "mcp_core_tools": mcp_core_tools,
                "mcp_core_bytes": len(mcp_core_line.encode("utf-8")),
                "bash_rg_rewritten": "xerj" in rewritten_cmd and "rg" in rewritten_cmd,
                "rewritten_cmd": rewritten_cmd,
                "grep_raw_bytes": len(raw_grep["stdout"].encode("utf-8")),
                "grep_compacted_bytes": len(compacted_out.encode("utf-8")),
                "grep_compact_applied": bool(compacted_out) and len(compacted_out) < len(raw_grep["stdout"]),
                "conversational_prefetch_bytes": len(conv_out["stdout"].encode("utf-8")),
                "absent_symbol_not_found": absent_ok,
            },
            "summary": {
                "tasks_total": len(tasks),
                "xerj_found": xerj_hits,
                "grep_found": grep_hits,
                "total_grep_bytes": total_grep_bytes,
                "total_xerj_bytes": total_xerj_bytes,
                "total_grep_est_tokens": round(total_grep_bytes / 4.0, 1),
                "total_xerj_est_tokens": round(total_xerj_bytes / 4.0, 1),
                "overall_token_reduction_pct": round((1.0 - total_xerj_bytes / max(1, total_grep_bytes)) * 100.0, 1),
                "overall_size_ratio": round(total_grep_bytes / max(1, total_xerj_bytes), 2),
            },
            "tasks": task_rows,
        }
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(json.dumps(report, indent=2))
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
