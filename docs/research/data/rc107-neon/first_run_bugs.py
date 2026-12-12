#!/usr/bin/env python3
"""Reproduce the first-run bugs in the rc.107 (Neon) release post on one binary.

Each row's "ok" is true when the binary does NOT show the bug. Rows P0-2, P0-4
and P0-7 are features new in rc.107: on rc.106 they read "not a bug" (P0-2) or
fail because the command or flag does not exist (P0-4, P0-7).

Usage:
    python3 first_run_bugs.py --suite <checkout>/scripts/bench/neon-suite \
        --bin <xerj> --label <name> --out <report.json>

Every node is a throwaway node started by the neon suite's `ThrowawayNode`
(lexical embedder, query cache off, a free loopback port). HOME, the hub home
and the code home point into a temporary directory, so nothing outside it is
written. The hub rows need network access to sync the hub catalogue. PATH is
`/usr/bin:/bin`; the P0-8 row expects no real `rg` there (rc.106 hands the
empty pipe to a real `rg` when it finds one).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from pathlib import Path


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--suite", required=True, help="path to scripts/bench/neon-suite")
    ap.add_argument("--bin", required=True, help="xerj binary under test")
    ap.add_argument("--label", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    sys.path.insert(0, args.suite)
    from common import ThrowawayNode  # noqa: E402

    xbin = str(Path(args.bin).resolve())
    tmp = Path(tempfile.mkdtemp(prefix="xerj-first-run-bugs-"))
    (tmp / "home").mkdir()
    env = dict(os.environ)
    env.update({
        "HOME": str(tmp / "home"),
        "XERJ_AUTO_NEURAL": "0",
        "XERJ_NO_AUTOSTART": "1",
        "XERJ_DISABLE_FEEDBACK": "true",
        "XERJ_DISABLE_QUERY_CACHE": "1",
        "XERJ_HUB_HOME": str(tmp / "hub-home"),
        "XERJ_CODE_HOME": str(tmp / "code-home"),
        "PATH": "/usr/bin:/bin",
    })
    # The suite's ThrowawayNode copies os.environ: give the nodes the same isolation.
    os.environ.update({k: env[k] for k in ("HOME", "XERJ_AUTO_NEURAL", "XERJ_NO_AUTOSTART", "XERJ_DISABLE_FEEDBACK")})
    out: dict = {"label": args.label, "version": "", "rows": {}}

    def clean(s: str) -> str:
        return s.replace(str(tmp), "<tmp>")

    def cli(argv, cwd=None, stdin=None, timeout=120):
        p = subprocess.run([xbin, *argv], cwd=str(cwd or tmp), input=stdin, capture_output=True,
                           text=True, timeout=timeout, env=env)
        return {"rc": p.returncode, "stdout": clean(p.stdout)[:3000], "stderr": clean(p.stderr)[:1500]}

    def http(url, method="GET", body=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(url, data=data, method=method, headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                return json.loads(r.read() or b"null")
        except urllib.error.HTTPError as e:
            return {"http_error": e.code}

    def mcp(extra, calls):
        msgs = [{"jsonrpc": "2.0", "id": 1, "method": "initialize",
                 "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "repro", "version": "0"}}},
                {"jsonrpc": "2.0", "method": "notifications/initialized"}]
        msgs += [{"jsonrpc": "2.0", "id": 2 + i, "method": m, "params": p} for i, (m, p) in enumerate(calls)]
        p = subprocess.run([xbin, "mcp", *extra], input="".join(json.dumps(m) + "\n" for m in msgs),
                           capture_output=True, text=True, timeout=120, env=env, cwd=str(tmp))
        replies = {}
        for line in p.stdout.splitlines():
            try:
                o = json.loads(line)
            except ValueError:
                continue
            if isinstance(o.get("id"), int) and o["id"] >= 2:
                replies[o["id"] - 2] = (line, o)
        return replies, clean(p.stderr)[:300]

    def text_of(reply):
        if not reply:
            return ""
        try:
            return clean("\n".join(c.get("text", "") for c in reply[1]["result"]["content"]))
        except (KeyError, TypeError):
            return clean(reply[0])[:2000]

    def write(path: Path, text: str):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    rows = out["rows"]
    try:
        out["version"] = cli(["--version"])["stdout"].strip()

        # P0-8: `xerj rg PATTERN` with no path and an empty stdin pipe.
        d = tmp / "rg"
        write(d / "notes.txt", "alpha\nthe PATTERN_X1 line\nomega\n")
        r = cli(["rg", "PATTERN_X1"], cwd=d, stdin="")
        rows["P0-8 rg, no path, empty stdin"] = {"out": r, "ok": r["rc"] == 0 and "PATTERN_X1" in r["stdout"]}

        attr = tmp / "attr"
        write(attr / "src" / "cache.rs",
              "use std::time::Duration;\n\n/// Bounded response cache configuration.\n#[derive(Debug, Clone)]\n"
              "#[serde(default)]\npub struct ResponseCacheConfig {\n    pub max_entries: usize,\n    pub ttl: Duration,\n}\n")
        write(attr / "limiter.py", "import functools\n\n\n@functools.lru_cache(maxsize=None)\n@staticmethod\n"
                                   "def rate_limit_key(user):\n    return user\n")
        policy = tmp / "brain"
        write(policy / "policies" / "expense-policy.md",
              "# Expense policy\n\n## Limits\n\n| Item | Limit |\n|---|---|\n| Hotel | 200 per night |\n"
              "| Meals | 60 per day |\n\nTravel over the hotel limit needs a manager's approval.\n")
        logs = tmp / "logs"
        msgs = ["request timeout after 30s", "connection reset by peer", "disk quota exceeded on volume",
                "user login succeeded", "cache miss for key"]
        write(logs / "app.jsonl", "".join(json.dumps({"ts": f"2026-12-01T00:{i // 60:02d}:{i % 60:02d}Z",
                                                       "level": "warn" if i % 5 == 0 else "info",
                                                       "service": f"svc{i % 3}", "msg": msgs[i % 5]}) + "\n"
                                          for i in range(500)))
        proj = tmp / "proj"
        write(proj / "src" / "watermark.rs", "/// The cache watermark is set by CACHE_WATERMARK_BYTES.\n"
                                             "pub const CACHE_WATERMARK_BYTES: usize = 4096;\n")
        write(proj / "sub" / "README.md", "# sub\n")

        with ThrowawayNode(xbin, embed_mode="lexical") as node:
            u = node.url
            for folder, prefix in ((attr, "pattr"), (policy, "pmd"), (logs, "plog"), (proj, "pproj")):
                cli(["autoindex", str(folder), "--url", u, "--prefix", prefix, "--no-graph", "--yes"])

            # P0-6 (a): `xerj def --brief` on an attributed struct and a decorated function.
            rs = cli(["def", "--brief", "--url", u, "--prefix", "pattr", "ResponseCacheConfig"])
            py = cli(["def", "--brief", "--url", u, "--prefix", "pattr", "rate_limit_key"])
            first_rs = (rs["stdout"].splitlines() or [""])[0]
            first_py = (py["stdout"].splitlines() or [""])[0]
            rows["P0-6a def --brief signature"] = {"out": {"rust": rs, "python": py},
                                                   "ok": "pub struct ResponseCacheConfig" in first_rs and "def rate_limit_key" in first_py}

            # P0-6 (b): the locator compact search gives that struct (declared at line 6).
            s = cli(["search", "--url", u, "--prefix", "pattr", "ResponseCacheConfig"])
            m = re.search(r"src/cache\.rs:(\d+)", s["stdout"])
            replies, _ = mcp(["--url", u], [("tools/call", {"name": "xerj_search", "arguments": {"query": "ResponseCacheConfig", "prefix": "pattr"}})])
            mt = text_of(replies.get(0))
            mm = re.search(r"src/cache\.rs:(\d+)", mt)
            rows["P0-6b compact search locator"] = {"out": {"cli": s, "mcp": mt[:1200]},
                                                    "cli_line": int(m.group(1)) if m else None,
                                                    "mcp_line": int(mm.group(1)) if mm else None,
                                                    "ok": bool(m and mm and m.group(1) == "6" and mm.group(1) == "6")}

            # P0-1: a Markdown policy with a pipe table.
            res = http(f"{u}/pmd*/_search", "POST", {"size": 10, "query": {"match_all": {}}})
            secs = [h.get("_source", {}) for h in res.get("hits", {}).get("hits", [])]
            secs = [{"ax_format": x.get("ax_format"), "fields": sorted(k for k in x if not k.startswith("ax_"))}
                    for x in secs if x.get("ax_locator") != "file"]
            # The link detectors read `body`; rc.106 put this section in `text`.
            rows["P0-1 Markdown table"] = {"out": secs,
                                           "ok": bool(secs) and all("body" in x["fields"] and "text" not in x["fields"] for x in secs)}

            # P0-3: templated JSONL `msg`.
            mp = http(f"{u}/plog*/_mapping")
            types = {i: v.get("mappings", {}).get("properties", {}).get("msg") for i, v in mp.items()} if isinstance(mp, dict) else mp
            cnt = http(f"{u}/plog*/_count", "POST", {"query": {"match": {"msg": "timeout"}}})
            rows["P0-3 JSONL msg"] = {"out": {"msg_mapping": types, "match_msg_timeout": cnt.get("count")},
                                      "ok": (cnt.get("count") or 0) > 0}

            # P0-4: `xerj memory list` without --json.
            cli(["memory", "store", "agent-p", "--text", "the user prefers dark mode", "--url", u])
            ml = cli(["memory", "list", "agent-p", "--url", u])
            rows["P0-4 memory list"] = {"out": ml, "ok": ml["rc"] == 0 and "dark mode" in ml["stdout"]}

            # P0-5: the prompt hook run from a subdirectory of the project.
            init = cli(["init", "--hooks", "--mode", "prefetch", "--url", u], cwd=proj)
            hook = {}
            for name, cwd in (("root", proj), ("subdir", proj / "sub")):
                ev = {"hook_event_name": "UserPromptSubmit", "cwd": str(cwd), "session_id": "repro",
                      "prompt": "where is the cache watermark bytes constant defined"}
                hook[name] = cli(["init", "hook", "--project", str(proj)], cwd=cwd, stdin=json.dumps(ev))
            rows["P0-5 hook from a subdirectory"] = {"out": {"init": init, **hook},
                                                     "ok": "additionalContext" in hook["subdir"]["stdout"],
                                                     "control_root_prints": "additionalContext" in hook["root"]["stdout"]}

            # P0-7: the core MCP profile refuses a non-core tool; tools/list sizes.
            sizes = {}
            for name, extra in (("default", []), ("profile_core", ["--profile", "core"]), ("tools_all", ["--tools", "all"])):
                replies, err = mcp(["--url", u, *extra], [("tools/list", {})])
                if 0 in replies:
                    line, o = replies[0]
                    # the JSON-RPC response line with its newline, for request id 2
                    sizes[name] = {"tools": len(o.get("result", {}).get("tools", [])), "response_line_bytes": len(line.encode()) + 1}
                else:
                    sizes[name] = {"error": err}
            replies, err = mcp(["--url", u, "--profile", "core"],
                               [("tools/call", {"name": "xerj_brain_overview", "arguments": {"brain": "x"}})])
            refusal = text_of(replies.get(0)) if replies else err
            rows["P0-7 MCP --profile core"] = {"out": {"tools_list": sizes, "non_core_call": refusal[:400]},
                                               "ok": "not enabled under --profile core" in refusal}

        # P0-2: `xerj search` on a node with no index.
        with ThrowawayNode(xbin, embed_mode="lexical") as node:
            r = cli(["search", "--url", node.url, "--prefix", "ax", "absentSymbolXyz"])
            rows["P0-2 search with no index"] = {"out": r, "ok": "NOT FOUND" not in r["stdout"]}

        # P1-4: a question no hub pack covers, and the MCP hub text.
        cli(["hub", "sync"])
        q = "lattice quantum chromodynamics gauge field monte carlo"
        hf = cli(["hub", "find", q])
        replies, _ = mcp([], [("tools/call", {"name": "xerj_hub_find", "arguments": {"question": q}})])
        mt = text_of(replies.get(0))
        rows["P1-4 hub no coverage"] = {"out": {"cli": hf, "mcp": mt[:1500]},
                                        "ok": hf["rc"] == 1 and "xerj autoindex" in hf["stdout"]
                                        and "adapt-with-attribution" in mt and " MB)" in mt}
    finally:
        Path(args.out).write_text(json.dumps(out, indent=1) + "\n", encoding="utf-8")
        shutil.rmtree(tmp, ignore_errors=True)
    for k, v in rows.items():
        print(f"{'ok ' if v.get('ok') else 'BUG'}  {k}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
