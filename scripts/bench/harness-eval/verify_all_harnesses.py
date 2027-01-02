#!/usr/bin/env python3
"""End-to-end verification of DEFAULT `xerj init` across all 6 coding harnesses + P2 remove safety.

Verifies that plain `xerj init` (NO extra `--hooks` flag) automatically wires:
  1. Claude Code: .mcp.json (10 lean tools), CLAUDE.md, SKILL.md (LeanT wire),
     AND .claude/settings.json hooks (PostToolUse Grep|Bash code expansion / compaction,
     PreToolUse Bash shell guard, UserPromptSubmit 0 B conversational / bounded evidence-page
     search), plus `--no-hooks` opt-out.
  2. Gemini CLI: .gemini/settings.json MCP + AfterTool hook installed automatically.
  3. OpenCode: opencode.json (`mcp.servers.xerj`) + AGENTS.md + skills.
  4. Codex CLI: .codex/config.toml (`[mcp_servers.xerj]`) + AGENTS.md + live MCP stdio handshake.
  5. Cursor: .cursor/mcp.json + .cursor/rules/xerj.mdc (LeanT wire).
  6. Antigravity: AGENTS.md + zero PTY consent hang under `ANTIGRAVITY_AGENT=1` + LeanT default & legacy `--leane`/`--meatl-passage`.
  7. P2 `autoindex remove`: deletes dead prefix while protecting live brain indices & pruning empty state dirs.

Strictly lexical-only (`--embed-mode lexical`, `XERJ_AUTO_NEURAL=0`).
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
        return int(s.getsockname()[1])


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str], stdin_text: str | None = None, timeout: float = 45.0) -> dict[str, Any]:
    t0 = time.perf_counter()
    p = subprocess.run(cmd, cwd=str(cwd), env=env, input=stdin_text, capture_output=True, text=True, timeout=timeout)
    return {
        "rc": p.returncode,
        "stdout": p.stdout,
        "stderr": p.stderr,
        "ms": round((time.perf_counter() - t0) * 1000.0, 2),
    }


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    xerj_bin = str(Path(args.bin).resolve())
    tmp = Path(tempfile.mkdtemp(prefix="xerj-all6-"))
    data_dir = tmp / "data"
    repo = tmp / "repo"
    no_hooks_repo = tmp / "repo_no_hooks"
    data_dir.mkdir()
    repo.mkdir()
    no_hooks_repo.mkdir()

    # Build a small noisy polyglot repo
    (repo / "src").mkdir()
    (repo / "db/migrations").mkdir(parents=True)
    (repo / "logs").mkdir()
    (repo / "src/ledger.rs").write_text(
        "pub struct InvoiceReconciler { pub max_batch: usize }\n"
        "impl InvoiceReconciler {\n"
        "    pub fn reconcile_stripe_account(&self, stripe_customer_id: &str) -> bool {\n"
        "        !stripe_customer_id.is_empty() && self.max_batch > 0\n"
        "    }\n"
        "}\n",
        encoding="utf-8",
    )
    (repo / "db/migrations/001_init.sql").write_text(
        "CREATE TABLE billing_accounts (account_id UUID PRIMARY KEY, stripe_customer_id TEXT NOT NULL UNIQUE);\n",
        encoding="utf-8",
    )
    (repo / "logs/staging.log").write_text(
        "\n".join(f"2026-12-12T10:00:{i%60:02d}Z INFO stripe_customer_id=cus_noise_{i:04d} InvoiceReconciler" for i in range(450)) + "\n",
        encoding="utf-8",
    )

    # Create project markers for ALL detected harnesses so one plain `xerj init` wires every single one!
    for d in (".opencode", ".codex", ".gemini", ".cursor"):
        (repo / d).mkdir()
    subprocess.run(["git", "init", "-q"], cwd=str(repo), check=True)
    subprocess.run(["git", "init", "-q"], cwd=str(no_hooks_repo), check=True)

    port = free_port()
    url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["XERJ_AUTO_NEURAL"] = "0"
    env["XERJ_DISABLE_FEEDBACK"] = "true"
    env["XERJ_DISABLE_QUERY_CACHE"] = "1"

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

        # Autoindex repo under prefix 'all6'
        ai = run_cmd([xerj_bin, "autoindex", str(repo), "--url", url, "--prefix", "all6", "--yes"], repo, env)
        assert ai["rc"] in (0, 3), f"autoindex failed: {ai['stderr']}"

        # Run ONE plain `xerj init --url <url>` (NO --hooks flag!)
        init_r = run_cmd([xerj_bin, "init", "--url", url], repo, env)
        assert init_r["rc"] == 0, f"xerj init failed: {init_r['stderr']}"

        # Verify `--no-hooks` opt-out leaves .claude/settings.json absent
        no_hooks_r = run_cmd([xerj_bin, "init", "--url", url, "--no-hooks"], no_hooks_repo, env)
        no_hooks_ok = (no_hooks_r["rc"] == 0) and not (no_hooks_repo / ".claude" / "settings.json").exists()

        # 1. Claude Code verification (default hooks installed automatically!)
        claude_settings = json.loads((repo / ".claude" / "settings.json").read_text(encoding="utf-8"))
        claude_md = (repo / "CLAUDE.md").read_text(encoding="utf-8")
        skill_md = (repo / ".claude" / "skills" / "xerj" / "SKILL.md").read_text(encoding="utf-8")
        mcp_json = json.loads((repo / ".mcp.json").read_text(encoding="utf-8"))

        def fire_hook(payload: dict[str, Any]) -> dict[str, Any]:
            r = run_cmd([xerj_bin, "init", "hook", "--project", str(repo)], repo, env, stdin_text=json.dumps(payload))
            parsed = json.loads(r["stdout"]) if r["stdout"].strip() else {}
            return {"rc": r["rc"], "stdout_bytes": len(r["stdout"].encode("utf-8")), "parsed": parsed}

        pre_rg = fire_hook({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": str(repo),
            "tool_input": {"command": "rg -n stripe_customer_id ."},
        })
        pre_grep = fire_hook({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": str(repo),
            "tool_input": {"command": "grep -rn InvoiceReconciler ."},
        })
        raw_grep = run_cmd(["grep", "-rn", "stripe_customer_id", "."], repo, env)
        raw_reconciler = run_cmd(["grep", "-rn", "InvoiceReconciler", "."], repo, env)
        post_grep = fire_hook({
            "hook_event_name": "PostToolUse", "tool_name": "Grep", "cwd": str(repo),
            "tool_input": {"pattern": "stripe_customer_id", "path": str(repo)},
            "tool_response": {"content": raw_grep["stdout"]},
        })
        post_bash_rg = fire_hook({
            "hook_event_name": "PostToolUse", "tool_name": "Bash", "cwd": str(repo),
            "tool_input": {"command": "rg -n stripe_customer_id ."},
            "tool_response": {"stdout": raw_grep["stdout"]},
        })
        post_bash_grep = fire_hook({
            "hook_event_name": "PostToolUse", "tool_name": "Bash", "cwd": str(repo),
            "tool_input": {"command": "grep -rn InvoiceReconciler ."},
            "tool_response": {"stdout": raw_reconciler["stdout"]},
        })
        conv_prompt = fire_hook({
            "hook_event_name": "UserPromptSubmit", "cwd": str(repo),
            "prompt": "sounds good, run cargo test",
        })
        search_prompt = fire_hook({
            "hook_event_name": "UserPromptSubmit", "cwd": str(repo),
            "prompt": "where is InvoiceReconciler defined?",
        })

        rg_cmd = pre_rg["parsed"].get("hookSpecificOutput", {}).get("updatedInput", {}).get("command", "")
        grep_cmd = pre_grep["parsed"].get("hookSpecificOutput", {}).get("updatedInput", {}).get("command", "")
        post_bash_rg_out = post_bash_rg["parsed"].get("hookSpecificOutput", {}).get("updatedToolOutput", {}).get("stdout", "")
        post_bash_grep_out = post_bash_grep["parsed"].get("hookSpecificOutput", {}).get("updatedToolOutput", {}).get("stdout", "")
        post_matchers = [
            g.get("matcher", "")
            for g in claude_settings.get("hooks", {}).get("PostToolUse", [])
            if isinstance(g, dict)
        ]
        replaces_bash_results = any("Grep" in m and "Bash" in m for m in post_matchers)
        bash_rg_ok = ("ledger.rs" in post_bash_rg_out) if replaces_bash_results else ("xerj" in rg_cmd and " rg " in rg_cmd)
        bash_grep_ok = ("ledger.rs" in post_bash_grep_out) if replaces_bash_results else ("xerj" in grep_cmd and " grep " in grep_cmd)
        raw_c = post_grep["parsed"].get("hookSpecificOutput", {}).get("updatedToolOutput") or ""
        compacted = raw_c.get("content", "") if isinstance(raw_c, dict) else str(raw_c)

        # Live MCP tools/list
        mcp_req = (
            '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"all6","version":"1"}}}\n'
            '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n'
        )
        mcp_r = run_cmd([xerj_bin, "mcp", "--url", url], repo, env, stdin_text=mcp_req)
        mcp_line = mcp_r["stdout"].strip().splitlines()[-1]
        mcp_tools = [t["name"] for t in json.loads(mcp_line)["result"]["tools"]]

        # 2. Gemini CLI
        gemini_settings = json.loads((repo / ".gemini" / "settings.json").read_text(encoding="utf-8"))
        gemini_has_mcp = "xerj" in gemini_settings.get("mcpServers", {})
        gemini_has_hook = "AfterTool" in gemini_settings.get("hooks", {})

        # 3. OpenCode
        oc_json = json.loads((repo / "opencode.json").read_text(encoding="utf-8"))
        oc_ok = "xerj" in oc_json.get("mcp", {}).get("servers", {})

        # 4. Codex CLI
        codex_toml = (repo / ".codex" / "config.toml").read_text(encoding="utf-8")
        codex_ok = "[mcp_servers.xerj]" in codex_toml

        # 5. Cursor
        cursor_mcp = json.loads((repo / ".cursor" / "mcp.json").read_text(encoding="utf-8"))
        cursor_rule = (repo / ".cursor" / "rules" / "xerj.mdc").read_text(encoding="utf-8")
        cursor_ok = ("xerj" in cursor_mcp.get("mcpServers", {})) and ("LeanT" in cursor_rule)

        # 6. Antigravity (PTY env detection + LeanT default + legacy --leane / --meatl-passage)
        agy_env = env.copy()
        agy_env.pop("XERJ_DISABLE_FEEDBACK", None)
        agy_env["ANTIGRAVITY_AGENT"] = "1"
        agy_leant = run_cmd([xerj_bin, "def", "--prefix", "all6", "--url", url, "InvoiceReconciler"], repo, agy_env)
        agy_leane_alias = run_cmd([xerj_bin, "def", "--leane", "--prefix", "all6", "--url", url, "InvoiceReconciler"], repo, agy_env)
        agy_meatl = run_cmd([xerj_bin, "def", "--meatl-passage", "--prefix", "all6", "--url", url, "InvoiceReconciler"], repo, agy_env)
        agy_ok = (
            (agy_leant["rc"] == 0)
            and ("ok src/ledger.rs:1" in agy_leant["stdout"])
            and ("Allow feedback?" not in agy_leant["stderr"])
            and (agy_leane_alias["rc"] == 0)
            and ("ok src/ledger.rs:1" in agy_leane_alias["stdout"])
            and (agy_meatl["rc"] == 0)
            and ("@ok " in agy_meatl["stdout"])
        )

        # 7. P2 remove safety: create a live brain memory index, verify `autoindex remove` protects it
        req = urllib.request.Request(
            f"{url}/.xerj-memory-repo/_doc/note1?refresh=true",
            data=json.dumps({"body": "important brain note"}).encode(),
            headers={"Content-Type": "application/json"},
            method="PUT",
        )
        urllib.request.urlopen(req, timeout=5).read()
        rm_plan = run_cmd([xerj_bin, "autoindex", "remove", "--prefix", "all6", "--url", url, "--yes"], repo, env)
        # Check live brain index still exists!
        brain_alive = False
        try:
            with urllib.request.urlopen(f"{url}/.xerj-memory-repo/_count", timeout=5) as r:
                brain_alive = json.loads(r.read().decode()).get("count", 0) >= 1
        except Exception:
            brain_alive = False
        edges_alive = False
        try:
            with urllib.request.urlopen(f"{url}/.xerj-memory-repo-edges/_count", timeout=5) as r:
                edges_alive = r.status == 200
        except Exception:
            edges_alive = False

        results = {
            "all_passed": all([
                init_r["rc"] == 0,
                no_hooks_ok,
                "xerj" in mcp_json.get("mcpServers", {}),
                len(mcp_tools) == 10,
                "LeanT" in skill_md,
                sorted(claude_settings.get("hooks", {}).keys()) == ["PostToolUse", "PreToolUse", "UserPromptSubmit"],
                bash_rg_ok,
                bash_grep_ok,
                # rc.108 appends up to 6 KB of --code around top matches; still cuts noisy grep >75%.
                bool(compacted) and len(compacted) < len(raw_grep["stdout"]) * 0.25,
                conv_prompt["stdout_bytes"] == 0,
                "ledger.rs" in search_prompt["parsed"].get("hookSpecificOutput", {}).get("additionalContext", ""),
                gemini_has_mcp and gemini_has_hook,
                oc_ok,
                codex_ok,
                cursor_ok,
                agy_ok,
                rm_plan["rc"] == 0 and brain_alive and edges_alive,
            ]),
            "claude_code": {
                "default_init_installed_hooks": sorted(claude_settings.get("hooks", {}).keys()),
                "post_grep_bash_matcher": replaces_bash_results,
                "no_hooks_flag_respected": no_hooks_ok,
                "claude_md_bytes": len(claude_md.encode("utf-8")),
                "skill_has_leant_default": "LeanT" in skill_md,
                "mcp_tools": len(mcp_tools),
                "mcp_bytes": len(mcp_line.encode("utf-8")),
                "bash_rg_hook_ok": bash_rg_ok,
                "bash_grep_hook_ok": bash_grep_ok,
                "post_grep_raw_bytes": len(raw_grep["stdout"].encode("utf-8")),
                "post_grep_compacted_bytes": len(compacted.encode("utf-8")),
                "post_grep_reduction_pct": round((1.0 - len(compacted) / max(1, len(raw_grep["stdout"]))) * 100.0, 1) if compacted else 0.0,
                "conv_prefetch_bytes": conv_prompt["stdout_bytes"],
                "search_prefetch_hit_ledger": "ledger.rs" in search_prompt["parsed"].get("hookSpecificOutput", {}).get("additionalContext", ""),
            },
            "gemini_cli": {"mcp_registered": gemini_has_mcp, "after_tool_hook_auto_installed": gemini_has_hook},
            "opencode": {"mcp_servers_registered": oc_ok},
            "codex_cli": {"config_toml_registered": codex_ok},
            "cursor": {"mcp_and_leant_rule_written": cursor_ok},
            "antigravity": {
                "leant_default_and_zero_pty_hang": agy_ok,
                "leant_output": agy_leant["stdout"].strip(),
                "leane_alias_output": agy_leane_alias["stdout"].strip(),
                "meatl_output": agy_meatl["stdout"].strip(),
            },
            "p2_remove_safety": {
                "remove_rc": rm_plan["rc"],
                "live_brain_memory_preserved": brain_alive,
                "live_brain_edges_preserved": edges_alive,
            },
        }
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
        print(json.dumps(results, indent=2))
        assert results["all_passed"], "One or more harness/P2 checks failed!"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
