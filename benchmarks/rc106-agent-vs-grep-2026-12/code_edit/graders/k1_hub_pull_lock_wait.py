#!/usr/bin/env python3
"""k1: the hub pull lock wait (60 s) becomes configurable via
XERJ_HUB_PULL_LOCK_WAIT_SECS, default unchanged. Compile: cargo check -p xerj-hub."""
import os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

ENV = "XERJ_HUB_PULL_LOCK_WAIT_SECS"
ALLOWED = ["engine/crates/xerj-hub/*", "docs/*", "engine/docs/*", "engine/README.md"]
CLI = "engine/crates/xerj-hub/src/cli.rs"
CONST_LINE = "const PULL_LOCK_WAIT: Duration = Duration::from_secs(60);"

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]

hub_src = [p for p in changes if p.startswith("engine/crates/xerj-hub/src/") and p.endswith(".rs")]
code = {p: g.strip_comments(g.read(tree, p) or "") for p in hub_src}
env_files = [p for p, c in code.items() if f'"{ENV}"' in c]
checks.append(g.check("env var name appears in xerj-hub code (not only a comment)", bool(env_files),
                      ", ".join(env_files) or f"{ENV} not found in changed xerj-hub sources"))
reads_env = any(re.search(r"env::var(_os)?\s*\(|std::env::vars", c) for p, c in code.items()
                if p in env_files) or any("env::var" in c for c in code.values())
checks.append(g.check("an environment read is present in the changed code", reads_env))

cli = g.strip_comments(g.read(tree, CLI) or "")
calls = re.findall(r"PullLock::acquire\s*\((.*?)\)\s*\?", cli, re.S)
args_ok = False
detail = f"acquire calls: {len(calls)}"
acquire_body = g.fn_body(cli, "acquire") or ""
for c in calls:
    parts = [a.strip() for a in c.split(",")]
    if len(parts) >= 4:
        detail += f"; wait arg = {parts[3]!r}"
        if parts[3] != "PULL_LOCK_WAIT":
            args_ok = True
if f'"{ENV}"' in acquire_body:
    args_ok = True
# A LazyLock/static redefinition shows up as `*PULL_LOCK_WAIT` at the call (≠ the bare const).
checks.append(g.check("the pull's lock wait uses the configured value, not the bare 60 s const", args_ok, detail))

default_ok = CONST_LINE in (g.read(tree, CLI) or "")
if not default_ok:
    for p in env_files:
        c = code[p]
        i = c.find(f'"{ENV}"')
        window = c[max(0, i - 900): i + 900]
        if re.search(r"\b60(_?u64)?\b", window):
            default_ok = True
checks.append(g.check("default stays 60 s", default_ok,
                      "original const kept" if CONST_LINE in (g.read(tree, CLI) or "") else "60 near env read"))

checks += g.rustfmt_checks(tree, list(changes))
if checks[0]["ok"] and all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("hub") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        rc, out, secs = m.cargo(["check", "-p", "xerj-hub"])
    checks.append(g.check("cargo check -p xerj-hub", rc == 0, f"{secs}s rc={rc} " + (g.tail(out) if rc else "")))
else:
    checks.append(g.check("cargo check -p xerj-hub", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
