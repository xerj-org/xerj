//! `xerj def "<symbol>"` — go-to-definition over a XERJ index.
//!
//! `xerj search` answers "find me something relevant"; this answers the
//! sharper question an agent doing reference coding actually has most of the
//! time: "where is this symbol DEFINED, and what is its signature?". It leans
//! on the per-symbol documents a code autoindex writes (issue #500 —
//! `name`/`kind`/`line`/`code`, with `name` mapped as a keyword), so an exact
//! identifier is a `term` hit at the top, and falls back to the file-level
//! `defs` text for indexes built before symbol docs existed. Output is one
//! `path:line` plus the declaration per hit — the measured shape that lets an
//! agent act in one call instead of re-searching (~570 output tokens vs a
//! whole-file dump).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::esclient::Es;
use crate::search::{
    corpus_snapshot, empty_lookup_report, field_lookup_ok, hit_location, is_identifier,
    mapped_property_names, numeric_property_names, parse_count_arg, passage_text,
    query_failure_message, weighted_query_fields,
};
use serde_json::{json, Value};
use xerj_common::xccode::render::{
    leane_weak_path_line, render_answer, render_folder_contexts, AnswerFormat, AnswerHit,
    AnswerOpts,
};

const USAGE: &str = "\
xerj def — find where a symbol is defined (go-to-definition, no scripts)
Default ranking is lexical: it matches the words you typed, and it is not a neural reading of the code.

USAGE:
    xerj def [OPTIONS] \"<symbol or capability>\"

OPTIONS:
    --url <U>       node endpoint (default $XERJ_URL or http://localhost:9200)
    --prefix <P>    one index prefix to search (default \"ax\" — what `xerj autoindex` writes);
                    no comma lists
    --api-key <K>   Authorization (or $XERJ_API_KEY; --insecure nodes need none)
    -k <N>          number of definitions to return (default 5)
    --kind <KIND>   filter by symbol kind (function, class, method, ...)
    --lang <LANG>   filter by language (python, rust, typescript, ...)
    --json          print the raw response instead of formatted definitions
    --leant-passage LeanT wire with 1-space verbatim declarations (default;
                    spec: https://leant.org/spec, tools/xerj-code/LEANT.md;
                    legacy alias: --leane-passage)
    --leant         LeanT locator lines only (`ok <path:line> : <kind>`, no body;
                    legacy alias: --leane)
    --text, --prose legacy box-drawing prose output (`─── path:line`)
    --meatl         one MEATL line per definition instead of declarations:
                    @ok f=<path:line> kind=<kind> (grammar: tools/xerj-code/MEATL.md)
    --meatl-passage the same lines with the declaration in p=\"...\"
    --brief         one line per definition (path:line kind text), the index's
                    ranking plus declaration lines of that exact name on disk

EXAMPLE:
    xerj def IOSIntfLine                       # exact identifier -> its declaration
    xerj def \"euler angles to rotation matrix\"  # plain words also resolve the definer

SEE ALSO:
    xerj search \"<plain words>\"    ranked passages when you don't know the name
";

/// How much of a declaration `xerj def` prints. `xerj search --full`
/// defaults to the same 600 characters. Two lines hid a constant that
/// sat further down a real signature.
const DECLARATION_PREVIEW_CHARS: usize = 600;

/// The declaration an agent can act on: later short lines stay, and a
/// passage longer than [`DECLARATION_PREVIEW_CHARS`] stops. The first
/// line is always kept, cut with an ellipsis when that line alone is
/// over the budget.
pub(crate) fn declaration_preview(text: &str) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    for (i, line) in text.lines().enumerate() {
        let line_chars = line.chars().count();
        let extra = line_chars + usize::from(i > 0);
        if i > 0 && chars + extra > DECLARATION_PREVIEW_CHARS {
            break;
        }
        if i > 0 {
            out.push('\n');
        }
        if i == 0 && line_chars > DECLARATION_PREVIEW_CHARS {
            out.extend(line.chars().take(DECLARATION_PREVIEW_CHARS));
            out.push('…');
            break;
        }
        out.push_str(line);
        chars += extra;
    }
    out
}

/// Historical `xerj def` multi_match weights. Order is part of the
/// code-corpus query.
const DEF_MM_FIELDS: &[(&str, &str)] = &[
    ("name", "name^4"),
    ("defs", "defs^3"),
    ("code", "code^2"),
    ("title", "title"),
];

/// Joined into the recall floor only when the target maps no `name` /
/// `code` / `defs` (#1601). `body` is not in the code-shaped list above.
const DEF_PROSE_EXTRA_FIELDS: &[&str] = &["body", "text", "impl", "message"];

/// Symbol kinds that are the definition a `xerj def` caller wants when
/// several hits share the name. A type alias and a `mod` line are not in
/// this list.
const PREFERRED_KINDS: &[&str] = &[
    "struct",
    "class",
    "function",
    "method",
    "enum",
    "trait",
    "interface",
    "impl",
    "protocol",
];

/// `ax_path` globs for tests, examples, fuzz targets, and benches. `*`
/// matches across `/` (the engine's wildcard is "zero or more chars").
const DEMOTED_PATH_GLOBS: &[&str] = &[
    "tests/*",
    "*/tests/*",
    "test/*",
    "*/test/*",
    "examples/*",
    "*/examples/*",
    "example/*",
    "*/example/*",
    "fuzz/*",
    "*/fuzz/*",
    "fuzz_targets/*",
    "*/fuzz_targets/*",
    "benches/*",
    "*/benches/*",
    "bench/*",
    "*/bench/*",
    // Test files named by convention rather than by directory (rc.106 rank
    // eval: `xerj-autoindex/src/incremental_reconcile_http_tests.rs` and
    // `failure_resume_http_tests.rs` ranked 1 and 2 above `esclient.rs` for
    // "bulk too many actions per request limit folder indexer split retry").
    // Rust `#[cfg(test)] mod tests;` files, Go `_test.go`, pytest modules.
    "*_tests.rs",
    "*_test.rs",
    "tests.rs",
    "*/tests.rs",
    "*_test.go",
    "test_*.py",
    "*/test_*.py",
    "*_test.py",
];

/// Fields `xerj def` may name. A numeric mapping of one of these on any
/// index drops it from the wildcard (#1284), including `term` / `match_phrase`
/// and the kind/`pub` ranking weights.
const DEF_LOOKUP_FIELDS: &[&str] = &[
    "name", "defs", "code", "title", "body", "text", "impl", "message", "kind", "language",
];

/// True only when a mapping was actually read and names `field`. `None` and
/// an empty set stay on the historical query (`field_mapped` treats both as
/// "assume the code fields"), so a new clause that is not in that historical
/// shape must use this and not [`field_lookup_ok`].
fn explicitly_mapped(mapped: Option<&BTreeSet<String>>, field: &str) -> bool {
    mapped.is_some_and(|set| set.contains(field))
}

/// The `xerj def` query body: definition-first ranking over the per-symbol
/// docs, narrowed by the optional `--kind` / `--lang` filters.
///
/// `mapped` is the union of property names under the prefix. `None` keeps
/// the historical code-shaped clauses. A read mapping drops every lookup
/// clause whose field no index maps, including `--kind` / `--lang` — those
/// `term` filters 400 a strict index the same way `name` does (#1601).
fn def_query(
    query: &str,
    kind: Option<&str>,
    lang: Option<&str>,
    k: usize,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
) -> Value {
    let built = build_def_query(query, kind, lang, k, mapped, numeric);
    let empty = built
        .pointer("/query/bool/should")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    // A numeric field must stay dropped. Restoring the historical query
    // would name it again. `minimum_should_match: 1` with an empty `should`
    // matches nothing, which is the safe result.
    let numeric_lookup =
        numeric.is_some_and(|set| DEF_LOOKUP_FIELDS.iter().any(|name| set.contains(*name)));
    if empty && !numeric_lookup {
        return build_def_query(query, kind, lang, k, None, None);
    }
    built
}

/// Build the CLI/MCP definition query, including the wider local-rerank window.
/// An unreadable mapping keeps the historical code query; numeric fields on
/// any index in the scope are excluded from text lookups and filters.
pub fn definition_query(
    query: &str,
    kind: Option<&str>,
    lang: Option<&str>,
    k: usize,
    mapping: Option<&Value>,
) -> Value {
    let mapped = mapping.and_then(mapped_property_names);
    let numeric = mapped.as_ref().and(mapping.map(numeric_property_names));
    let mut body = def_query(
        query,
        kind,
        lang,
        def_collect_size(k),
        mapped.as_ref(),
        numeric.as_ref(),
    );
    // A dataset analyzed as code splits the identifier; the recall legs must
    // still match it whole, or `TopDocs` lists every `top`/`doc` symbol.
    if let Some(mapping) = mapping.filter(|m| xerj_common::code_query::mapping_holds_code_text(m)) {
        xerj_common::code_query::require_whole_identifier(
            &mut body,
            query,
            xerj_common::code_query::whole_identifier(mapping).as_ref(),
        );
    }
    body
}

/// Rank the fetched window, keep the best hit per location, and return `k`
/// definitions. Only `hits.hits` is replaced: totals still describe engine
/// matches before deduplication, just as in `xerj def --json`.
pub fn finalize_definition_response(response: &mut Value, query: &str, k: usize) -> Vec<Value> {
    let mut hits = response
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rerank_def_hits(&mut hits, query);
    let mut hits = unique_locations(hits);
    // Drop redundant file-level `defs`-outline hits for any file that already
    // has a concrete symbol-doc hit (`_source.name` + `_source.code`), so
    // `xerj def` shows the symbol declaration rather than dumping unrelated
    // sibling names from the same file's outline.
    let symbol_files: BTreeSet<String> = hits
        .iter()
        .filter(|h| {
            let src = h.get("_source").unwrap_or(&Value::Null);
            src.get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                && src
                    .get("code")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
        })
        .map(|h| source_path_for_demotion(h.get("_source").unwrap_or(&Value::Null)).to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if !symbol_files.is_empty() {
        hits.retain(|h| {
            let src = h.get("_source").unwrap_or(&Value::Null);
            let is_symbol = src
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || src
                    .get("code")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
            if is_symbol {
                return true;
            }
            let path = source_path_for_demotion(src);
            !symbol_files.contains(path)
        });
    }
    demote_literal_references(&mut hits, query);
    hits.truncate(k);
    if let Some(slot) = response.pointer_mut("/hits/hits") {
        *slot = Value::Array(hits.clone());
    }
    hits
}

fn build_def_query(
    query: &str,
    kind: Option<&str>,
    lang: Option<&str>,
    k: usize,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
) -> Value {
    // Definition-first ranking, measured at 94% correct-file-at-rank-1 on an
    // 80-task cross-file benchmark (vs 38% for body-text search):
    //   - `term name`: the whole query IS the identifier — keyword-exact on
    //     the per-symbol docs, the strongest signal, boost 12.
    //   - `match_phrase defs`: the file-level definition list; also carries
    //     pre-#500 indexes that have no symbol docs, boost 8.
    //   - `multi_match`: recall floor so plain-words queries ("euler angles to
    //     rotation matrix") still surface the definer via `defs`/`code` text.
    let mut should = Vec::new();
    if field_lookup_ok(mapped, numeric, "name") {
        should.push(json!({ "term": { "name": { "value": query, "boost": 12 } } }));
    }
    if field_lookup_ok(mapped, numeric, "defs") {
        should.push(json!({ "match_phrase": { "defs": { "query": query, "boost": 8 } } }));
    }
    let mut fields = weighted_query_fields(
        DEF_MM_FIELDS,
        DEF_PROSE_EXTRA_FIELDS,
        mapped,
        numeric,
        false,
    );
    // A phrase ("flush the tree to disk") lives in the symbol body (`impl`),
    // not in the declaration. Only when the read mapping actually has `impl`
    // and no index maps it as numeric: the historical code query
    // (mapped = None) does not name that field, and a numeric `impl` would
    // fail the wildcard the same way a numeric `name` does.
    if !is_identifier(query)
        && explicitly_mapped(mapped, "impl")
        && !numeric.is_some_and(|set| set.contains("impl"))
        && !fields.iter().any(|f| f.split('^').next() == Some("impl"))
    {
        fields.push("impl^2".to_string());
    }
    if !fields.is_empty() {
        should.push(json!({ "multi_match": {
            "query": query,
            "fields": fields,
            "type": "most_fields"
        }}));
    }
    // Same coverage clauses as `xerj search` (#2327). An identifier does not
    // grow them: `coverage_match_clauses` is empty below three tokens, so
    // `xerj def Token` stays an exact `name` lookup.
    should.extend(xerj_common::code_query::coverage_match_clauses(
        query, &fields,
    ));
    if is_identifier(query) && field_lookup_ok(mapped, numeric, "code") {
        // `code` holds the declaration text; a phrase hit there ("def <name>(",
        // "class <name>:") is a definition even when `name` casing differs.
        should.push(json!({ "match_phrase": { "code": { "query": query, "boost": 4 } } }));
    }
    if is_identifier(query) && query.len() >= 4 && field_lookup_ok(mapped, numeric, "name") {
        // Partial-identifier fallback (below exact `term` boost 12): lets
        // `ResponseCache` find `ResponseCacheConfig`, `cache_watermark` find
        // `enforce_cache_watermark`, `replaceLiveDocument` find
        // `replaceLiveDocumentHtml`, and `update_doc_content` find
        // `brain_update_doc_content`.
        should.push(json!({
            "wildcard": {
                "name": {
                    "value": format!("*{query}*"),
                    "case_insensitive": true,
                    "boost": 5.0
                }
            }
        }));
    }
    let mut filter = Vec::new();
    if let Some(kd) = kind {
        if field_lookup_ok(mapped, numeric, "kind") {
            filter.push(json!({ "term": { "kind": kd } }));
        }
    }
    if let Some(lg) = lang {
        if field_lookup_ok(mapped, numeric, "language") {
            filter.push(json!({ "term": { "language": lg } }));
        }
    }
    // A filter clause makes every `should` optional, so without this a
    // `--kind`/`--lang` filter alone matches: a name defined nowhere came
    // back as every definition of that kind instead of "no definition".
    // Kind and `pub` weights are applied in [`rerank_def_hits`] on the
    // returned page. They used to be a `function_score` filter. On the tokio
    // index (12,107 docs) that wrapper took 422ms of engine time against 6ms
    // for this bool; a `wildcard` on `ax_path` and a `match` on `code` inside
    // the function are what made the scan leave the bounded top-k path.
    json!({
        "size": k,
        "query": {
            "bool": {
                "should": should,
                "filter": filter,
                "minimum_should_match": 1
            }
        },
        "_source": ["ax_path", "path", "line", "start_line", "kind", "language", "name", "code", "page", "cell"],
        "fields": ["_passage"]
    })
}

/// How many hits to fetch before the local rerank. The printed page is `k`.
/// The extra window is what lets a `pub struct` just outside the top `k`
/// outrank a higher-BM25 test double. Capped so `-k 1000` does not pull
/// every match.
pub(crate) fn def_collect_size(k: usize) -> usize {
    const WINDOW: usize = 40;
    const CAP: usize = 200;
    k.saturating_add(WINDOW).min(k.max(CAP))
}

/// `*` is zero or more characters, including `/` — the same reading the
/// engine's `wildcard` query uses for [`DEMOTED_PATH_GLOBS`].
fn glob_match(pattern: &str, text: &str) -> bool {
    fn rec(pattern: &[u8], text: &[u8]) -> bool {
        let mut i = 0;
        let mut j = 0;
        while i < pattern.len() {
            if pattern[i] == b'*' {
                while i < pattern.len() && pattern[i] == b'*' {
                    i += 1;
                }
                if i == pattern.len() {
                    return true;
                }
                while j <= text.len() {
                    if rec(&pattern[i..], &text[j..]) {
                        return true;
                    }
                    if j == text.len() {
                        return false;
                    }
                    j += 1;
                }
                return false;
            }
            if j >= text.len() || pattern[i] != text[j] {
                return false;
            }
            i += 1;
            j += 1;
        }
        j == text.len()
    }
    rec(pattern.as_bytes(), text.as_bytes())
}

/// True when `path` is a test, example, fuzz target, or bench
/// (`tests/…`, `examples/…`, `fuzz/…`, `benches/…`, at any directory depth).
///
/// `xerj def` withholds the preferred-kind bonus on these paths.
/// Plain-word `xerj search` and the plain-string `xerj_search` tool apply
/// [`penalize_demoted_paths`] with the same predicate (#2122) — one set of
/// path rules, not a second copy. `*` matches across `/`.
pub fn path_is_demoted(path: &str) -> bool {
    DEMOTED_PATH_GLOBS.iter().any(|glob| glob_match(glob, path))
}

/// Share of its BM25 `_score` a demoted path keeps.
///
/// Halving puts a test file that only barely outscored the implementation
/// behind it, and leaves a test file that scored more than twice as high —
/// the query is about that test — in front. The hit is never removed.
pub const DEMOTED_PATH_SCORE_FACTOR: f64 = 0.5;

fn source_path_for_demotion(src: &Value) -> &str {
    src.get("ax_path")
        .or_else(|| src.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Ranking penalty for plain-word search over a code index (#2122).
///
/// Demoted paths keep [`DEMOTED_PATH_SCORE_FACTOR`] of their `_score`, then
/// the slice is stable-sorted by that score. This is not a filter: a page
/// that is only tests is unchanged in order, and a test that still leads
/// after the penalty stays first. Paths the predicate does not match,
/// including `*.test.ts` and `fixtures/`, are left alone. Hits with no
/// numeric `_score` are not given one.
pub fn penalize_demoted_paths(hits: &mut [Value]) {
    penalize_demoted_paths_for_query(hits, "");
}

/// Query-aware version of [`penalize_demoted_paths`]: preserves `benches/*`
/// and `bench/*` scores when the query explicitly asks for benchmarks, and
/// `examples/*` when the query explicitly asks for examples.
pub fn penalize_demoted_paths_for_query(hits: &mut [Value], query: &str) {
    let q_low = query.to_ascii_lowercase();
    let wants_bench = q_low
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| matches!(w, "bench" | "benches" | "benchmark" | "benchmarks"));
    let wants_example = q_low
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| matches!(w, "example" | "examples"));
    let mut adjusted: Vec<(f64, Option<f64>)> = Vec::with_capacity(hits.len());
    let mut any = false;
    for hit in hits.iter() {
        let src = hit.get("_source").unwrap_or(&Value::Null);
        let path = source_path_for_demotion(src);
        let is_bench = path.starts_with("benches/")
            || path.starts_with("bench/")
            || path.contains("/benches/")
            || path.contains("/bench/");
        let is_example = path.starts_with("examples/")
            || path.starts_with("example/")
            || path.contains("/examples/")
            || path.contains("/example/");
        let demoted =
            path_is_demoted(path) && !(wants_bench && is_bench) && !(wants_example && is_example);
        let base = hit.get("_score").and_then(Value::as_f64);
        let (sort_score, rewrite) = match base {
            Some(base) if demoted => {
                let penalized = base * DEMOTED_PATH_SCORE_FACTOR;
                (penalized, Some(penalized))
            }
            Some(base) => (base, None),
            None => (0.0, None),
        };
        any |= demoted;
        adjusted.push((sort_score, rewrite));
    }
    if !any {
        return;
    }
    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_by(|&a, &b| {
        adjusted[b]
            .0
            .partial_cmp(&adjusted[a].0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    let original = hits.to_vec();
    for (place, old) in order.into_iter().enumerate() {
        let mut hit = original[old].clone();
        if let Some(score) = adjusted[old].1 {
            if let Some(obj) = hit.as_object_mut() {
                obj.insert("_score".into(), json!(score));
            }
        }
        hits[place] = hit;
    }
}

/// The old `function_score` filter matched the tokens `pub`, `public`, and
/// `export` on `code`. Split on non-letters so `publication` does not count
/// and `pub(crate)` does.
fn declaration_is_public(code: &str) -> bool {
    code.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| matches!(word, "pub" | "public" | "export"))
}

/// Add the kind and visibility weights to hits the bool query already
/// returned, then sort. A preferred kind scores +20 unless the path is a
/// test, example, fuzz target, or bench. A public declaration scores +5.
/// Ties keep the engine order.
pub(crate) fn rerank_def_hits(hits: &mut [Value], query: &str) {
    const KIND_WEIGHT: f64 = 20.0;
    const PUB_WEIGHT: f64 = 5.0;
    let adjusted: Vec<f64> = hits
        .iter()
        .map(|hit| {
            let base = hit.get("_score").and_then(Value::as_f64).unwrap_or(0.0);
            let src = hit.get("_source").unwrap_or(&Value::Null);
            let mut bonus = 0.0;
            let kind = src.get("kind").and_then(Value::as_str).unwrap_or("");
            if PREFERRED_KINDS.contains(&kind) && !path_is_demoted(source_path_for_demotion(src)) {
                bonus += KIND_WEIGHT;
            }
            if src
                .get("code")
                .and_then(Value::as_str)
                .is_some_and(declaration_is_public)
            {
                bonus += PUB_WEIGHT;
            }
            base + bonus
        })
        .collect();
    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_by(|&a, &b| {
        adjusted[b]
            .partial_cmp(&adjusted[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    let original = hits.to_vec();
    for (place, old) in order.into_iter().enumerate() {
        let mut hit = original[old].clone();
        if let Some(obj) = hit.as_object_mut() {
            obj.insert("_score".into(), json!(adjusted[old]));
        }
        hits[place] = hit;
    }
    // After the kind/visibility sort, so a +20 preferred kind cannot put a
    // one-word type back above a definition that covers the question (#2327).
    xerj_common::xccode::render::demote_sparse_definitions(hits, query);
}

/// True when `text` names `name` (as a whole identifier) at least once and
/// every such occurrence sits inside a quoted string or a `[...]` list.
///
/// Quotes are `"`, `` ` `` and, unless `apostrophe_quotes` is false (Rust
/// and OCaml use `'` for lifetimes and type variables), `'`. A quote counts
/// only when it closes on the same line (backslash escapes honoured), so a
/// stray apostrophe opens nothing. Bracket depth carries across lines, so a
/// list that spans lines is one list. Comments are not parsed: a name in a
/// comment counts as an occurrence outside a literal, which keeps the hit a
/// declaration.
fn only_in_literals(text: &str, name: &str, apostrophe_quotes: bool) -> bool {
    if name.is_empty() {
        return false;
    }
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    // The quote at `open` has a matching close later on the same line.
    let closes = |bytes: &[u8], open: usize| {
        let q = bytes[open];
        let mut j = open + 1;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => j += 2,
                b if b == q => return true,
                _ => j += 1,
            }
        }
        false
    };
    let needle = name.as_bytes();
    let mut depth = 0usize;
    let mut seen = false;
    for line in text.lines() {
        let bytes = line.as_bytes();
        let mut quote: Option<u8> = None;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            } else {
                match b {
                    b'"' | b'`' if closes(bytes, i) => quote = Some(b),
                    b'\'' if apostrophe_quotes && closes(bytes, i) => quote = Some(b),
                    b'[' => depth += 1,
                    b']' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            if bytes[i..].starts_with(needle)
                && (i == 0 || !word(bytes[i - 1]))
                && bytes.get(i + needle.len()).is_none_or(|&n| !word(n))
            {
                seen = true;
                if quote.is_none() && depth == 0 {
                    return false;
                }
                i += needle.len();
                continue;
            }
            i += 1;
        }
    }
    seen
}

/// #3270: a hit that is not a declaration of `query` and names it only
/// inside a string or a list (a helper script's `LABELS = ["foo", ...]`)
/// is a reference. References keep their order but sort after every other
/// hit, and carry `reference: true`. Only an identifier query is checked;
/// a plain-words query has no single name to look for.
pub(crate) fn demote_literal_references(hits: &mut Vec<Value>, query: &str) {
    let name = query.trim();
    if !is_identifier(name) {
        return;
    }
    let mut declarations = Vec::with_capacity(hits.len());
    let mut references = Vec::new();
    for mut hit in hits.drain(..) {
        let src = hit.get("_source").unwrap_or(&Value::Null);
        let declares = src.get("name").and_then(Value::as_str) == Some(name);
        let text = src
            .get("code")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| passage_text(&hit));
        let apostrophes = !matches!(
            src.get("language").and_then(Value::as_str),
            Some("rust" | "ocaml" | "ocaml_interface")
        );
        let reference = !declares && text.is_some_and(|t| only_in_literals(&t, name, apostrophes));
        if reference {
            if let Some(obj) = hit.as_object_mut() {
                obj.insert("reference".into(), Value::Bool(true));
            }
            references.push(hit);
        } else {
            declarations.push(hit);
        }
    }
    declarations.extend(references);
    *hits = declarations;
}

/// What the freshness pass (#3268) or the reference check (#3270) said
/// about a hit. Printed after its kind in the bracketed tag.
fn hit_notes(hit: &Value) -> Vec<String> {
    let mut tags = Vec::new();
    if hit.get("reanchored") == Some(&Value::Bool(true)) {
        match hit.get("indexed_line").and_then(Value::as_u64) {
            Some(old) => tags.push(format!("reanchored, indexed at line {old}")),
            None => tags.push("reanchored".into()),
        }
    }
    if hit.get("unindexed") == Some(&Value::Bool(true)) {
        tags.push("unindexed: in the file on disk, not in the index yet".into());
    }
    if hit.get("reference") == Some(&Value::Bool(true)) {
        tags.push("reference: named inside a string or list, not declared".into());
    }
    tags
}

/// Lines on either side of an indexed line checked during local disk
/// verification (#3818).
const DISK_VERIFY_NEAR_WINDOW: usize = 16;

/// Outcome of verifying `xerj def` hits against local files on disk (#3818).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DiskVerifyResult {
    /// Repo-relative (or local) paths whose indexed definition is missing or
    /// drifted on disk, deduplicated in hit order.
    pub stale_paths: Vec<String>,
    /// Number of stale hits removed so they are not served as fresh.
    pub dropped: usize,
    /// First stale hit's `(root, rel_path, change)` used to synthesize a
    /// [`crate::staleness::StalenessHint`] when the mtime walk stayed silent
    /// inside `MTIME_GRACE`.
    pub first_stale: Option<(String, String, &'static str)>,
}

impl DiskVerifyResult {
    pub fn is_stale(&self) -> bool {
        !self.stale_paths.is_empty()
    }
}

fn has_word_match(line: &str, name: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        crate::freshness::has_word(line, name)
    } else {
        crate::freshness::has_word(&line.to_ascii_lowercase(), &name.to_ascii_lowercase())
    }
}

fn lines_contain_word(
    lines: &[&str],
    start_1based: usize,
    end_1based: usize,
    name: &str,
    case_sensitive: bool,
) -> bool {
    if lines.is_empty() || start_1based > end_1based {
        return false;
    }
    let lo = start_1based.saturating_sub(1).min(lines.len());
    let hi = end_1based.min(lines.len());
    lines[lo..hi]
        .iter()
        .any(|l| has_word_match(l, name, case_sensitive))
}

fn ext_of_path(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn resolve_local_hit_path(
    hit: &Value,
    roots: &BTreeMap<String, String>,
    fallback_root: Option<&str>,
) -> Option<(PathBuf, String, String)> {
    let src = hit.get("_source")?;
    let raw = src
        .get("ax_path")
        .or_else(|| src.get("path"))
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let index = hit.get("_index").and_then(Value::as_str).unwrap_or("");
    let root = crate::staleness::root_of_index(roots, index)
        .or_else(|| {
            (roots.len() == 1 && index.is_empty()).then(|| roots.values().next().unwrap().as_str())
        })
        .or_else(|| fallback_root.filter(|r| !r.trim().is_empty()));

    if let Some(root_str) = root {
        let root_path = Path::new(root_str);
        if !root_path.is_dir() {
            return None;
        }
        let rel = crate::staleness::safe_rel(raw)?;
        return Some((root_path.join(rel), rel.to_string(), root_str.to_string()));
    }

    let candidate = Path::new(raw);
    if candidate.is_absolute() && candidate.parent().is_some_and(Path::is_dir) {
        let root_str = candidate
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        return Some((candidate.to_path_buf(), raw.to_string(), root_str));
    }
    None
}

enum HitDiskStatus {
    Intact,
    Stale {
        drop: bool,
        change: &'static str,
        display_path: String,
        root: String,
    },
}

fn verify_single_hit_on_disk(
    hit: &Value,
    query: &str,
    roots: &BTreeMap<String, String>,
    fallback_root: Option<&str>,
) -> HitDiskStatus {
    let Some((local_path, display_path, root)) = resolve_local_hit_path(hit, roots, fallback_root)
    else {
        return HitDiskStatus::Intact;
    };
    let meta = match fs::metadata(&local_path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return HitDiskStatus::Stale {
                drop: true,
                change: "deleted",
                display_path,
                root,
            };
        }
        Err(_) => return HitDiskStatus::Intact,
    };
    if !meta.is_file() || meta.len() > crate::extract::code::CODE_CAP {
        return HitDiskStatus::Intact;
    }
    let Some(text) = crate::freshness::read_capped(&local_path, crate::extract::code::CODE_CAP)
    else {
        return HitDiskStatus::Intact;
    };

    let src = hit.get("_source").unwrap_or(&Value::Null);
    let hit_name = src
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let query_ident = {
        let q = query.trim();
        is_identifier(q).then_some(q)
    };
    let (sym, exact_case) = match (hit_name, query_ident) {
        (Some(name), _) => (name, true),
        (None, Some(q)) => (q, false),
        (None, None) => return HitDiskStatus::Intact,
    };
    let indexed_line = src
        .get("line")
        .or_else(|| src.get("start_line"))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .filter(|&n| n >= 1);
    let code = src.get("code").and_then(Value::as_str).unwrap_or("");
    let lines: Vec<&str> = text.lines().collect();

    // Fast path: signature line still sits verbatim at/near the indexed line
    // -> zero extractor work and zero full-file scan.
    if let Some(line_no) = indexed_line {
        if let Some(sig) = crate::freshness::signature_line(code, sym) {
            let lo = line_no.saturating_sub(3).min(lines.len());
            let hi = (line_no + 2).min(lines.len());
            if lines[lo..hi].iter().any(|l| same_declaration(l, sig, sym)) {
                return HitDiskStatus::Intact;
            }
        } else if hit_name.is_none()
            && lines_contain_word(
                &lines,
                line_no.saturating_sub(DISK_VERIFY_NEAR_WINDOW).max(1),
                line_no.saturating_add(DISK_VERIFY_NEAR_WINDOW),
                sym,
                exact_case,
            )
        {
            return HitDiskStatus::Intact;
        }
    }

    // Slow path (only when the indexed line changed on disk):
    // 1. If the symbol does not appear anywhere in the file, it was removed.
    if !lines.iter().any(|l| has_word_match(l, sym, exact_case)) {
        return HitDiskStatus::Stale {
            drop: true,
            change: "newer",
            display_path,
            root,
        };
    }

    // 2. If the query itself was a distinct identifier that used to appear in
    //    `code` (e.g. a string-list reference hit) and is now gone from the
    //    file, flag stale.
    if let (Some(name), Some(q)) = (hit_name, query_ident) {
        if name != q
            && has_word_match(code, q, false)
            && !lines.iter().any(|l| has_word_match(l, q, false))
        {
            return HitDiskStatus::Stale {
                drop: true,
                change: "newer",
                display_path,
                root,
            };
        }
    }

    // 3. For indexed symbol docs in a language the extractor understands,
    //    confirm a definition of `sym` still exists (so a surviving call site
    //    does not mask a removed function!).
    if hit_name.is_some() {
        let ext = ext_of_path(&display_path);
        if let Some(lang) = crate::extract::code::language_for(&ext, &text) {
            let defs = crate::extract::code::definitions(&display_path, lang, &text);
            let matching: Vec<_> = defs.iter().filter(|d| d.symbol == sym).collect();
            if matching.is_empty() {
                return HitDiskStatus::Stale {
                    drop: true,
                    change: "newer",
                    display_path,
                    root,
                };
            }
            if let Some(line_no) = indexed_line {
                let nearest = matching
                    .iter()
                    .map(|d| (d.line as usize).abs_diff(line_no))
                    .min()
                    .unwrap_or(0);
                if nearest > DISK_VERIFY_NEAR_WINDOW {
                    return HitDiskStatus::Stale {
                        drop: false,
                        change: "newer",
                        display_path,
                        root,
                    };
                }
            }
            return HitDiskStatus::Intact;
        }
    }

    // 4. Fallback for file-level hits or unsupported extensions: symbol must
    //    still appear near the indexed line when a line is known.
    if let Some(line_no) = indexed_line {
        let near = lines_contain_word(
            &lines,
            line_no.saturating_sub(DISK_VERIFY_NEAR_WINDOW).max(1),
            line_no.saturating_add(DISK_VERIFY_NEAR_WINDOW),
            sym,
            exact_case,
        );
        if !near {
            return HitDiskStatus::Stale {
                drop: true,
                change: "newer",
                display_path,
                root,
            };
        }
    }
    HitDiskStatus::Intact
}

/// Whether the disk line still holds the declaration `sig` of `sym`: the same
/// text, or the same text up to and including the name. The index stores a
/// signature without its body brace and joins one that spans lines, so
/// equality alone sent almost every function to the extractor, which compiles
/// a whole grammar (~130 ms of CPU for each `xerj def`). A name with no
/// keyword before it (`foo() {` in a class) could also be a call, so that
/// needs the full text.
fn same_declaration(line: &str, sig: &str, sym: &str) -> bool {
    let line = line.trim();
    if line == sig {
        return true;
    }
    let continues = |head: &str| {
        line.strip_prefix(head)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    };
    match sig.find(sym) {
        Some(at) if !sig[..at].trim().is_empty() => continues(&sig[..at + sym.len()]),
        _ => false,
    }
}

/// Verify local-file definition hits against current files on disk (#3818).
///
/// Catches edits and deletions made within `staleness::MTIME_GRACE` (2s) so
/// `xerj def` never silently returns a removed definition as fresh. Never
/// fails when paths are remote or unreadable.
pub fn verify_definition_hits_on_disk(
    hits: &mut Vec<Value>,
    query: &str,
    roots: &BTreeMap<String, String>,
    fallback_root: Option<&str>,
) -> DiskVerifyResult {
    let mut result = DiskVerifyResult::default();
    if hits.is_empty() {
        return result;
    }
    let mut seen_stale = BTreeSet::new();
    let mut kept = Vec::with_capacity(hits.len());
    for hit in hits.drain(..) {
        match verify_single_hit_on_disk(&hit, query, roots, fallback_root) {
            HitDiskStatus::Intact => kept.push(hit),
            HitDiskStatus::Stale {
                drop,
                change,
                display_path,
                root,
            } => {
                if result.first_stale.is_none() {
                    result.first_stale = Some((root, display_path.clone(), change));
                }
                if seen_stale.insert(display_path.clone()) {
                    result.stale_paths.push(display_path);
                }
                if drop {
                    result.dropped += 1;
                } else {
                    kept.push(hit);
                }
            }
        }
    }
    *hits = kept;
    result
}

/// [`verify_definition_hits_on_disk`] on `response["hits"]["hits"]`.
pub fn verify_definition_response(
    response: &mut Value,
    query: &str,
    roots: &BTreeMap<String, String>,
    fallback_root: Option<&str>,
) -> DiskVerifyResult {
    let Some(hits) = response
        .pointer_mut("/hits/hits")
        .and_then(Value::as_array_mut)
    else {
        return DiskVerifyResult::default();
    };
    verify_definition_hits_on_disk(hits, query, roots, fallback_root)
}

/// Format stale-index notice lines for `xerj def` across LeanT, MEATL, and
/// legacy CLI text (#3818).
pub(crate) fn render_def_stale_notice(
    output_format: AnswerFormat,
    hint: Option<&crate::staleness::StalenessHint>,
    verify: &DiskVerifyResult,
) -> String {
    if output_format.is_leane() {
        if !verify.stale_paths.is_empty() {
            let fix = hint.and_then(crate::search::stale_fix_command);
            let mut out = String::new();
            for path in &verify.stale_paths {
                out.push_str(&leane_weak_path_line(path, "index-stale", fix));
            }
            return out;
        }
        return hint
            .map(crate::search::stale_leane_line)
            .unwrap_or_default();
    }
    if output_format.is_meatl() {
        return hint
            .map(crate::search::stale_meatl_line)
            .unwrap_or_default();
    }
    hint.map(|h| format!("{}\n", h.cli_line_for("def")))
        .unwrap_or_default()
}

#[derive(Debug)]
struct ParsedDef {
    url: String,
    api_key: Option<String>,
    prefix: String,
    k: usize,
    kind: Option<String>,
    lang: Option<String>,
    as_json: bool,
    /// Output layout (`--leant-passage` default, `--leant`, `--meatl`,
    /// `--meatl-passage`, or `--text`/`--prose` for legacy CLI output;
    /// `--leane-passage`/`--leane` accepted as legacy aliases).
    output_format: AnswerFormat,
    query: Option<String>,
}

#[derive(Debug)]
enum DefCli {
    Help,
    Query(ParsedDef),
}

fn parse_def_cli(
    args: impl Iterator<Item = String>,
    mut url: String,
    mut api_key: Option<String>,
) -> Result<DefCli, String> {
    let mut prefix = crate::search::DEFAULT_SEARCH_PREFIX.to_string();
    let mut k: usize = 5;
    let mut kind: Option<String> = None;
    let mut lang: Option<String> = None;
    let mut as_json = false;
    let mut output_format = AnswerFormat::LeanePassage;
    let mut query: Option<String> = None;

    let mut it = args;
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(DefCli::Help),
            "--url" => url = it.next().unwrap_or_default(),
            "--prefix" => prefix = it.next().unwrap_or(prefix),
            "--api-key" => api_key = it.next(),
            "-k" => k = parse_count_arg("-k", it.next())?,
            "--kind" => kind = it.next(),
            "--lang" => {
                lang = it
                    .next()
                    .map(|l| crate::extract::code::lang_filter_value(&l))
            }
            "--json" => as_json = true,
            "--leant" | "--leane" => output_format = AnswerFormat::Leane,
            "--leant-passage" | "--leane-passage" => output_format = AnswerFormat::LeanePassage,
            "--text" | "--prose" => output_format = AnswerFormat::Cli,
            "--meatl" => output_format = AnswerFormat::Meatl,
            "--meatl-passage" => output_format = AnswerFormat::MeatlPassage,
            "--disable-feedback" => {}
            "--" => {
                if let Some(rest) = it.next() {
                    if query.is_none() {
                        query = Some(rest);
                    } else {
                        return Err(format!("unexpected argument '{rest}'"));
                    }
                }
                if let Some(extra) = it.next() {
                    return Err(format!("unexpected argument '{extra}'"));
                }
                break;
            }
            other if !other.starts_with('-') && query.is_none() => query = Some(other.to_string()),
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }
    Ok(DefCli::Query(ParsedDef {
        url,
        api_key,
        prefix,
        k,
        kind,
        lang,
        as_json,
        output_format,
        query,
    }))
}

/// Entry point for the `def` subcommand. Returns a process exit code.
pub fn run_def_cli() -> i32 {
    let url = std::env::var("XERJ_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let api_key = std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty());

    // Skip argv[0] (binary) + argv[1] ("def").
    let argv = xerj_common::argv::args_after_subcommand();
    // `--brief`: one line per definition, index + disk (`tiny.rs`).
    if argv.iter().any(|a| a == "--brief") {
        return crate::tiny::run_def_brief(&argv);
    }
    let ParsedDef {
        mut url,
        mut api_key,
        prefix,
        k,
        kind,
        lang,
        as_json,
        output_format,
        query,
    } = match parse_def_cli(argv.into_iter(), url, api_key) {
        Ok(DefCli::Help) => {
            print!("{USAGE}");
            return 0;
        }
        Ok(DefCli::Query(parsed)) => parsed,
        Err(e) => {
            eprintln!("xerj def: {e}\n\n{USAGE}");
            return 2;
        }
    };

    let query = match query {
        Some(q) if !q.trim().is_empty() => q,
        _ => {
            eprintln!("xerj def: a symbol or phrase is required.\n\n{USAGE}");
            return 2;
        }
    };
    let resolved = match crate::search::resolve_prefix(&prefix) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("xerj def: {e}\n\n{USAGE}");
            return 2;
        }
    };
    if let Some(note) = crate::search::prefix_rewrite_note(&prefix, &resolved) {
        eprintln!("xerj def: {note}");
    }
    let prefix = resolved.prefix;
    let pattern = resolved.pattern;
    if url.is_empty() {
        // #3267: the local node's recorded port, not a fixed :9200.
        url = xerj_common::localnode::default_url();
    }
    // #3267: a stopped loopback node is started (detached) before the lookup.
    xerj_common::localnode::ensure_for_cli("xerj def", &url);
    if api_key.is_none() && xerj_common::localauth::url_is_loopback(&url) {
        if let Some(found) =
            xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&url)
        {
            eprintln!(
                "xerj def: no --api-key/XERJ_API_KEY given; using the admin key at {} ({})",
                found.path.display(),
                found.provenance()
            );
            if let Some(warning) = found.foreign_warning("--api-key or XERJ_API_KEY") {
                eprintln!("xerj def: warning: {warning}");
            }
            api_key = Some(found.key);
        }
    }

    let es = match Es::new(&url, api_key.clone()) {
        Ok(es) => es,
        Err(e) => {
            eprintln!("xerj def: could not build client for {url}: {e}");
            return 2;
        }
    };
    if let Err(e) = es.ping() {
        if crate::esclient::Es::ping_failure_is_auth(&e) {
            eprintln!("xerj def: the node at {url} answered, but authentication failed.\n{e:#}");
            return 2;
        }
        eprintln!(
            "xerj def: no XERJ node reachable at {url} ({e}).\n\n\
             Start one, then index a repo:\n  \
             xerj --insecure -d ./.xerj-data &\n  \
             xerj autoindex <folder>\n\n\
             (or point at an existing node with --url / $XERJ_URL)"
        );
        return 2;
    }

    let raw_mapping = es.get_json(&format!("/{pattern}/_mapping")).ok();
    let mapped = raw_mapping.as_ref().and_then(mapped_property_names);
    if let Some(set) = mapped.as_ref().filter(|s| !s.is_empty()) {
        if kind.is_some() && !set.contains("kind") {
            eprintln!("xerj def: --kind ignored; no index under this prefix maps `kind`");
        }
        if lang.is_some() && !set.contains("language") {
            eprintln!("xerj def: --lang ignored; no index under this prefix maps `language`");
        }
    }
    let body = definition_query(
        &query,
        kind.as_deref(),
        lang.as_deref(),
        k,
        raw_mapping.as_ref(),
    );
    // Same catalog + mtime check as `xerj search` (#2345), run beside the
    // query: a definition from an index older than the folder can be stale
    // or missing (#2426), and the lookup should say so.
    let stale = crate::search::spawn_staleness_check(&url, api_key.as_deref(), &prefix);
    let folders = {
        let (url, api_key, prefix) = (url.to_string(), api_key.clone(), prefix.to_string());
        xerj_common::thread_spawn::try_spawn_or_defer("xerj-def-folder-roots", move || {
            crate::staleness::fetch_folder_roots(&url, api_key.as_deref(), &prefix)
        })
    };
    let mut resp = match es.search(&pattern, &body) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}", query_failure_message("def", &url, &pattern, e));
            return 1;
        }
    };

    let mut hits = finalize_definition_response(&mut resp, &query, k);
    let mut hint = stale.finish();
    let folders = folders.join().ok().flatten().unwrap_or_default();
    // #3268: only a prefix the check found stale is compared with the
    // folder, so a fresh tree reads no file and prints what it always did.
    let mut correction = hint.as_ref().map(|hint| {
        let fixed = crate::freshness::correct_definition_response(
            &mut resp,
            hint,
            &query,
            kind.as_deref(),
            lang.as_deref(),
            k,
        );
        if !fixed.is_empty() {
            hits = resp
                .pointer("/hits/hits")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
        }
        fixed
    });
    // #3818: verify returned local-file hits against disk so quick edits or
    // deletions inside the 2s MTIME_GRACE window are never served as fresh.
    let verify = verify_definition_response(
        &mut resp,
        &query,
        &folders,
        hint.as_ref().map(|h| h.root.as_str()),
    );
    if verify.dropped > 0 {
        hits = resp
            .pointer("/hits/hits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let entry = correction.get_or_insert_with(Default::default);
        entry.dropped += verify.dropped;
    }
    if hint.is_none() {
        if let Some((root, rel, change)) = &verify.first_stale {
            hint = Some(crate::staleness::hint_from_disk_drift(
                &prefix, root, rel, change,
            ));
        }
    }

    if as_json {
        if let Some(hint) = &hint {
            crate::staleness::attach(&mut resp, hint);
        }
        if let Some(fixed) = correction.as_ref().filter(|c| !c.is_empty()) {
            crate::freshness::attach(&mut resp, fixed);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&resp).unwrap_or_default()
        );
        return 0;
    }

    print!(
        "{}",
        render_def_stale_notice(output_format, hint.as_ref(), &verify)
    );
    if let Some(line) = correction.as_ref().and_then(|c| c.cli_line()) {
        if output_format.is_structured() {
            // A correction note is prose: off the structured stream.
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }

    if hits.is_empty() {
        let snap = corpus_snapshot(&es, &prefix);
        let (lines, exit) = empty_lookup_report("def", &prefix, &query, false, &snap);
        if output_format.is_meatl() {
            print!(
                "{}",
                xerj_common::xccode::render::meatl_no_line(
                    &query,
                    crate::search::no_match_slug(exit)
                )
            );
            for line in lines {
                eprintln!("{line}");
            }
            return exit;
        }
        if output_format.is_leane() {
            print!(
                "{}",
                xerj_common::xccode::render::leane_no_line(
                    &query,
                    crate::search::leane_no_match_slug(&snap)
                )
            );
            for line in lines {
                eprintln!("{line}");
            }
            return exit;
        }
        for line in lines {
            println!("{line}");
        }
        return exit;
    }

    // The declaration, not the file: `code` on symbol docs is the
    // signature block; `_passage` covers file-level hits. The preview
    // keeps later short lines up to 600 characters — `xerj search
    // --full` exists for reading the whole file.
    let contexts = crate::search::folder_contexts_for_hits(
        &hits,
        &folders,
        hint.as_ref().map(|h| h.root.as_str()),
    );
    let answer = answer_hits(&hits);
    if output_format.is_meatl() {
        print!("{}", render_folder_contexts(&contexts, output_format));
        print!(
            "{}",
            render_answer(
                &answer,
                &AnswerOpts {
                    format: output_format,
                    snippet_chars: crate::search::MEATL_PASSAGE_CHARS,
                    show_score: false,
                    more_hint: None,
                    max_lines: None,
                },
            )
        );
        return 0;
    }
    if output_format.is_leane() {
        print!("{}", render_folder_contexts(&contexts, output_format));
        print!(
            "{}",
            render_answer(
                &answer,
                &AnswerOpts {
                    format: output_format,
                    snippet_chars: if output_format == AnswerFormat::LeanePassage {
                        DECLARATION_PREVIEW_CHARS
                    } else {
                        0
                    },
                    show_score: false,
                    more_hint: None,
                    max_lines: None,
                },
            )
        );
        return 0;
    }
    print!("{}", render_folder_contexts(&contexts, AnswerFormat::Cli));
    print!(
        "{}",
        render_answer(
            &answer,
            &AnswerOpts {
                format: AnswerFormat::Cli,
                snippet_chars: usize::MAX,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        )
    );
    println!(
        "\n{} definition(s) from '{pattern}'. Cite path:line for anything you rely on.",
        hits.len()
    );
    0
}

/// The hits of a `xerj def` response as the renderer's answer hits: the
/// cited location, the kind, the freshness notes and the declaration preview.
pub fn answer_hits(hits: &[Value]) -> Vec<AnswerHit> {
    hits.iter()
        .map(|h| {
            let src = h.get("_source").unwrap_or(&Value::Null);
            let loc = hit_location(h);
            let path = src
                .get("ax_path")
                .or_else(|| src.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let decl = src
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| passage_text(h));
            AnswerHit {
                has_line: !path.is_empty()
                    && loc
                        .strip_prefix(path.as_str())
                        .and_then(|rest| rest.strip_prefix(':'))
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
                path,
                loc,
                kind: src
                    .get("kind")
                    .and_then(Value::as_str)
                    .filter(|k| !k.is_empty())
                    .map(str::to_string),
                notes: hit_notes(h),
                score: h.get("_score").and_then(Value::as_f64),
                archived: false,
                text: decl.map(|text| declaration_preview(&text)),
                focus: None,
                more: Vec::new(),
                weak: false,
            }
        })
        .collect()
}

/// The same `path:line` can come back twice: a symbol doc and a file-level
/// hit, or two passages of one declaration. `xerj def` is a location list,
/// so the first (highest-ranked) hit for a location is the one that is shown.
/// A location is per index: two indexed folders can both hold `src/lib.rs:2`,
/// and those are two definitions, not one.
fn unique_locations(hits: Vec<Value>) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let index = hit
            .get("_index")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if seen.insert((index, hit_location(&hit))) {
            out.push(hit);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_signature_matches_its_line_with_the_body_brace_or_split_arguments() {
        let same = same_declaration;
        assert!(same(
            "fn a_router() -> Router {",
            "fn a_router() -> Router",
            "a_router"
        ));
        assert!(same(
            "    pub fn build(",
            "pub fn build(a: A, b: B) -> C",
            "build"
        ));
        assert!(same("class Cache:", "class Cache:", "Cache"));
        // Another symbol, a comment, a call and a bare method name do not count.
        assert!(!same("fn a_router_v2() {", "fn a_router()", "a_router"));
        assert!(!same("// fn a_router() {", "fn a_router()", "a_router"));
        assert!(!same("let r = a_router();", "fn a_router()", "a_router"));
        assert!(!same("render(now);", "render(at) {", "render"));
    }

    #[test]
    fn help_says_the_default_ranking_is_lexical() {
        assert!(
            USAGE.contains("Default ranking is lexical") && USAGE.contains("not a neural reading"),
            "{USAGE}"
        );
    }

    #[test]
    fn declaration_preview_keeps_a_later_constant_and_caps_a_huge_line() {
        let sig = "pub fn open(\n    path: &Path,\n    mode: u32,\n) -> Result<File> {\n    const MODE_MASK: u32 = 0o777;\n    let _ = path;\n";
        let preview = declaration_preview(sig);
        assert!(
            preview.contains("const MODE_MASK: u32 = 0o777;"),
            "a constant past line 2 is part of the signature block: {preview}"
        );
        assert!(preview.contains("pub fn open("), "{preview}");

        let huge = format!("pub fn wide({})", "a: i32, ".repeat(200));
        let capped = declaration_preview(&huge);
        assert!(
            capped.chars().count() <= DECLARATION_PREVIEW_CHARS + 1,
            "{capped}"
        );
        assert!(capped.ends_with('…'), "{capped}");
        assert!(capped.starts_with("pub fn wide("), "{capped}");
    }

    /// ES `bool` semantics: once a `filter` clause is present, `should`
    /// clauses are optional unless `minimum_should_match` says otherwise. A
    /// `--kind`/`--lang` filter must narrow the definitions of the name, not
    /// replace the name with "anything of this kind".
    #[test]
    fn the_same_path_and_line_is_listed_once() {
        let hit = |id: &str, line: u64| {
            json!({
                "_id": id,
                "_source": { "ax_path": "qabot/agents.py", "line": line, "code": "def _run():" }
            })
        };
        let kept = unique_locations(vec![hit("a", 266), hit("b", 266), hit("c", 10)]);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0]["_id"], "a");
        assert_eq!(kept[1]["_id"], "c");
        // The same path and line in two indexed folders: two definitions.
        let mut other = hit("d", 266);
        other["_index"] = json!("ax-b-docs");
        let mut first = hit("a", 266);
        first["_index"] = json!("ax-docs");
        let kept = unique_locations(vec![first, other]);
        assert_eq!(kept.len(), 2, "{kept:?}");
    }

    /// #3270: `foo:` in an assembly file is the definition. `"foo"` inside a
    /// helper script's list, with a higher engine score, is a reference.
    #[test]
    fn a_name_inside_a_string_list_ranks_after_the_declaration() {
        let script = json!({
            "_score": 30.0,
            "_source": {
                "ax_path": "tools/fixup.py", "name": "LABELS", "kind": "const", "line": 3,
                "code": "LABELS = [\"foo\", \"bar_loop\"]"
            }
        });
        let label = json!({
            "_score": 12.0,
            "_source": {
                "ax_path": "rt/lib.s", "name": "foo", "kind": "label", "line": 3500,
                "code": "foo:"
            }
        });
        let mut resp = json!({ "hits": { "hits": [script, label] } });
        let hits = finalize_definition_response(&mut resp, "foo", 5);
        assert_eq!(hits[0]["_source"]["ax_path"], "rt/lib.s");
        assert_eq!(hits[1]["reference"], true);
        assert!(hits[0].get("reference").is_none());
        let notes = hit_notes(&hits[1]).join(", ");
        assert!(notes.contains("reference"), "{notes}");
        // The printed tag is the kind, then the notes.
        let printed = render_answer(
            &answer_hits(&hits[1..2]),
            &AnswerOpts {
                format: AnswerFormat::Cli,
                snippet_chars: usize::MAX,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert!(
            printed.contains("reference: named inside a string or list, not declared]"),
            "{printed}"
        );

        assert!(only_in_literals("X = ['a',\n  'foo',\n]", "foo", true));
        assert!(only_in_literals("call(\"foo\")", "foo", true));
        assert!(!only_in_literals("def foo(x):", "foo", true));
        assert!(!only_in_literals("y = foo + \"foo\"", "foo", true));
        assert!(!only_in_literals("names = [\"food\"]", "foo", true));
        assert!(!only_in_literals("s = \"a\\\"\" ; foo()", "foo", true));
        // A Rust lifetime is not a quote, and an unclosed apostrophe opens
        // nothing.
        assert!(!only_in_literals("fn bar<'a>(x: Foo<'a>)", "Foo", false));
        assert!(!only_in_literals("// don't call foo here", "foo", true));
        // A plain-words query is not classified.
        let mut words = vec![json!({"_source": {"name": "x", "code": "\"flush the tree\""}})];
        demote_literal_references(&mut words, "flush the tree");
        assert!(words[0].get("reference").is_none());
    }

    #[test]
    fn kind_and_lang_filters_still_require_the_name_to_match() {
        for (kind, lang) in [
            (Some("function"), None),
            (None, Some("python")),
            (Some("class"), Some("rust")),
            (None, None),
        ] {
            let body = def_query("zzqq_nonexistent", kind, lang, 5, None, None);
            let b = body.pointer("/query/bool").expect("bool query");
            assert_eq!(b["minimum_should_match"], 1, "{body}");
            assert!(!b["should"].as_array().unwrap().is_empty());
            let filters = b["filter"].as_array().unwrap().len();
            assert_eq!(filters, kind.is_some() as usize + lang.is_some() as usize);
        }
    }

    /// `xerj def` prints with the same `hit_location` as search, so a PDF or
    /// notebook definition can cite `page` / `cell` only when the projection
    /// asks for them.
    #[test]
    fn def_source_projection_includes_page_and_cell() {
        let body = def_query("open_path", None, None, 5, None, None);
        let fields = body["_source"].as_array().unwrap();
        assert!(fields.iter().any(|f| f == "page"), "{body}");
        assert!(fields.iter().any(|f| f == "cell"), "{body}");
    }

    fn names_of(fields: &[&str]) -> BTreeSet<String> {
        let mut props = serde_json::Map::new();
        for f in fields {
            props.insert((*f).to_string(), json!({ "type": "text" }));
        }
        mapped_property_names(&json!({
            "c-docs": { "mappings": { "properties": props } }
        }))
        .expect("mapping shape")
    }

    /// #1601: `xerj def` on a corpus with no symbol fields must not send
    /// `term name`, `match_phrase defs`, or `match_phrase code`. An identifier
    /// query is the case that used to add the `code` leg.
    #[test]
    fn prose_mapping_drops_unmapped_definition_legs() {
        let prose = names_of(&["body", "title", "text", "impl"]);
        let body = def_query(
            "compressPayload",
            Some("function"),
            Some("markdown"),
            5,
            Some(&prose),
            None,
        );
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        assert_eq!(should.len(), 1, "{body}");
        assert_eq!(
            should[0]["multi_match"]["fields"],
            json!(["title", "body", "text", "impl"])
        );
        assert!(
            body["query"]["bool"]["filter"]
                .as_array()
                .unwrap()
                .is_empty(),
            "kind and language are unmapped, so their term filters must not 400 the query: {body}"
        );
        let rendered = body["query"].to_string();
        assert!(!rendered.contains("\"defs\""), "{rendered}");
        assert!(!rendered.contains("\"name\""), "{rendered}");
        assert!(!rendered.contains("\"code\""), "{rendered}");
        assert!(!rendered.contains("\"kind\""), "{rendered}");
    }

    /// The measured code-corpus query is unchanged when those fields are mapped.
    #[test]
    fn code_mapping_keeps_the_historical_def_query() {
        let code = names_of(&[
            "name", "defs", "code", "title", "body", "kind", "language", "text",
        ]);
        let query = "compressPayload";
        assert_eq!(
            def_query(query, Some("function"), Some("rust"), 5, Some(&code), None),
            def_query(query, Some("function"), Some("rust"), 5, None, None)
        );
        assert_eq!(
            def_query(query, None, None, 5, Some(&BTreeSet::new()), None),
            def_query(query, None, None, 5, None, None)
        );
    }

    /// A dataset analyzed as code splits `TopDocs` into sub-words; its recall
    /// leg requires them all. Without the marker the body is unchanged.
    #[test]
    fn identifier_def_on_a_code_dataset_matches_the_whole_identifier() {
        let props = json!({
            "name": {"type": "keyword"}, "defs": {"type": "text"}, "code": {"type": "text"},
            "body": {"type": "text"}, "title": {"type": "text"}, "impl": {"type": "text"}
        });
        let marked = json!({"p-src": {"mappings": {
            "_meta": {"xerj_text": "code"}, "properties": props.clone()
        }}});
        let unmarked = json!({"p-src": {"mappings": {"properties": props}}});
        let recall = |body: &Value| {
            body["query"]["bool"]["should"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|c| c.get("multi_match").cloned())
                .unwrap()
        };
        let body = definition_query("TopDocs", None, None, 5, Some(&marked));
        assert_eq!(recall(&body)["operator"], json!("and"), "{body}");
        let rendered = body.to_string();
        assert!(!rendered.contains("match_phrase"), "{rendered}");
        assert!(
            body["query"]["bool"]["should"]
                .as_array()
                .unwrap()
                .contains(&json!({"match": {"defs": {
                    "query": "TopDocs", "operator": "and", "boost": 8
                }}})),
            "{rendered}"
        );
        // With the analyzer named, the recall leg scores the whole token:
        // an all-terms filter plus a `stemmer` match per text field.
        let mut named = marked.clone();
        named["p-src"]["mappings"]["_meta"]["xerj_text_analyzer"] = json!("code_stem");
        let body = definition_query("TopDocs", None, None, 5, Some(&named));
        let legs = body["query"]["bool"]["should"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|c| c.pointer("/bool/should").cloned())
            .unwrap();
        assert_eq!(
            legs[0]["constant_score"]["filter"]["multi_match"]["operator"],
            json!("and"),
            "{body}"
        );
        assert!(
            legs.as_array()
                .unwrap()
                .contains(&json!({"match": {"defs": {
                    "query": "TopDocs", "operator": "and", "analyzer": "stemmer", "boost": 3.0
                }}})),
            "{body}"
        );
        let body = definition_query("TopDocs", None, None, 5, Some(&unmarked));
        assert!(recall(&body).get("operator").is_none(), "{body}");
        let body = definition_query("flush", None, None, 5, Some(&marked));
        assert!(recall(&body).get("operator").is_none(), "{body}");
    }

    /// A struct/function outranks a type alias and a test double of the same
    /// name, and a `pub` declaration outranks a private one. The weights are
    /// applied to the hits already returned — not as a `function_score`,
    /// which scored every match (422ms vs 6ms on the tokio index).
    #[test]
    fn preferred_kinds_and_pub_are_weighted_and_aliases_are_demoted() {
        let body = def_query("Db", None, None, 5, None, None);
        let rendered = body["query"].to_string();
        assert!(
            !rendered.contains("function_score"),
            "the slow wrapper must stay out of the request: {body}"
        );
        assert!(
            !rendered.contains("ax_path"),
            "path demotion is local, not a wildcard filter: {rendered}"
        );
        assert_eq!(def_collect_size(5), 45);
        assert_eq!(def_collect_size(180), 200);
        assert_eq!(def_collect_size(500), 500);

        let test_struct = json!({
            "_score": 172.15,
            "_source": {
                "ax_path": "tokio/src/runtime/tests/task.rs",
                "name": "Runtime",
                "kind": "struct",
                "line": 384,
                "code": "#[derive(Clone)]\nstruct Runtime"
            }
        });
        let src_struct = json!({
            "_score": 170.17,
            "_source": {
                "ax_path": "tokio/src/runtime/runtime.rs",
                "name": "Runtime",
                "kind": "struct",
                "line": 97,
                "code": "#[derive(Debug)]\npub struct Runtime"
            }
        });
        let alias = json!({
            "_score": 170.17,
            "_source": {
                "ax_path": "tokio/src/runtime/runtime.rs",
                "name": "Runtime",
                "kind": "type",
                "line": 12,
                "code": "pub type Runtime = Handle"
            }
        });
        let mut hits = vec![test_struct, alias.clone(), src_struct];
        rerank_def_hits(&mut hits, "");
        assert_eq!(
            hits[0]["_source"]["ax_path"],
            "tokio/src/runtime/runtime.rs"
        );
        assert_eq!(hits[0]["_source"]["kind"], "struct");
        assert_eq!(hits[1]["_source"]["kind"], "type");
        assert!(
            hits[0]["_score"].as_f64().unwrap() > hits[2]["_score"].as_f64().unwrap(),
            "src struct must outrank the higher-BM25 test double: {hits:?}"
        );
        // The type alias shares the src path but is not a preferred kind.
        // It still gets the pub weight, so it sorts above the private test
        // struct and below the pub struct.
        assert!(hits[1]["_score"].as_f64().unwrap() > hits[2]["_score"].as_f64().unwrap());

        assert!(path_is_demoted("tokio/src/runtime/tests/task.rs"));
        assert!(path_is_demoted("examples/dump.rs"));
        assert!(path_is_demoted("fuzz/fuzz_targets/x.rs") || path_is_demoted("tokio/fuzz/a.rs"));
        assert!(!path_is_demoted("tokio/src/runtime/runtime.rs"));
        assert!(
            !path_is_demoted("src/Foo.test.tsx"),
            "a test suffix is not one of the path rules"
        );
        assert!(!path_is_demoted("src/fixtures/transcript.json"));
        for test_file in [
            "engine/crates/xerj-autoindex/src/failure_resume_http_tests.rs",
            "crates/x/src/objwatch/tests.rs",
            "tests.rs",
            "pkg/server/handler_test.go",
            "src/x/query_test.rs",
            "pkg/tests/test_api.py",
            "lib/parser_test.py",
        ] {
            assert!(path_is_demoted(test_file), "{test_file}");
        }
        for source in [
            "engine/crates/xerj-autoindex/src/esclient.rs",
            "src/contests.rs",
            "src/attestation.rs",
            "pkg/latest.go",
            "src/protest_py.py",
        ] {
            assert!(!path_is_demoted(source), "{source}");
        }
        assert!(!declaration_is_public("struct Runtime"));
        assert!(declaration_is_public("pub(crate) struct Runtime"));
        assert!(!declaration_is_public("publication"));
    }

    /// #2327: kind and `pub` weights run first. A one-word type with a higher
    /// score still finishes behind the definition that covers the question.
    /// An exact `Token` lookup does not move.
    #[test]
    fn a_one_word_type_does_not_outrank_a_multi_term_definition() {
        let token = json!({
            "_score": 400.0,
            "_source": {
                "ax_path": "src/types.ts",
                "name": "Token",
                "kind": "type",
                "line": 1,
                "code": "export type Token = string"
            }
        });
        let refresh = json!({
            "_score": 3.0,
            "_source": {
                "ax_path": "src/session.ts",
                "name": "refreshSession",
                "kind": "function",
                "line": 12,
                "code": "export function refreshSession(token: Token, handler: Handler): Session"
            }
        });
        let mut hits = vec![token, refresh];
        rerank_def_hits(&mut hits, "session token refresh handler");
        assert_eq!(hits[0]["_source"]["name"], "refreshSession");
        assert_eq!(hits[1]["_source"]["name"], "Token");

        let mut exact = vec![
            json!({
                "_score": 50.0,
                "_source": { "name": "Token", "kind": "type", "code": "export type Token = string", "ax_path": "a.ts" }
            }),
            json!({
                "_score": 10.0,
                "_source": { "name": "Alias", "kind": "type", "code": "type Alias = number", "ax_path": "b.ts" }
            }),
        ];
        rerank_def_hits(&mut exact, "Token");
        assert_eq!(exact[0]["_source"]["name"], "Token");
        assert_eq!(exact[1]["_source"]["name"], "Alias");
    }

    /// "flush the tree to disk" has to search the symbol body. An identifier
    /// does not grow that leg, and a mapping without `impl` does not either.
    #[test]
    fn a_phrase_searches_impl_only_when_the_mapping_has_it() {
        let code = names_of(&["name", "defs", "code", "title", "impl", "kind"]);
        let phrase = def_query("flush the tree to disk", None, None, 5, Some(&code), None);
        let fields = phrase["query"]["bool"]["should"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|c| c.get("multi_match"))
            .expect("multi_match");
        assert!(
            fields["fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f.as_str() == Some("impl^2")),
            "{phrase}"
        );
        let ident = def_query("flush", None, None, 5, Some(&code), None);
        let rendered = ident.to_string();
        assert!(!rendered.contains("impl^2"), "{ident}");
        let no_impl = names_of(&["name", "defs", "code", "title", "kind"]);
        let phrase = def_query(
            "flush the tree to disk",
            None,
            None,
            5,
            Some(&no_impl),
            None,
        );
        let fields = phrase.to_string();
        assert!(
            !fields.contains("impl^2"),
            "no impl field, so the body leg must stay out: {phrase}"
        );
    }

    /// #1284: `name` mapped `long` on any index must not be a `term` or a
    /// `multi_match` leg, and `defs` mapped `double` must not be a phrase.
    /// `keyword` is not numeric, so a keyword-only `name` stays.
    #[test]
    fn a_numeric_name_or_defs_field_is_not_looked_up() {
        assert!(!numeric_property_names(&json!({
            "only": { "mappings": { "properties": { "name": { "type": "keyword" } } } }
        }))
        .contains("name"));
        let mapping = json!({
            "symbols": { "mappings": { "properties": {
                "name": { "type": "keyword" },
                "defs": { "type": "text" },
                "code": { "type": "text" },
                "title": { "type": "text" },
                "kind": { "type": "keyword" }
            }}},
            "metrics": { "mappings": { "properties": {
                "name": { "type": "long" },
                "defs": { "type": "double" },
                "kind": { "type": "integer" }
            }}}
        });
        let names = mapped_property_names(&mapping).unwrap();
        let numeric = numeric_property_names(&mapping);
        let body = def_query(
            "compressPayload",
            Some("function"),
            None,
            5,
            Some(&names),
            Some(&numeric),
        );
        let query = body["query"].to_string();
        assert!(!query.contains("\"name\""), "{query}");
        assert!(!query.contains("defs"), "{query}");
        assert!(!query.contains("kind"), "{query}");
        assert!(query.contains("code"), "{query}");
        assert!(query.contains("title"), "{query}");
        // `code` is still text. The numeric `kind` must not be named: that
        // filter would 400 the wildcard. The pub weight is applied locally.
        let should = body
            .pointer("/query/bool/should")
            .and_then(Value::as_array)
            .expect("should clauses");
        let fields = should
            .iter()
            .find_map(|clause| clause.get("multi_match"))
            .expect("recall floor")["fields"]
            .as_array()
            .unwrap();
        let bare: Vec<&str> = fields
            .iter()
            .map(|f| f.as_str().unwrap().split('^').next().unwrap())
            .collect();
        assert_eq!(bare, vec!["code", "title"]);
    }

    #[test]
    fn answer_hits_carry_the_declaration_preview_and_the_freshness_notes() {
        let hits = vec![
            json!({"_source": {"ax_path": "src/cache.rs", "line": 7, "kind": "struct",
                               "code": "pub struct Cache"},
                   "reanchored": true, "indexed_line": 5}),
            json!({"_source": {"ax_path": "src/old.rs"},
                   "fields": {"_passage": [{"field": "defs", "text": "struct Cache"}]}}),
        ];
        let answer = answer_hits(&hits);
        assert_eq!(answer[0].loc, "src/cache.rs:7");
        assert!(answer[0].has_line);
        assert_eq!(answer[0].kind.as_deref(), Some("struct"));
        assert_eq!(
            answer[0].notes,
            vec!["reanchored, indexed at line 5".to_string()]
        );
        assert_eq!(answer[0].text.as_deref(), Some("pub struct Cache"));
        assert_eq!(answer[1].loc, "src/old.rs");
        assert!(!answer[1].has_line);

        // `xerj def` prints exactly what it printed before the shared renderer.
        let printed = render_answer(
            &answer,
            &AnswerOpts {
                format: AnswerFormat::Cli,
                snippet_chars: usize::MAX,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(
            printed,
            "\n─── src/cache.rs:7  [struct, reanchored, indexed at line 5]\n    pub struct Cache\n\
             \n─── src/old.rs\n    struct Cache\n"
        );
        // `xerj def --meatl`: the note rides in `why`.
        let meatl = render_answer(
            &answer,
            &AnswerOpts {
                format: AnswerFormat::Meatl,
                snippet_chars: crate::search::MEATL_PASSAGE_CHARS,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(
            meatl,
            "@ok f=src/cache.rs:7 kind=struct why=\"reanchored, indexed at line 5\"\n@ok f=src/old.rs\n"
        );
        for line in meatl.lines() {
            assert_eq!(
                xerj_common::xccode::render::meatl_check(line),
                Ok(()),
                "{line}"
            );
        }
        assert!(USAGE.contains("--meatl ") && USAGE.contains("--meatl-passage"));
    }

    #[test]
    fn finalize_drops_file_outline_hit_when_symbol_doc_exists_for_same_file() {
        let mut resp = json!({
            "hits": {
                "hits": [
                    {
                        "_score": 12.0,
                        "_source": {
                            "ax_path": "src/folding_long.rs",
                            "line": 20,
                            "kind": "struct",
                            "name": "NeonAsciiFolder",
                            "code": "pub struct NeonAsciiFolder;"
                        }
                    },
                    {
                        "_score": 8.0,
                        "_source": {
                            "ax_path": "src/folding_long.rs",
                            "start_line": 1
                        },
                        "fields": {
                            "_passage": ["fn helper_pad_a_1()\nfn helper_pad_a_5()\nstruct NeonAsciiFolder"]
                        }
                    }
                ]
            }
        });
        let hits = finalize_definition_response(&mut resp, "NeonAsciiFolder", 5);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0]["_source"]["name"], "NeonAsciiFolder");
    }

    #[test]
    fn build_def_query_adds_partial_identifier_wildcard_for_camel_and_snake() {
        let code = names_of(&["name", "defs", "code", "body"]);
        for q in [
            "ResponseCache",
            "cache_watermark",
            "replaceLiveDocument",
            "update_doc_content",
        ] {
            let body = def_query(q, None, None, 5, Some(&code), None);
            let should = body["query"]["bool"]["should"].as_array().unwrap();
            assert!(
                should.iter().any(|c| {
                    c.pointer("/wildcard/name/value") == Some(&json!(format!("*{q}*")))
                        && c.pointer("/wildcard/name/case_insensitive") == Some(&json!(true))
                }),
                "missing partial wildcard for {q}: {body}"
            );
        }
    }

    #[test]
    fn penalize_demoted_paths_for_query_preserves_benches_when_asked() {
        let mut hits = vec![
            json!({"_score": 10.0, "_source": {"ax_path": "benches/all.rs"}}),
            json!({"_score": 8.0, "_source": {"ax_path": "src/lib.rs"}}),
        ];
        penalize_demoted_paths_for_query(&mut hits, "benchmark build hnsw");
        assert_eq!(hits[0]["_source"]["ax_path"], "benches/all.rs");
        assert_eq!(hits[0]["_score"], 10.0);

        penalize_demoted_paths_for_query(&mut hits, "build hnsw");
        assert_eq!(hits[0]["_source"]["ax_path"], "src/lib.rs");
    }

    /// #3818: quick edit within 1s (inside staleness::MTIME_GRACE) removing a
    /// function must be flagged stale and not served as fresh.
    #[test]
    fn quick_edit_within_mtime_grace_removing_function_is_flagged_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/engine.rs");
        fs::write(
            &file,
            "pub fn keep_me() -> i32 { 1 }\n\npub fn obsolete_helper(x: i32) -> i32 {\n    x + 1\n}\n",
        )
        .unwrap();

        // Simulate indexing right now, then editing within < 1s (inside MTIME_GRACE = 2s).
        let stamp = crate::staleness::IndexStamp {
            prefix: "ax".into(),
            run_id: "r1".into(),
            root: root.display().to_string(),
            indexed_at: std::time::SystemTime::now(),
            indexed_at_raw: "2026-12-13T15:00:00Z".into(),
        };
        // Edit removes `obsolete_helper` while keeping a call/comment-free file.
        fs::write(&file, "pub fn keep_me() -> i32 { 1 }\n").unwrap();
        // Confirm the mtime walk stayed silent because the edit fell inside MTIME_GRACE.
        let mtime_hint = crate::staleness::hint_for_stamp(
            &stamp,
            &crate::staleness::WalkLimits::default(),
            Vec::new,
        );
        assert!(
            mtime_hint.is_none(),
            "edit inside MTIME_GRACE should not trigger mtime walk: {mtime_hint:?}"
        );

        let mut resp = json!({
            "hits": {
                "hits": [{
                    "_index": "ax-code",
                    "_score": 12.0,
                    "_source": {
                        "ax_path": "src/engine.rs",
                        "path": "src/engine.rs",
                        "name": "obsolete_helper",
                        "kind": "function",
                        "line": 3,
                        "start_line": 3,
                        "code": "pub fn obsolete_helper(x: i32) -> i32 {"
                    }
                }]
            }
        });
        let mut roots = BTreeMap::new();
        roots.insert("ax".into(), root.display().to_string());

        let verify = verify_definition_response(&mut resp, "obsolete_helper", &roots, None);
        assert!(verify.is_stale(), "{verify:?}");
        assert_eq!(verify.stale_paths, vec!["src/engine.rs".to_string()]);
        assert_eq!(verify.dropped, 1);
        assert!(
            resp["hits"]["hits"].as_array().unwrap().is_empty(),
            "removed definition must not be served as fresh: {resp}"
        );

        let (stale_root, stale_rel, change) = verify.first_stale.as_ref().unwrap();
        let hint = crate::staleness::hint_from_disk_drift("ax", stale_root, stale_rel, change);
        crate::staleness::attach(&mut resp, &hint);
        assert_eq!(resp["_xerj"]["hints"][0]["code"], "index_stale");

        let leane_notice =
            render_def_stale_notice(AnswerFormat::LeanePassage, Some(&hint), &verify);
        assert!(
            leane_notice.starts_with("weak src/engine.rs : index-stale"),
            "{leane_notice}"
        );
        assert_eq!(
            xerj_common::xccode::render::leane_check(&leane_notice),
            Ok(())
        );

        let text_notice = render_def_stale_notice(AnswerFormat::Cli, Some(&hint), &verify);
        assert!(
            text_notice.contains("xerj def:") && text_notice.contains("src/engine.rs"),
            "{text_notice}"
        );
    }

    /// #3818: removing a definition while a call site still mentions the symbol
    /// name in the same file is still detected and flagged stale.
    #[test]
    fn quick_edit_removing_def_with_surviving_call_site_is_flagged_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/caller.rs"),
            "pub fn run() {\n    removed_fn();\n}\n",
        )
        .unwrap();

        let mut resp = json!({
            "hits": {
                "hits": [{
                    "_index": "ax-code",
                    "_score": 12.0,
                    "_source": {
                        "ax_path": "src/caller.rs",
                        "name": "removed_fn",
                        "kind": "function",
                        "line": 1,
                        "code": "pub fn removed_fn() {}"
                    }
                }]
            }
        });
        let mut roots = BTreeMap::new();
        roots.insert("ax".into(), root.display().to_string());

        let verify = verify_definition_response(&mut resp, "removed_fn", &roots, None);
        assert!(verify.is_stale());
        assert_eq!(verify.stale_paths, vec!["src/caller.rs".to_string()]);
        assert_eq!(verify.dropped, 1);
        assert!(resp["hits"]["hits"].as_array().unwrap().is_empty());
    }

    /// #3818: deleted file within the grace window is flagged stale & dropped.
    #[test]
    fn deleted_file_is_flagged_stale_and_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        // File does not exist on disk.
        let mut resp = json!({
            "hits": {
                "hits": [{
                    "_index": "ax-code",
                    "_score": 12.0,
                    "_source": {
                        "ax_path": "src/gone.rs",
                        "name": "vanished",
                        "kind": "function",
                        "line": 5,
                        "code": "pub fn vanished() {}"
                    }
                }]
            }
        });
        let mut roots = BTreeMap::new();
        roots.insert("ax".into(), root.display().to_string());

        let verify = verify_definition_response(&mut resp, "vanished", &roots, None);
        assert!(verify.is_stale());
        assert_eq!(verify.stale_paths, vec!["src/gone.rs".to_string()]);
        assert_eq!(verify.first_stale.as_ref().unwrap().2, "deleted");
        assert_eq!(verify.dropped, 1);
        assert!(resp["hits"]["hits"].as_array().unwrap().is_empty());
    }

    /// #3818: an intact definition on disk is served cleanly with zero stale
    /// warning, and an unreadable/remote root never fails or drops hits.
    #[test]
    fn intact_definition_and_remote_root_have_no_stale_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/intact.rs"),
            "pub fn steady_fn(x: usize) -> usize {\n    x * 2\n}\n",
        )
        .unwrap();

        let hit = json!({
            "_index": "ax-code",
            "_score": 15.0,
            "_source": {
                "ax_path": "src/intact.rs",
                "path": "src/intact.rs",
                "name": "steady_fn",
                "kind": "function",
                "line": 1,
                "start_line": 1,
                "code": "pub fn steady_fn(x: usize) -> usize {"
            }
        });
        let mut resp = json!({ "hits": { "hits": [hit.clone()] } });
        let mut roots = BTreeMap::new();
        roots.insert("ax".into(), root.display().to_string());

        let verify = verify_definition_response(&mut resp, "steady_fn", &roots, None);
        assert!(!verify.is_stale(), "{verify:?}");
        assert_eq!(verify.dropped, 0);
        assert_eq!(resp["hits"]["hits"], json!([hit]));
        assert_eq!(
            render_def_stale_notice(AnswerFormat::LeanePassage, None, &verify),
            ""
        );

        // Remote / non-existent root must never fail or falsely flag stale.
        let mut remote_roots = BTreeMap::new();
        remote_roots.insert("ax".into(), "/nonexistent/remote/hub/repo".into());
        let remote_verify = verify_definition_response(&mut resp, "steady_fn", &remote_roots, None);
        assert!(!remote_verify.is_stale());
        assert_eq!(remote_verify.dropped, 0);
        assert_eq!(resp["hits"]["hits"].as_array().unwrap().len(), 1);
    }

    /// #3802: `xerj def` renders deduplicated `.xerj-context` notes in LeanT
    /// and legacy text, with zero output change when absent.
    #[test]
    fn def_renders_folder_context_when_present_and_silent_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/crypto")).unwrap();
        let hits = vec![
            json!({
                "_index": "ax-code",
                "_source": {
                    "ax_path": "src/crypto/sign.rs",
                    "name": "sign",
                    "kind": "function",
                    "line": 10,
                    "code": "pub fn sign() {}"
                }
            }),
            json!({
                "_index": "ax-code",
                "_source": {
                    "ax_path": "src/crypto/verify.rs",
                    "name": "verify",
                    "kind": "function",
                    "line": 20,
                    "code": "pub fn verify() {}"
                }
            }),
        ];
        let mut roots = BTreeMap::new();
        roots.insert("ax".into(), root.display().to_string());

        let absent = crate::search::folder_contexts_for_hits(&hits, &roots, None);
        assert!(absent.is_empty());
        assert_eq!(
            render_folder_contexts(&absent, AnswerFormat::LeanePassage),
            ""
        );

        fs::write(
            root.join("src/crypto/.xerj-context"),
            "Constant-time crypto only; audited module.\n",
        )
        .unwrap();
        let present = crate::search::folder_contexts_for_hits(&hits, &roots, None);
        assert_eq!(present.len(), 1);
        let leane = format!(
            "{}{}",
            render_folder_contexts(&present, AnswerFormat::LeanePassage),
            render_answer(
                &answer_hits(&hits),
                &AnswerOpts {
                    format: AnswerFormat::LeanePassage,
                    snippet_chars: DECLARATION_PREVIEW_CHARS,
                    show_score: false,
                    more_hint: None,
                    max_lines: None,
                },
            )
        );
        assert_eq!(
            leane
                .matches("ctx src/crypto/ : Constant-time crypto only; audited module.")
                .count(),
            1,
            "{leane}"
        );
        assert_eq!(xerj_common::xccode::render::leane_check(&leane), Ok(()));
    }

    fn parsed_def(args: &[&str]) -> ParsedDef {
        match parse_def_cli(args.iter().map(|a| a.to_string()), String::new(), None) {
            Ok(DefCli::Query(parsed)) => parsed,
            other => panic!("not a query: {other:?}"),
        }
    }

    #[test]
    fn format_flags_default_to_leant_passage_and_accept_leane_aliases() {
        assert_eq!(
            parsed_def(&["Cache"]).output_format,
            AnswerFormat::LeanePassage
        );
        assert_eq!(
            parsed_def(&["--leant", "Cache"]).output_format,
            AnswerFormat::Leane
        );
        assert_eq!(
            parsed_def(&["--leant-passage", "Cache"]).output_format,
            AnswerFormat::LeanePassage
        );
        // Legacy aliases must parse identically to `--leant` / `--leant-passage`.
        assert_eq!(
            parsed_def(&["--leane", "Cache"]).output_format,
            parsed_def(&["--leant", "Cache"]).output_format
        );
        assert_eq!(
            parsed_def(&["--leane-passage", "Cache"]).output_format,
            parsed_def(&["--leant-passage", "Cache"]).output_format
        );
        assert_eq!(
            parsed_def(&["--text", "Cache"]).output_format,
            AnswerFormat::Cli
        );
        assert_eq!(
            parsed_def(&["--prose", "Cache"]).output_format,
            AnswerFormat::Cli
        );
        assert_eq!(
            parsed_def(&["--meatl", "Cache"]).output_format,
            AnswerFormat::Meatl
        );
        assert_eq!(
            parsed_def(&["Cache", "--meatl-passage"]).output_format,
            AnswerFormat::MeatlPassage
        );
        assert!(USAGE.contains("--leant ") && USAGE.contains("--leant-passage"));
        assert!(USAGE.contains("LeanT"), "{USAGE}");
        assert!(USAGE.contains("https://leant.org/spec"), "{USAGE}");
        assert!(USAGE.contains("tools/xerj-code/LEANT.md"), "{USAGE}");
        assert!(USAGE.contains("--leane") && USAGE.contains("--leane-passage"));
        assert!(USAGE.contains("--meatl ") && USAGE.contains("--meatl-passage"));
        assert!(USAGE.contains("tools/xerj-code/MEATL.md"), "{USAGE}");
    }
}
