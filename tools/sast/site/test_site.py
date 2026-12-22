#!/usr/bin/env python3
"""End-to-end check of the site on a tiny fixture: build shards, start `wrangler dev`, query the API and MCP.
Needs node and wrangler on PATH (or WRANGLER="npx wrangler"). Uses a temporary directory; touches no account."""
import gzip, json, os, shlex, shutil, signal, socket, subprocess, sys, tempfile, time, urllib.error, urllib.request
HERE = os.path.dirname(os.path.abspath(__file__))

def fixture(d):
    f = lambda n, line, calls, **k: dict(_id=f"sys/kern/t.c:{line}:{n}", path="sys/kern/t.c", subsystem="kern", name=n, line=line, end_line=line + 5, signature=f"int {n}(void)", code=f"int {n}(void)\n{{ /* é <b> */ }}", calls=calls, **k)
    rows = {"func": [f("sys_foo", 10, ["copyin", "helper"], entry_kind=["syscall"], features=["copyin_len_unchecked"]), f("helper", 30, ["free"]), f("constructor", 50, []), f("huge", 70, ["x" * 99 + str(i) for i in range(2000)])],
      "sink": [dict(_id=f"s{i}", path="sys/kern/t.c", subsystem="kern", line=11 + i, func="sys_foo", callee="copyin", sink_class="user-copy", snippet="copyin(uap->p, &x, uap->len)") for i in range(230)],
      "ast": [dict(_id="sys/kern/t.c:10:sys_foo", ast="(function_definition@10 sys_foo)")],
      "advisory": [dict(_id="SA-26:01.foo", title="Heap overflow in foo", problem="A missing length check", bug_class="overflow-heap", announced="2026-01-01")],
      "vuln": [dict(_id="v1", advisory="SA-26:01.foo", bug_class="overflow-heap", path="sys/kern/old.c", name="sys_old", diff="+ if (len > MAX)")],
      "lookalike": [dict(_id="l1", loc="sys/kern/t.c:10", path="sys/kern/t.c", name="sys_foo", subsystem="kern", entry_kind=["syscall"], advisory="SA-26:01.foo", bug_class="overflow-heap", vuln_path="sys/kern/old.c", vuln_func="sys_old", score=.8, missing_guards=["imin"])]}
    for n, r in rows.items(): open(f"{d}/fbsd-{n}.ndjson", "w").write("".join(json.dumps(x) + "\n" for x in r))

def main():
    t = tempfile.mkdtemp(prefix="sast_site_"); app = f"{t}/app"; data = f"{t}/data"; os.mkdir(data)
    shutil.copytree(HERE, app, ignore=shutil.ignore_patterns("d", "node_modules", ".wrangler")); fixture(data)
    subprocess.run([sys.executable, f"{HERE}/build.py", "--data", data, "--out", f"{app}/public"], check=True)
    with socket.socket() as s: s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]
    log = open(f"{t}/log", "w"); base = f"http://127.0.0.1:{port}"
    p = subprocess.Popen(shlex.split(os.environ.get("WRANGLER", "wrangler")) + ["dev", "--ip", "127.0.0.1", "--port", str(port)], cwd=app, stdout=log, stderr=log, stdin=subprocess.DEVNULL, start_new_session=True)
    def get(path, body=None):
        r = urllib.request.Request(base + path, None if body is None else json.dumps(body).encode(), {"content-type": "application/json"})
        try:
            with urllib.request.urlopen(r, timeout=20) as f: return f.status, f.read().decode()
        except urllib.error.HTTPError as e: return e.code, e.read().decode()
    try:
        for _ in range(60):
            try: get("/llms.txt"); break
            except OSError: time.sleep(.5)
        else: sys.exit(open(f"{t}/log").read())
        n = 0
        def check(path, status, *want, body=None):
            nonlocal n; st, tx = get(path, body); n += 1
            assert st == status and all(w in tx for w in want), (path, st, tx[:600])
        check("/", 200, "FreeBSD"); check("/core.js", 200, "export"); check("/app.js", 200, "SourceMap"); check("/map.js", 200, "class SourceMap"); check("/app.css", 200, "--brand")
        with urllib.request.urlopen(base + "/d/map.gz", timeout=20) as f: g = json.loads(gzip.decompress(f.read()))
        assert [s[0] for s in g["subs"]] == ["kern"] and g["files"][0][1] == "sys/kern/t.c" and g["files"][0][4] == 4 and g["marks"][0][2] == "sys_foo", g; n += 1
        check("/api/func/sys_foo", 200, "é <b>", "sink 11 copyin", "SA-26:01.foo", "lacks-from-fix=imin")
        check("/api/func/helper", 200, "callers (by name, 1): sys_foo@"); check("/api/func/nope", 200, "no match")
        check("/api/func/huge", 200, "## sys/kern/t.c:70")
        check("/api/func/constructor", 200, "## sys/kern/t.c:50"); check("/api/func/toString", 200, "no match")
        check("/api/ast/sys_foo", 200, "function_definition@10"); check("/api/next?class=overflow-heap&entry=syscall&subsystem=kern", 200, "sys_foo")
        check("/api/sinks?callee=copyin", 200, "25 of 230"); check("/api/sinks?class=user-copy&subsystem=kern&page=1&k=200", 200, "sys_foo"); check("/api/sinks", 400, "missing class or callee")
        check("/api/feature/copyin_len_unchecked", 200, "sys_foo"); check("/api/feature?entry=syscall", 200, "sys_foo")
        check("/api/bug/SA-26:01", 200, "len > MAX", "like sys/kern/t.c:10"); check("/api/bug/sa-26%3A01.foo?format=json", 200, '"id":"SA-26:01.foo"')
        check("/api/search?q=length+sys_foo", 200, "SA-26:01.foo", "sys/kern/t.c:10:sys_foo"); check("/api/stats", 200, "functions: 4")
        check("/api/constructor", 400, "unknown command"); check("/api/func/%E0%A4%A", 400, "error")
        call = lambda m, **k: dict(jsonrpc="2.0", id=1, method=m, params=k)
        check("/mcp", 200, "protocolVersion", body=call("initialize", protocolVersion="2025-06-18")); check("/mcp", 200, "freebsd_next", body=call("tools/list"))
        check("/mcp", 200, "sink 11 copyin", "not confirmed", body=call("tools/call", name="freebsd_func", arguments={"name": "sys_foo"}))
        check("/mcp", 200, '"isError":true', "missing name", body=call("tools/call", name="freebsd_func", arguments={}))
        check("/mcp", 202, body=dict(jsonrpc="2.0", method="notifications/initialized")); check("/mcp", 405); check("/mcp", 200, "-32601", body=call("nope"))
        print(f"{n} checks passed")
    finally:
        os.killpg(p.pid, signal.SIGTERM); p.wait(20); shutil.rmtree(t, ignore_errors=True)
if __name__ == "__main__": main()
