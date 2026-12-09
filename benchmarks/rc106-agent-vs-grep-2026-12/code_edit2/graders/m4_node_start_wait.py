#!/usr/bin/env python3
"""m4 (one setting, three starters, two crates + docs): the "how long to wait
for a node I started" variable (XERJ_AUTOSTART_TIMEOUT_SECS, xerj-common
localnode.rs) is honoured by CLI/MCP auto-start only. The hub's pack node
(xerj-hub node.rs, ensure_node / resolve_pulled_node, fixed 60 s) and the
server `xerj brain` boots (xerj-server brain.rs wait_ready, fixed 120 s)
ignore it. Make both honour it; unset keeps each default; docs/LOCAL_NODE.md
says so.

Graded by: a hidden xerj-hub test (env = 1 s, public ensure_node against a
silent loopback URL with a launcher that never becomes healthy; must give up
in well under the 60 s default with the "did not report a healthy cluster"
error), structural checks (hub still defaults to 60 s, pulled-node path also
honours the variable; brain's wait honours it and keeps 120 s), `cargo check
-p xerj-server`, and a docs check."""
import difflib, os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

HUB = "engine/crates/xerj-hub/src/node.rs"
BRAIN = "engine/crates/xerj-server/src/brain.rs"
COMMON = "engine/crates/xerj-common/src/localnode.rs"
DOC = "docs/LOCAL_NODE.md"
ALLOWED = ["engine/crates/xerj-hub/*", "engine/crates/xerj-server/*", "engine/crates/xerj-common/*",
           "docs/*", "engine/docs/*", "engine/README.md"]
ENV_PAT = r"AUTOSTART_TIMEOUT_ENV|XERJ_AUTOSTART_TIMEOUT_SECS|start_timeout\w*\s*\("
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_m4 {
    use super::*;
    use std::time::Instant;

    #[test]
    fn bench_hidden_hub_node_honours_the_autostart_wait() {
        let hub = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let launcher = NodeLauncher {
            exe: PathBuf::from("sh"),
            pre_args: vec!["-c".into(), "sleep 30; true".into(), "sh".into()],
        };
        std::env::set_var("XERJ_AUTOSTART_TIMEOUT_SECS", "1");
        let t0 = Instant::now();
        let res = ensure_node(hub.path(), Some(&url), &launcher);
        let took = t0.elapsed();
        std::env::remove_var("XERJ_AUTOSTART_TIMEOUT_SECS");
        let err = match res {
            Ok(_) => panic!("a node that never gets healthy cannot be used"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("did not report a healthy cluster"), "{err}");
        assert!(took < Duration::from_secs(15), "waited {took:?} with the variable at 1 s");
        println!("BENCH_TOOK_MS={}", took.as_millis());
    }
}
'''


def added_lines(rel, tree):
    a = (g.master(rel) or "").splitlines()
    b = (g.read(tree, rel) or "").splitlines()
    return [l[1:] for l in difflib.unified_diff(a, b, lineterm="", n=0)
            if l.startswith("+") and not l.startswith("+++")]


def reaches_env(src, fn, depth=3, seen=None):
    """True when `fn`'s body (or a same-file fn it calls, a few levels deep)
    reads the autostart-wait variable, directly or via a const/static/fn."""
    seen = seen or set()
    if fn in seen or depth < 0:
        return False
    seen.add(fn)
    body = g.fn_body(src, fn) or ""
    if re.search(ENV_PAT, body):
        return True
    for callee in set(re.findall(r"\b([a-z_][a-z0-9_]*)\s*\(", body)):
        if callee != fn and g.fn_body(src, callee) and reaches_env(src, callee, depth - 1, seen):
            return True
    return False


t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]

hub = g.strip_comments(g.read(tree, HUB) or "")
common = g.strip_comments(g.read(tree, COMMON) or "")
checks.append(g.check("hub: the 60 s default is kept", bool(re.search(r"from_secs\(\s*60\s*\)", hub))))
for fn in ("ensure_node", "resolve_pulled_node"):
    checks.append(g.check(f"hub: {fn} honours the autostart wait", reaches_env(hub, fn),
                          "no path from the public entry to the variable"))

brain = g.strip_comments(g.read(tree, BRAIN) or "")
checks.append(g.check("brain: the server boot wait honours the autostart wait", reaches_env(brain, "wait_ready")))
checks.append(g.check("brain: the 120 s default is kept",
                      bool(re.search(r"from_secs\(\s*120\s*\)", brain + common))))
wr = g.fn_body(brain, "wait_ready") or ""
stale_msg = "BOOT_TIMEOUT.as_secs()" in wr and not re.search(r"deadline\s*=\s*Instant::now\(\)\s*\+\s*BOOT_TIMEOUT\b", wr)
checks.append(g.check("brain: the give-up message reports the wait actually used", not stale_msg,
                      "message still prints the fixed 120 s" if stale_msg else "ok", required=False))

doc_add = " ".join(added_lines(DOC, tree))
doc_ok = re.search(r"hub", doc_add, re.I) and re.search(r"brain", doc_add)
checks.append(g.check("docs/LOCAL_NODE.md says the hub node and `xerj brain` honour the variable",
                      bool(doc_ok), doc_add[:240] or "no added lines"))
checks += g.rustfmt_checks(tree, list(changes))

if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("hub") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        m.write(HUB, m.text(HUB) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-hub", "--lib", "--", "bench_hidden_m4", "--nocapture"])
    took = re.search(r"BENCH_TOOK_MS=(\d+)", out)
    checks.append(g.check("cargo test -p xerj-hub --lib bench_hidden_m4 (hub gives up after 1 s when told to)",
                          rc == 0 and "bench_hidden_hub_node_honours_the_autostart_wait ... ok" in out,
                          f"{secs}s rc={rc} took_ms={took.group(1) if took else '?'} " + g.tail(out)))
    if checks[-1]["ok"]:
        with g.Mirror("server") as m:
            m.overlay(tree, [p for p in changes if p.startswith("engine/")])
            rc2, out2, secs2 = m.cargo(["check", "-p", "xerj-server"])
        checks.append(g.check("cargo check -p xerj-server", rc2 == 0,
                              f"{secs2}s rc={rc2} " + (g.tail(out2) if rc2 else "")))
else:
    checks.append(g.check("cargo test xerj-hub + check xerj-server", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
