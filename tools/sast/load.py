#!/usr/bin/env python3
"""Load data/<index>.ndjson into XERJ. Usage: load.py DATA_DIR [index ...]. Rebuilds each index it created, then checks the counts."""
import json, sys, os, urllib.request, urllib.error
from concurrent.futures import ThreadPoolExecutor

URL = os.environ.get("XERJ_URL", "http://localhost:9200")
KW, TX, IN, BO, FL = ({"type": t} for t in ("keyword", "text", "integer", "boolean", "float"))
TK = {"type": "text", "fields": {"raw": {"type": "keyword", "ignore_above": 512}}}
OFF = {"type": "keyword", "index": False, "doc_values": False}
COMMON = dict(path=KW, subsystem=KW, name=TK, line=IN, end_line=IN, loc=KW, func=TK, callee=KW, sink_class=KW, sinks=KW,
  sink_classes=KW, features=KW, calls=KW, entry_kind=KW, code=TX, signature=TX, snippet=TX, why=TX, advisory=KW, bug_class=KW,
  title=TX, problem=TX, impact=TX, background=TX, category=KW, module=KW, cve=KW, files=KW, functions=KW, in_sys=BO, partial=BO,
  code_before=TX, code_after=TX, diff=TX, calls_before=KW, calls_after=KW, features_before=KW, features_after=KW, shape=OFF, ast=OFF, shape_before=OFF,
  score=FL, risk=FL, missing_guards=KW, shared_calls=KW, shared_features=KW, vuln_path=KW, vuln_func=KW, same_name=BO, lookalikes=IN)
INDICES = ["fbsd-func", "fbsd-sink", "fbsd-ast", "fbsd-advisory", "fbsd-vuln", "fbsd-lookalike"]

def req(method, path, body=None, ctype="application/json"):
    r = urllib.request.Request(URL + path, data=body, method=method, headers={"Content-Type": ctype})
    try:
        with urllib.request.urlopen(r, timeout=300) as f: return f.status, json.loads(f.read() or b"{}")
    except urllib.error.HTTPError as e: return e.code, e.read().decode(errors="replace")[:500]

def batches(path, limit=8 << 20):
    buf, n = [], 0
    for line in open(path):
        d = json.loads(line); i = d.pop("_id"); d.pop("shape", None); d.pop("shape_before", None)
        s = json.dumps({"index": {"_id": i}}) + "\n" + json.dumps(d) + "\n"
        buf.append(s); n += len(s)
        if n > limit: yield "".join(buf).encode(); buf, n = [], 0
    if buf: yield "".join(buf).encode()

def load(index):
    src = f"{DATA}/{index}.ndjson"
    ids = [json.loads(l)["_id"] for l in open(src)]
    assert len(ids) == len(set(ids)), f"{index}: {len(ids)-len(set(ids))} duplicate _id"
    req("DELETE", "/" + index)
    st, r = req("PUT", "/" + index, json.dumps({"mappings": {"properties": COMMON}}).encode())
    assert st == 200, r
    def send(b):
        st, r = req("POST", f"/{index}/_bulk", b, "application/x-ndjson")
        assert st == 200, r
        bad = [i for i in r["items"] if i["index"]["status"] >= 300]
        assert not bad, bad[:2]
    with ThreadPoolExecutor(4) as ex: list(ex.map(send, batches(src)))
    req("POST", f"/{index}/_refresh")
    got = req("GET", f"/{index}/_count")[1]["count"]
    assert got == len(ids), f"{index}: loaded {got} of {len(ids)}"
    print(f"{index}: {got} docs", flush=True)

if __name__ == "__main__":
    DATA = sys.argv[1]
    for i in sys.argv[2:] or INDICES: load(i)
