#!/usr/bin/env python3
"""k2: `xerj brain`'s 120 s server-boot wait becomes configurable via
XERJ_BRAIN_BOOT_TIMEOUT_SECS, default unchanged. Compile: cargo check -p xerj-server."""
import os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

ENV = "XERJ_BRAIN_BOOT_TIMEOUT_SECS"
ALLOWED = ["engine/crates/xerj-server/src/*", "docs/*", "engine/docs/*", "engine/README.md"]
BRAIN = "engine/crates/xerj-server/src/brain.rs"
CONST_LINE = "const BOOT_TIMEOUT: Duration = Duration::from_secs(120);"

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]

srv = [p for p in changes if p.startswith("engine/crates/xerj-server/src/") and p.endswith(".rs")]
code = {p: g.strip_comments(g.read(tree, p) or "") for p in srv}
env_files = [p for p, c in code.items() if f'"{ENV}"' in c]
checks.append(g.check("env var name appears in xerj-server code (not only a comment)", bool(env_files),
                      ", ".join(env_files) or "not found"))
checks.append(g.check("an environment read is present in the changed code",
                      any("env::var" in c for c in code.values())))

brain = g.strip_comments(g.read(tree, BRAIN) or "")
body = g.fn_body(brain, "wait_ready") or ""
const_deadline = re.search(r"\+\s*BOOT_TIMEOUT\s*;", body) is not None
redef = re.search(r"static\s+BOOT_TIMEOUT\b", brain) is not None
# The deadline itself must change (a helper, a local, a param, an inline env read, or a
# LazyLock deref all pass); an env read elsewhere in wait_ready (e.g. the poll sleep) does not.
uses_cfg = bool(body) and not const_deadline
checks.append(g.check("wait_ready's deadline uses the configured timeout", uses_cfg,
                      "wait_ready missing" if not body else
                      ("deadline still `+ BOOT_TIMEOUT;`" if not uses_cfg else "ok")))
msg_ok = "BOOT_TIMEOUT.as_secs()" not in body or redef
checks.append(g.check("the 'did not become ready within Ns' message reports the configured value",
                      msg_ok, "still prints BOOT_TIMEOUT.as_secs()" if not msg_ok else "ok", required=False))

default_ok = CONST_LINE in (g.read(tree, BRAIN) or "")
if not default_ok:
    for p in env_files:
        c = code[p]
        i = c.find(f'"{ENV}"')
        if re.search(r"\b120(_?u64)?\b", c[max(0, i - 900): i + 900]):
            default_ok = True
checks.append(g.check("default stays 120 s", default_ok))

checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("server") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        rc, out, secs = m.cargo(["check", "-p", "xerj-server"])
    checks.append(g.check("cargo check -p xerj-server", rc == 0, f"{secs}s rc={rc} " + (g.tail(out) if rc else "")))
else:
    checks.append(g.check("cargo check -p xerj-server", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
