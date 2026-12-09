#!/usr/bin/env python3
"""mcp_smoke.py -- talk to an MCP stdio server with no LLM in the loop.

Usage:
    python3 -I mcp_smoke.py <mcp-config.json> <out.jsonl> [--server xerj]
                            [--tool xerj_search] [--args '<json>']

Reads the server entry from a Claude-Code-shaped config
({"mcpServers": {"<name>": {"command", "args", "env"}}}), starts it with the
same kind of environment the benchmark gives `claude -p` (a minimal env plus
the entry's "env", which wins), and speaks newline-delimited JSON-RPC 2.0:

    initialize -> notifications/initialized -> tools/list -> tools/call

Every line that crosses stdin/stdout is appended to <out.jsonl> verbatim, as
{"seq", "t", "dir": "c2s"|"s2c"|"stderr", "bytes", "raw"}; "raw" is the exact
line (json.loads(raw) gives the message back). A summary, including the byte
size of the tools/list result, is printed on stdout and appended as a final
{"dir": "summary"} record. stdlib only.
"""
import argparse
import datetime
import json
import os
import queue
import subprocess
import sys
import threading
import time

BASE_ENV_KEYS = ("PATH", "LANG", "USER", "LOGNAME")


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="milliseconds")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("config")
    ap.add_argument("out")
    ap.add_argument("--server", default="xerj")
    ap.add_argument("--tool", default="xerj_search")
    ap.add_argument("--args", default='{"query": "autoindex resume journal"}')
    ap.add_argument("--timeout", type=float, default=60.0)
    a = ap.parse_args()

    entry = json.load(open(a.config))["mcpServers"][a.server]
    env = {k: os.environ[k] for k in BASE_ENV_KEYS if k in os.environ}
    env["HOME"] = os.environ.get("HOME", "")
    env.update(entry.get("env", {}))
    cmd = [entry["command"]] + list(entry.get("args", []))

    out = open(a.out, "w")
    seq = [0]
    lock = threading.Lock()

    def record(direction, raw):
        with lock:
            seq[0] += 1
            out.write(json.dumps({"seq": seq[0], "t": now(), "dir": direction,
                                  "bytes": len(raw.encode("utf-8")), "raw": raw},
                                 ensure_ascii=False) + "\n")
            out.flush()

    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, env=env, cwd="/",
                            text=True, encoding="utf-8", bufsize=1)
    inbox = queue.Queue()

    def pump_stdout():
        for line in proc.stdout:
            line = line.rstrip("\n")
            if not line:
                continue
            record("s2c", line)
            inbox.put(line)

    def pump_stderr():
        for line in proc.stderr:
            record("stderr", line.rstrip("\n"))

    threading.Thread(target=pump_stdout, daemon=True).start()
    threading.Thread(target=pump_stderr, daemon=True).start()

    def send(msg):
        raw = json.dumps(msg, separators=(",", ":"))
        record("c2s", raw)
        proc.stdin.write(raw + "\n")
        proc.stdin.flush()

    def wait_for(msg_id):
        deadline = time.time() + a.timeout
        while time.time() < deadline:
            try:
                line = inbox.get(timeout=max(0.1, deadline - time.time()))
            except queue.Empty:
                break
            try:
                m = json.loads(line)
            except json.JSONDecodeError:
                continue
            if m.get("id") == msg_id:
                return m, line
        raise SystemExit(f"timeout waiting for response id={msg_id}")

    summary = {"config": os.path.abspath(a.config), "command": cmd,
               "env_from_config": entry.get("env", {})}
    t0 = time.time()
    send({"jsonrpc": "2.0", "id": 1, "method": "initialize",
          "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                     "clientInfo": {"name": "bench-mcp-smoke", "version": "1"}}})
    init, init_raw = wait_for(1)
    summary["initialize_ms"] = round((time.time() - t0) * 1000)
    summary["server_info"] = init.get("result", {}).get("serverInfo")
    summary["protocol_version"] = init.get("result", {}).get("protocolVersion")
    instr = init.get("result", {}).get("instructions")
    summary["server_instructions_bytes"] = len(instr.encode("utf-8")) if instr else 0
    send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    t1 = time.time()
    send({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
    tl, tl_raw = wait_for(2)
    summary["tools_list_ms"] = round((time.time() - t1) * 1000)
    result = tl.get("result", {})
    tools = result.get("tools", [])
    summary["tools_list_response_line_bytes"] = len(tl_raw.encode("utf-8"))
    summary["tools_list_result_bytes_compact_json"] = len(
        json.dumps(result, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
    summary["tool_count"] = len(tools)
    summary["tools"] = [{
        "name": t.get("name"),
        "description_bytes": len((t.get("description") or "").encode("utf-8")),
        "schema_bytes": len(json.dumps(t.get("inputSchema", {}), separators=(",", ":")).encode("utf-8")),
        "meta": t.get("_meta"),
    } for t in tools]
    if a.tool not in {t.get("name") for t in tools}:
        raise SystemExit(f"tool {a.tool!r} not in tools/list")

    t2 = time.time()
    send({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
          "params": {"name": a.tool, "arguments": json.loads(a.args)}})
    call, call_raw = wait_for(3)
    summary["tools_call_ms"] = round((time.time() - t2) * 1000)
    cres = call.get("result", {})
    texts = [c.get("text", "") for c in cres.get("content", []) if c.get("type") == "text"]
    summary["tools_call"] = {"name": a.tool, "arguments": json.loads(a.args),
                             "is_error": cres.get("isError", False),
                             "response_line_bytes": len(call_raw.encode("utf-8")),
                             "text_chars": sum(len(t) for t in texts),
                             "error": call.get("error")}

    proc.stdin.close()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.terminate()
        proc.wait(timeout=10)
    time.sleep(0.2)
    summary["server_exit_code"] = proc.returncode
    with lock:
        out.write(json.dumps({"seq": seq[0] + 1, "t": now(), "dir": "summary",
                              "summary": summary}, ensure_ascii=False) + "\n")
    out.close()
    print(json.dumps(summary, indent=1, ensure_ascii=False))
    preview = texts[0][:1500] if texts else json.dumps(cres)[:1500]
    print("\n--- first 1500 chars of the tools/call text ---\n" + preview)


if __name__ == "__main__":
    main()
