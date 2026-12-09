#!/usr/bin/env python3
"""Offline retrieval check for the ref_code suite (no LLM).

For every task in tasks.jsonl (ref_qa: truth_file; ref_port: the peer file the
port comes from) and two query forms (the task text as asked, and its short
`retrieval_query`), ask each node:
  * `xerj code refpeers "<q>" -k 3 --meatl`                (CLI reference-coding path)
  * MCP `xerj_search {"prefix": "ref", "query": q, "size": 3}`   (what the agent arm calls)
  * MCP `xerj_code_search {"corpus": "refpeers", "query": q, "k": 3}`
and record whether the truth file is among the top 3 distinct files.

Usage: python3 -I retrieval.py <out.json>     (stdlib only)
"""
import json
import os
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
B = "/home/user/ai/xerj-bench-data"
NODES = {
    "rc105": {"bin": f"{B}/bin/rc105/xerj", "home": f"{B}/home-rc105", "url": "http://127.0.0.1:19205"},
    "rc106": {"bin": f"{B}/bin/rc106/xerj", "home": f"{B}/home-rc106", "url": "http://127.0.0.1:19206"},
}
PEERS = "/home/user/ai/xerj-bench-data/corpus/ref-peers-2026-12-08/"
PORT_TRUTH = {
    "p1_lsm_blob_gc": "lsm-tree/src/compaction/worker.rs",
    "p2_instant_distance_heuristic": "instant-distance/instant-distance/src/lib.rs",
    "p3_fjall_backpressure": "fjall/src/keyspace/mod.rs",
    "p4_redb_god_byte": "redb/src/tree_store/page_store/header.rs",
}
PATH_RE = re.compile(r"(fjall|lsm-tree|redb|instant-distance|usearch|tantivy)/[A-Za-z0-9_./-]+\.[A-Za-z0-9]+")


def norm(p):
    p = p.split(":")[0]
    i = p.find("ref-peers-2026-12-08/")
    if i >= 0:
        p = p[i + len("ref-peers-2026-12-08/"):]
    i = p.find("corpora/refpeers/")
    if i >= 0:
        p = p[i + len("corpora/refpeers/"):]
    return p


def top_files(paths, n=3):
    out = []
    for p in paths:
        p = norm(p)
        if p not in out:
            out.append(p)
        if len(out) == n:
            break
    return out


def cli_code(node, q):
    env = dict(os.environ, HOME=node["home"])
    t = time.time()
    p = subprocess.run([node["bin"], "code", "refpeers", q, "-k", "3", "--meatl", "--url", node["url"]],
                       capture_output=True, text=True, env=env, timeout=120)
    paths = re.findall(r"^@ok f=(\S+)", p.stdout, re.M)
    return top_files(paths), round(time.time() - t, 2), p.returncode


class Mcp:
    def __init__(self, node):
        env = {k: os.environ[k] for k in ("PATH", "LANG", "USER", "LOGNAME") if k in os.environ}
        env.update(HOME=node["home"], XERJ_URL=node["url"], XERJ_NO_AUTOSTART="1")
        self.p = subprocess.Popen([node["bin"], "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True, env=env)
        self.id = 0
        self.call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                 "clientInfo": {"name": "bench", "version": "0"}})
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.p.stdin.flush()

    def call(self, method, params):
        self.id += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("mcp server closed")
            m = json.loads(line)
            if m.get("id") == self.id:
                return m

    def tool(self, name, args):
        t = time.time()
        m = self.call("tools/call", {"name": name, "arguments": args})
        text = "".join(c.get("text", "") for c in m.get("result", {}).get("content", []))
        return text, round(time.time() - t, 2), m.get("result", {}).get("isError", False)

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=10)


def search_paths(text):
    """Ordered file paths from an xerj_search reply (JSON hits or compact text)."""
    try:
        d = json.loads(text)
    except Exception:
        d = None
    paths = []
    if isinstance(d, dict):
        hits = d.get("hits", {})
        hits = hits.get("hits", []) if isinstance(hits, dict) else hits
        for h in hits:
            s = h.get("_source", h) if isinstance(h, dict) else {}
            p = s.get("ax_path") or s.get("path") or h.get("ax_path") or h.get("path") or ""
            if p:
                paths.append(p)
    if not paths:
        paths = [m.group(0) for m in PATH_RE.finditer(text)]
    return paths


def main(out):
    tasks = [json.loads(l) for l in open(os.path.join(HERE, "tasks.jsonl"))]
    rows = []
    only = os.environ.get("REF_NODES", "rc105,rc106").split(",")
    for nname, node in NODES.items():
        if nname not in only:
            continue
        mcp = Mcp(node)
        for t in tasks:
            truth = t.get("truth_file") or PORT_TRUTH[t["id"]]
            for form, q in (("asked", t.get("ask") or t.get("task")), ("short", t["retrieval_query"])):
                row = {"node": nname, "id": t["id"], "kind": t["kind"], "form": form, "truth": truth}
                files, sec, rc = cli_code(node, q)
                row["code_top3"], row["code_hit"], row["code_s"] = files, truth in files, sec
                text, sec, err = mcp.tool("xerj_search", {"prefix": "ref", "query": q, "size": 3})
                files = top_files(search_paths(text))
                row["search_top3"], row["search_hit"], row["search_s"], row["search_err"] = files, truth in files, sec, err
                if not files:
                    row["search_raw"] = text[:400]
                text, sec, err = mcp.tool("xerj_code_search", {"corpus": "refpeers", "query": q, "k": 3})
                files = top_files([m.group(0) for m in PATH_RE.finditer(text)])
                row["mcode_top3"], row["mcode_hit"], row["mcode_s"], row["mcode_err"] = files, truth in files, sec, err
                if not files:
                    row["mcode_raw"] = text[:400]
                rows.append(row)
                print(json.dumps(row), flush=True)
        mcp.close()
    json.dump(rows, open(out, "w"), indent=1)


if __name__ == "__main__":
    main(sys.argv[1])
