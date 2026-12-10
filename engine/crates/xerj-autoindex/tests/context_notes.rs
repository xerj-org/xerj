use xerj_autoindex::cli;

#[test]
fn context_cli_accepts_add_list_rm_and_json() {
    for args in [
        vec!["context", "add", "./notes", "Personal notes"],
        vec!["context", "list", "--json"],
        vec!["context", "rm", "./notes"],
    ] {
        let result = cli::parse(args.iter().map(|s| (*s).into()).collect());
        assert!(result.is_ok(), "{args:?}: {result:?}");
        assert!(format!("{:?}", result.unwrap()).starts_with("Context("));
    }
}

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use xerj_autoindex::context::{self, ContextAction, ContextCfg};
use xerj_common::context_notes::nearest_context;
use xerj_common::AUTOINDEX_CONTEXT_INDEX;

#[derive(Default)]
struct State {
    exists: bool,
    docs: BTreeMap<String, Value>,
    roots: Vec<Value>,
    requests: Vec<(String, String, String)>,
    fail_write: bool,
    partial: bool,
}

struct Node {
    url: String,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    worker: Option<xerj_common::thread_spawn::SpawnedThread>,
    durable: tempfile::TempDir,
}

impl Node {
    fn new(root: &Path) -> Self {
        let listener =
            xerj_common::loopback_test::expect_loopback(TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let durable = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(State {
            roots: vec![
                json!({"doc_kind":"run", "prefix":"my-proj", "root":root.canonicalize().unwrap(), "started":"2026-12-10T00:00:00Z"}),
            ],
            ..State::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let state_thread = state.clone();
        let stop_thread = stop.clone();
        let durable_file = durable.path().join("notes.json");
        let worker = xerj_common::thread_spawn::try_spawn("context-fixture", move || {
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let (method, path, headers, body) = read_request(&mut stream);
                        let mut state = state_thread.lock().unwrap();
                        state.requests.push((method.clone(), path.clone(), headers));
                        let (status, response) = endpoint(&mut state, &method, &path, body);
                        if method == "PUT" && path.contains("/_doc/") && status < 300
                            || method == "DELETE" && status < 300
                        {
                            std::fs::write(&durable_file, serde_json::to_vec(&state.docs).unwrap())
                                .unwrap();
                        }
                        let bytes = response.to_string();
                        write!(stream, "HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bytes}", bytes.len()).unwrap();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(2))
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            }
        }).unwrap();
        Self {
            url,
            state,
            stop,
            worker: Some(worker),
            durable,
        }
    }
    fn cfg(&self, action: ContextAction) -> ContextCfg {
        ContextCfg {
            url: self.url.clone(),
            api_key: Some("stage3-test".into()),
            ca_cert: None,
            prefix: Some("my-proj".into()),
            action,
            json: false,
            xerj_url_note: None,
        }
    }
    fn list(&self) -> Vec<xerj_common::context_notes::ContextNote> {
        context::execute(&self.cfg(ContextAction::List { target: None }))
            .unwrap()
            .notes
    }
}
impl Drop for Node {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Err(payload) = self.worker.take().unwrap().join() {
            if !std::thread::panicking() {
                std::panic::resume_unwind(payload);
            }
        }
    }
}

fn read_request(stream: &mut TcpStream) -> (String, String, String, Value) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = Vec::new();
    let end = loop {
        let mut buf = [0; 4096];
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buf[..n]);
        assert!(bytes.len() < 8 * 1024 * 1024);
        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
    let length: usize = headers
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|n| n.trim().parse().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < end + length {
        let mut buf = [0; 4096];
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buf[..n]);
    }
    let mut first = headers.lines().next().unwrap().split_whitespace();
    (
        first.next().unwrap().into(),
        first.next().unwrap().into(),
        headers.clone(),
        if length == 0 {
            Value::Null
        } else {
            serde_json::from_slice(&bytes[end..end + length]).unwrap()
        },
    )
}
fn matches_query(doc: &Value, query: &Value) -> bool {
    if let Some(terms) = query
        .get("term")
        .or_else(|| query.get("match_phrase"))
        .and_then(Value::as_object)
    {
        return terms.iter().all(|(key, value)| doc.get(key) == Some(value));
    }
    if let Some(parts) = query.pointer("/bool/filter").and_then(Value::as_array) {
        return parts.iter().all(|q| matches_query(doc, q));
    }
    true
}
fn endpoint(state: &mut State, method: &str, path: &str, body: Value) -> (u16, Value) {
    let path = path.split('?').next().unwrap();
    if path == "/autoindex-catalog/_search" {
        let hits: Vec<Value> = state
            .roots
            .iter()
            .filter(|d| matches_query(d, &body["query"]))
            .map(|d| json!({"_source":d}))
            .collect();
        return (
            200,
            json!({"timed_out":false,"hits":{"total":{"value":hits.len()},"hits":hits}}),
        );
    }
    let base = format!("/{AUTOINDEX_CONTEXT_INDEX}");
    if path == base && method == "PUT" {
        if state.exists {
            return (
                400,
                json!({"error":{"type":"resource_already_exists_exception"}}),
            );
        }
        state.exists = true;
        return (200, json!({"acknowledged":true}));
    }
    if !state.exists {
        return (404, json!({"error":{"type":"index_not_found_exception"}}));
    }
    if path == format!("{base}/_search") {
        let hits: Vec<Value> = state
            .docs
            .iter()
            .filter(|(_, d)| matches_query(d, &body["query"]))
            .map(|(id, d)| json!({"_id":id,"_source":d}))
            .collect();
        return (
            200,
            json!({"timed_out":state.partial,"hits":{"total":{"value":hits.len()},"hits":hits}}),
        );
    }
    if let Some(id) = path.strip_prefix(&format!("{base}/_doc/")) {
        match method {
            "PUT" => {
                if state.fail_write {
                    return (
                        403,
                        json!({"error":{"type":"security_exception","reason":"write denied"}}),
                    );
                }
                let old = state.docs.insert(id.into(), body).is_some();
                return (
                    if old { 200 } else { 201 },
                    json!({"result":if old {"updated"} else {"created"},"_id":id}),
                );
            }
            "GET" => {
                return match state.docs.get(id) {
                    Some(doc) => (200, json!({"found":true,"_source":doc})),
                    None => (404, json!({"found":false})),
                }
            }
            "DELETE" => {
                return if state.docs.remove(id).is_some() {
                    (200, json!({"result":"deleted"}))
                } else {
                    (404, json!({"result":"not_found"}))
                }
            }
            _ => {}
        }
    }
    if path.ends_with("/_refresh") {
        return (200, json!({"_shards":{"failed":0}}));
    }
    (400, json!({"error":"unexpected request"}))
}

#[test]
fn context_missing_index_reads_and_rm_are_empty_without_creation() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::new(root.path());
    assert!(node.list().is_empty());
    let result = context::execute(&node.cfg(ContextAction::Remove { target: None })).unwrap();
    assert_eq!(result.result, "not_found");
    assert!(!node.state.lock().unwrap().exists);
}

#[test]
fn context_durable_crud_overwrites_and_removing_child_reveals_parent() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("notes/2024");
    std::fs::create_dir_all(&dir).unwrap();
    let node = Node::new(root.path());
    for (target, text) in [
        (None, "default"),
        (Some(root.path().join("notes")), "parent"),
        (Some(dir.clone()), "child"),
        (Some(dir.clone()), "replacement"),
    ] {
        context::execute(&node.cfg(ContextAction::Add {
            target,
            text: text.into(),
        }))
        .unwrap();
    }
    let notes = node.list();
    assert_eq!(notes.len(), 3);
    let canonical = root.path().canonicalize().unwrap();
    assert_eq!(
        nearest_context(&notes, "my-proj", canonical.to_str(), "notes/2024/a")
            .unwrap()
            .unwrap()
            .text,
        "replacement"
    );
    let stored: BTreeMap<String, Value> =
        serde_json::from_slice(&std::fs::read(node.durable.path().join("notes.json")).unwrap())
            .unwrap();
    assert_eq!(stored.len(), 3);
    context::execute(&node.cfg(ContextAction::Remove { target: Some(dir) })).unwrap();
    assert_eq!(
        nearest_context(&node.list(), "my-proj", canonical.to_str(), "notes/2024/a")
            .unwrap()
            .unwrap()
            .text,
        "parent"
    );
    let report = context::execute(&node.cfg(ContextAction::List { target: None })).unwrap();
    let parsed: Value = serde_json::from_str(&report.render(true).unwrap()).unwrap();
    assert_eq!(parsed["notes"].as_array().unwrap().len(), 2);
    assert!(report.render(false).unwrap().contains("parent"));
    assert!(node.state.lock().unwrap().requests.iter().all(|(_, _, h)| h
        .to_ascii_lowercase()
        .contains("authorization: apikey stage3-test")));
}

#[test]
fn context_failed_write_and_invalid_input_preserve_prior_state() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::new(root.path());
    context::execute(&node.cfg(ContextAction::Add {
        target: None,
        text: "before".into(),
    }))
    .unwrap();
    let before = std::fs::read(node.durable.path().join("notes.json")).unwrap();
    node.state.lock().unwrap().fail_write = true;
    let error = context::execute(&node.cfg(ContextAction::Add {
        target: None,
        text: "after".into(),
    }))
    .unwrap_err();
    assert!(error.to_string().contains("403"));
    assert_eq!(
        std::fs::read(node.durable.path().join("notes.json")).unwrap(),
        before
    );
    let requests = node.state.lock().unwrap().requests.len();
    assert!(context::execute(&node.cfg(ContextAction::Add {
        target: None,
        text: "\u{1b}".into()
    }))
    .is_err());
    assert_eq!(node.state.lock().unwrap().requests.len(), requests);
    assert_eq!(node.list()[0].text, "before");
}

#[test]
fn context_canonical_folder_scope_and_ambiguous_catalog_are_checked() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("notes");
    std::fs::create_dir(&dir).unwrap();
    let node = Node::new(root.path());
    let mut config = node.cfg(ContextAction::Add {
        target: Some(dir.clone()),
        text: "canonical".into(),
    });
    config.prefix = None;
    let report = context::execute(&config).unwrap();
    assert_eq!(
        report.notes[0].root.as_deref(),
        root.path().canonicalize().unwrap().to_str()
    );
    assert_eq!(report.notes[0].rel_path, "notes");
    node.state.lock().unwrap().roots.push(json!({"doc_kind":"run","prefix":"other-proj","root":root.path().canonicalize().unwrap(),"started":"2026-12-10T00:00:00Z"}));
    assert!(context::execute(&config)
        .unwrap_err()
        .to_string()
        .contains("ambiguous"));
    #[cfg(target_os = "macos")]
    {
        let alias_fixture = tempfile::tempdir_in("/var/tmp").unwrap();
        let canonical = alias_fixture.path().canonicalize().unwrap();
        let spelling = PathBuf::from(
            canonical
                .to_string_lossy()
                .replace("/private/var/", "/var/"),
        );
        assert_ne!(spelling, canonical);
        assert_eq!(
            context::canonical_folder(&spelling).unwrap(),
            context::canonical_folder(&canonical).unwrap()
        );
    }
}

#[test]
fn context_list_rejects_partial_results_instead_of_claiming_empty() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::new(root.path());
    context::execute(&node.cfg(ContextAction::Add {
        target: None,
        text: "x".into(),
    }))
    .unwrap();
    node.state.lock().unwrap().partial = true;
    assert!(context::execute(&node.cfg(ContextAction::List { target: None })).is_err());
}

#[test]
#[ignore = "requires XERJ_CONTEXT_TEST_SERVER pointing at a separately built upstream xerj binary"]
fn context_real_node_survives_unchanged_rerun_and_fresh() {
    use std::process::{Child, Command, Stdio};
    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.0.kill().ok();
            self.0.wait().unwrap();
        }
    }
    let binary =
        std::env::var_os("XERJ_CONTEXT_TEST_SERVER").expect("set XERJ_CONTEXT_TEST_SERVER");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("context");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("notes.txt"),
        "Orchid context persistence fixture.\n",
    )
    .unwrap();
    let (port, guards) = (20000u16..30000)
        .step_by(3)
        .find_map(|p| {
            let mut guards = Vec::new();
            for n in p..p + 3 {
                match TcpListener::bind(("127.0.0.1", n)) {
                    Ok(l) => guards.push(l),
                    Err(_) => return None,
                }
            }
            Some((p, guards))
        })
        .expect("three free scratch ports");
    drop(guards);
    let log = std::fs::File::create(temp.path().join("server.log")).unwrap();
    let mut child = ChildGuard(
        Command::new(binary)
            .args(["--insecure", "--port", &port.to_string(), "--data-dir"])
            .arg(temp.path().join("data"))
            .arg("--disable-feedback")
            .env_remove("HOME")
            .env_remove("USERPROFILE")
            .env_remove("XERJ_CONFIG")
            .env_remove("XERJ_FACTS_MODEL_DIR")
            .env("XERJ_DISABLE_FEEDBACK", "true")
            .current_dir(temp.path())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    let url = format!("http://127.0.0.1:{port}");
    let es = xerj_autoindex::esclient::Es::new(&url, None).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while es.get_status("/").ok() != Some(200) {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "scratch server exited"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "scratch server readiness deadline"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut cfg = ContextCfg {
        url: url.clone(),
        api_key: None,
        ca_cert: None,
        prefix: Some("my-proj".into()),
        action: ContextAction::Add {
            target: None,
            text: "prefix default".into(),
        },
        json: true,
        xerj_url_note: None,
    };
    context::execute(&cfg).unwrap();
    for pass in 0..3 {
        let args = vec![
            root.to_string_lossy().into_owned(),
            "--url".into(),
            url.clone(),
            "--prefix".into(),
            "my-proj".into(),
            "--state-dir".into(),
            temp.path().join("state").to_string_lossy().into_owned(),
            "--no-graph".into(),
            "--no-semantic".into(),
            "--quiet".into(),
        ];
        let cli::Cmd::Index(mut index) = cli::parse(args).unwrap() else {
            panic!("literal context folder must still index")
        };
        index.fresh = pass == 2;
        let outcome = xerj_autoindex::run_index_report(*index);
        if pass == 2 {
            let error = outcome.unwrap_err().to_string();
            assert!(
                error.contains("--fresh") && error.contains("committed corpus generation"),
                "{error}"
            );
        } else {
            assert_eq!(outcome.unwrap().0, 0);
        }
        if pass == 0 {
            cfg.action = ContextAction::Add {
                target: Some(root.clone()),
                text: "folder note".into(),
            };
            context::execute(&cfg).unwrap();
        }
        cfg.action = ContextAction::List { target: None };
        let notes = context::execute(&cfg).unwrap().notes;
        assert_eq!(notes.len(), 2, "notes survived pass {pass}");
        assert!(notes.iter().any(|n| n.text == "folder note"));
    }
    // A fresh, isolated destination remains supported and cannot sweep notes.
    cfg.prefix = Some("fresh-proj".into());
    cfg.action = ContextAction::Add {
        target: None,
        text: "isolated note".into(),
    };
    context::execute(&cfg).unwrap();
    let cli::Cmd::Index(mut isolated) = cli::parse(vec![
        root.to_string_lossy().into_owned(),
        "--url".into(),
        url.clone(),
        "--prefix".into(),
        "fresh-proj".into(),
        "--state-dir".into(),
        temp.path()
            .join("isolated-state")
            .to_string_lossy()
            .into_owned(),
        "--no-graph".into(),
        "--no-semantic".into(),
        "--quiet".into(),
    ])
    .unwrap() else {
        panic!("index command")
    };
    isolated.fresh = true;
    assert_eq!(xerj_autoindex::run_index_report(*isolated).unwrap().0, 0);
    cfg.action = ContextAction::List { target: None };
    assert_eq!(
        context::execute(&cfg).unwrap().notes[0].text,
        "isolated note"
    );

    let scope = context::isolate_scope(&url, None, "*").unwrap().unwrap();
    assert!(!scope.split(',').any(|n| n == AUTOINDEX_CONTEXT_INDEX));
    let mut found = es
        .search("my-proj-*", &json!({"size":10,"query":{"match_all":{}}}))
        .unwrap();
    let before = found["hits"]["hits"].clone();
    context::decorate(&url, None, &mut found, None);
    let hits = found["hits"]["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    for (hit, prior) in hits.iter().zip(before.as_array().unwrap()) {
        assert_eq!(hit["context"]["text"], "folder note", "{found}");
        assert_eq!(hit["_source"], prior["_source"]);
        assert_eq!(hit["_score"], prior["_score"]);
    }
    let request = |yes| xerj_autoindex::remove::RemoveRequest {
        url: url.clone(),
        ca_cert: None,
        api_key: None,
        prefix: "my-proj".into(),
        root: Some(root.to_string_lossy().into_owned()),
        yes,
        prompt: false,
        state_dir: Some(temp.path().join("state")),
        uncataloged: false,
    };
    let preview = xerj_autoindex::remove::execute(request(false)).unwrap();
    assert_eq!(preview.exit_code, 4);
    assert_eq!(
        preview.body["remove"]["context_notes"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        xerj_autoindex::remove::execute(request(true))
            .unwrap()
            .exit_code,
        0
    );
    cfg.prefix = Some("my-proj".into());
    assert!(context::execute(&cfg).unwrap().notes.is_empty());
    cfg.prefix = Some("fresh-proj".into());
    assert_eq!(
        context::execute(&cfg).unwrap().notes[0].text,
        "isolated note"
    );
    assert_eq!(
        es.get_status(&format!("/{AUTOINDEX_CONTEXT_INDEX}"))
            .unwrap(),
        200
    );
}

#[test]
fn context_transport_flags_and_invalid_scopes_are_checked() {
    let args = [
        "--url",
        "https://node.example:9200",
        "context",
        "add",
        "prefix note",
        "--prefix",
        "My_Proj",
        "--api-key",
        "test-key",
        "--ca-cert",
        "/tmp/test.pem",
        "--json",
    ];
    let parsed = cli::parse(args.iter().map(|s| (*s).into()).collect());
    assert!(parsed.is_ok(), "{parsed:?}");
    let debug = format!("{:?}", parsed.unwrap());
    assert!(debug.contains("my-proj"));
    assert!(debug.contains("test.pem"));
    for args in [
        vec!["context", "add", "only text"],
        vec!["context", "add", "text", "--prefix", "p,*"],
        vec!["context", "list", "--fresh"],
        vec!["context", "list", "--url"],
        vec!["context", "rm", "--prefix"],
    ] {
        assert!(
            cli::parse(args.iter().map(|s| (*s).into()).collect()).is_err(),
            "{args:?}"
        );
    }
}

#[test]
fn context_literal_dot_context_is_still_an_index_folder() {
    assert!(matches!(
        cli::parse(vec![
            "./context".into(),
            "--prefix".into(),
            "my-proj".into()
        ])
        .unwrap(),
        cli::Cmd::Index(_)
    ));
}

#[test]
fn context_path_preflight_rejects_parent_and_outside_root_without_writes() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let node = Node::new(root.path());
    for target in [
        root.path().join("notes/../other"),
        outside.path().to_owned(),
    ] {
        assert!(context::execute(&node.cfg(ContextAction::Add {
            target: Some(target),
            text: "x".into()
        }))
        .is_err());
        assert!(!node.state.lock().unwrap().exists);
    }
}

#[test]
fn context_new_root_cannot_overwrite_or_remove_old_folder_note() {
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("notes");
    std::fs::create_dir(&old).unwrap();
    let next = tempfile::tempdir().unwrap();
    let new = next.path().join("notes");
    std::fs::create_dir(&new).unwrap();
    let node = Node::new(root.path());
    context::execute(&node.cfg(ContextAction::Add {
        target: Some(old),
        text: "old ownership".into(),
    }))
    .unwrap();
    node.state.lock().unwrap().roots.push(json!({"doc_kind":"run","prefix":"my-proj","root":next.path().canonicalize().unwrap(),"started":"2026-12-11T00:00:00Z"}));
    for action in [
        ContextAction::Add {
            target: Some(new.clone()),
            text: "replacement".into(),
        },
        ContextAction::Remove { target: Some(new) },
    ] {
        assert!(context::execute(&node.cfg(action))
            .unwrap_err()
            .to_string()
            .contains("another run root"));
        assert_eq!(node.list()[0].text, "old ownership");
    }
}

#[test]
fn context_remove_selects_folder_notes_and_preserves_other_scopes() {
    use xerj_common::context_notes::{ContextNote, ScopeKind};
    let notes = vec![
        ContextNote::new(ScopeKind::Prefix, "p", "", None, "prefix").unwrap(),
        ContextNote::new(ScopeKind::Folder, "p", "notes", Some("/repo"), "owned").unwrap(),
        ContextNote::new(
            ScopeKind::Folder,
            "p",
            "notes",
            Some("/other"),
            "other root",
        )
        .unwrap(),
        ContextNote::new(ScopeKind::Prefix, "other-p", "", None, "other prefix").unwrap(),
    ];
    let selected = context::removal_notes(&notes, "p", "/repo", true);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].text, "owned");
    let selected = context::removal_notes(&notes, "p", "/repo", false);
    assert_eq!(selected.len(), 2);
}

struct DeltaReader;
impl context::NoteReader for DeltaReader {
    fn request_json(
        &self,
        method: &str,
        path: &str,
        _: Option<&Value>,
    ) -> anyhow::Result<(u16, Value)> {
        if method == "HEAD" {
            return Ok((200, Value::Null));
        }
        if path.contains("catalog") {
            let rows = vec![
                json!({"doc_kind":"dataset","index_name":"p-docs","slug":"docs","run_id":"old"}),
                json!({"doc_kind":"run","prefix":"p","run_id":"old","root":"/old","started":"1"}),
                json!({"doc_kind":"run","prefix":"p","run_id":"new","root":"/new","started":"2"}),
            ];
            return Ok((
                200,
                json!({"hits":{"total":{"value":rows.len()},"hits":rows.into_iter().map(|v|json!({"_source":v})).collect::<Vec<_>>()}}),
            ));
        }
        let n = xerj_common::context_notes::ContextNote::new(
            xerj_common::context_notes::ScopeKind::Folder,
            "p",
            "notes",
            Some("/old"),
            "old note",
        )
        .unwrap();
        Ok((
            200,
            json!({"hits":{"total":{"value":1},"hits":[{"_id":n.id(),"_source":n}]}}),
        ))
    }
}
fn delta_page() -> Value {
    json!({"hits":{"hits":[{"_index":"p-docs","_id":"a","_source":{"ax_run":"old","ax_path":"notes/a"}}]}})
}
fn delta_mapping() -> Value {
    json!({"p-docs":{"mappings":{"properties":{"ax_run":{"type":"keyword"}}}}})
}
#[test]
fn context_delta_actual_run_ownership() {
    let mut p = delta_page();
    context::decorate_with(&DeltaReader, &mut p, Some(&delta_mapping())).unwrap();
    assert_eq!(p["hits"]["hits"][0]["context"]["text"], "old note");
}
#[test]
fn context_delta_empty_index_is_per_hit() {
    let mut p = delta_page();
    p["hits"]["hits"]
        .as_array_mut()
        .unwrap()
        .push(json!({"_index":"","unindexed":true}));
    context::decorate_with(&DeltaReader, &mut p, Some(&delta_mapping())).unwrap();
    assert_eq!(p["hits"]["hits"][0]["context"]["text"], "old note");
}
#[test]
fn context_delta_seventeen_indices_keep_relevant_scope() {
    let mut p = delta_page();
    for i in 0..16 {
        p["hits"]["hits"]
            .as_array_mut()
            .unwrap()
            .push(json!({"_index":format!("unrelated-{i}"),"_id":"x"}));
    }
    context::decorate_with(&DeltaReader, &mut p, Some(&delta_mapping())).unwrap();
    assert_eq!(p["hits"]["hits"][0]["context"]["text"], "old note");
}
#[test]
fn context_delta_crud_response_cap() {
    for action in [
        ContextAction::List { target: None },
        ContextAction::Add {
            target: None,
            text: "note".into(),
        },
        ContextAction::Remove { target: None },
    ] {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let w = xerj_common::thread_spawn::try_spawn("context-cap", move || {
            let (mut s, _) = l.accept().unwrap();
            let mut b = [0; 8192];
            assert!(s.read(&mut b).unwrap() > 0);
            let v=json!({"found":false,"padding":"x".repeat(300000),"hits":{"total":{"value":0},"hits":[]}}).to_string();
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                v.len(),
                v
            );
        });
        let w = w.unwrap();
        let c = ContextCfg {
            url,
            api_key: None,
            ca_cert: None,
            prefix: Some("p".into()),
            action,
            json: true,
            xerj_url_note: None,
        };
        let r = context::execute(&c);
        w.join().unwrap();
        assert!(r.unwrap_err().to_string().contains("oversized"));
    }
}
