#!/usr/bin/env python3
"""m3 (natural gap; MCP surface + docs): the REST memory API supports
validity windows (`valid_from`/`valid_to` on store, top-level `as_of` on
recall; xerj-api memory_api.rs), but the MCP memory tools neither advertise
nor forward them (xerj-mcp lib.rs build_memory_store/build_memory_recall copy
fixed key lists; only `graph.as_of` gets through). Expose them with the REST
names and formats, refuse other JSON types before sending, advertise them in
the tool schemas, and document the MCP route in docs/recipes/agentic-memory.md.

Graded by a hidden xerj-mcp unit test (builders + tool_specs_with), and a docs
check; the hidden test compiles xerj-mcp in the hub mirror."""
import difflib, os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

MCP = "engine/crates/xerj-mcp/src/lib.rs"
DOC = "docs/recipes/agentic-memory.md"
ALLOWED = ["engine/crates/xerj-mcp/*", "engine/crates/xerj-api/*", "docs/*", "engine/docs/*",
           "engine/README.md"]
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_m3 {
    use super::*;
    use serde_json::json;

    fn body(r: Result<BuiltRequest, String>) -> Value {
        r.expect("builder accepts the call").2.expect("builder sends a body")
    }

    #[test]
    fn bench_hidden_memory_tools_carry_validity() {
        let b = body(build_memory_store(&json!({
            "namespace": "ops", "text": "deploys go to eu-west-1", "id": "deploy-target",
            "valid_from": "2026-03-01T00:00:00Z", "valid_to": 1789430400000i64
        })));
        assert_eq!(b["valid_from"], json!("2026-03-01T00:00:00Z"), "{b}");
        assert_eq!(b["valid_to"], json!(1789430400000i64), "an epoch-ms number stays a number: {b}");
        assert_eq!(b["id"], json!("deploy-target"));
        let b = body(build_memory_store(&json!({"namespace": "ops", "text": "plain"})));
        assert!(b.get("valid_from").is_none() && b.get("valid_to").is_none(), "{b}");
        for bad in [json!(true), json!({"t": 1}), json!([1])] {
            assert!(
                build_memory_store(&json!({"namespace": "ops", "text": "x", "valid_to": bad.clone()})).is_err(),
                "valid_to {bad} must be refused"
            );
        }

        let b = body(build_memory_recall(&json!({
            "namespace": "ops", "query": "where do deploys go", "as_of": "2026-06-01T00:00:00Z"
        })));
        assert_eq!(b["as_of"], json!("2026-06-01T00:00:00Z"), "{b}");
        let b = body(build_memory_recall(&json!({
            "namespace": "ops", "query": "q", "as_of": 1780272000000i64,
            "graph": {"mode": "blend", "as_of": 5}
        })));
        assert_eq!(b["as_of"], json!(1780272000000i64), "{b}");
        assert_eq!(b["graph"]["as_of"], json!(5), "graph.as_of is left alone: {b}");
        let b = body(build_memory_recall(&json!({"namespace": "ops", "query": "q"})));
        assert!(b.get("as_of").is_none(), "{b}");
        assert!(build_memory_recall(&json!({"namespace": "ops", "query": "q", "as_of": false})).is_err());

        let specs = tool_specs_with(false);
        let tools = specs.as_array().unwrap();
        let props = |name: &str| {
            tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]["properties"].clone()
        };
        let store = props("xerj_memory_store");
        assert!(store.get("valid_from").is_some() && store.get("valid_to").is_some(), "{store}");
        assert!(props("xerj_memory_recall").get("as_of").is_some(), "top-level as_of advertised");
    }
}
'''


def added_lines(rel, tree):
    a = (g.master(rel) or "").splitlines()
    b = (g.read(tree, rel) or "").splitlines()
    return [l[1:] for l in difflib.unified_diff(a, b, lineterm="", n=0)
            if l.startswith("+") and not l.startswith("+++")]


t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
doc_add = " ".join(added_lines(DOC, tree))
doc_ok = (re.search(r"MCP|xerj_memory_(store|recall)", doc_add)
          and re.search(r"as_of|valid_from|valid_to", doc_add))
checks.append(g.check("docs/recipes/agentic-memory.md documents validity over MCP", bool(doc_ok),
                      doc_add[:240] or "no added lines in the recipe"))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("hub") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        m.write(MCP, m.text(MCP) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-mcp", "--lib", "--", "memory"])
    ok = rc == 0 and "bench_hidden_memory_tools_carry_validity ... ok" in out
    checks.append(g.check("cargo test -p xerj-mcp --lib memory (existing memory tests + hidden test)", ok,
                          f"{secs}s rc={rc} " + g.tail(out)))
else:
    checks.append(g.check("cargo test xerj-mcp", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
