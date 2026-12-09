#!/usr/bin/env python3
"""m1 (feature across crates + docs): a per-source `lag_threshold_secs`
option (whole seconds, >= 1, default 30) for live database sources.

Edit sites in the reference: xerj-sources spec.rs (field, serde default,
validation, test struct literal), worker.rs (test struct literal),
pg/connector.rs (the streaming/lagging decision), cli.rs (`xerj connect
--lag-threshold-secs` + help), xerj-api sources_api.rs (GET echo; must not
join the re-snapshot trigger), xerj-mcp lib.rs (xerj_sources connect schema +
pass-through key list), docs/LIVE_SOURCES.md.

Graded by: hidden xerj-sources test through serde + validate() (field name
free; only the JSON key is fixed), hidden xerj-mcp test through the
xerj_sources builder and the published tool schema, structural checks for the
connector, CLI, API echo/re-snapshot rule and docs; compiles xerj-sources
tests (common mirror) and xerj-mcp tests (hub mirror, which also builds the
changed xerj-api and xerj-sources)."""
import difflib, os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

SPEC = "engine/crates/xerj-sources/src/spec.rs"
CONN = "engine/crates/xerj-sources/src/pg/connector.rs"
CLI = "engine/crates/xerj-sources/src/cli.rs"
API = "engine/crates/xerj-api/src/sources_api.rs"
MCP = "engine/crates/xerj-mcp/src/lib.rs"
DOC = "docs/LIVE_SOURCES.md"
KEY = "lag_threshold_secs"
FLAG = "--lag-threshold-secs"
ALLOWED = ["engine/crates/xerj-sources/*", "engine/crates/xerj-api/*", "engine/crates/xerj-mcp/*",
           "docs/*", "engine/docs/*", "engine/README.md"]

HIDDEN_SOURCES = r'''

#[cfg(test)]
mod bench_hidden_m1 {
    use super::*;
    use serde_json::json;

    fn parse(v: serde_json::Value) -> Result<SourceSpec, String> {
        serde_json::from_value::<SourceSpec>(v).map_err(|e| e.to_string())
    }

    #[test]
    fn bench_hidden_lag_threshold_option() {
        let base = json!({"name": "shop", "url": "postgres://app@db.internal:5432/shop"});
        let s = parse(base.clone()).expect("a spec without the option still parses");
        s.validate().expect("and validates");
        let out = serde_json::to_value(&s).unwrap();
        match out.get("lag_threshold_secs") {
            None | Some(serde_json::Value::Null) => println!("BENCH_DEFAULT_NOT_SERIALIZED"),
            Some(v) => assert_eq!(v.as_f64(), Some(30.0), "default must stay 30 s, got {v}"),
        }
        for n in [1u64, 120, 300, 3600] {
            let mut b = base.clone();
            b["lag_threshold_secs"] = json!(n);
            let s = parse(b).expect("the option parses");
            s.validate().expect("a positive threshold validates");
            // What the node stores and reads back keeps the value.
            let stored = serde_json::to_value(&s).unwrap();
            assert_eq!(stored["lag_threshold_secs"].as_f64(), Some(n as f64), "{stored}");
            let again = parse(stored).expect("the stored spec parses again");
            assert_eq!(serde_json::to_value(&again).unwrap()["lag_threshold_secs"].as_f64(), Some(n as f64));
        }
        let mut z = base.clone();
        z["lag_threshold_secs"] = json!(0);
        let refused = match parse(z) {
            Err(_) => true,
            Ok(s) => s.validate().is_err(),
        };
        assert!(refused, "a zero threshold must be refused");
    }
}
'''

HIDDEN_MCP = r'''

#[cfg(test)]
mod bench_hidden_m1 {
    use super::*;

    #[test]
    fn bench_hidden_sources_connect_carries_lag_threshold() {
        let (_, path, body) = build_sources(&serde_json::json!({
            "action": "connect", "name": "shop", "url": "postgres://app@db/shop",
            "lag_threshold_secs": 300
        }))
        .unwrap();
        assert_eq!(path, "/_xerj/sources/shop");
        let body = body.expect("connect sends a body");
        assert_eq!(body["lag_threshold_secs"].as_f64(), Some(300.0), "{body}");
        let specs = tool_specs_with(false);
        let tool = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "xerj_sources")
            .expect("xerj_sources is listed");
        assert!(
            tool["inputSchema"]["properties"].get("lag_threshold_secs").is_some(),
            "the tool schema advertises the option"
        );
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

conn = g.strip_comments(g.read(tree, CONN) or "")
checks.append(g.check("connector: the lagging decision no longer compares against the fixed constant",
                      not re.search(r">\s*=?\s*(?:[\w:]+::)?LAG_SECS\b", conn) and "State::Lagging" in conn,
                      "found `> LAG_SECS`" if re.search(r">\s*=?\s*(?:[\w:]+::)?LAG_SECS\b", conn) else "ok"))
checks.append(g.check("connector: uses the per-source threshold", "lag_threshold" in conn))

cli = g.strip_comments(g.read(tree, CLI) or "")
connect = g.fn_body(cli, "connect") or ""
cli_ok = f'"{FLAG}"' in connect and f'"{KEY}"' in connect
help_ok = FLAG in (g.read(tree, CLI) or "").split("const SOURCES_HELP")[0]
checks.append(g.check(f"CLI: `xerj connect {FLAG}` sets {KEY}", cli_ok))
checks.append(g.check(f"CLI: connect help lists {FLAG}", help_ok))

api = g.strip_comments(g.read(tree, API) or "")
echo = g.fn_body(api, "body_for") or ""
checks.append(g.check("REST: GET /_xerj/sources echoes the option", f'"{KEY}"' in echo))
put = g.fn_body(api, "put_source") or ""
m = re.search(r"let\s+changed_source\s*=(.*?);", put, re.S)
checks.append(g.check("REST: changing the threshold does not trigger a re-snapshot",
                      bool(m) and "lag" not in m.group(1),
                      (m.group(1).strip()[:200] if m else "changed_source not found")))

doc_add = " ".join(added_lines(DOC, tree))
checks.append(g.check("docs/LIVE_SOURCES.md documents the option",
                      KEY in doc_add or FLAG in doc_add, (doc_add[:200] or "no added lines")))
checks += g.rustfmt_checks(tree, list(changes))

if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("common") as mi:
        mi.overlay(tree, [p for p in changes if p.startswith("engine/crates/xerj-sources/")])
        mi.write(SPEC, mi.text(SPEC) + HIDDEN_SOURCES)
        rc, out, secs = mi.cargo(["test", "-p", "xerj-sources", "--lib", "--", "--nocapture"])
    ok = rc == 0 and "bench_hidden_lag_threshold_option ... ok" in out
    checks.append(g.check("cargo test -p xerj-sources --lib (all module tests + hidden spec test)", ok,
                          f"{secs}s rc={rc} " + g.tail(out)))
    if "BENCH_DEFAULT_NOT_SERIALIZED" in out:
        src = " ".join(g.strip_comments(g.read(tree, p) or "") for p in (SPEC, CONN,
                       "engine/crates/xerj-sources/src/status.rs"))
        dflt = re.search(r"lag_threshold\w*[\s\S]{0,200}?(unwrap_or|map_or)\w*\s*\([\s\S]{0,60}?(\b30\b|LAG_SECS)", src)
        checks.append(g.check("default stays 30 s (option not serialized when unset; fallback found)", bool(dflt)))
    if ok:
        with g.Mirror("hub") as mh:
            mh.overlay(tree, [p for p in changes if p.startswith("engine/")])
            mh.write(MCP, mh.text(MCP) + HIDDEN_MCP)
            rc2, out2, secs2 = mh.cargo(["test", "-p", "xerj-mcp", "--lib", "--", "bench_hidden_m1"])
        checks.append(g.check("cargo test -p xerj-mcp --lib bench_hidden_m1 (builds the changed xerj-api/xerj-sources too)",
                              rc2 == 0 and "bench_hidden_sources_connect_carries_lag_threshold ... ok" in out2,
                              f"{secs2}s rc={rc2} " + g.tail(out2)))
else:
    checks.append(g.check("cargo tests", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
