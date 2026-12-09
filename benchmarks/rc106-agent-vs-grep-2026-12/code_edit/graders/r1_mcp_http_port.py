#!/usr/bin/env python3
"""r1: the default port of `xerj mcp --http` moves 9330 -> 9440 everywhere it is
stated (default bind, CLI help, `xerj init`'s remote-setup text and its tests),
without touching unrelated 9330s (scratch-port ranges in workflow scripts, a
0.9330 metric, datasets, fixtures). Compile: cargo check -p xerj-hub (pulls in
xerj-autoindex, which holds init.rs)."""
import os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

HTTP = "engine/crates/xerj-mcp/src/http.rs"
LIB = "engine/crates/xerj-mcp/src/lib.rs"
INIT = "engine/crates/xerj-autoindex/src/init.rs"
ALLOWED = ["engine/crates/xerj-mcp/*", INIT, "docs/*", "engine/docs/*", "engine/README.md"]
UNRELATED = [
    "docs/design/second_brain_finish_wf.js",
    "docs/design/second_brain_graph_wf.js",
    "docs/examples/rust-ast-audit/whitebox_methodology_wf.js",
    "docs/DECIDE_MODEL.md",
    "engine/tests/datasets/access_logs.ndjson",
    "engine/tests/datasets/error_logs.ndjson",
    "engine/crates/xerj-storage/tests/fixtures/zstd-0.13.3/stored_v2_merge_l1.hex",
]

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
touched = [p for p in UNRELATED if p in changes]
checks.append(g.check("unrelated 9330 occurrences untouched", not touched, ", ".join(touched) or "ok"))

http = g.read(tree, HTTP) or ""
bind = [l for l in http.splitlines() if re.search(r"\bDEFAULT_BIND\b.*=", l)]
checks.append(g.check("http.rs DEFAULT_BIND is 127.0.0.1:9440",
                      any("127.0.0.1:9440" in l for l in bind) and not any("9330" in l for l in bind),
                      " | ".join(l.strip() for l in bind)))

lib = g.read(tree, LIB) or ""
left = [f"{i+1}: {l.strip()}" for i, l in enumerate(lib.splitlines())
        if "9330" in l and "--bind wants" not in l]
checks.append(g.check("mcp lib.rs help/usage text no longer states 9330 (the --bind example may keep it)",
                      not left, "; ".join(left)[:600] or "ok"))
checks.append(g.check("mcp lib.rs states the new default 9440", "9440" in lib))
checks.append(g.check("mcp lib.rs '--bind wants ADDR:PORT such as ...' example updated",
                      not any("9330" in l for l in lib.splitlines() if "--bind wants" in l), required=False))

init = g.read(tree, INIT) or ""
left = [f"{i+1}: {l.strip()}" for i, l in enumerate(init.splitlines()) if "9330" in l]
checks.append(g.check("init.rs (constant and its test expectations) has no 9330 left", not left,
                      "; ".join(left)[:600] or "ok"))
port = re.search(r"MCP_HTTP_PORT\s*:\s*u16\s*=\s*(\d+)", init)
checks.append(g.check("init.rs MCP_HTTP_PORT = 9440 (or the port comes from xerj-mcp)",
                      (port and port.group(1) == "9440") or (not port and "9440" in init),
                      port.group(0) if port else "constant not found"))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("hub") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        rc, out, secs = m.cargo(["check", "-p", "xerj-hub"])
    checks.append(g.check("cargo check -p xerj-hub (covers init.rs)", rc == 0,
                          f"{secs}s rc={rc} " + (g.tail(out) if rc else "")))
else:
    checks.append(g.check("cargo check -p xerj-hub", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0, notes="xerj-mcp itself is not compiled (it depends on xerj-engine); its edits are string literals")
