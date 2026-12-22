//! The code view: indexed source as a call graph a person can click through.
//!
//! ```text
//! GET /_xerj-console/api/v1/code                 which indices hold code
//! GET /_xerj-console/api/v1/code/:index/map      directories, files, layout, totals
//! GET /_xerj-console/api/v1/code/:index/list     ranked functions for one lens
//! GET /_xerj-console/api/v1/code/:index/file     the functions of one file
//! GET /_xerj-console/api/v1/code/:index/function one function: code, callers, calls
//! GET /_xerj-console/api/v1/code/:index/find     names, files and calls by prefix
//! ```
//!
//! ## Why a model and not aggregations
//!
//! The map needs every function's calls at once. Asking `_search` for that
//! (`terms` on `callees`) materialises the corpus: on an index of the FreeBSD
//! kernel (1.4 M records) the engine refuses it, 2.7 GB against the 512 MB
//! query limit. This module folds the index once
//! ([`xerj_engine::Index::fold_match_sources`], one document in memory at a
//! time) into interned names and integer edges, and answers every click from
//! that. The two most recently used sources are kept.
//!
//! ## Two kinds of source
//!
//! - **autoindex**: any index whose mapping has `name`, `kind`, `line`,
//!   `callees` and `ax_path`, which `xerj autoindex` writes for code.
//!   Dangerous calls come from the labels `--label-pack` stored, or from the
//!   language layers of the label packs when there are none.
//! - **security corpus**: `<base>-func` with one index per kind of record. Dangerous
//!   calls come from `<base>-sink`, and functions that resemble code an
//!   advisory fixed from `<base>-lookalike` and `<base>-vuln`.
//!
//! ## What it does not claim
//!
//! Edges join by *name*: the index records the bare name at a call site, not
//! the resolved target. So a call is attributed to a function only as far as
//! its name goes; the payload says how many definitions share the name, and
//! the ranking and the lines between directories use only names defined once.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::{
    extract::{Path, Query, State},
    response::Response,
};
use serde::Deserialize;
use serde_json::{json, Value};
use xerj_engine::Index;
use xerj_labels::{builtin, Stack};

use crate::auth::sessions::AuthSession;
use crate::code_layout::{pack, spread};
use crate::data_sources::is_hidden_index;
use crate::error::{ConsoleApiError, ConsoleResult};
use crate::response::ok;
use crate::state::ConsoleState;

/// Functions read into one model. Past it the map says it is partial.
const MAX_FUNCTIONS: usize = 1_000_000;
/// Models kept in memory.
const KEEP: usize = 2;
/// Directories drawn at most.
const MAX_DIRS: usize = 400;
/// How long a request waits for a build before it reports progress instead.
const WAIT: Duration = Duration::from_millis(1500);

// ─────────────────────────────────────────────────────────────────────────────
// RULES
// ─────────────────────────────────────────────────────────────────────────────

/// Names too common for "the only definition" to mean the call goes there.
fn common_names() -> &'static HashSet<String> {
    static NAMES: OnceLock<HashSet<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        serde_json::from_str(include_str!("../rules/common-names.json"))
            .expect("rules/common-names.json is valid JSON (unit-tested)")
    })
}

/// The language layers of the label packs, for code that was indexed without
/// `--label-pack`.
fn language_layers() -> &'static [Stack] {
    static LAYERS: OnceLock<Vec<Stack>> = OnceLock::new();
    LAYERS.get_or_init(|| {
        builtin::slugs()
            .filter_map(|slug| builtin::stack(slug).ok())
            .filter(|s| s.detect.is_empty() && (s.layers.len() == 1 || s.slug == "cpp"))
            .collect()
    })
}

/// The kinds of dangerous call seen so far, with why each is dangerous.
#[derive(Default)]
struct Classes {
    ids: HashMap<String, u8>,
    all: Vec<(String, String)>,
}

impl Classes {
    /// `None` once there are more kinds than a byte can number.
    fn id(&mut self, class: &str, why: impl FnOnce() -> String) -> Option<u8> {
        if let Some(&id) = self.ids.get(class) {
            return Some(id);
        }
        let id = u8::try_from(self.all.len()).ok()?;
        self.all.push((class.to_string(), why()));
        self.ids.insert(class.to_string(), id);
        Some(id)
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn number(v: &Value) -> u32 {
    v.as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32
}

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Value::String(s) => vec![s.clone()],
        _ => Vec::new(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SOURCES
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Autoindex,
    Corpus,
}

/// Does this index hold functions, and in which of the two shapes?
async fn kind_of(name: &str, idx: &Index) -> Option<Kind> {
    let schema = idx.schema().await;
    let has = |fields: &[&str]| fields.iter().all(|f| schema.has_field(f));
    if has(&["name", "kind", "line", "callees", "ax_path"]) {
        Some(Kind::Autoindex)
    } else if name.ends_with("-func") && has(&["name", "path", "line", "calls", "loc", "code"]) {
        Some(Kind::Corpus)
    } else {
        None
    }
}

/// What a person calls the source: the prefix they indexed it under.
fn title_of(index: &str, kind: Kind) -> String {
    let suffix = if kind == Kind::Corpus {
        "-func"
    } else {
        "-docs"
    };
    index.strip_suffix(suffix).unwrap_or(index).to_string()
}

fn open(state: &ConsoleState, index: &str) -> ConsoleResult<Arc<Index>> {
    // Same boundary as the panel search proxy: system indices and the reserved
    // brain namespace answer exactly like an index that does not exist.
    if is_hidden_index(index) {
        return Err(ConsoleApiError::NotFound(format!("index {index}")));
    }
    state
        .engine
        .get_index(index)
        .map_err(|_| ConsoleApiError::NotFound(format!("index {index}")))
}

pub async fn sources(
    State(state): State<ConsoleState>,
    _sess: AuthSession,
) -> ConsoleResult<Response> {
    let mut found = Vec::new();
    for name in state.engine.index_name_list() {
        if is_hidden_index(&name) {
            continue;
        }
        let Ok(idx) = state.engine.get_index(&name) else {
            continue;
        };
        if let Some(kind) = kind_of(&name, &idx).await {
            let docs = idx.live_doc_count();
            if docs > 0 {
                found.push((kind == Kind::Corpus, docs, name, kind));
            }
        }
    }
    // A security corpus says more about the same code, so it opens first.
    found.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    let sources: Vec<Value> = found
        .iter()
        .map(|(corpus, docs, name, kind)| {
            json!({ "index": name, "title": title_of(name, *kind), "records": docs, "security": corpus })
        })
        .collect();
    Ok(ok(json!({ "sources": sources }), None))
}

// ─────────────────────────────────────────────────────────────────────────────
// MODEL
// ─────────────────────────────────────────────────────────────────────────────

struct Fun {
    name: u32,
    file: u32,
    /// Position in its file; the page derives the dot's place from it.
    k: u32,
    line: u32,
    end: u32,
    /// (callee name, line). Line 0 when the index does not record it.
    calls: Box<[(u32, u32)]>,
    /// (line, callee name, class).
    sinks: Vec<(u32, u32, u8)>,
}

struct File {
    path: String,
    dir: u32,
    x: f64,
    y: f64,
    funs: std::ops::Range<usize>,
}

struct Dir {
    name: String,
    x: f64,
    y: f64,
    r: f64,
    funs: usize,
}

/// A function that resembles code an advisory fixed.
struct Past {
    fun: u32,
    advisory: String,
    title: String,
    url: String,
    class: String,
    diff: String,
    like: String,
    like_path: String,
    score: f64,
    missing: Vec<String>,
}

#[derive(Default)]
struct Names {
    ids: HashMap<Arc<str>, u32>,
    all: Vec<Arc<str>>,
}

impl Names {
    fn id(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.ids.get(s) {
            return i;
        }
        let (i, s) = (self.all.len() as u32, Arc::<str>::from(s));
        self.all.push(Arc::clone(&s));
        self.ids.insert(s, i);
        i
    }
}

struct Model {
    kind: Kind,
    names: Names,
    funs: Vec<Fun>,
    files: Vec<File>,
    dirs: Vec<Dir>,
    edges: Vec<(usize, usize, usize)>,
    classes: Vec<(String, String)>,
    /// name id → functions with that name / functions that call it.
    defs: Vec<Vec<u32>>,
    callers: Vec<Vec<u32>>,
    /// Functions other code leans on, most callers first.
    hubs: Vec<u32>,
    long: Vec<u32>,
    past: Vec<Past>,
    past_of: HashMap<u32, usize>,
    by_path: HashMap<String, u32>,
    truncated: bool,
}

/// One function as read from the index, before names are resolved.
struct Raw {
    path: String,
    name: u32,
    line: u32,
    end: u32,
    calls: Vec<(u32, u32)>,
    sinks: Vec<(u32, u32, u8)>,
    past: Vec<Past>,
}

/// A C-family prototype: a declaration that ends where a body would start.
fn is_prototype(doc: &Value) -> bool {
    let body = doc["impl"].as_str().or_else(|| doc["code"].as_str());
    matches!(doc["language"].as_str(), Some("c" | "cpp" | "objc"))
        && body.is_some_and(|b| !b.contains('{'))
}

fn read_autoindex(doc: &Value, names: &mut Names, classes: &mut Classes) -> Option<Raw> {
    if !matches!(doc["kind"].as_str(), Some("function" | "method")) || is_prototype(doc) {
        return None;
    }
    let name = doc["name"].as_str().filter(|n| !n.is_empty())?;
    let path = doc["ax_path"].as_str().or_else(|| doc["path"].as_str())?;
    let line = number(&doc["line"]);
    let mut calls: Vec<(u32, u32)> = doc["call_sites"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| Some((names.id(c["callee"].as_str()?), number(&c["line"]))))
        .collect();
    if calls.is_empty() {
        calls = strings(&doc["callees"])
            .iter()
            .map(|c| (names.id(c), 0))
            .collect();
    }
    let sinks = if doc["label_pack"].is_string() {
        packed_sinks(doc, names, classes)
    } else {
        default_sinks(doc, line, &calls, names, classes)
    };
    let past = doc["resembles"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| Past {
            fun: 0,
            advisory: text(&p["advisory"]),
            title: text(&p["advisory_title"]),
            url: text(&p["url"]),
            class: text(&p["bug_class"]),
            diff: text(&p["diff"]),
            like: text(&p["function"]),
            like_path: text(&p["path"]),
            score: p["score"].as_f64().unwrap_or(0.0),
            missing: strings(&p["missing_guards"]),
        })
        .collect();
    Some(Raw {
        path: path.to_string(),
        name: names.id(name),
        line,
        end: number(&doc["end_line"]).max(line),
        calls,
        sinks,
        past,
    })
}

/// The dangerous calls a label pack found while the code was indexed.
fn packed_sinks(doc: &Value, names: &mut Names, classes: &mut Classes) -> Vec<(u32, u32, u8)> {
    let whys = strings(&doc["risk_why"]);
    let why = |class: &str| {
        whys.iter()
            .find_map(|w| w.strip_prefix(class)?.strip_prefix(": "))
            .unwrap_or_default()
            .to_string()
    };
    doc["risk_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let class = c["class"].as_str()?;
            let id = classes.id(class, || why(class))?;
            Some((number(&c["line"]), names.id(c["callee"].as_str()?), id))
        })
        .collect()
}

fn default_sinks(
    doc: &Value,
    first: u32,
    calls: &[(u32, u32)],
    names: &Names,
    classes: &mut Classes,
) -> Vec<(u32, u32, u8)> {
    let Some(language) = doc["language"].as_str() else {
        return Vec::new();
    };
    let Some(layer) = language_layers().iter().find(|s| s.covers(language)) else {
        return Vec::new();
    };
    let body: Vec<&str> = doc["impl"].as_str().unwrap_or_default().lines().collect();
    calls
        .iter()
        .filter_map(|&(c, line)| {
            // Older indices hold calls without their line.
            let offset = line.checked_sub(first);
            let source = offset.and_then(|o| body.get(o as usize)).copied();
            let hit = layer.call(language, &names.all[c as usize], source)?;
            // One reason per kind: a call's own reason would describe the others wrongly.
            let why = || layer.classes[hit.class].why.clone();
            Some((line, c, classes.id(hit.class, why)?))
        })
        .collect()
}

fn read_corpus(doc: &Value, names: &mut Names) -> Option<Raw> {
    let line = number(&doc["line"]);
    Some(Raw {
        path: doc["path"].as_str()?.to_string(),
        name: names.id(doc["name"].as_str().filter(|n| !n.is_empty())?),
        line,
        end: number(&doc["end_line"]).max(line),
        calls: strings(&doc["calls"])
            .iter()
            .map(|c| (names.id(c), 0))
            .collect(),
        sinks: Vec::new(),
        past: Vec::new(),
    })
}

fn query(q: Value) -> ConsoleResult<xerj_query::ast::SearchRequest> {
    xerj_query::parser::parse_request(&q).map_err(|e| ConsoleApiError::Internal(e.to_string()))
}

async fn build(
    engine: &xerj_engine::Engine,
    index: &str,
    idx: &Index,
    kind: Kind,
    seen: &AtomicU64,
) -> ConsoleResult<Model> {
    let mut names = Names::default();
    let mut raw: Vec<Raw> = Vec::new();
    let mut truncated = false;
    let mut classes = Classes::default();
    let wanted = query(match kind {
        Kind::Autoindex => json!({ "query": { "terms": { "kind": ["function", "method"] } } }),
        Kind::Corpus => json!({ "query": { "match_all": {} } }),
    })?;
    idx.fold_match_sources(&wanted.query, &mut |doc: &Value| {
        seen.fetch_add(1, Ordering::Relaxed);
        if raw.len() >= MAX_FUNCTIONS {
            truncated = true;
            return;
        }
        raw.extend(match kind {
            Kind::Autoindex => read_autoindex(doc, &mut names, &mut classes),
            Kind::Corpus => read_corpus(doc, &mut names),
        });
    })
    .await;
    raw.sort_by(|a, b| {
        (a.path.as_str(), a.line, &names.all[a.name as usize]).cmp(&(
            b.path.as_str(),
            b.line,
            &names.all[b.name as usize],
        ))
    });
    raw.dedup_by(|a, b| a.path == b.path && a.line == b.line && a.name == b.name);

    let mut past_docs: Vec<Past> = Vec::new();
    for (i, f) in raw.iter_mut().enumerate() {
        past_docs.extend(f.past.drain(..).map(|p| Past { fun: i as u32, ..p }));
    }
    if kind == Kind::Corpus {
        let base = index.strip_suffix("-func").unwrap_or(index);
        let all = query(json!({ "query": { "match_all": {} } }))?;
        // `path:line:name` → position, the id the corpus files sinks under.
        let at: HashMap<String, usize> = raw
            .iter()
            .enumerate()
            .map(|(i, f)| {
                (
                    format!("{}:{}:{}", f.path, f.line, names.all[f.name as usize]),
                    i,
                )
            })
            .collect();
        if let Ok(sinks) = engine.get_index(&format!("{base}-sink")) {
            sinks
                .fold_match_sources(&all.query, &mut |doc: &Value| {
                    let Some(&i) = doc["func_id"].as_str().and_then(|id| at.get(id)) else {
                        return;
                    };
                    let class = text(&doc["sink_class"]);
                    let Some(id) = classes.id(&class, || text(&doc["why"])) else {
                        return;
                    };
                    let callee = names.id(doc["callee"].as_str().unwrap_or_default());
                    raw[i].sinks.push((number(&doc["line"]), callee, id));
                })
                .await;
        }
        if let Ok(like) = engine.get_index(&format!("{base}-lookalike")) {
            like.fold_match_sources(&all.query, &mut |doc: &Value| {
                let id = format!("{}:{}", text(&doc["loc"]), text(&doc["name"]));
                if let Some(&i) = at.get(&id) {
                    past_docs.push(Past {
                        fun: i as u32,
                        advisory: text(&doc["advisory"]),
                        title: String::new(),
                        url: String::new(),
                        diff: String::new(),
                        class: text(&doc["bug_class"]),
                        like: text(&doc["vuln_func"]),
                        like_path: text(&doc["vuln_path"]),
                        score: doc["score"].as_f64().unwrap_or(0.0),
                        missing: strings(&doc["missing_guards"]),
                    });
                }
            })
            .await;
        }
    }
    Ok(assemble(
        kind,
        names,
        raw,
        classes.all,
        past_docs,
        truncated,
    ))
}

/// Name each file's directory: split the heaviest directory into its children
/// until none holds more than about 1/25 of the functions.
fn directories(files: &[(String, usize)]) -> Vec<String> {
    struct Group {
        depth: usize,
        files: Vec<usize>,
        weight: usize,
        done: bool,
    }
    let parts: Vec<Vec<&str>> = files
        .iter()
        .map(|(p, _)| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    let total: usize = files.iter().map(|f| f.1).sum();
    let limit = (total / 25).max(12);
    let mut groups = vec![Group {
        depth: 0,
        files: (0..files.len()).collect(),
        weight: total,
        done: false,
    }];
    while groups.len() < MAX_DIRS {
        let Some(at) = (0..groups.len())
            .filter(|&i| !groups[i].done && (groups[i].weight > limit || groups[i].depth == 0))
            .max_by_key(|&i| (groups[i].weight, std::cmp::Reverse(i)))
        else {
            break;
        };
        let g = groups.swap_remove(at);
        let mut children: BTreeMap<Option<&str>, Vec<usize>> = BTreeMap::new();
        for &f in &g.files {
            let dir = (parts[f].len() > g.depth + 1).then(|| parts[f][g.depth]);
            children.entry(dir).or_default().push(f);
        }
        if groups.len() + children.len() > MAX_DIRS {
            groups.push(Group { done: true, ..g });
            break;
        }
        for (dir, members) in children {
            groups.push(Group {
                depth: g.depth + usize::from(dir.is_some()),
                weight: members.iter().map(|&f| files[f].1).sum(),
                done: dir.is_none(),
                files: members,
            });
        }
    }
    let mut out = vec![String::new(); files.len()];
    for g in groups {
        for f in g.files {
            out[f] = if g.depth == 0 {
                "(top level)".into()
            } else {
                parts[f][..g.depth].join("/")
            };
        }
    }
    out
}

fn assemble(
    kind: Kind,
    names: Names,
    raw: Vec<Raw>,
    classes: Vec<(String, String)>,
    mut past: Vec<Past>,
    truncated: bool,
) -> Model {
    // Files, in path order, with the range of functions each one holds.
    let mut spans: Vec<(String, std::ops::Range<usize>)> = Vec::new();
    let mut funs = Vec::with_capacity(raw.len());
    for (i, f) in raw.into_iter().enumerate() {
        match spans.last_mut() {
            Some((p, r)) if *p == f.path => r.end = i + 1,
            _ => spans.push((f.path, i..i + 1)),
        }
        let (_, span) = &spans[spans.len() - 1];
        let mut sinks = f.sinks;
        sinks.sort_unstable();
        funs.push(Fun {
            name: f.name,
            file: spans.len() as u32 - 1,
            k: (i - span.start) as u32,
            line: f.line,
            end: f.end,
            calls: f.calls.into(),
            sinks,
        });
    }
    let sizes: Vec<(String, usize)> = spans.iter().map(|(p, r)| (p.clone(), r.len())).collect();
    let dir_names = directories(&sizes);
    let mut members: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, d) in dir_names.iter().enumerate() {
        members.entry(d).or_default().push(i);
    }
    let mut order: Vec<(&str, Vec<usize>, usize)> = members
        .into_iter()
        .map(|(d, m)| {
            let n = m.iter().map(|&i| sizes[i].1).sum();
            (d, m, n)
        })
        .collect();
    order.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)));

    // Who defines and who calls each name.
    let mut defs = vec![Vec::new(); names.all.len()];
    let mut callers: Vec<Vec<u32>> = vec![Vec::new(); names.all.len()];
    for (i, f) in funs.iter().enumerate() {
        defs[f.name as usize].push(i as u32);
        for &(c, _) in f.calls.iter() {
            let list = &mut callers[c as usize];
            if list.last() != Some(&(i as u32)) {
                list.push(i as u32);
            }
        }
    }

    // Place files in their directory, then the directories by call traffic.
    let mut files: Vec<File> = spans
        .into_iter()
        .map(|(path, r)| File {
            path,
            dir: 0,
            x: 0.0,
            y: 0.0,
            funs: r,
        })
        .collect();
    let mut dirs = Vec::with_capacity(order.len());
    for (d, (name, m, n)) in order.iter_mut().enumerate() {
        m.sort_by(|&a, &b| sizes[b].1.cmp(&sizes[a].1).then(a.cmp(&b)));
        let radii: Vec<f64> = m
            .iter()
            .map(|&i| 0.6 * (sizes[i].1 as f64).sqrt() + 0.9)
            .collect();
        let (placed, outer) = pack(&radii);
        for (&i, c) in m.iter().zip(&placed) {
            (files[i].dir, files[i].x, files[i].y) = (d as u32, c.x, c.y);
        }
        dirs.push(Dir {
            name: (*name).to_string(),
            x: 0.0,
            y: 0.0,
            r: outer + 1.0,
            funs: *n,
        });
    }
    let common = common_names();
    // Only a name with one definition says where a call goes.
    let target = |c: u32| -> Option<u32> {
        let d = &defs[c as usize];
        (d.len() == 1 && !common.contains(&*names.all[c as usize])).then(|| d[0])
    };
    let mut traffic: HashMap<(u32, u32), usize> = HashMap::new();
    for f in &funs {
        let from = files[f.file as usize].dir;
        let mut done: Vec<u32> = Vec::new();
        for &(c, _) in f.calls.iter() {
            if done.contains(&c) {
                continue;
            }
            done.push(c);
            if let Some(t) = target(c) {
                let to = files[funs[t as usize].file as usize].dir;
                if to != from {
                    *traffic.entry((from, to)).or_default() += 1;
                }
            }
        }
    }
    let floor = if funs.len() > 20_000 { 5 } else { 1 };
    let mut edges: Vec<(usize, usize, usize)> = traffic
        .into_iter()
        .filter(|&(_, n)| n >= floor)
        .map(|((s, t), n)| (s as usize, t as usize, n))
        .collect();
    edges.sort_by(|a, b| b.2.cmp(&a.2).then(a.cmp(b)));
    let radii: Vec<f64> = dirs.iter().map(|d| d.r).collect();
    let pulls: Vec<(usize, usize, f64)> = edges
        .iter()
        .map(|&(s, t, n)| (s, t, ((n as f64).log10() / 4.0).clamp(0.05, 1.0)))
        .collect();
    for (d, c) in dirs.iter_mut().zip(spread(&radii, &pulls)) {
        (d.x, d.y) = (c.x, c.y);
    }
    for f in &mut files {
        f.x += dirs[f.dir as usize].x;
        f.y += dirs[f.dir as usize].y;
    }

    let mut hubs: Vec<(usize, u32)> = (0..funs.len() as u32)
        .filter_map(|i| {
            let name = funs[i as usize].name;
            let n = callers[name as usize].iter().filter(|&&c| c != i).count();
            (n > 0 && target(name) == Some(i)).then_some((n, i))
        })
        .collect();
    hubs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut long: Vec<u32> = (0..funs.len() as u32).collect();
    long.sort_by_key(|&i| {
        let f = &funs[i as usize];
        (std::cmp::Reverse(f.end - f.line), i)
    });
    past.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.fun.cmp(&b.fun))
            .then(a.advisory.cmp(&b.advisory))
    });
    let mut past_of = HashMap::new();
    for (i, p) in past.iter().enumerate() {
        past_of.entry(p.fun).or_insert(i);
    }
    let by_path = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.clone(), i as u32))
        .collect();
    Model {
        kind,
        names,
        funs,
        files,
        dirs,
        edges,
        classes,
        defs,
        callers,
        hubs: hubs.into_iter().map(|h| h.1).collect(),
        long,
        past,
        past_of,
        by_path,
        truncated,
    }
}

impl Model {
    fn name(&self, id: u32) -> &str {
        &self.names.all[id as usize]
    }

    fn callers_of(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        let name = self.funs[i as usize].name;
        self.callers[name as usize]
            .iter()
            .copied()
            .filter(move |&c| c != i)
    }

    /// `[file, position, name, line]`, the page's handle on a function.
    fn handle(&self, i: u32) -> Value {
        let f = &self.funs[i as usize];
        json!([f.file, f.k, self.name(f.name), f.line])
    }

    fn map(&self) -> Value {
        let round = |v: f64| (v * 10.0).round() / 10.0;
        let mut totals = vec![(0usize, 0usize); self.classes.len()];
        let files: Vec<Value> = self
            .files
            .iter()
            .map(|f| {
                let mut per: BTreeMap<u8, usize> = BTreeMap::new();
                for fun in &self.funs[f.funs.clone()] {
                    let mut hit: Vec<u8> = fun.sinks.iter().map(|s| s.2).collect();
                    for &c in &hit {
                        totals[c as usize].0 += 1;
                    }
                    hit.sort_unstable();
                    hit.dedup();
                    for c in hit {
                        *per.entry(c).or_default() += 1;
                        totals[c as usize].1 += 1;
                    }
                }
                let sinks: Vec<usize> =
                    per.into_iter().flat_map(|(c, n)| [c as usize, n]).collect();
                json!([f.dir, f.path, round(f.x), round(f.y), f.funs.len(), sinks])
            })
            .collect();
        let classes: Vec<Value> = self
            .classes
            .iter()
            .zip(totals)
            .map(|((id, why), (calls, funs))| json!({ "id": id, "why": why, "calls": calls, "functions": funs }))
            .collect();
        json!({
            "ready": true,
            "functions": self.funs.len(),
            "truncated": self.truncated,
            "security": self.kind == Kind::Corpus,
            "past": self.past_of.len(),
            "risky": self.funs.iter().filter(|f| !f.sinks.is_empty()).count(),
            "dirs": self.dirs.iter().map(|d| json!([d.name, round(d.x), round(d.y), round(d.r), d.funs])).collect::<Vec<_>>(),
            "files": files,
            "edges": self.edges.iter().take(4000).map(|e| json!([e.0, e.1, e.2])).collect::<Vec<_>>(),
            "classes": classes,
        })
    }

    fn list(&self, q: &ListQuery) -> ConsoleResult<Value> {
        let inside = |i: u32| {
            q.dir.is_empty()
                || self.dirs[self.files[self.funs[i as usize].file as usize].dir as usize].name
                    == q.dir
        };
        let class = self
            .classes
            .iter()
            .position(|c| c.0 == q.class)
            .map(|c| c as u8);
        let callee = self.names.ids.get(q.callee.as_str()).copied();
        // (function, number shown, detail)
        let rows: Vec<(u32, usize, Value)> = match q.lens.as_str() {
            "called" => self
                .hubs
                .iter()
                .filter(|&&i| inside(i))
                .map(|&i| (i, self.callers_of(i).count(), Value::Null))
                .collect(),
            "long" => self
                .long
                .iter()
                .filter(|&&i| inside(i))
                .map(|&i| {
                    let f = &self.funs[i as usize];
                    (i, (f.end - f.line + 1) as usize, Value::Null)
                })
                .collect(),
            "past" => {
                let mut seen = HashSet::new();
                self.past
                    .iter()
                    .filter(|p| {
                        (q.class.is_empty() || p.class == q.class)
                            && inside(p.fun)
                            && seen.insert(p.fun)
                    })
                    .map(|p| {
                        (
                            p.fun,
                            (p.score * 100.0).round() as usize,
                            json!([p.advisory, p.class, p.like, p.missing]),
                        )
                    })
                    .collect()
            }
            "dangerous" => {
                let mut rows: Vec<(u32, usize, Value)> = (0..self.funs.len() as u32)
                    .filter(|&i| inside(i))
                    .filter_map(|i| {
                        let hits: Vec<_> = self.funs[i as usize]
                            .sinks
                            .iter()
                            .filter(|s| {
                                (q.class.is_empty() || Some(s.2) == class)
                                    && (q.callee.is_empty() || Some(s.1) == callee)
                            })
                            .collect();
                        let mut calls: Vec<&str> = Vec::new();
                        for s in &hits {
                            if !calls.contains(&self.name(s.1)) {
                                calls.push(self.name(s.1));
                            }
                        }
                        calls.truncate(4);
                        (!hits.is_empty()).then(|| (i, hits.len(), json!(calls)))
                    })
                    .collect();
                rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                rows
            }
            other => {
                return Err(ConsoleApiError::BadRequest(format!(
                    "unknown lens '{other}': use called, dangerous, long or past"
                )))
            }
        };
        let page: Vec<Value> = rows
            .iter()
            .skip(q.from)
            .take(q.size.clamp(1, 500))
            .map(|(i, n, detail)| json!([self.handle(*i), n, detail]))
            .collect();
        Ok(json!({ "total": rows.len(), "rows": page }))
    }

    /// `[name, line, classes of its dangerous calls, callers, resembles a past
    /// bug]` per function.
    fn file(&self, path: &str) -> Option<Value> {
        let f = &self.files[*self.by_path.get(path)? as usize];
        let rows: Vec<Value> = f
            .funs
            .clone()
            .map(|i| {
                let fun = &self.funs[i];
                let classes: Vec<u8> = fun.sinks.iter().map(|s| s.2).collect();
                json!([
                    self.name(fun.name),
                    fun.line,
                    classes,
                    self.callers_of(i as u32).count(),
                    self.past_of.contains_key(&(i as u32))
                ])
            })
            .collect();
        Some(json!({ "path": f.path, "functions": rows }))
    }

    /// The definition a link means: the exact line, the function around it,
    /// the same file, the caller's neighbourhood, then the first one.
    fn pick(&self, q: &FunctionQuery) -> Option<u32> {
        let defs = &self.defs[*self.names.ids.get(q.name.as_str())? as usize];
        let file = self.by_path.get(&q.path).copied();
        let near = self.by_path.get(&q.near).copied();
        let of = |i: u32| &self.funs[i as usize];
        let find = |p: &dyn Fn(&Fun) -> bool| defs.iter().copied().find(|&i| p(of(i)));
        file.and_then(|f| {
            find(&|d| d.file == f && d.line == q.line)
                .or_else(|| find(&|d| d.file == f && d.line <= q.line && q.line <= d.end))
                .or_else(|| find(&|d| d.file == f))
        })
        .or_else(|| near.and_then(|f| find(&|d| d.file == f)))
        .or_else(|| {
            near.and_then(|f| {
                find(&|d| self.files[d.file as usize].dir == self.files[f as usize].dir)
            })
        })
        .or_else(|| defs.first().copied())
    }

    fn function(&self, i: u32) -> Value {
        let f = &self.funs[i as usize];
        let callers: Vec<u32> = self.callers_of(i).collect();
        let bad: HashSet<u32> = f.sinks.iter().map(|s| s.1).collect();
        let mut calls: Vec<(u32, Vec<u32>)> = Vec::new();
        for &(c, line) in f.calls.iter() {
            if bad.contains(&c) {
                continue;
            }
            match calls.iter_mut().find(|x| x.0 == c) {
                Some(x) => x.1.push(line),
                None => calls.push((c, vec![line])),
            }
        }
        // Calls into this codebase first: those are the ones to click.
        calls.sort_by_key(|(c, _)| self.defs[*c as usize].is_empty());
        let past: Vec<Value> = self
            .past
            .iter()
            .filter(|p| p.fun == i)
            .take(4)
            .map(|p| json!({ "advisory": p.advisory, "title": p.title, "url": p.url, "diff": p.diff, "class": p.class, "like": p.like, "like_path": p.like_path, "score": p.score, "missing": p.missing }))
            .collect();
        json!({
            "name": self.name(f.name), "path": self.files[f.file as usize].path, "file": f.file, "k": f.k,
            "line": f.line, "end": f.end,
            "definitions": self.defs[f.name as usize].iter().filter(|&&d| d != i).take(12).map(|&d| self.handle(d)).collect::<Vec<_>>(),
            "n_definitions": self.defs[f.name as usize].len(),
            "callers": callers.iter().take(60).map(|&c| self.handle(c)).collect::<Vec<_>>(),
            "n_callers": callers.len(),
            "calls": calls.iter().map(|(c, l)| json!([self.name(*c), l, self.defs[*c as usize].len()])).collect::<Vec<_>>(),
            "sinks": f.sinks.iter().map(|s| json!([s.0, self.name(s.1), self.classes[s.2 as usize].0])).collect::<Vec<_>>(),
            "past": past,
        })
    }

    fn find(&self, q: &str) -> Value {
        let q = q.trim().to_lowercase();
        if q.is_empty() {
            return json!({ "functions": [], "files": [], "dirs": [], "calls": [] });
        }
        // (rank, length, id): exact, then prefix, then anywhere.
        let rank = |s: &str| {
            let s = s.to_lowercase();
            if s == q {
                Some(0)
            } else if s.starts_with(&q) {
                Some(1)
            } else {
                s.contains(&q).then_some(2)
            }
        };
        let mut hits: Vec<(u8, std::cmp::Reverse<usize>, usize, u32)> = Vec::new();
        for (id, name) in self.names.all.iter().enumerate() {
            if !self.defs[id].is_empty() {
                if let Some(r) = rank(name) {
                    hits.push((
                        r,
                        std::cmp::Reverse(self.callers[id].len()),
                        name.len(),
                        id as u32,
                    ));
                }
            }
        }
        hits.sort_unstable();
        let functions: Vec<Value> = hits
            .iter()
            .take(10)
            .map(|h| {
                json!([
                    self.handle(self.defs[h.3 as usize][0]),
                    self.defs[h.3 as usize].len()
                ])
            })
            .collect();
        let mut files: Vec<(u8, usize, usize)> = self
            .files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                let base = f.path.rsplit('/').next().unwrap_or(&f.path);
                let r = rank(base).or_else(|| rank(&f.path).map(|_| 3))?;
                Some((r, f.path.len(), i))
            })
            .collect();
        files.sort_unstable();
        let dirs: Vec<Value> = self
            .dirs
            .iter()
            .filter(|d| rank(&d.name).is_some())
            .take(3)
            .map(|d| json!([d.name, d.funs]))
            .collect();
        let mut calls: HashMap<u32, usize> = HashMap::new();
        for f in &self.funs {
            for s in &f.sinks {
                *calls.entry(s.1).or_default() += 1;
            }
        }
        let mut calls: Vec<(&str, usize)> = calls
            .into_iter()
            .map(|(c, n)| (self.name(c), n))
            .filter(|(c, _)| c.to_lowercase().starts_with(&q))
            .collect();
        calls.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        calls.truncate(3);
        json!({
            "functions": functions,
            "files": files.iter().take(5).map(|f| json!([f.2, self.files[f.2].funs.len()])).collect::<Vec<_>>(),
            "dirs": dirs,
            "calls": calls,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CACHE
// ─────────────────────────────────────────────────────────────────────────────

/// Which state of the index a model was built from: sequence number and live
/// documents.
type Stamp = (u64, u64);

struct Built {
    model: Arc<Model>,
    /// Tells a deleted and re-created index apart from the one it replaced.
    /// The weak reference keeps the allocation, so its address is not reused.
    of: Weak<Index>,
    stamp: Stamp,
    at: Instant,
    took: Duration,
}

#[derive(Default)]
struct Slot {
    built: Mutex<Option<Built>>,
    error: Mutex<Option<String>>,
    building: AtomicBool,
    seen: AtomicU64,
}

/// Models by index name, most recently used last.
#[derive(Default)]
pub struct CodeCache(Mutex<Vec<(String, Arc<Slot>)>>);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl CodeCache {
    fn slot(&self, index: &str) -> Arc<Slot> {
        let mut all = lock(&self.0);
        let slot = match all.iter().position(|s| s.0 == index) {
            Some(i) => all.remove(i).1,
            None => Arc::default(),
        };
        all.push((index.to_string(), Arc::clone(&slot)));
        while all.len() > KEEP {
            all.remove(0);
        }
        slot
    }
}

/// Clears the flag even when a build panics, so the next request retries.
struct Building(Arc<Slot>);
impl Drop for Building {
    fn drop(&mut self) {
        self.0.building.store(false, Ordering::Release);
    }
}

enum Ready {
    Model(Arc<Model>),
    /// Functions read so far.
    Reading(u64),
}

async fn model(state: &ConsoleState, index: &str) -> ConsoleResult<Ready> {
    let idx = open(state, index)?;
    let kind = kind_of(index, &idx)
        .await
        .ok_or_else(|| ConsoleApiError::NotFound(format!("no code in index {index}")))?;
    let stamp: Stamp = (idx.current_seq_no(), idx.live_doc_count());
    let of = Arc::downgrade(&idx);
    let slot = state.code.slot(index);
    let mut stale = None;
    if let Some(b) = lock(&slot.built).as_ref() {
        // An index being written changes on every document. Serve the last
        // picture and rebuild it no more often than its cost allows.
        let rest = (b.took * 10).max(Duration::from_secs(30));
        let same = b.of.ptr_eq(&of);
        if same && (b.stamp == stamp || b.at.elapsed() < rest) {
            return Ok(Ready::Model(Arc::clone(&b.model)));
        }
        if same {
            stale = Some(Arc::clone(&b.model));
        }
    }
    if !slot.building.swap(true, Ordering::AcqRel) {
        slot.seen.store(0, Ordering::Relaxed);
        *lock(&slot.error) = None;
        let (engine, index, guard) = (
            state.engine.clone(),
            index.to_string(),
            Building(Arc::clone(&slot)),
        );
        let runtime = tokio::runtime::Handle::current();
        // The fold is CPU-bound for seconds on a large index: keep it off the
        // workers that answer other requests, and let it outlive this one.
        tokio::task::spawn_blocking(move || {
            let slot = &guard.0;
            let t = Instant::now();
            match runtime.block_on(build(&engine, &index, &idx, kind, &slot.seen)) {
                Ok(model) => {
                    let took = t.elapsed();
                    tracing::info!(%index, functions = model.funs.len(), files = model.files.len(), took_ms = took.as_millis() as u64, "code map built");
                    *lock(&slot.built) = Some(Built {
                        model: Arc::new(model),
                        of: Arc::downgrade(&idx),
                        stamp,
                        at: Instant::now(),
                        took,
                    });
                }
                Err(e) => *lock(&slot.error) = Some(e.to_string()),
            }
        });
    }
    if let Some(m) = stale {
        return Ok(Ready::Model(m));
    }
    let t = Instant::now();
    loop {
        let working = slot.building.load(Ordering::Acquire);
        if let Some(b) = lock(&slot.built).as_ref().filter(|b| b.of.ptr_eq(&of)) {
            return Ok(Ready::Model(Arc::clone(&b.model)));
        }
        if !working {
            let why = lock(&slot.error).clone();
            return Err(ConsoleApiError::Internal(
                why.unwrap_or_else(|| "the code map could not be built".into()),
            ));
        }
        if t.elapsed() > WAIT {
            return Ok(Ready::Reading(slot.seen.load(Ordering::Relaxed)));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn reading(n: u64) -> Response {
    ok(json!({ "ready": false, "read": n }), None)
}

// ─────────────────────────────────────────────────────────────────────────────
// HANDLERS
// ─────────────────────────────────────────────────────────────────────────────

pub async fn map(
    State(state): State<ConsoleState>,
    _sess: AuthSession,
    Path(index): Path<String>,
) -> ConsoleResult<Response> {
    match model(&state, &index).await? {
        Ready::Reading(n) => Ok(reading(n)),
        Ready::Model(m) => Ok(ok(m.map(), None)),
    }
}

#[derive(Deserialize)]
pub struct ListQuery {
    lens: String,
    #[serde(default)]
    class: String,
    #[serde(default)]
    callee: String,
    #[serde(default)]
    dir: String,
    #[serde(default)]
    from: usize,
    #[serde(default = "page_size")]
    size: usize,
}

fn page_size() -> usize {
    60
}

pub async fn list(
    State(state): State<ConsoleState>,
    _sess: AuthSession,
    Path(index): Path<String>,
    Query(q): Query<ListQuery>,
) -> ConsoleResult<Response> {
    match model(&state, &index).await? {
        Ready::Reading(n) => Ok(reading(n)),
        Ready::Model(m) => Ok(ok(m.list(&q)?, None)),
    }
}

#[derive(Deserialize)]
pub struct FileQuery {
    path: String,
}

pub async fn file(
    State(state): State<ConsoleState>,
    _sess: AuthSession,
    Path(index): Path<String>,
    Query(q): Query<FileQuery>,
) -> ConsoleResult<Response> {
    match model(&state, &index).await? {
        Ready::Reading(n) => Ok(reading(n)),
        Ready::Model(m) => m.file(&q.path).map(|v| ok(v, None)).ok_or_else(|| {
            ConsoleApiError::NotFound(format!("no functions indexed in {}", q.path))
        }),
    }
}

#[derive(Deserialize)]
pub struct FindQuery {
    q: String,
}

pub async fn find(
    State(state): State<ConsoleState>,
    _sess: AuthSession,
    Path(index): Path<String>,
    Query(q): Query<FindQuery>,
) -> ConsoleResult<Response> {
    match model(&state, &index).await? {
        Ready::Reading(n) => Ok(reading(n)),
        Ready::Model(m) => Ok(ok(m.find(&q.q), None)),
    }
}

#[derive(Deserialize)]
pub struct FunctionQuery {
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    line: u32,
    /// The file the reader came from, to choose between same-named functions.
    #[serde(default)]
    near: String,
}

/// The indexed records of the function at `path`:`line`.
async fn record(
    idx: &Index,
    kind: Kind,
    name: &str,
    path: &str,
    line: u32,
) -> ConsoleResult<Option<Value>> {
    let filter = match kind {
        Kind::Autoindex => json!([{ "term": { "ax_path": path } }, { "term": { "name": name } }]),
        Kind::Corpus => json!([{ "term": { "loc": format!("{path}:{line}") } }]),
    };
    let found = idx
        .search(&query(
            json!({ "query": { "bool": { "filter": filter } }, "size": 50 }),
        )?)
        .await?;
    Ok(found
        .hits
        .into_iter()
        .map(|h| h.source)
        .find(|s| number(&s["line"]) == line && s["name"].as_str() == Some(name)))
}

/// The change that fixed the code each `past` entry resembles.
async fn past_fixes(state: &ConsoleState, index: &str, past: &mut Value) -> ConsoleResult<()> {
    let base = index.strip_suffix("-func").unwrap_or(index);
    let Ok(idx) = state.engine.get_index(&format!("{base}-vuln")) else {
        return Ok(());
    };
    for p in past.as_array_mut().into_iter().flatten() {
        let body = json!({ "query": { "term": { "advisory": p["advisory"] } }, "size": 200 });
        let found = idx.search(&query(body)?).await?;
        let fix = found
            .hits
            .iter()
            .map(|h| &h.source)
            .find(|s| s["name"] == p["like"] && s["path"] == p["like_path"]);
        if let Some(s) = fix {
            p["title"] = s["title"].clone();
            p["diff"] = s["diff"].clone();
        }
    }
    Ok(())
}

pub async fn function(
    State(state): State<ConsoleState>,
    _sess: AuthSession,
    Path(index): Path<String>,
    Query(q): Query<FunctionQuery>,
) -> ConsoleResult<Response> {
    let m = match model(&state, &index).await? {
        Ready::Reading(n) => return Ok(reading(n)),
        Ready::Model(m) => m,
    };
    let Some(i) = m.pick(&q) else {
        // Called, but no body in the index: a library, a macro, a pointer.
        let callers: Vec<Value> = m
            .names
            .ids
            .get(q.name.as_str())
            .map(|&id| {
                m.callers[id as usize]
                    .iter()
                    .take(200)
                    .map(|&c| m.handle(c))
                    .collect()
            })
            .unwrap_or_default();
        let n = m
            .names
            .ids
            .get(q.name.as_str())
            .map_or(0, |&id| m.callers[id as usize].len());
        return Ok(ok(
            json!({ "name": q.name, "defined": false, "callers": callers, "n_callers": n }),
            None,
        ));
    };
    let mut out = m.function(i);
    out["defined"] = json!(true);
    let (name, path) = (text(&out["name"]), text(&out["path"]));
    let idx = open(&state, &index)?;
    if let Some(src) = record(&idx, m.kind, &name, &path, number(&out["line"])).await? {
        out["language"] = src["language"].clone();
        let either = |a: &str, b: &str| match &src[a] {
            Value::Null => src[b].clone(),
            found => found.clone(),
        };
        out["entry"] = either("entry_kind", "entry");
        out["features"] = either("features", "risk_patterns");
        out["label_pack"] = src["label_pack"].clone();
        // `impl` starts at `line`; the corpus keeps the return type above it.
        let code = src["impl"]
            .as_str()
            .or_else(|| src["code"].as_str())
            .unwrap_or_default();
        out["code_line"] = json!(number(&out["line"]));
        out["code"] = json!(code);
    }
    past_fixes(&state, &index, &mut out["past"]).await?;
    Ok(ok(out, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_has_one_default_layer_that_explains_itself() {
        assert!(common_names().contains("new"));
        let layers = language_layers();
        for language in [
            "c",
            "cpp",
            "python",
            "typescript",
            "go",
            "java",
            "rust",
            "php",
        ] {
            let n = layers.iter().filter(|s| s.covers(language)).count();
            assert_eq!(n, 1, "{language}");
        }
        assert!(layers
            .iter()
            .all(|s| s.classes.values().all(|c| !c.why.is_empty())));
    }

    fn dirs_of(paths: &[(&str, usize)]) -> Vec<String> {
        directories(
            &paths
                .iter()
                .map(|(p, n)| (p.to_string(), *n))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn heavy_directories_split_and_light_ones_stay_whole() {
        let d = dirs_of(&[
            ("src/a/x.rs", 500),
            ("src/b/y.rs", 500),
            ("src/main.rs", 3),
            ("tests/deep/er/t.rs", 2),
            ("top.rs", 1),
        ]);
        assert_eq!(d, ["src/a", "src/b", "src", "tests", "(top level)"]);
    }

    #[test]
    fn many_directories_stop_at_the_cap() {
        let files: Vec<(String, usize)> = (0..2000).map(|i| (format!("d{i}/f.c"), 1)).collect();
        let distinct: HashSet<String> = directories(&files).into_iter().collect();
        assert!(distinct.len() <= MAX_DIRS);
    }
}
