//! The code view's API (`/_xerj-console/api/v1/code/*`): what the page draws
//! must be what the index holds.

use axum::{body::Body, http::Request, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;
use xerj_common::config::Config;
use xerj_common::types::{FieldConfig, FieldType, Schema};
use xerj_console_api::{
    auth::{sessions, store},
    state::ClusterMode,
    xerj_console_router, ConsoleState,
};
use xerj_engine::Engine;

const CODE: &str = "/_xerj-console/api/v1/code";

struct App {
    router: Router,
    engine: Engine,
    cookie: String,
    _dir: TempDir,
}

fn schema(keywords: &[&str], longs: &[&str], texts: &[&str]) -> Schema {
    let mut s = Schema::empty();
    let all = [
        (keywords, FieldType::Keyword),
        (longs, FieldType::Long),
        (texts, FieldType::Text),
    ];
    for (names, t) in all {
        for n in names {
            s.add_field(FieldConfig::new(*n, t)).expect("add field");
        }
    }
    s
}

fn autoindex_schema() -> Schema {
    schema(
        &["name", "kind", "language", "callees", "ax_path"],
        &["line", "end_line"],
        &["code", "impl"],
    )
}

fn function(path: &str, name: &str, line: u32, calls: &[(&str, u32)]) -> Value {
    json!({
        "name": name, "kind": "function", "language": "c", "ax_path": path, "line": line, "end_line": line + 9,
        "impl": format!("int {name}(void)\n{{\n}}"),
        "callees": calls.iter().map(|c| c.0).collect::<Vec<_>>(),
        "call_sites": calls.iter().map(|c| json!({ "callee": c.0, "line": c.1 })).collect::<Vec<_>>(),
    })
}

async fn put(engine: &Engine, index: &str, schema: Schema, docs: Vec<Value>) {
    if engine.get_index(index).is_err() {
        engine.create_index(index, schema).unwrap();
    }
    let idx = engine.get_index(index).unwrap();
    for d in docs {
        idx.index_document(None, d).await.unwrap();
    }
}

async fn boot() -> App {
    let dir = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.server.data_dir = dir.path().to_string_lossy().into_owned();
    let engine = Engine::new(cfg).unwrap();
    let outcome = xerj_console_api::bootstrap::run(&engine, dir.path(), "http://localhost:9200")
        .await
        .unwrap();
    let state = ConsoleState::new(
        engine.clone(),
        "local".into(),
        outcome.master_key,
        ClusterMode::Standalone,
    );
    let user = store::User {
        id: "u_owner".into(),
        email: "owner@example.com".into(),
        display_name: "owner".into(),
        role: "owner".into(),
        status: store::UserStatus::Active,
        created_at: xerj_console_api::time::now_iso(),
        last_seen_at: None,
    };
    store::upsert_user(&engine, &user).await.unwrap();
    let (_s, signed) = sessions::mint_session(&state, &user.id, "passkey", None, None)
        .await
        .unwrap();
    App {
        router: xerj_console_router(state),
        engine,
        cookie: format!("xerj_session={signed}"),
        _dir: dir,
    }
}

async fn get(app: &App, path: &str) -> (u16, Value) {
    let req = Request::get(format!("{CODE}{path}"))
        .header("cookie", &app.cookie)
        .body(Body::empty())
        .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body.get("data").cloned().unwrap_or(body))
}

async fn with_code() -> App {
    let app = boot().await;
    let mut prototype = function("inc/util.h", "helper", 3, &[]);
    prototype["impl"] = json!("int helper(void);");
    put(
        &app.engine,
        "proj-docs",
        autoindex_schema(),
        vec![
            function(
                "src/main.c",
                "main",
                10,
                &[("helper", 12), ("strcpy", 13), ("strcpy", 14)],
            ),
            function("src/other.c", "other", 5, &[("helper", 6), ("printf", 7)]),
            function("lib/util.c", "helper", 1, &[("memcpy", 2)]),
            prototype,
            json!({ "name": "point", "kind": "struct", "ax_path": "inc/util.h", "line": 8 }),
            json!({ "name": "readme", "ax_path": "README.md" }),
        ],
    )
    .await;
    app
}

#[tokio::test]
async fn a_node_without_code_lists_no_source() {
    let app = boot().await;
    put(
        &app.engine,
        "mail",
        schema(&["name"], &[], &["body"]),
        vec![json!({ "name": "a", "body": "b" })],
    )
    .await;
    assert_eq!(get(&app, "").await, (200, json!({ "sources": [] })));
    assert_eq!(get(&app, "/mail/map").await.0, 404);
    assert_eq!(get(&app, "/.xerj_users/map").await.0, 404);
    assert_eq!(get(&app, "/nothing/map").await.0, 404);
}

#[tokio::test]
async fn every_route_needs_a_session() {
    let app = with_code().await;
    for path in [
        "",
        "/proj-docs/map",
        "/proj-docs/list?lens=called",
        "/proj-docs/file?path=src/main.c",
        "/proj-docs/function?name=main",
        "/proj-docs/find?q=ma",
    ] {
        let req = Request::get(format!("{CODE}{path}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.router.clone().oneshot(req).await.unwrap().status(),
            401,
            "{path}"
        );
    }
}

#[tokio::test]
async fn the_map_counts_functions_not_prototypes_or_types() {
    let app = with_code().await;
    let (_, s) = get(&app, "").await;
    assert_eq!(s["sources"][0]["index"], "proj-docs");
    assert_eq!(s["sources"][0]["title"], "proj");
    let (status, m) = get(&app, "/proj-docs/map").await;
    assert_eq!(
        (status, &m["functions"], &m["risky"]),
        (200, &json!(3), &json!(2))
    );
    assert_eq!(m["files"].as_array().unwrap().len(), 3);
    let class = |id: &str| {
        m["classes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(class("str-copy-unbounded")["calls"], 2);
    assert_eq!(class("str-copy-unbounded")["functions"], 1);
    assert_eq!(class("mem-copy")["calls"], 1);
}

#[tokio::test]
async fn a_function_names_its_callers_calls_and_dangerous_lines() {
    let app = with_code().await;
    let (_, f) = get(
        &app,
        "/proj-docs/function?name=main&path=src/main.c&line=10",
    )
    .await;
    assert_eq!(
        f["sinks"],
        json!([
            [13, "strcpy", "str-copy-unbounded"],
            [14, "strcpy", "str-copy-unbounded"]
        ])
    );
    assert_eq!(f["calls"], json!([["helper", [12], 1]]));
    assert!(f["code"].as_str().unwrap().starts_with("int main(void)"));
    let (_, h) = get(&app, "/proj-docs/function?name=helper").await;
    let callers: Vec<&str> = h["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c[2].as_str().unwrap())
        .collect();
    assert_eq!(
        (callers, &h["path"]),
        (vec!["main", "other"], &json!("lib/util.c"))
    );
    // Called but not indexed: say so and list who calls it.
    let (_, p) = get(&app, "/proj-docs/function?name=printf").await;
    assert_eq!((&p["defined"], &p["n_callers"]), (&json!(false), &json!(1)));
}

#[tokio::test]
async fn lists_and_find_answer_from_the_same_model() {
    let app = with_code().await;
    let (_, l) = get(&app, "/proj-docs/list?lens=called").await;
    assert_eq!(
        (&l["total"], &l["rows"][0][0][2], &l["rows"][0][1]),
        (&json!(1), &json!("helper"), &json!(2))
    );
    let (_, l) = get(&app, "/proj-docs/list?lens=dangerous&callee=memcpy").await;
    assert_eq!(
        (&l["total"], &l["rows"][0][0][2]),
        (&json!(1), &json!("helper"))
    );
    assert_eq!(get(&app, "/proj-docs/list?lens=nonsense").await.0, 400);
    let (_, r) = get(&app, "/proj-docs/find?q=HELP").await;
    assert_eq!(r["functions"][0][0][2], "helper");
    let (_, r) = get(&app, "/proj-docs/find?q=strc").await;
    assert_eq!(r["calls"], json!([["strcpy", 2]]));
    let (_, r) = get(&app, "/proj-docs/file?path=src/main.c").await;
    assert_eq!(r["functions"][0][0], "main");
}

#[tokio::test]
async fn a_recreated_index_is_read_again() {
    let app = with_code().await;
    assert_eq!(get(&app, "/proj-docs/map").await.1["functions"], 3);
    app.engine.delete_index("proj-docs").await.unwrap();
    assert_eq!(get(&app, "/proj-docs/map").await.0, 404);
    put(
        &app.engine,
        "proj-docs",
        autoindex_schema(),
        vec![function("a.c", "only", 1, &[])],
    )
    .await;
    assert_eq!(get(&app, "/proj-docs/map").await.1["functions"], 1);
}

#[tokio::test]
async fn a_security_corpus_brings_its_own_sinks_and_past_bugs() {
    let app = boot().await;
    let func = json!({ "path": "sys/a.c", "name": "f", "line": 4, "end_line": 9, "loc": "sys/a.c:4", "calls": ["copyin"], "code": "int\nf(void)\n{\n}" });
    put(
        &app.engine,
        "k-func",
        schema(
            &["path", "name", "loc", "calls"],
            &["line", "end_line"],
            &["code"],
        ),
        vec![func],
    )
    .await;
    let sink = json!({ "func_id": "sys/a.c:4:f", "line": 6, "callee": "copyin", "sink_class": "user-copy", "why": "check the length" });
    put(
        &app.engine,
        "k-sink",
        schema(&["func_id", "callee", "sink_class"], &["line"], &["why"]),
        vec![sink],
    )
    .await;
    let like = json!({ "loc": "sys/a.c:4", "name": "f", "advisory": "SA-1", "bug_class": "overflow", "vuln_func": "g", "vuln_path": "sys/g.c", "score": 0.9, "missing_guards": ["min"] });
    put(
        &app.engine,
        "k-lookalike",
        schema(&["loc", "name", "advisory"], &[], &[]),
        vec![like],
    )
    .await;
    let vuln = json!({ "advisory": "SA-1", "name": "g", "path": "sys/g.c", "title": "bad g", "diff": "-a\n+b" });
    put(
        &app.engine,
        "k-vuln",
        schema(&["advisory", "name", "path"], &[], &["diff"]),
        vec![vuln],
    )
    .await;
    let (_, m) = get(&app, "/k-func/map").await;
    assert_eq!(
        (&m["security"], &m["past"], &m["classes"][0]["why"]),
        (&json!(true), &json!(1), &json!("check the length"))
    );
    let (_, f) = get(&app, "/k-func/function?name=f").await;
    assert_eq!(f["sinks"], json!([[6, "copyin", "user-copy"]]));
    assert_eq!(
        (&f["past"][0]["title"], &f["past"][0]["diff"]),
        (&json!("bad g"), &json!("-a\n+b"))
    );
    let (_, l) = get(&app, "/k-func/list?lens=past").await;
    assert_eq!(l["rows"][0][1], 90);
}

/// Code indexed with `--label-pack` is shown with the pack's own labels.
#[tokio::test]
async fn labels_stored_while_indexing_replace_the_defaults() {
    let app = boot().await;
    let mut labelled = function("sys/a.c", "sys_foo", 10, &[("copyin", 12), ("strcpy", 13)]);
    labelled["label_pack"] = json!("freebsd-kernel@1");
    labelled["risk_calls"] = json!([{ "line": 12, "callee": "copyin", "class": "user-copyin" }]);
    labelled["risk_why"] = json!(["user-copyin: The caller controls the length."]);
    labelled["entry"] = json!(["syscall"]);
    labelled["resembles"] = json!([{ "advisory": "SA-1", "advisory_title": "Overflow", "bug_class": "race",
        "function": "old", "path": "sys/b.c", "score": 0.5, "missing_guards": ["check"], "diff": "+x" }]);
    let mut plain = function("sys/c.c", "other", 1, &[("strcpy", 3)]);
    plain.as_object_mut().unwrap().remove("call_sites");
    put(
        &app.engine,
        "ax-docs",
        autoindex_schema(),
        vec![labelled, plain],
    )
    .await;

    let map = get(&app, "/ax-docs/map").await.1;
    let kinds: Vec<&str> = map["classes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(
        kinds.contains(&"user-copyin") && kinds.len() == 2,
        "{kinds:?}"
    );
    assert_eq!(map["past"], 1);
    let f = get(&app, "/ax-docs/function?name=sys_foo&path=sys/a.c")
        .await
        .1;
    assert_eq!(f["sinks"], json!([[12, "copyin", "user-copyin"]]));
    assert_eq!(f["entry"], json!(["syscall"]));
    assert_eq!(f["past"][0]["title"], "Overflow");
    assert_eq!(f["past"][0]["diff"], "+x");
}
