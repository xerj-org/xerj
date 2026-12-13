//! AST call-graph MCP tools (`xerj_callers`, `xerj_callees`, `xerj_impact`) (#1791).
//!
//! Built on top of the tree-sitter call edges extracted by `xerj-autoindex` into
//! per-symbol documents (`callees: keyword[]`, `call_sites: [{callee, line}]`).
//!
//! Scope & honesty:
//! - Edges are AST direct calls (function calls, method calls, constructors /
//!   `new`, Rust macro invocations) matched by bare callee identifier; comments
//!   and string literals are excluded by the parser.
//! - Dynamic dispatch, function pointers, callbacks passed as values, trait
//!   objects, and aliased/reflective calls are NOT statically resolved.
//! - Because edges match bare callee identifiers, same-named methods on
//!   unrelated types may co-match in `callers` and `impact`.
//! - When querying an older index that does not map `callees`, `xerj_callers`
//!   and `xerj_impact` fall back explicitly to a lexical scan (`"mode":
//!   "lexical_fallback"`) and state that clearly.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Value};

use crate::references::{
    analyzed_term, declared_name, hit_path, query_body as lex_query_body, scan_hit, text_indices,
    validate_symbol, TEXT_FIELDS,
};
use crate::{
    enc, engine_request, fetch_mapping, opt_u64, search_index, token_budget, tool_text, Ctx, Method,
};

const DEFAULT_CALLEES_SIZE: u64 = 10;
const MAX_CALLEES_SIZE: u64 = 50;
const DEFAULT_CALLERS_SIZE: u64 = 50;
const MAX_CALLERS_SIZE: u64 = 200;
const DEFAULT_IMPACT_DEPTH: u64 = 2;
const MAX_IMPACT_DEPTH: u64 = 3;
const DEFAULT_IMPACT_MAX_NODES: u64 = 100;
const MAX_IMPACT_MAX_NODES: u64 = 500;
/// Per-index page size when fetching AST caller hits.
const CALLER_PAGE: usize = 100;
/// Cap on lexical fallback files scanned per symbol lookup.
const LEX_MAX_FILES: usize = 500;
/// Cap on frontier symbols expanded per hop during lexical fallback BFS.
const LEX_MAX_FRONTIER_PER_HOP: usize = 25;

const CALLEES_LIMITATIONS: &str = "AST direct calls only (function/method/constructor calls and Rust macros; comments and string literals excluded). Dynamic dispatch, function pointers, callbacks passed as values, trait objects, and aliased/reflective calls are not statically resolved.";
const CALLERS_AST_LIMITATIONS: &str = "AST direct calls matched by bare callee identifier (comments and string literals excluded). Dynamic dispatch, function pointers, trait objects, and aliased/reflective calls are not statically resolved, and same-named methods on unrelated types may co-match.";
const CALLERS_LEX_LIMITATIONS: &str = "Index lacks AST `callees` field (reindex with `xerj autoindex --fresh` to enable `ast_callgraph` mode). Lexical fallback matches identifier occurrences in stored text, which includes comments and string literals and may miss calls through aliases.";

/// CLI subcommand selector shared with `lib.rs` / `xerj-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallgraphCliKind {
    Callers,
    Callees,
    Impact,
}

fn max_tokens_schema(item_label: &str) -> Value {
    json!({
        "type": "integer",
        "minimum": token_budget::MIN_MAX_TOKENS,
        "default": token_budget::DEFAULT_JSON_MAX_TOKENS,
        "description": format!(
            "Token budget for the successful payload. A token is counted as {}. {item_label} \
             are dropped from the end of the page until it fits; `budget.trimmed` says how \
             many. Minimum {}; when omitted the budget is {}.",
            token_budget::TOKENIZER_NAME,
            token_budget::MIN_MAX_TOKENS,
            token_budget::DEFAULT_JSON_MAX_TOKENS,
        )
    })
}

pub(crate) fn callees_spec() -> Value {
    json!({
        "name": "xerj_callees",
        "description": concat!(
            "AST direct outgoing callees of a function or method symbol: looks up the symbol's ",
            "definition doc(s) and returns every direct call target (`callees`) with `path:line` ",
            "call sites extracted by tree-sitter (Rust, Python, JS/TS, Go, Java, C/C++). Comments ",
            "and string literals are excluded. Returns compact text by default; pass `verbose: true` ",
            "for structured JSON. Honest scope: AST direct calls only — dynamic dispatch, function ",
            "pointers, trait objects, and reflective/aliased calls are not resolved. On older ",
            "indices built without `callees`, reports `mode: \"unavailable_older_index\"`."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbol": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Function or method identifier, e.g. `parse_symbols` or `Cache::get`. Bare name is matched against indexed symbol definitions."
                },
                "prefix": {
                    "type": "string",
                    "description": "Autoindex prefix: `project` searches `project-*`. Cannot be combined with `index`. Defaults to `ax`."
                },
                "index": {
                    "type": "string",
                    "description": "Explicit index name or pattern instead of `prefix`."
                },
                "lang": {
                    "type": "string",
                    "description": "Optional language filter, e.g. `rust`, `python`, `typescript`."
                },
                "size": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_CALLEES_SIZE,
                    "default": DEFAULT_CALLEES_SIZE,
                    "description": "Maximum definitions of `symbol` to inspect (1..=50, default 10)."
                },
                "verbose": {
                    "type": "boolean",
                    "default": false,
                    "description": "false (default): compact text. true: full structured JSON."
                },
                "max_tokens": max_tokens_schema("Callee entries")
            },
            "required": ["symbol"]
        }
    })
}

pub(crate) fn callers_spec() -> Value {
    json!({
        "name": "xerj_callers",
        "description": concat!(
            "AST direct callers of a symbol: queries indexed function/method symbol docs whose ",
            "tree-sitter `callees` field contains `symbol`, returning each caller (`path:line`, ",
            "kind, name) and the exact call-site lines. Comments and string literals are excluded. ",
            "Returns compact text by default; pass `verbose: true` for structured JSON. Tags ",
            "`mode: \"ast_callgraph\"` when the index maps `callees`, or falls back clearly with ",
            "`mode: \"lexical_fallback\"` on older indices that lack `callees`. Honest scope: ",
            "matches bare callee identifiers; dynamic dispatch, function pointers, and trait ",
            "objects are not resolved, and same-named methods on unrelated types may co-match."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbol": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Target callee identifier, e.g. `parse_symbols` or `Cache::get`."
                },
                "prefix": {
                    "type": "string",
                    "description": "Autoindex prefix: `project` searches `project-*`. Cannot be combined with `index`. Defaults to `ax`."
                },
                "index": {
                    "type": "string",
                    "description": "Explicit index name or pattern instead of `prefix`."
                },
                "lang": {
                    "type": "string",
                    "description": "Optional language filter, e.g. `rust`, `python`, `typescript`."
                },
                "size": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_CALLERS_SIZE,
                    "default": DEFAULT_CALLERS_SIZE,
                    "description": "Maximum callers to return (1..=200, default 50)."
                },
                "verbose": {
                    "type": "boolean",
                    "default": false,
                    "description": "false (default): compact text. true: full structured JSON."
                },
                "max_tokens": max_tokens_schema("Caller entries")
            },
            "required": ["symbol"]
        }
    })
}

pub(crate) fn impact_spec() -> Value {
    json!({
        "name": "xerj_impact",
        "description": concat!(
            "Transitive caller impact analysis: runs a bounded BFS over `xerj_callers` up to ",
            "`depth` hops (1..=3, default 2) and `max_nodes` budget (1..=500, default 100), ",
            "returning impacted callers grouped by hop distance plus the deduplicated list of ",
            "affected files. Returns compact text by default; pass `verbose: true` for structured ",
            "JSON. Uses `mode: \"ast_callgraph\"` when the index maps `callees`, falling back ",
            "clearly to `mode: \"lexical_fallback\"` on older indices. Honest scope: AST direct ",
            "calls matched by bare identifier; dynamic dispatch, function pointers, and trait ",
            "objects are not statically resolved."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbol": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Changed/target symbol identifier to trace upstream callers from."
                },
                "depth": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_IMPACT_DEPTH,
                    "default": DEFAULT_IMPACT_DEPTH,
                    "description": "BFS caller hop depth (1..=3, default 2)."
                },
                "max_nodes": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_IMPACT_MAX_NODES,
                    "default": DEFAULT_IMPACT_MAX_NODES,
                    "description": "Maximum impacted caller nodes to collect across all hops (1..=500, default 100)."
                },
                "prefix": {
                    "type": "string",
                    "description": "Autoindex prefix: `project` searches `project-*`. Cannot be combined with `index`. Defaults to `ax`."
                },
                "index": {
                    "type": "string",
                    "description": "Explicit index name or pattern instead of `prefix`."
                },
                "lang": {
                    "type": "string",
                    "description": "Optional language filter, e.g. `rust`, `python`, `typescript`."
                },
                "verbose": {
                    "type": "boolean",
                    "default": false,
                    "description": "false (default): compact text. true: full structured JSON."
                },
                "max_tokens": max_tokens_schema("Impacted caller entries")
            },
            "required": ["symbol"]
        }
    })
}

fn opt_bool(args: &Value, key: &str, default: bool) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(format!("`{key}` must be a boolean")),
    }
}

fn opt_lang(args: &Value) -> Result<Option<String>, String> {
    match args.get("lang") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => {
            Ok(Some(xerj_autoindex::extract::code::lang_filter_value(s)))
        }
        _ => Err("`lang` must be a non-empty string".into()),
    }
}

fn is_numeric_type(ty: Option<&str>) -> bool {
    matches!(
        ty,
        Some("long" | "integer" | "short" | "byte" | "double" | "float" | "half_float")
    )
}

#[derive(Debug, Clone)]
struct IndexCaps {
    name: String,
    has_callees: bool,
    has_name: bool,
    has_language: bool,
    has_kind: bool,
}

/// Inspect `_mapping` response to discover per-index call-graph capabilities.
fn index_capabilities(mapping: Option<&Value>) -> Option<Vec<IndexCaps>> {
    let obj = mapping?.as_object()?;
    let mut out = Vec::new();
    for (idx_name, m) in obj {
        let props = m.pointer("/mappings/properties").and_then(Value::as_object);
        let has_non_numeric = |field: &str| -> bool {
            props
                .and_then(|p| p.get(field))
                .is_some_and(|spec| !is_numeric_type(spec.get("type").and_then(Value::as_str)))
        };
        out.push(IndexCaps {
            name: idx_name.clone(),
            has_callees: has_non_numeric("callees"),
            has_name: has_non_numeric("name"),
            has_language: has_non_numeric("language"),
            has_kind: has_non_numeric("kind"),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CallSiteEntry {
    callee: String,
    line: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CalleeDef {
    name: String,
    kind: String,
    path: String,
    line: u64,
    end_line: Option<u64>,
    language: Option<String>,
    callees: Vec<String>,
    call_sites: Vec<CallSiteEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CallerEntry {
    name: String,
    kind: String,
    path: String,
    line: u64,
    end_line: Option<u64>,
    language: Option<String>,
    call_lines: Vec<u64>,
    via: Vec<String>,
}

fn parse_call_sites(src: &Value) -> Vec<CallSiteEntry> {
    src.get("call_sites")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let callee = item.get("callee").and_then(Value::as_str)?.to_string();
                    let line = item.get("line").and_then(Value::as_u64)?;
                    Some(CallSiteEntry { callee, line })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_callees(src: &Value) -> Vec<String> {
    src.get("callees")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_line(src: &Value) -> u64 {
    src.get("line")
        .and_then(Value::as_u64)
        .or_else(|| src.get("start_line").and_then(Value::as_u64))
        .unwrap_or(0)
}

fn symbol_source_fields() -> Value {
    json!([
        "name",
        "kind",
        "path",
        "ax_path",
        "title",
        "line",
        "start_line",
        "end_line",
        "language",
        "callees",
        "call_sites"
    ])
}

async fn search_hits(ctx: &Ctx, target: &str, body: Value) -> Result<(Vec<Value>, u64), Value> {
    let result = engine_request(
        ctx,
        Method::Post,
        &format!("/{}/_search", enc(target)),
        Some(body),
        None,
        None,
        None,
        true,
    )
    .await;
    if result["isError"] == true {
        return Err(result);
    }
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    let resp: Value = serde_json::from_str(text)
        .map_err(|_| tool_text("XERJ returned invalid JSON for call-graph lookup", true))?;
    let hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| {
            tool_text(
                "XERJ returned a call-graph response without hits.hits",
                true,
            )
        })?;
    let total = resp
        .pointer("/hits/total/value")
        .and_then(Value::as_u64)
        .or_else(|| resp.pointer("/hits/total").and_then(Value::as_u64))
        .unwrap_or(hits.len() as u64);
    Ok((hits, total))
}

/// Fetch AST callers for a set of bare callee identifiers (`targets`) across
/// all concrete indices that map `callees`.
async fn fetch_ast_callers(
    ctx: &Ctx,
    indices: &[IndexCaps],
    targets: &[String],
    lang: Option<&str>,
    limit: usize,
) -> Result<(Vec<CallerEntry>, bool), Value> {
    if targets.is_empty() {
        return Ok((Vec::new(), false));
    }
    let target_set: HashSet<&str> = targets.iter().map(String::as_str).collect();
    let mut by_key: BTreeMap<(String, u64, String), CallerEntry> = BTreeMap::new();
    let mut truncated = false;

    for idx in indices {
        let mut filter = Vec::new();
        if targets.len() == 1 {
            filter.push(json!({ "term": { "callees": targets[0] } }));
        } else {
            filter.push(json!({ "terms": { "callees": targets } }));
        }
        if let Some(l) = lang {
            if idx.has_language {
                filter.push(json!({ "term": { "language": l } }));
            }
        }
        let mut from = 0usize;
        loop {
            let body = json!({
                "query": { "bool": { "filter": filter } },
                "_source": symbol_source_fields(),
                "from": from,
                "size": CALLER_PAGE,
                "track_total_hits": true
            });
            let (hits, total) = search_hits(ctx, &idx.name, body).await?;
            let count = hits.len();
            for hit in &hits {
                let src = &hit["_source"];
                let Some(name) = src.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                let path = hit_path(hit);
                let line = parse_line(src);
                let kind = src
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("function")
                    .to_string();
                let end_line = src.get("end_line").and_then(Value::as_u64);
                let language = src
                    .get("language")
                    .and_then(Value::as_str)
                    .map(str::to_string);

                let sites = parse_call_sites(src);
                let callees = parse_callees(src);
                let mut call_lines: BTreeSet<u64> = BTreeSet::new();
                let mut via: BTreeSet<String> = BTreeSet::new();
                for cs in &sites {
                    if target_set.contains(cs.callee.as_str()) {
                        call_lines.insert(cs.line);
                        via.insert(cs.callee.clone());
                    }
                }
                for c in &callees {
                    if target_set.contains(c.as_str()) {
                        via.insert(c.clone());
                    }
                }
                if via.is_empty() {
                    // Fallback when `_source` lacked `callees`/`call_sites` in mock tests.
                    if targets.len() == 1 {
                        via.insert(targets[0].clone());
                    }
                }

                let key = (path.clone(), line, name.to_string());
                match by_key.get_mut(&key) {
                    Some(existing) => {
                        let mut merged_lines: BTreeSet<u64> =
                            existing.call_lines.iter().copied().collect();
                        merged_lines.extend(call_lines);
                        existing.call_lines = merged_lines.into_iter().collect();
                        let mut merged_via: BTreeSet<String> =
                            existing.via.iter().cloned().collect();
                        merged_via.extend(via);
                        existing.via = merged_via.into_iter().collect();
                    }
                    None => {
                        if by_key.len() >= limit {
                            truncated = true;
                            break;
                        }
                        by_key.insert(
                            key,
                            CallerEntry {
                                name: name.to_string(),
                                kind,
                                path,
                                line,
                                end_line,
                                language,
                                call_lines: call_lines.into_iter().collect(),
                                via: via.into_iter().collect(),
                            },
                        );
                    }
                }
            }
            from += count;
            if by_key.len() >= limit {
                if (from as u64) < total {
                    truncated = true;
                }
                break;
            }
            if count < CALLER_PAGE || (from as u64) >= total {
                break;
            }
        }
    }

    Ok((by_key.into_values().collect(), truncated))
}

/// Lexical fallback caller lookup for older indices that lack the AST `callees` field.
async fn fetch_lexical_callers(
    ctx: &Ctx,
    index: &str,
    mapping: Option<&Value>,
    symbol: &str,
    limit: usize,
) -> Result<(Vec<CallerEntry>, bool), Value> {
    let targets = match text_indices(mapping) {
        Some(found) if !found.is_empty() => found,
        Some(_) => return Ok((Vec::new(), false)),
        None => vec![(index.to_string(), TEXT_FIELDS.to_vec())],
    };
    let mut by_key: BTreeMap<(String, u64, String), CallerEntry> = BTreeMap::new();
    let mut scanned = 0usize;
    let mut matched = 0u64;

    'indices: for (target, text_fields) in &targets {
        let mut fields = Vec::new();
        for field in text_fields {
            let terms = analyzed_term(ctx, target, field, symbol).await;
            fields.push((field.to_string(), terms));
        }
        let mut from_file = 0usize;
        loop {
            let (hits, total) =
                search_hits(ctx, target, lex_query_body(symbol, &fields, from_file)).await?;
            if from_file == 0 {
                matched += total;
            }
            let count = hits.len();
            for hit in &hits {
                let found = scan_hit(hit, symbol);
                for r in found.refs {
                    let (caller_name, caller_kind, caller_line) = match r.enclosing {
                        Some((n, k, l)) => (n, k, l),
                        None => ("<top-level>".to_string(), "file".to_string(), r.line),
                    };
                    let key = (r.path.clone(), caller_line, caller_name.clone());
                    match by_key.get_mut(&key) {
                        Some(existing) => {
                            if !existing.call_lines.contains(&r.line) {
                                existing.call_lines.push(r.line);
                                existing.call_lines.sort_unstable();
                            }
                        }
                        None => {
                            if by_key.len() >= limit {
                                return Ok((by_key.into_values().collect(), true));
                            }
                            by_key.insert(
                                key,
                                CallerEntry {
                                    name: caller_name,
                                    kind: caller_kind,
                                    path: r.path,
                                    line: caller_line,
                                    end_line: None,
                                    language: None,
                                    call_lines: vec![r.line],
                                    via: vec![declared_name(symbol).to_string()],
                                },
                            );
                        }
                    }
                }
            }
            scanned += count;
            from_file += count;
            if scanned >= LEX_MAX_FILES {
                break 'indices;
            }
            if count < CALLER_PAGE || (from_file as u64) >= total {
                break;
            }
        }
    }

    let truncated = (scanned as u64) < matched;
    Ok((by_key.into_values().collect(), truncated))
}

fn render_callees_compact(symbol: &str, mode: &str, defs: &[CalleeDef], trimmed: usize) -> String {
    let unique_callees: BTreeSet<&str> = defs
        .iter()
        .flat_map(|d| d.callees.iter().map(String::as_str))
        .collect();
    let mut out = format!(
        "callees of {symbol} [mode={mode}, definitions={}, callees={}]\n",
        defs.len(),
        unique_callees.len()
    );
    if mode == "unavailable_older_index" {
        out.push_str(
            "note: index lacks AST `callees` field; reindex with `xerj autoindex --fresh` to populate AST call edges.\n",
        );
    }
    if defs.is_empty() {
        out.push_str("(no matching function/method definitions found)\n");
    } else {
        for def in defs {
            out.push_str(&format!(
                "def {}:{} ({} {})\n",
                def.path, def.line, def.kind, def.name
            ));
            if def.callees.is_empty() {
                out.push_str("  (no direct AST calls)\n");
            } else {
                for callee in &def.callees {
                    let lines: Vec<String> = def
                        .call_sites
                        .iter()
                        .filter(|cs| cs.callee == *callee)
                        .map(|cs| format!("{}:{}", def.path, cs.line))
                        .collect();
                    if lines.is_empty() {
                        out.push_str(&format!("  - {callee}\n"));
                    } else {
                        out.push_str(&format!("  - {callee} ({})\n", lines.join(", ")));
                    }
                }
            }
        }
    }
    if trimmed > 0 {
        out.push_str(&format!("(trimmed {trimmed} entries to fit max_tokens)\n"));
    }
    out.push_str(&format!("note: {CALLEES_LIMITATIONS}"));
    out
}

fn render_callers_compact(
    symbol: &str,
    mode: &str,
    callers: &[CallerEntry],
    total: usize,
    files: usize,
    truncated: bool,
    trimmed: usize,
) -> String {
    let mut out = format!(
        "callers of {symbol} [mode={mode}, total={total}, files={files}{}]\n",
        if truncated { ", truncated=true" } else { "" }
    );
    if callers.is_empty() {
        out.push_str("(no callers found)\n");
    } else {
        for c in callers {
            if c.call_lines.is_empty() {
                out.push_str(&format!("  {}:{} {} {}\n", c.path, c.line, c.kind, c.name));
            } else {
                let locs: Vec<String> = c.call_lines.iter().map(|l| format!(":{l}")).collect();
                out.push_str(&format!(
                    "  {}:{} {} {} (calls at {})\n",
                    c.path,
                    c.line,
                    c.kind,
                    c.name,
                    locs.join(", ")
                ));
            }
        }
    }
    if trimmed > 0 {
        out.push_str(&format!("(trimmed {trimmed} callers to fit max_tokens)\n"));
    }
    let note = if mode == "ast_callgraph" {
        CALLERS_AST_LIMITATIONS
    } else {
        CALLERS_LEX_LIMITATIONS
    };
    out.push_str(&format!("note: {note}"));
    out
}

fn render_impact_compact(
    symbol: &str,
    mode: &str,
    depth: usize,
    max_nodes: usize,
    hops: &[(usize, Vec<CallerEntry>)],
    affected_files: &[String],
    truncated: bool,
    trimmed: usize,
) -> String {
    let total_impacted: usize = hops.iter().map(|(_, v)| v.len()).sum();
    let mut out = format!(
        "impact of {symbol} [mode={mode}, depth={depth}, max_nodes={max_nodes}, impacted={total_impacted}, files={}{}]\n",
        affected_files.len(),
        if truncated { ", truncated=true" } else { "" }
    );
    if total_impacted == 0 {
        out.push_str("(no upstream callers found)\n");
    } else {
        for (hop, callers) in hops {
            out.push_str(&format!("hop {hop} ({} callers):\n", callers.len()));
            for c in callers {
                let via = if c.via.is_empty() {
                    String::new()
                } else {
                    format!(" -> {}", c.via.join(", "))
                };
                let lines = if c.call_lines.is_empty() {
                    String::new()
                } else {
                    let ls: Vec<String> = c.call_lines.iter().map(|l| format!(":{l}")).collect();
                    format!(" ({})", ls.join(", "))
                };
                out.push_str(&format!(
                    "  {}:{} {} {}{via}{lines}\n",
                    c.path, c.line, c.kind, c.name
                ));
            }
        }
        out.push_str(&format!("affected_files ({}):\n", affected_files.len()));
        for f in affected_files {
            out.push_str(&format!("  {f}\n"));
        }
    }
    if trimmed > 0 {
        out.push_str(&format!("(trimmed {trimmed} entries to fit max_tokens)\n"));
    }
    let note = if mode == "ast_callgraph" {
        CALLERS_AST_LIMITATIONS
    } else {
        CALLERS_LEX_LIMITATIONS
    };
    out.push_str(&format!("note: {note}"));
    out
}

fn caller_to_json(c: &CallerEntry) -> Value {
    let mut v = json!({
        "name": c.name,
        "kind": c.kind,
        "path": c.path,
        "line": c.line,
        "call_lines": c.call_lines,
    });
    if let Some(end) = c.end_line {
        v["end_line"] = json!(end);
    }
    if let Some(lang) = &c.language {
        v["language"] = json!(lang);
    }
    if !c.via.is_empty() {
        v["via"] = json!(c.via);
    }
    v
}

fn def_to_json(d: &CalleeDef) -> Value {
    let mut v = json!({
        "name": d.name,
        "kind": d.kind,
        "path": d.path,
        "line": d.line,
        "callees": d.callees,
        "call_sites": d.call_sites.iter().map(|cs| json!({
            "callee": cs.callee,
            "line": cs.line,
            "loc": format!("{}:{}", d.path, cs.line),
        })).collect::<Vec<_>>(),
    });
    if let Some(end) = d.end_line {
        v["end_line"] = json!(end);
    }
    if let Some(lang) = &d.language {
        v["language"] = json!(lang);
    }
    v
}

pub(crate) async fn run_callees(ctx: &Ctx, args: &Value) -> Value {
    let validated = (|| -> Result<_, String> {
        let symbol = match args.get("symbol") {
            Some(Value::String(s)) => validate_symbol(s)?.to_string(),
            None | Some(Value::Null) => return Err(validate_symbol("").unwrap_err()),
            Some(_) => return Err("`symbol` must be a string".to_string()),
        };
        let index = search_index(args)?;
        let lang = opt_lang(args)?;
        let size = opt_u64(args, "size")?.unwrap_or(DEFAULT_CALLEES_SIZE);
        if !(1..=MAX_CALLEES_SIZE).contains(&size) {
            return Err(format!(
                "`size` must be an integer from 1 to {MAX_CALLEES_SIZE}"
            ));
        }
        let verbose = opt_bool(args, "verbose", false)?;
        let budget = token_budget::opt_max_tokens(args)?;
        Ok((symbol, index, lang, size as usize, verbose, budget))
    })();
    let (symbol, index, lang, size, verbose, budget) = match validated {
        Ok(v) => v,
        Err(e) => return tool_text(e, true),
    };

    let bare = declared_name(&symbol).to_string();
    let mapping = fetch_mapping(ctx, &index).await;
    let caps = index_capabilities(mapping.as_ref());
    let has_any_callees = caps
        .as_ref()
        .is_none_or(|v| v.iter().any(|c| c.has_callees));
    let targets: Vec<IndexCaps> = match caps {
        Some(v) => {
            let name_indices: Vec<IndexCaps> = v.into_iter().filter(|c| c.has_name).collect();
            if name_indices.is_empty() {
                return tool_text(
                    format!(
                        "no index matching `{index}` maps symbol definitions (`name`). \
                         xerj_callees reads autoindexed code (`xerj autoindex <folder> --prefix <name>`)."
                    ),
                    true,
                );
            }
            name_indices
        }
        None => vec![IndexCaps {
            name: index.clone(),
            has_callees: true,
            has_name: true,
            has_language: false,
            has_kind: false,
        }],
    };

    let mut defs: BTreeMap<(String, u64, String), CalleeDef> = BTreeMap::new();
    for idx in &targets {
        let mut filter = vec![json!({ "term": { "name": bare } })];
        if let Some(l) = &lang {
            if idx.has_language {
                filter.push(json!({ "term": { "language": l } }));
            }
        }
        if idx.has_kind {
            filter.push(json!({ "terms": { "kind": ["function", "method"] } }));
        }
        let body = json!({
            "query": { "bool": { "filter": filter } },
            "_source": symbol_source_fields(),
            "size": size.max(20),
            "track_total_hits": true
        });
        let (hits, _) = match search_hits(ctx, &idx.name, body).await {
            Ok(v) => v,
            Err(e) => return e,
        };
        for hit in &hits {
            let src = &hit["_source"];
            let Some(name) = src.get("name").and_then(Value::as_str) else {
                continue;
            };
            let kind = src
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("function")
                .to_string();
            if !matches!(kind.as_str(), "function" | "method") && src.get("callees").is_none() {
                continue;
            }
            let path = hit_path(hit);
            let line = parse_line(src);
            let key = (path.clone(), line, name.to_string());
            defs.entry(key).or_insert_with(|| CalleeDef {
                name: name.to_string(),
                kind,
                path,
                line,
                end_line: src.get("end_line").and_then(Value::as_u64),
                language: src
                    .get("language")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                callees: parse_callees(src),
                call_sites: parse_call_sites(src),
            });
        }
    }

    let mut defs: Vec<CalleeDef> = defs.into_values().take(size).collect();
    let mode = if has_any_callees {
        "ast_callgraph"
    } else {
        "unavailable_older_index"
    };

    let text = if verbose {
        let build = |ds: &[CalleeDef], trimmed: usize| {
            let mut all_callees: Vec<String> = Vec::new();
            let mut seen = HashSet::new();
            for d in ds {
                for c in &d.callees {
                    if seen.insert(c.clone()) {
                        all_callees.push(c.clone());
                    }
                }
            }
            let mut v = json!({
                "symbol": symbol,
                "bare_name": bare,
                "mode": mode,
                "definitions": ds.iter().map(def_to_json).collect::<Vec<_>>(),
                "callees": all_callees,
                "total_callees": all_callees.len(),
                "limitations": CALLEES_LIMITATIONS,
            });
            if trimmed > 0 {
                v["budget"] = json!({
                    "trimmed": trimmed,
                    "note": "definitions dropped from the end to fit max_tokens"
                });
            }
            v.to_string()
        };
        let mut trimmed = 0usize;
        let mut out = build(&defs, 0);
        if let Some(max) = budget {
            while !defs.is_empty() && token_budget::count_tokens(&out) > max {
                defs.pop();
                trimmed += 1;
                out = build(&defs, trimmed);
            }
        }
        out
    } else {
        let mut trimmed = 0usize;
        let mut out = render_callees_compact(&symbol, mode, &defs, 0);
        if let Some(max) = budget {
            while !defs.is_empty() && token_budget::count_tokens(&out) > max {
                defs.pop();
                trimmed += 1;
                out = render_callees_compact(&symbol, mode, &defs, trimmed);
            }
        }
        out
    };

    let hint = crate::search_staleness(ctx, "xerj_callees", args).await;
    crate::apply_staleness(tool_text(text, false), hint)
}

pub(crate) async fn run_callers(ctx: &Ctx, args: &Value) -> Value {
    let validated = (|| -> Result<_, String> {
        let symbol = match args.get("symbol") {
            Some(Value::String(s)) => validate_symbol(s)?.to_string(),
            None | Some(Value::Null) => return Err(validate_symbol("").unwrap_err()),
            Some(_) => return Err("`symbol` must be a string".to_string()),
        };
        let index = search_index(args)?;
        let lang = opt_lang(args)?;
        let size = opt_u64(args, "size")?.unwrap_or(DEFAULT_CALLERS_SIZE);
        if !(1..=MAX_CALLERS_SIZE).contains(&size) {
            return Err(format!(
                "`size` must be an integer from 1 to {MAX_CALLERS_SIZE}"
            ));
        }
        let verbose = opt_bool(args, "verbose", false)?;
        let budget = token_budget::opt_max_tokens(args)?;
        Ok((symbol, index, lang, size as usize, verbose, budget))
    })();
    let (symbol, index, lang, size, verbose, budget) = match validated {
        Ok(v) => v,
        Err(e) => return tool_text(e, true),
    };

    let bare = declared_name(&symbol).to_string();
    let mapping = fetch_mapping(ctx, &index).await;
    let caps = index_capabilities(mapping.as_ref());
    let ast_indices: Vec<IndexCaps> = match caps {
        Some(v) => v.into_iter().filter(|c| c.has_callees).collect(),
        None => vec![IndexCaps {
            name: index.clone(),
            has_callees: true,
            has_name: true,
            has_language: false,
            has_kind: false,
        }],
    };

    let (mode, mut callers, truncated) = if !ast_indices.is_empty() {
        let (list, trunc) = match fetch_ast_callers(
            ctx,
            &ast_indices,
            std::slice::from_ref(&bare),
            lang.as_deref(),
            size,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => return e,
        };
        ("ast_callgraph", list, trunc)
    } else {
        let (list, trunc) =
            match fetch_lexical_callers(ctx, &index, mapping.as_ref(), &symbol, size).await {
                Ok(v) => v,
                Err(e) => return e,
            };
        ("lexical_fallback", list, trunc)
    };

    let total = callers.len();
    let files: BTreeSet<String> = callers.iter().map(|c| c.path.clone()).collect();
    let file_count = files.len();

    let text = if verbose {
        let limitations = if mode == "ast_callgraph" {
            CALLERS_AST_LIMITATIONS
        } else {
            CALLERS_LEX_LIMITATIONS
        };
        let build = |list: &[CallerEntry], trimmed: usize| {
            let mut v = json!({
                "symbol": symbol,
                "bare_name": bare,
                "mode": mode,
                "total": total,
                "files": file_count,
                "callers": list.iter().map(caller_to_json).collect::<Vec<_>>(),
                "truncated": truncated,
                "limitations": limitations,
            });
            if trimmed > 0 {
                v["budget"] = json!({
                    "trimmed": trimmed,
                    "note": "callers dropped from the end to fit max_tokens"
                });
            }
            v.to_string()
        };
        let mut trimmed = 0usize;
        let mut out = build(&callers, 0);
        if let Some(max) = budget {
            while !callers.is_empty() && token_budget::count_tokens(&out) > max {
                callers.pop();
                trimmed += 1;
                out = build(&callers, trimmed);
            }
        }
        out
    } else {
        let mut trimmed = 0usize;
        let mut out =
            render_callers_compact(&symbol, mode, &callers, total, file_count, truncated, 0);
        if let Some(max) = budget {
            while !callers.is_empty() && token_budget::count_tokens(&out) > max {
                callers.pop();
                trimmed += 1;
                out = render_callers_compact(
                    &symbol, mode, &callers, total, file_count, truncated, trimmed,
                );
            }
        }
        out
    };

    let hint = crate::search_staleness(ctx, "xerj_callers", args).await;
    crate::apply_staleness(tool_text(text, false), hint)
}

pub(crate) async fn run_impact(ctx: &Ctx, args: &Value) -> Value {
    let validated = (|| -> Result<_, String> {
        let symbol = match args.get("symbol") {
            Some(Value::String(s)) => validate_symbol(s)?.to_string(),
            None | Some(Value::Null) => return Err(validate_symbol("").unwrap_err()),
            Some(_) => return Err("`symbol` must be a string".to_string()),
        };
        let index = search_index(args)?;
        let lang = opt_lang(args)?;
        let depth = opt_u64(args, "depth")?.unwrap_or(DEFAULT_IMPACT_DEPTH);
        if !(1..=MAX_IMPACT_DEPTH).contains(&depth) {
            return Err(format!(
                "`depth` must be an integer from 1 to {MAX_IMPACT_DEPTH}"
            ));
        }
        let max_nodes = opt_u64(args, "max_nodes")?.unwrap_or(DEFAULT_IMPACT_MAX_NODES);
        if !(1..=MAX_IMPACT_MAX_NODES).contains(&max_nodes) {
            return Err(format!(
                "`max_nodes` must be an integer from 1 to {MAX_IMPACT_MAX_NODES}"
            ));
        }
        let verbose = opt_bool(args, "verbose", false)?;
        let budget = token_budget::opt_max_tokens(args)?;
        Ok((
            symbol,
            index,
            lang,
            depth as usize,
            max_nodes as usize,
            verbose,
            budget,
        ))
    })();
    let (symbol, index, lang, depth, max_nodes, verbose, budget) = match validated {
        Ok(v) => v,
        Err(e) => return tool_text(e, true),
    };

    let bare = declared_name(&symbol).to_string();
    let mapping = fetch_mapping(ctx, &index).await;
    let caps = index_capabilities(mapping.as_ref());
    let ast_indices: Vec<IndexCaps> = match caps {
        Some(v) => v.into_iter().filter(|c| c.has_callees).collect(),
        None => vec![IndexCaps {
            name: index.clone(),
            has_callees: true,
            has_name: true,
            has_language: false,
            has_kind: false,
        }],
    };
    let mode = if !ast_indices.is_empty() {
        "ast_callgraph"
    } else {
        "lexical_fallback"
    };

    let mut visited_names: HashSet<String> = HashSet::new();
    visited_names.insert(bare.clone());
    let mut visited_nodes: BTreeSet<(String, u64, String)> = BTreeSet::new();
    let mut frontier: Vec<String> = vec![bare.clone()];
    let mut hops: Vec<(usize, Vec<CallerEntry>)> = Vec::new();
    let mut total_collected = 0usize;
    let mut truncated = false;

    for hop in 1..=depth {
        if frontier.is_empty() || total_collected >= max_nodes {
            break;
        }
        let remaining = max_nodes.saturating_sub(total_collected);
        let (raw_callers, hop_trunc) =
            if mode == "ast_callgraph" {
                match fetch_ast_callers(
                    ctx,
                    &ast_indices,
                    &frontier,
                    lang.as_deref(),
                    remaining + 64,
                )
                .await
                {
                    Ok(v) => v,
                    Err(e) => return e,
                }
            } else {
                let mut merged: BTreeMap<(String, u64, String), CallerEntry> = BTreeMap::new();
                let mut any_trunc = frontier.len() > LEX_MAX_FRONTIER_PER_HOP;
                for sym in frontier.iter().take(LEX_MAX_FRONTIER_PER_HOP) {
                    let (list, trunc) =
                        match fetch_lexical_callers(ctx, &index, mapping.as_ref(), sym, remaining)
                            .await
                        {
                            Ok(v) => v,
                            Err(e) => return e,
                        };
                    any_trunc |= trunc;
                    for c in list {
                        let key = (c.path.clone(), c.line, c.name.clone());
                        merged.entry(key).or_insert(c);
                    }
                }
                (merged.into_values().collect(), any_trunc)
            };
        truncated |= hop_trunc;

        let mut hop_callers: Vec<CallerEntry> = Vec::new();
        let mut next_frontier_set: BTreeSet<String> = BTreeSet::new();
        for c in raw_callers {
            let key = (c.path.clone(), c.line, c.name.clone());
            if !visited_nodes.insert(key) {
                continue;
            }
            if total_collected >= max_nodes {
                truncated = true;
                break;
            }
            if c.name != "<top-level>" && visited_names.insert(c.name.clone()) {
                next_frontier_set.insert(c.name.clone());
            }
            hop_callers.push(c);
            total_collected += 1;
        }
        if !hop_callers.is_empty() {
            hops.push((hop, hop_callers));
        }
        frontier = next_frontier_set.into_iter().collect();
    }

    let affected_files: Vec<String> = hops
        .iter()
        .flat_map(|(_, list)| list.iter().map(|c| c.path.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let text = if verbose {
        let limitations = if mode == "ast_callgraph" {
            CALLERS_AST_LIMITATIONS
        } else {
            CALLERS_LEX_LIMITATIONS
        };
        let build = |hs: &[(usize, Vec<CallerEntry>)], trimmed: usize| {
            let total_impacted: usize = hs.iter().map(|(_, list)| list.len()).sum();
            let mut v = json!({
                "symbol": symbol,
                "bare_name": bare,
                "mode": mode,
                "depth": depth,
                "max_nodes": max_nodes,
                "total_impacted": total_impacted,
                "truncated": truncated,
                "hops": hs.iter().map(|(h, list)| json!({
                    "hop": h,
                    "count": list.len(),
                    "callers": list.iter().map(caller_to_json).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "affected_files": affected_files,
                "limitations": limitations,
            });
            if trimmed > 0 {
                v["budget"] = json!({
                    "trimmed": trimmed,
                    "note": "impacted callers dropped from the deepest hop to fit max_tokens"
                });
            }
            v.to_string()
        };
        let mut trimmed = 0usize;
        let mut out = build(&hops, 0);
        if let Some(max) = budget {
            while token_budget::count_tokens(&out) > max {
                if let Some((_, last_list)) = hops.last_mut() {
                    if last_list.pop().is_some() {
                        trimmed += 1;
                        if last_list.is_empty() {
                            hops.pop();
                        }
                        out = build(&hops, trimmed);
                        continue;
                    }
                }
                break;
            }
        }
        out
    } else {
        let mut trimmed = 0usize;
        let mut out = render_impact_compact(
            &symbol,
            mode,
            depth,
            max_nodes,
            &hops,
            &affected_files,
            truncated,
            0,
        );
        if let Some(max) = budget {
            while token_budget::count_tokens(&out) > max {
                if let Some((_, last_list)) = hops.last_mut() {
                    if last_list.pop().is_some() {
                        trimmed += 1;
                        if last_list.is_empty() {
                            hops.pop();
                        }
                        out = render_impact_compact(
                            &symbol,
                            mode,
                            depth,
                            max_nodes,
                            &hops,
                            &affected_files,
                            truncated,
                            trimmed,
                        );
                        continue;
                    }
                }
                break;
            }
        }
        out
    };

    let hint = crate::search_staleness(ctx, "xerj_impact", args).await;
    crate::apply_staleness(tool_text(text, false), hint)
}

// ── CLI argument parsing for `xerj callers`, `xerj callees`, `xerj impact` ───

pub(crate) struct CliOptions {
    pub args: Value,
    pub url: Option<String>,
    pub auth: Option<String>,
}

pub(crate) fn cli_help(kind: CallgraphCliKind) -> &'static str {
    match kind {
        CallgraphCliKind::Callers => {
            "xerj callers — AST direct callers of a symbol (#1791)\n\n\
             USAGE: xerj callers <symbol> [--prefix P | --index I] [--lang L] [--size N] [--json] [--url URL] [--auth VALUE]\n\n\
             Queries indexed function/method symbol docs whose tree-sitter `callees` field\n\
             contains <symbol>. Falls back to lexical scan on older indices lacking `callees`.\n\
             --json / --verbose prints full structured JSON.\n"
        }
        CallgraphCliKind::Callees => {
            "xerj callees — AST direct outgoing callees of a function/method (#1791)\n\n\
             USAGE: xerj callees <symbol> [--prefix P | --index I] [--lang L] [--size N] [--json] [--url URL] [--auth VALUE]\n\n\
             Looks up definition doc(s) for <symbol> and prints its AST-extracted outgoing\n\
             callees with file:line call sites.\n\
             --json / --verbose prints full structured JSON.\n"
        }
        CallgraphCliKind::Impact => {
            "xerj impact — transitive caller impact analysis (#1791)\n\n\
             USAGE: xerj impact <symbol> [--depth 1..3] [--max-nodes N] [--prefix P | --index I] [--lang L] [--json] [--url URL] [--auth VALUE]\n\n\
             Runs a bounded BFS over callers (default depth=2, max_nodes=100) and lists\n\
             impacted callers by hop plus affected files.\n\
             --json / --verbose prints full structured JSON.\n"
        }
    }
}

pub(crate) fn parse_cli_options(
    kind: CallgraphCliKind,
    args: &[String],
) -> Result<CliOptions, String> {
    let mut symbol: Option<String> = None;
    let mut prefix: Option<String> = None;
    let mut index: Option<String> = None;
    let mut lang: Option<String> = None;
    let mut size: Option<u64> = None;
    let mut depth: Option<u64> = None;
    let mut max_nodes: Option<u64> = None;
    let mut max_tokens: Option<u64> = None;
    let mut verbose = false;
    let mut url: Option<String> = None;
    let mut auth: Option<String> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--prefix" => {
                prefix = Some(
                    it.next()
                        .ok_or_else(|| "--prefix requires a value".to_string())?
                        .clone(),
                );
            }
            "--index" => {
                index = Some(
                    it.next()
                        .ok_or_else(|| "--index requires a value".to_string())?
                        .clone(),
                );
            }
            "--lang" => {
                lang = Some(
                    it.next()
                        .ok_or_else(|| "--lang requires a value".to_string())?
                        .clone(),
                );
            }
            "--size" | "-k" => {
                let raw = it
                    .next()
                    .ok_or_else(|| format!("{arg} requires a positive integer"))?;
                size = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("{arg} requires a positive integer, got `{raw}`"))?,
                );
            }
            "--depth" if kind == CallgraphCliKind::Impact => {
                let raw = it
                    .next()
                    .ok_or_else(|| "--depth requires an integer 1..=3".to_string())?;
                depth = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("--depth requires an integer 1..=3, got `{raw}`"))?,
                );
            }
            "--max-nodes" if kind == CallgraphCliKind::Impact => {
                let raw = it
                    .next()
                    .ok_or_else(|| "--max-nodes requires a positive integer".to_string())?;
                max_nodes = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--max-nodes requires a positive integer, got `{raw}`")
                })?);
            }
            "--max-tokens" => {
                let raw = it
                    .next()
                    .ok_or_else(|| "--max-tokens requires a positive integer".to_string())?;
                max_tokens = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--max-tokens requires a positive integer, got `{raw}`")
                })?);
            }
            "--json" | "--verbose" => verbose = true,
            "--url" => {
                url = Some(
                    it.next()
                        .ok_or_else(|| "--url requires a value".to_string())?
                        .clone(),
                );
            }
            "--auth" => {
                auth = Some(
                    it.next()
                        .ok_or_else(|| "--auth requires a value".to_string())?
                        .clone(),
                );
            }
            xerj_common::feedback::DISABLE_FLAG => {}
            other if other.starts_with('-') => {
                return Err(format!("unknown argument `{other}`; see --help for usage"));
            }
            positional => {
                if symbol.is_some() {
                    return Err(format!(
                        "unexpected extra positional argument `{positional}` (symbol already set)"
                    ));
                }
                symbol = Some(positional.to_string());
            }
        }
    }
    let symbol = symbol.ok_or_else(|| "missing required <symbol>; see --help".to_string())?;
    let mut map = serde_json::Map::new();
    map.insert("symbol".into(), json!(symbol));
    map.insert("verbose".into(), json!(verbose));
    if let Some(p) = prefix {
        map.insert("prefix".into(), json!(p));
    }
    if let Some(i) = index {
        map.insert("index".into(), json!(i));
    }
    if let Some(l) = lang {
        map.insert("lang".into(), json!(l));
    }
    if let Some(s) = size {
        map.insert("size".into(), json!(s));
    }
    if let Some(d) = depth {
        map.insert("depth".into(), json!(d));
    }
    if let Some(m) = max_nodes {
        map.insert("max_nodes".into(), json!(m));
    }
    if let Some(t) = max_tokens {
        map.insert("max_tokens".into(), json!(t));
    }
    Ok(CliOptions {
        args: Value::Object(map),
        url,
        auth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_have_required_symbol_and_honest_limitations() {
        for (spec, name) in [
            (callees_spec(), "xerj_callees"),
            (callers_spec(), "xerj_callers"),
            (impact_spec(), "xerj_impact"),
        ] {
            assert_eq!(spec["name"], name);
            let desc = spec["description"].as_str().unwrap();
            assert!(desc.contains("dynamic dispatch"), "{name}: {desc}");
            assert_eq!(spec["inputSchema"]["required"], json!(["symbol"]));
            assert!(
                spec["inputSchema"]["properties"]["verbose"].is_object(),
                "{name} must expose verbose"
            );
            assert!(
                spec["inputSchema"]["properties"]["max_tokens"].is_object(),
                "{name} must expose max_tokens"
            );
        }
    }

    #[test]
    fn index_capabilities_detects_callees_mapping() {
        let mapping = json!({
            "new-code": { "mappings": { "properties": {
                "name": {"type": "keyword"},
                "callees": {"type": "keyword"},
                "language": {"type": "keyword"},
                "kind": {"type": "keyword"}
            }}},
            "old-code": { "mappings": { "properties": {
                "name": {"type": "keyword"},
                "body": {"type": "text"}
            }}}
        });
        let caps = index_capabilities(Some(&mapping)).unwrap();
        assert_eq!(caps.len(), 2);
        let new_c = caps.iter().find(|c| c.name == "new-code").unwrap();
        assert!(new_c.has_callees && new_c.has_name && new_c.has_language && new_c.has_kind);
        let old_c = caps.iter().find(|c| c.name == "old-code").unwrap();
        assert!(!old_c.has_callees && old_c.has_name && !old_c.has_language);
    }

    #[test]
    fn compact_renderers_include_mode_and_locations() {
        let defs = vec![CalleeDef {
            name: "run".into(),
            kind: "function".into(),
            path: "src/lib.rs".into(),
            line: 10,
            end_line: Some(20),
            language: Some("rust".into()),
            callees: vec!["helper".into()],
            call_sites: vec![CallSiteEntry {
                callee: "helper".into(),
                line: 15,
            }],
        }];
        let txt = render_callees_compact("run", "ast_callgraph", &defs, 0);
        assert!(txt.contains("mode=ast_callgraph"));
        assert!(txt.contains("src/lib.rs:15"));
        assert!(txt.to_ascii_lowercase().contains("dynamic dispatch"));

        let callers = vec![CallerEntry {
            name: "main".into(),
            kind: "function".into(),
            path: "src/main.rs".into(),
            line: 1,
            end_line: Some(12),
            language: Some("rust".into()),
            call_lines: vec![5, 9],
            via: vec!["run".into()],
        }];
        let ctxt = render_callers_compact("run", "ast_callgraph", &callers, 1, 1, false, 0);
        assert!(ctxt.contains("src/main.rs:1 function main (calls at :5, :9)"));

        let itxt = render_impact_compact(
            "leaf",
            "ast_callgraph",
            2,
            100,
            &[(1, callers)],
            &["src/main.rs".into()],
            false,
            0,
        );
        assert!(itxt.contains("hop 1 (1 callers):"));
        assert!(itxt.contains("affected_files (1):"));
        assert!(itxt.contains("src/main.rs"));
    }

    #[test]
    fn cli_parser_handles_flags_and_rejects_bad_usage() {
        let parsed = parse_cli_options(
            CallgraphCliKind::Impact,
            &[
                "foo".into(),
                "--depth".into(),
                "3".into(),
                "--max-nodes".into(),
                "40".into(),
                "--prefix".into(),
                "proj".into(),
                "--json".into(),
            ],
        )
        .unwrap();
        assert_eq!(parsed.args["symbol"], "foo");
        assert_eq!(parsed.args["depth"], 3);
        assert_eq!(parsed.args["max_nodes"], 40);
        assert_eq!(parsed.args["prefix"], "proj");
        assert_eq!(parsed.args["verbose"], true);

        assert!(parse_cli_options(CallgraphCliKind::Callers, &[]).is_err());
        assert!(parse_cli_options(
            CallgraphCliKind::Callers,
            &["foo".into(), "--depth".into(), "2".into()]
        )
        .is_err());
    }
}
