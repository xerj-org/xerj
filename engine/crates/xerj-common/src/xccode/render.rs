//! The ONE output renderer. `xerj code` prints its `text`; the
//! `xerj_code_search` MCP tool returns the same bytes as its payload — parity
//! pinned by test, because two renderers always drift.
//!
//! A weak page is labelled [`WEAK_PAGE_PROSE`] and each passage is marked
//! `weak`. A page that clears the checks in [`page_is_weak_match`] is
//! byte-identical to the unlabelled rendering, including every strong passage
//! on a page whose tail alone is weak.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::licence;
use super::passage::{
    best_window, commaus, locator_repo, py_len, query_terms, symbol_passage, take_chars,
};

/// Printed once, above the hits, when [`page_is_weak_match`] is true.
/// Agents key off this exact line.
pub const WEAK_PAGE_PROSE: &str = "weak match: the corpus may not cover this";

/// MEATL form of [`WEAK_PAGE_PROSE`].
const WEAK_PAGE_MEATL: &str = "@weak why=corpus-may-not-cover";

/// A passage whose `_score` is strictly below this fraction of the page's
/// top score is marked `weak` on its own header. Half the best hit is "well
/// below": an exact tie with half, and every nearer score, stays unmarked.
const WEAK_SCORE_RATIO: f64 = 0.5;

/// Coverage is only a page-level signal once the query has this many content
/// terms. Two terms (`start node`) would flag a hit that shares one of them.
const MIN_TERMS_FOR_COVERAGE: usize = 3;

/// English function words of length >= 3. They are not coverage: a nearest
/// neighbour is still English, so `the` / `with` / `into` would otherwise
/// count as the query being present. Technical words (`list`, `type`,
/// `index`, `set`) stay content.
const STOPWORDS: &[&str] = &[
    "about", "across", "after", "all", "also", "and", "any", "are", "been", "before", "being",
    "both", "but", "can", "could", "did", "does", "doing", "each", "for", "from", "had", "has",
    "have", "how", "into", "its", "just", "more", "most", "not", "one", "only", "other", "our",
    "out", "per", "should", "some", "such", "than", "that", "the", "them", "then", "they", "this",
    "under", "use", "used", "using", "via", "was", "were", "what", "when", "where", "which", "who",
    "whose", "why", "will", "with", "within", "without", "would", "you", "your",
];

/// How to render the hit list.
pub struct RenderOpts<'a> {
    pub corpus: &'a str,
    pub query: &'a str,
    /// Max chars per passage; 0 = file-head mode (first 400 chars, labelled
    /// as the file head — never passed off as a matching passage).
    pub full: usize,
    pub no_symbol: bool,
    pub meatl: bool,
    /// Show `rrf {x:.4}` (native hybrid) instead of `score {x:.2}`. The
    /// per-leg `[bm25 #r, vec #r]` annotation is deliberately gone: the
    /// server-side fuser exposes no per-leg ranks, and the every-run arms
    /// note carries which arms ran.
    pub rrf_scores: bool,
    pub age_days: Option<i64>,
    /// MCP `licence_policy:"strict"`: restricted hits keep locator + licence
    /// + warning but lose the passage text. The CLI passes false (warn).
    pub strict_licence: bool,
    /// BM25 passages store a 0-based line index in `_passage.ordinal`.
    /// A semantic passage stores a chunk index in the same field. Only a
    /// caller that knows the hit came from a lexical query may turn the
    /// ordinal into a file line.
    pub lexical_lines: bool,
    /// The corpus checkout (`<root>/corpora/<corpus>`), when it is on this
    /// machine. Prose records (Markdown, text, HTML sections) store no file
    /// line, and their passage ordinal counts lines of the re-flowed SECTION,
    /// not of the file; with the checkout the line is found in the file itself.
    pub checkout: Option<&'a std::path::Path>,
    /// Corpus marked first-party (#2339). An unidentified licence stays in
    /// the header and loses the do-not-copy banner. A named restricted
    /// licence still warns and still honours `strict_licence`.
    pub own: bool,
}

/// The longest non-empty string field of a source object (excluding `ax_*`
/// provenance metadata), "" when there is none — the content-bearing field of
/// a raw-JSON record (#1158). Fields are visited in sorted key order and only
/// a STRICTLY longer field replaces the winner, so a tie goes to the
/// alphabetically first name and the passage never depends on the wire's key
/// order.
fn longest_string_field(src: &Value) -> String {
    let mut best: Option<(usize, &str)> = None;
    if let Some(obj) = src.as_object() {
        let mut keys: Vec<&String> = obj.keys().collect();
        keys.sort();
        for key in keys {
            if key.starts_with("ax_") {
                continue;
            }
            if let Some(s) = obj[key].as_str() {
                if !s.trim().is_empty() && best.is_none_or(|(len, _)| s.chars().count() > len) {
                    best = Some((s.chars().count(), s));
                }
            }
        }
    }
    best.map(|(_, s)| s.to_string()).unwrap_or_default()
}

/// True for an autoindex `*-symbols` record: `name` and `kind` strings plus
/// a numeric `line`, alongside the declaration in `code`. A raw-JSON data
/// record that merely happens to have a `code` key does not match.
fn is_symbol_record(src: &Value) -> bool {
    src.get("name").is_some_and(Value::is_string)
        && src.get("kind").is_some_and(Value::is_string)
        && src.get("line").is_some_and(Value::is_u64)
        && src.get("code").is_some_and(Value::is_string)
}

/// Render the full result block: the optional arms-ran note line, the
/// weak-page line when [`page_is_weak_match`] says so, one block per hit,
/// the footer. `note` is printed EVERY time it exists — a silently
/// BM25-only "hybrid" result must never read as hybrid.
pub fn render(
    hits: &[Value],
    licences: &HashMap<String, String>,
    opts: &RenderOpts,
    note: Option<&str>,
) -> String {
    let top = top_score(hits);
    let page_weak = page_is_weak_match(hits, opts, top);
    let mut out = String::new();
    if let Some(n) = note {
        out.push_str(&note_line(n, opts.meatl));
        out.push('\n');
    }
    if page_weak {
        out.push_str(if opts.meatl {
            WEAK_PAGE_MEATL
        } else {
            WEAK_PAGE_PROSE
        });
        out.push('\n');
    }
    for h in hits {
        let score = hit_score(h);
        let weak = page_weak || passage_is_score_weak(score, top);
        out.push_str(&render_hit(h, licences, opts, weak));
    }
    if !opts.meatl {
        out.push('\n');
        out.push_str(&format!("{} passages from '{}'", hits.len(), opts.corpus));
        if opts.age_days.is_some_and(|d| d > 0) {
            out.push_str(&format!(" (index {}d old)", opts.age_days.unwrap_or(0)));
        }
        out.push_str("\nCite file:line for anything you rely on.\n");
    }
    out
}

/// The no-match text. Explicit, because a silent miss makes the next agent
/// re-run the same dead query — this is the line that stops the loop.
pub fn no_match_text(corpus: &str, query: &str, meatl: bool) -> String {
    if meatl {
        meatl_no_line(query, "no-match-in-corpus")
    } else {
        format!(
            "No passage in '{corpus}' matches: {query}\n\
             The corpus is likely wrong for this task — fall back to normal work \
             rather than forcing a bad match.\n"
        )
    }
}

fn note_line(note: &str, meatl: bool) -> String {
    if meatl {
        format!("@mode {note}")
    } else {
        format!("[{note}]")
    }
}

fn hit_score(hit: &Value) -> f64 {
    hit.get("_score").and_then(Value::as_f64).unwrap_or(0.0)
}

fn top_score(hits: &[Value]) -> f64 {
    hits.iter().map(hit_score).fold(0.0, f64::max)
}

/// True when `score` sits strictly below [`WEAK_SCORE_RATIO`] of `top`.
fn passage_is_score_weak(score: f64, top: f64) -> bool {
    top > 0.0 && score < top * WEAK_SCORE_RATIO
}

/// Query content terms: [`query_terms`], stopwords removed, order kept,
/// duplicates dropped. Matching is a lowercase substring of the hit text,
/// the same comparison passage selection uses — literal, so a stem the
/// engine would equate (`channels` / `channel`) counts only when the
/// surface form occurs.
fn content_terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for term in query_terms(query) {
        if STOPWORDS.contains(&term.as_str()) || out.iter().any(|seen| seen == &term) {
            continue;
        }
        out.push(term);
    }
    out
}

/// Every non-`ax_*` string on the hit, plus highlight passages. Coverage
/// reads the record, so a term outside the rendered window still counts.
fn hit_haystack(hit: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(src) = hit.get("_source").and_then(Value::as_object) {
        for (key, value) in src {
            if !key.starts_with("ax_") {
                collect_strings(value, &mut parts);
            }
        }
    }
    if let Some(passages) = hit.pointer("/fields/_passage").and_then(Value::as_array) {
        for passage in passages {
            if let Some(text) = passage.get("text").and_then(Value::as_str) {
                parts.push(text);
            }
        }
    }
    parts.join("\n").to_lowercase()
}

fn collect_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for value in map.values() {
                collect_strings(value, out);
            }
        }
        _ => {}
    }
}

fn terms_covered(haystack: &str, terms: &[String]) -> usize {
    terms
        .iter()
        .filter(|term| haystack.contains(term.as_str()))
        .count()
}

/// A directory or file name that marks archived documentation.
fn path_is_archived(path: &str) -> bool {
    path.split(['/', '\\']).any(|seg| {
        let s = seg.to_ascii_lowercase();
        matches!(
            s.as_str(),
            "archive" | "archived" | "archives" | "_archive" | "_archived"
        ) || s.starts_with("archived.")
            || s.ends_with(".archived")
            || s.contains(".archived.")
    })
}

/// True when the hit is an archived note or lives under an archive path.
///
/// Semantic pages mix current and archived docs with no other signal
/// (#2327). The path is already on the hit; this is the explicit mark the
/// header prints. A source file named `archive.ts` is not archived.
pub fn source_looks_archived(src: &Value) -> bool {
    if src.get("keep_archived").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let path = ["ax_path", "ax_file", "path", "file"]
        .iter()
        .find_map(|k| src.get(*k).and_then(Value::as_str))
        .unwrap_or("");
    path_is_archived(path)
}

/// True when `path` names a backup or archived copy rather than the live file:
/// an archive directory ([`path_is_archived`]), a backup directory
/// (`backup/`, `backups/`, `bak/`, `old/`, `备份/`, `root-bak-20261001/`), or a
/// backup file name (`notes.md.bak`, `notes.md.orig`, `notes.md~`,
/// `notes.md.old`).
///
/// Only used to choose WHICH name of a byte-identical group is cited, so a
/// false positive costs nothing but the name shown (#2402).
pub fn path_looks_like_copy(path: &str) -> bool {
    if path_is_archived(path) {
        return true;
    }
    let segments: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let Some((file, dirs)) = segments.split_last() else {
        return false;
    };
    let dir_is_copy = dirs.iter().any(|seg| {
        let s = seg.to_lowercase();
        matches!(
            s.as_str(),
            "backup" | "backups" | "bak" | "_backup" | "_backups" | "old" | "_old" | "备份"
        ) || s.starts_with("bak-")
            || s.starts_with("bak_")
            || s.starts_with("backup-")
            || s.starts_with("backup_")
            || s.ends_with("-bak")
            || s.ends_with("_bak")
            || s.ends_with(".bak")
            || s.contains("-bak-")
            || s.contains("_bak_")
    });
    let f = file.to_lowercase();
    dir_is_copy
        || f.ends_with('~')
        || [".bak", ".orig", ".old", ".backup"]
            .iter()
            .any(|ext| f.ends_with(ext))
}

/// Cite the live name of a deduplicated file, not its backup copy (#2402).
///
/// Byte-identical files are indexed once; the record keeps every name in
/// `ax_paths` and the canonical `ax_path` is the lowest native path, which is
/// stable for the sync manifest but is often `archive/...` or
/// `backups/...` — so a search answered with the backup's path even though
/// `docs/...` holds the same bytes. When the cited path looks like a copy
/// ([`path_looks_like_copy`]) and another name in `ax_paths` does not, the hit
/// cites that name instead (`ax_path`, and `path` when it mirrored it). The
/// bytes are identical, so lines and passages are unchanged; `ax_paths` and
/// `ax_file` are untouched. Returns whether any hit changed.
pub fn prefer_live_alias_paths(resp: &mut Value) -> bool {
    let Some(hits) = resp.pointer_mut("/hits/hits").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for hit in hits {
        let Some(src) = hit.get_mut("_source").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(cited) = src
            .get("ax_path")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        if !path_looks_like_copy(&cited) {
            continue;
        }
        let live = src
            .get("ax_paths")
            .and_then(Value::as_array)
            .and_then(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|p| *p != cited && !path_looks_like_copy(p))
                    .map(str::to_owned)
            });
        let Some(live) = live else {
            continue;
        };
        if src.get("path").and_then(Value::as_str) == Some(cited.as_str()) {
            src.insert("path".into(), Value::String(live.clone()));
        }
        src.insert("ax_path".into(), Value::String(live));
        changed = true;
    }
    changed
}

/// Share of its `_score` a documentation, demo, or icon hit keeps on a
/// code corpus when the query is a question rather than a lookup (#2513).
/// The same factor as the test/example penalty (#2122): a README that only
/// barely outscored the implementation falls behind it, one that scored
/// more than twice as high stays in front. Nothing is removed.
pub const DOC_PATH_SCORE_FACTOR: f64 = 0.5;

/// Query words that ask for the documentation, demo, or asset itself. A
/// question that names one is not demoted.
const DOC_INTENT_WORDS: &[&str] = &[
    "readme",
    "docs",
    "doc",
    "documentation",
    "demo",
    "demos",
    "sample",
    "samples",
    "example",
    "examples",
    "icon",
    "icons",
    "svg",
    "tutorial",
    "guide",
    "translation",
    "translations",
    "markdown",
    "changelog",
    "notes",
];

/// True when a code-corpus query reads as words, not as one identifier, so
/// implementation should rank above README/docs/demo passages (#2513).
///
/// [`looks_natural_language`](crate::code_query::looks_natural_language),
/// or two or more words that are all plain (letters or digits, any case:
/// `WAL rotation`). A single token (`getUserInfo`, `Tree::flush`,
/// `README`) and a query that holds an identifier (`QueryOrders live`)
/// stay lookups. A query that names docs, a demo, an example, or an icon
/// asks for that content and is left alone.
pub fn query_prefers_implementation(query: &str) -> bool {
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.len() < 2 {
        return false;
    }
    let bare = |w: &str| -> String {
        w.trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
    };
    if words
        .iter()
        .any(|w| DOC_INTENT_WORDS.contains(&bare(w).as_str()))
    {
        return false;
    }
    if crate::code_query::looks_natural_language(query) {
        return true;
    }
    words.iter().all(|w| {
        let w =
            w.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '"' | '\'' | '(' | ')' | '?'));
        if w.is_empty() || !w.chars().all(char::is_alphanumeric) {
            return false;
        }
        // `getUserInfo` / `QueryOrders`: an inner capital after a
        // lowercase letter is an identifier. `WAL` and `Rotation` are not.
        !w.as_bytes()
            .windows(2)
            .any(|p| p[0].is_ascii_lowercase() && p[1].is_ascii_uppercase())
    })
}

/// Directory names whose files are documentation, demos, samples, or icon
/// assets rather than the implementation.
fn is_doc_dir(seg: &str) -> bool {
    matches!(
        seg,
        "docs" | "documentation" | "sample" | "samples" | "icons"
    ) || seg.contains("demo")
}

/// Extensions of prose markup files. On a code corpus these are notes,
/// changelogs, feedback, and design text wherever they sit (#2513 found
/// `user-feedback/*.md` and `tools/**/*.md` above the code they describe),
/// not the implementation. `.txt` is left out: `CMakeLists.txt` and
/// `requirements.txt` are build inputs, and plain-text sources ride it.
const PROSE_MARKUP_EXTENSIONS: &[&str] =
    &[".md", ".markdown", ".mdx", ".rst", ".adoc", ".asciidoc"];

/// True for a README (any extension, any translation: `README.zh-CN.md`),
/// a prose markup file anywhere ([`PROSE_MARKUP_EXTENSIONS`]: `.md`,
/// `.rst`, `.adoc`, ...), a file under `docs/`, `demo/`, `*demo*/`,
/// `samples/`, `sample/` or `icons/`, and an `.svg` asset. `path` may use
/// `/` or `\`.
pub fn path_is_doc_like(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_lowercase();
    let segs: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    let Some((file, dirs)) = segs.split_last() else {
        return false;
    };
    let readme = *file == "readme" || file.starts_with("readme.");
    readme
        || file.ends_with(".svg")
        || PROSE_MARKUP_EXTENSIONS
            .iter()
            .any(|ext| file.ends_with(ext))
        || dirs.iter().any(|seg| is_doc_dir(seg))
}

/// An index whose name marks an icon or SVG asset dataset
/// (`ax-packages-icons`, #2513): a `-`/`_`-separated segment `icons`,
/// `icon`, or `svg`.
fn index_is_icon_dataset(index: &str) -> bool {
    index
        .to_lowercase()
        .split(['-', '_'])
        .any(|seg| matches!(seg, "icons" | "icon" | "svg"))
}

fn hit_is_doc_like(hit: &Value) -> bool {
    let src = hit.get("_source").unwrap_or(&Value::Null);
    let path = src
        .get("ax_path")
        .or_else(|| src.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("");
    path_is_doc_like(path)
        || hit
            .get("_index")
            .and_then(Value::as_str)
            .is_some_and(index_is_icon_dataset)
}

/// Halve the `_score` of README/docs/demo/icon hits on a code corpus when
/// [`query_prefers_implementation`] holds, then stable-sort by score
/// (#2513). Hits with no numeric `_score` sort as 0 and are not given one.
/// A lookup query, or a page with no such hit (or only such hits), is
/// unchanged.
pub fn demote_doc_hits_for_question(hits: &mut [Value], query: &str) {
    if hits.len() < 2 || !query_prefers_implementation(query) {
        return;
    }
    let flags: Vec<bool> = hits.iter().map(hit_is_doc_like).collect();
    if !flags.iter().any(|f| *f) || flags.iter().all(|f| *f) {
        return;
    }
    let scores: Vec<(f64, Option<f64>)> = hits
        .iter()
        .zip(&flags)
        .map(
            |(hit, doc)| match hit.get("_score").and_then(Value::as_f64) {
                Some(base) if *doc => {
                    let cut = base * DOC_PATH_SCORE_FACTOR;
                    (cut, Some(cut))
                }
                Some(base) => (base, None),
                None => (0.0, None),
            },
        )
        .collect();
    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_by(|&a, &b| {
        scores[b]
            .0
            .partial_cmp(&scores[a].0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    let original = hits.to_vec();
    for (place, old) in order.into_iter().enumerate() {
        let mut hit = original[old].clone();
        if let (Some(score), Some(obj)) = (scores[old].1, hit.as_object_mut()) {
            obj.insert("_score".into(), serde_json::json!(score));
        }
        hits[place] = hit;
    }
}

/// The plain-search ranking pass on a code corpus: the README/docs/demo
/// penalty for a question ([`demote_doc_hits_for_question`], #2513), then
/// [`demote_sparse_definitions`] (#2327).
///
/// `xerj search` and the `xerj_search` MCP tool call this after the
/// test/example penalty, and only on a code corpus, so the doc penalty
/// reaches both surfaces from here. `xerj def`, `xerj code` and a prose
/// corpus call [`demote_sparse_definitions`] alone: def and code scores are
/// not plain BM25 (kind weights, RRF), where a halving means something
/// else, and a prose corpus is all documentation.
pub fn demote_sparse_definition_hits(hits: &mut [Value], query: &str) {
    demote_doc_hits_for_question(hits, query);
    demote_sparse_definitions(hits, query);
}

/// Move a one-term symbol definition behind hits that cover more of a
/// multi-term question (#2327).
///
/// The definition is the per-symbol document (`name` + `kind`) whose name
/// matches exactly one content term and whose text matches no other. Hits
/// that cover more terms keep their relative order, then the sparse
/// definitions follow in theirs. A one- or two-term query is a lookup and
/// is left alone, including two definitions that share one name. When no
/// hit covers a second term, the page is unchanged.
pub fn demote_sparse_definitions(hits: &mut [Value], query: &str) {
    let terms = content_terms(query);
    if terms.len() < MIN_TERMS_FOR_COVERAGE || hits.len() < 2 {
        return;
    }
    let covered: Vec<usize> = hits
        .iter()
        .map(|hit| terms_covered(&hit_haystack(hit), &terms))
        .collect();
    if covered.iter().copied().max().unwrap_or(0) < 2 {
        return;
    }
    let sparse: Vec<bool> = hits
        .iter()
        .enumerate()
        .map(|(i, hit)| {
            let src = hit.get("_source").unwrap_or(&Value::Null);
            let Some(name) = src.get("name").and_then(Value::as_str) else {
                return false;
            };
            if name.is_empty() || src.get("kind").and_then(Value::as_str).is_none() {
                return false;
            }
            let name_l = name.to_lowercase();
            let name_hits = terms.iter().filter(|t| name_l.contains(t.as_str())).count();
            name_hits == 1 && covered[i] == 1
        })
        .collect();
    if sparse.iter().all(|flag| !flag) {
        return;
    }
    let mut order = Vec::with_capacity(hits.len());
    for (i, flag) in sparse.iter().enumerate() {
        if !flag {
            order.push(i);
        }
    }
    if order.is_empty() {
        return;
    }
    for (i, flag) in sparse.iter().enumerate() {
        if *flag {
            order.push(i);
        }
    }
    let original = hits.to_vec();
    for (dest, src) in order.into_iter().enumerate() {
        hits[dest] = original[src].clone();
    }
}

/// The query when it is one compound identifier: `LabPanoAdapter`,
/// `resolve_exports`, `svgTrend` (#2426).
///
/// Only compound names qualify. The analyzer splits them into parts, so a
/// different symbol that shares a part (`MapAdapter`) can outrank the one
/// the agent named. A plain word such as `Token` is left to the engine.
pub fn compound_identifier(query: &str) -> Option<&str> {
    let q = query.trim();
    let first = q.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return None;
    }
    if !q
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    {
        return None;
    }
    let bytes = q.as_bytes();
    let camel = bytes
        .windows(2)
        .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase());
    let snake = q.trim_matches('_').contains('_');
    (camel || snake).then_some(q)
}

/// True when the hit names `ident` as its symbol: the per-symbol `name`,
/// or an entry in the file record's `symbols` list. Case-sensitive.
fn hit_defines(hit: &Value, ident: &str) -> bool {
    let Some(src) = hit.get("_source") else {
        return false;
    };
    if src.get("name").and_then(Value::as_str) == Some(ident) {
        return true;
    }
    src.get("symbols")
        .and_then(Value::as_array)
        .is_some_and(|syms| {
            syms.iter()
                .any(|s| s.get("name").and_then(Value::as_str) == Some(ident))
        })
}

/// Move hits that define the queried compound identifier to the front
/// (#2426). Both groups keep their engine order. Any other query, or a page
/// with no such hit, is unchanged.
pub fn promote_exact_identifier_hits(hits: &mut [Value], query: &str) {
    let Some(ident) = compound_identifier(query) else {
        return;
    };
    let defines: Vec<bool> = hits.iter().map(|h| hit_defines(h, ident)).collect();
    if !defines.contains(&true) || defines.iter().all(|d| *d) {
        return;
    }
    let original = hits.to_vec();
    let order = (0..original.len())
        .filter(|&i| defines[i])
        .chain((0..original.len()).filter(|&i| !defines[i]));
    for (dest, src) in order.enumerate() {
        hits[dest] = original[src].clone();
    }
}

/// A warning when the query is a compound identifier and no hit on the page
/// contains it (#2426). The hits then match only parts of the name, and the
/// agent should not read them as the definition.
pub fn exact_identifier_miss(hits: &[Value], query: &str) -> Option<String> {
    let ident = compound_identifier(query)?;
    if hits.is_empty() {
        return None;
    }
    let needle = ident.to_lowercase();
    if hits.iter().any(|h| hit_haystack(h).contains(&needle)) {
        return None;
    }
    Some(format!(
        "no result contains `{ident}` itself; these hits only share parts of the name. \
         It may not be indexed in this corpus (or the index is stale): check the source \
         directly before relying on them"
    ))
}

/// One RRF leg at rank 1: `1/(k+1)`. Two legs at rank 1 — a typical strong
/// hybrid hit — score twice that. k is [`super::RRF_K`] (60), the value the
/// request sends.
fn rrf_one_leg_rank1() -> f64 {
    1.0 / (super::RRF_K as f64 + 1.0)
}

/// The page is a weak match when the best passage does not cover the query,
/// or when a hybrid/RRF top score is below one leg at rank 1.
///
/// Coverage: the query has at least [`MIN_TERMS_FOR_COVERAGE`] content terms
/// and the best hit's text contains strictly fewer than half of them
/// (`matched * 2 < terms`). That is the nearest-neighbour page, whose RRF
/// scores sit next to a real hit's (rank 1 on both legs is `2/(k+1)` either
/// way), and the one-term collision (`recall` inside `recall@k`).
///
/// Score: with `rrf_scores`, a top score strictly below [`rrf_one_leg_rank1`]
/// is under half of the two-leg rank-1 score. BM25 has no such bar — its
/// magnitude is the corpus's IDF — so a BM25 page is weak only on coverage,
/// and a passage is marked on its own only by [`passage_is_score_weak`].
fn page_is_weak_match(hits: &[Value], opts: &RenderOpts, top: f64) -> bool {
    if opts.rrf_scores && top > 0.0 && top < rrf_one_leg_rank1() {
        return true;
    }
    let terms = content_terms(opts.query);
    if terms.len() < MIN_TERMS_FOR_COVERAGE {
        return false;
    }
    let best = hits
        .iter()
        .map(|hit| terms_covered(&hit_haystack(hit), &terms))
        .max()
        .unwrap_or(0);
    best * 2 < terms.len()
}

/// `file:line` when the record or a lexical `_passage` carries one.
/// Otherwise a line-unknown header that says why and how to get a line —
/// a bare path reads as a finished citation, and a semantic chunk ordinal
/// is not a line.
#[cfg(test)]
fn citation(hit: &Value, lexical_lines: bool) -> String {
    citation_in(hit, lexical_lines, None, "")
}

/// Why a header has no line, and the command that puts one there.
///
/// A pack built before file lines were stored (no `line` / `start_line`, no
/// `symbols[].line`, no `code:<line>:<name>` locator) and with no checkout
/// to search used to print a bare `(line unknown)`. The footer still asks
/// the agent to cite file:line, so the header names the gap and the fix.
const LINE_UNKNOWN_HINT: &str = "no file line on this record or in the corpus checkout; re-pull the pack or rebuild with xerj corpus index <name> --fresh";

fn line_unknown(path: &str, explain: bool) -> String {
    if explain {
        format!("{path} (line unknown — {LINE_UNKNOWN_HINT})")
    } else {
        format!("{path} (line unknown)")
    }
}

/// [`citation`] with the corpus checkout and the query that selected the hit.
///
/// A prose section record (it has a `section` field, or an `s<N>` locator)
/// never turns its passage ordinal into a file line: that ordinal counts
/// lines of the re-flowed section, so every Markdown hit used to read
/// `file:1` or `file (line unknown)` (issue #1892). With the checkout, the
/// passage's first distinctive line is looked up in the file.
///
/// A whole-file code record (Python `.py`, locator `code`) has no top-level
/// line. Its matching line is the lexical `_passage` ordinal when that
/// passage is the source text. When the winning passage is the synthetic
/// `defs` / `title` / `name` list — the usual case for a long module whose
/// symbol names pack the query into one short field — that ordinal is not a
/// file line (issue #2195). The same record's `symbols[].line`, or the
/// passage text located in the checkout, is.
fn citation_in(
    hit: &Value,
    lexical_lines: bool,
    checkout: Option<&std::path::Path>,
    query: &str,
) -> String {
    let src = hit.get("_source").unwrap_or(&Value::Null);
    let path = ["ax_path", "ax_file", "path", "file"]
        .iter()
        .find_map(|k| src.get(*k).and_then(Value::as_str))
        .unwrap_or("?");
    let stored = ["line", "start_line", "lineno"]
        .iter()
        .find_map(|k| src.get(*k).and_then(Value::as_u64))
        .filter(|n| *n != 0);
    let line = stored.or_else(|| line_from_code_locator(src)).or_else(|| {
        if is_prose_section(src) {
            checkout.and_then(|dir| line_in_checkout(hit, src, dir, path))
        } else {
            lexical_passage_line(hit, lexical_lines)
                .or_else(|| symbol_file_line(src, query))
                .or_else(|| {
                    checkout.and_then(|dir| source_passage_line_in_checkout(hit, dir, path))
                })
                .or_else(|| symbol_named_in_passage(src, hit))
        }
    });
    match line {
        Some(n) => format!("{path}:{n}"),
        // A path that would leave the checkout is never opened, and it is
        // not a pack that a rebuild would fix.
        None => line_unknown(path, rel_stays_in_checkout(path)),
    }
}

/// `code:<line>:<name>` — the per-declaration locator. The line is the
/// file line even when the `line` field itself was not stored.
fn line_from_code_locator(src: &Value) -> Option<u64> {
    let loc = src.get("ax_locator").and_then(Value::as_str)?;
    let rest = loc.strip_prefix("code:")?;
    let (num, _) = rest.split_once(':')?;
    let n: u64 = num.parse().ok()?;
    (n != 0).then_some(n)
}

/// File line of the definition [`super::passage::symbol_passage`] would
/// show for `query`. That is the line on `symbols[].line`, which a
/// whole-file code record stores even when the header's passage came from
/// the `defs` list. The label format is `{kind} {name} @ line {start}`.
fn symbol_file_line(src: &Value, query: &str) -> Option<u64> {
    if query.is_empty() {
        return None;
    }
    let body = src
        .get("body")
        .and_then(Value::as_str)
        .or_else(|| src.get("text").and_then(Value::as_str))
        .unwrap_or("");
    if body.is_empty() {
        return None;
    }
    let (_, label) = symbol_passage(body, src, query, usize::MAX)?;
    let n = label.rsplit_once("@ line ")?.1.parse::<u64>().ok()?;
    (n != 0).then_some(n)
}

/// A `symbols[].line` whose name occurs in the passage text. Used when the
/// body is not on the hit (so [`symbol_file_line`] cannot score a span) and
/// the checkout does not hold the file. The earliest name in the passage
/// wins; equal positions keep the earlier symbol, which the extractor emits
/// in source order.
fn symbol_named_in_passage(src: &Value, hit: &Value) -> Option<u64> {
    let text = hit
        .pointer("/fields/_passage/0/text")
        .and_then(Value::as_str)?;
    let syms = src.get("symbols").and_then(Value::as_array)?;
    let mut found: Option<(usize, u64)> = None;
    for s in syms {
        let Some(name) = s.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(line) = s.get("line").and_then(Value::as_u64).filter(|n| *n != 0) else {
            continue;
        };
        if name.chars().count() < 3 {
            continue;
        }
        // Whole identifier only: `per` must not match inside `get_permissions`.
        if let Some(pos) = identifier_at(text, name) {
            if found.is_none_or(|(at, _)| pos < at) {
                found = Some((pos, line));
            }
        }
    }
    found.map(|(_, line)| line)
}

/// Byte index of `name` in `text` where both sides are identifier boundaries
/// (start/end, or a character that is not ASCII alphanumeric or `_`).
fn identifier_at(text: &str, name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(pos) = text[from..].find(name) {
        let abs = from + pos;
        let end = abs + name.len();
        // `find` returns a char boundary and the match is exactly `name`, so
        // `end` is a char boundary too.
        let before_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let after_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            return Some(abs);
        }
        from = end;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A record cut from prose by the document extractor: `section` is stamped on
/// multi-section documents, and the locator is `s<N>` (or `<prefix>-s<N>`).
fn is_prose_section(src: &Value) -> bool {
    if src.get("section").is_some() {
        return true;
    }
    let loc = src.get("ax_locator").and_then(Value::as_str).unwrap_or("");
    let tail = loc.rsplit('-').next().unwrap_or(loc);
    tail.len() > 1 && tail.starts_with('s') && tail[1..].bytes().all(|b| b.is_ascii_digit())
}

/// A line distinctive enough to look up: at least 12 non-space characters.
fn distinctive_line(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|l| l.chars().filter(|c| !c.is_whitespace()).count() >= 12)
}

/// True when `rel` is a relative path with only normal components, so joining
/// it onto the checkout cannot escape that directory.
fn rel_stays_in_checkout(rel: &str) -> bool {
    let rel_path = std::path::Path::new(rel);
    !rel_path.is_absolute()
        && rel_path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// 1-based line of `needle` in the checked-out file. `None` when the path
/// would leave the checkout, the file is not there, or the text is absent.
fn line_of_needle(dir: &std::path::Path, rel: &str, needle: &str) -> Option<u64> {
    if !rel_stays_in_checkout(rel) {
        return None;
    }
    let file = std::fs::read_to_string(dir.join(rel)).ok()?;
    file.lines()
        .position(|l| l.contains(needle))
        .map(|i| i as u64 + 1)
}

/// 1-based line of the passage (or, without one, of the section start) in the
/// checked-out file. `None` when the file is not there, the path would leave
/// the checkout, or the text is not found verbatim.
fn line_in_checkout(hit: &Value, src: &Value, dir: &std::path::Path, rel: &str) -> Option<u64> {
    let passage = hit
        .pointer("/fields/_passage/0/text")
        .and_then(Value::as_str)
        .and_then(distinctive_line);
    let section = src
        .get("body")
        .and_then(Value::as_str)
        .and_then(distinctive_line);
    let needle = passage.or(section)?;
    line_of_needle(dir, rel, needle)
}

/// Locate a code passage in the checkout. Only a passage taken from source
/// text (`body`, `text`, `code`, `impl`, or an unnamed field) is searched:
/// a `defs` / `title` / `name` passage is a synthetic list and is not a line
/// of the file. The whole `body` is not searched either — its first line is
/// the file head, not the match.
fn source_passage_line_in_checkout(hit: &Value, dir: &std::path::Path, rel: &str) -> Option<u64> {
    let field = hit
        .pointer("/fields/_passage/0/field")
        .and_then(Value::as_str);
    if matches!(field, Some("defs" | "title" | "name" | "defs_expanded")) {
        return None;
    }
    let needle = hit
        .pointer("/fields/_passage/0/text")
        .and_then(Value::as_str)
        .and_then(distinctive_line)?;
    line_of_needle(dir, rel, needle)
}

/// 1-based file line from a lexical passage. `ordinal` is a chunk index
/// on a semantic hit, so this stays `None` unless the caller set
/// `lexical_lines`. `defs` / `defs_expanded` / `title` / `name` ordinals are
/// lines of a synthetic list, not of the file, and a passage without
/// `start_offset` has no window to cite.
fn lexical_passage_line(hit: &Value, lexical_lines: bool) -> Option<u64> {
    if !lexical_lines {
        return None;
    }
    let first = hit.pointer("/fields/_passage/0")?.as_object()?;
    if matches!(
        first.get("field").and_then(Value::as_str),
        Some("defs" | "title" | "name" | "defs_expanded")
    ) {
        return None;
    }
    first.get("start_offset")?;
    first.get("ordinal").and_then(Value::as_u64).map(|o| o + 1)
}

fn render_hit(
    h: &Value,
    licences: &HashMap<String, String>,
    opts: &RenderOpts,
    weak: bool,
) -> String {
    let src = h.get("_source").cloned().unwrap_or(Value::Null);
    let loc = citation_in(h, opts.lexical_lines, opts.checkout, opts.query);
    let score = hit_score(h);
    let lic = licences
        .get(locator_repo(&loc))
        .cloned()
        .unwrap_or_default();
    // The header still names `lic` (including UNKNOWN / NONE-FOUND). The
    // banner and the strict withhold follow the copy-warning rule, which
    // drops only an unidentified licence on an own corpus.
    let restricted = licence::copy_warning_applies(&lic, opts.own);

    if opts.meatl {
        return meatl_ok_line(&MeatlOk {
            loc: &loc,
            score: Some(if opts.rrf_scores {
                MeatlScore::Rrf(score)
            } else {
                MeatlScore::Score(score)
            }),
            why: (!lic.is_empty()).then_some(lic.as_str()),
            weak,
            archived: source_looks_archived(&src),
            ..MeatlOk::default()
        });
    }

    let shown = if opts.rrf_scores {
        format!("rrf {score:.4}")
    } else {
        format!("score {score:.2}")
    };
    let lic_part = if lic.is_empty() {
        String::new()
    } else {
        format!(", {lic}")
    };
    let weak_part = if weak { ", weak" } else { "" };
    let archived_part = if source_looks_archived(&src) {
        ", archived"
    } else {
        ""
    };
    let mut out = format!("\n─── {loc}  ({shown}{lic_part}{weak_part}{archived_part})\n");

    // `body` is the content field of every family EXCEPT plain text (`.txt`
    // mirrors put their passage in `text`, #1139) and `*-symbols` records
    // (which store the declaration in `code`). `code` is trusted ONLY on a
    // record with the symbol shape (`name` + `kind` + numeric `line`): a
    // raw-JSON record (#1158) may carry its own short `code` field (an error
    // code, a CWE id) that must not displace its real content. A raw-JSON
    // record's text lives in schema-named fields (`summary`, `details`, …),
    // so the last resort is the longest non-`ax_*` string field.
    let body = src
        .get("body")
        .and_then(Value::as_str)
        .or_else(|| src.get("text").and_then(Value::as_str))
        .or_else(|| {
            is_symbol_record(&src)
                .then(|| src.get("code").and_then(Value::as_str))
                .flatten()
        })
        .map(str::to_string)
        .unwrap_or_else(|| longest_string_field(&src));

    if opts.full > 0 && !(restricted && opts.strict_licence) {
        // Prefer the matching DEFINITION over a byte window; fall back to the
        // window only when the record carries no usable symbols (a data
        // file, or a language whose extractor found nothing — issue #170).
        let sp = if opts.no_symbol {
            None
        } else {
            symbol_passage(&body, &src, opts.query, opts.full)
        };
        match sp {
            Some((text, label)) => {
                out.push_str(&format!(
                    "    [{label} — {} of {} chars]\n",
                    commaus(py_len(&text)),
                    commaus(py_len(&body))
                ));
                out.push_str(&text);
                out.push('\n');
            }
            None => {
                let (window, start, total) = best_window(&body, opts.query, opts.full);
                if total > py_len(&window) {
                    out.push_str(&format!(
                        "    [no symbol match; showing {} of {} chars from offset {}, \
                         window centred on the match]\n",
                        commaus(py_len(&window)),
                        commaus(total),
                        commaus(start)
                    ));
                }
                out.push_str(&window);
                out.push('\n');
            }
        }
    } else if opts.full > 0 {
        // strict licence policy: the code itself is the thing not to hand
        // over; provenance and the warning stay.
        out.push_str("    [passage withheld: restricted licence (licence_policy strict)]\n");
    } else {
        // Only reachable via `--full 0`. No highlight is ever requested
        // (issue #177 — it reorders hits), so this is the file head and is
        // labelled as such rather than passed off as a matching passage.
        let head = take_chars(&body, 400);
        if py_len(&body) > py_len(&head) {
            out.push_str(&format!(
                "    [file head; {} of {} chars — pass --full N for the matching definition]\n",
                commaus(py_len(&head)),
                commaus(py_len(&body))
            ));
        }
        out.push_str(&format!("    {}\n", head.replace('\n', "\n    ")));
    }

    if restricted {
        out.push_str(&licence::hit_warning_line(&lic));
        out.push('\n');
    }
    out
}

// ───────────────────────── MEATL lines (one writer) ─────────────────────────
//
// Spec: `tools/xerj-code/MEATL.md`. Every MEATL line XERJ prints is built
// here, and [`meatl_check`] is the grammar the spec states. The tests run
// each shipped shape through it, so the renderer and the spec cannot drift.

/// Keys the grammar admits. An unknown key is an error.
const MEATL_KEYS: &[&str] = &[
    "q", "k", "corpus", "lang", "f", "e", "why", "score", "rrf", "kind", "more", "fix", "p",
];

/// Bare tokens the grammar admits after the verb.
const MEATL_FLAGS: &[&str] = &["weak", "archived"];

/// Verbs and the key each one requires (`""`: none).
const MEATL_VERBS: &[(&str, &str)] = &[
    ("need", "q"),
    ("ok", "f"),
    ("no", "q"),
    ("weak", "why"),
    ("edit", "f"),
    ("fail", "e"),
    ("done", ""),
];

/// A MEATL value: bare when it has no whitespace, quote, backslash or `=`
/// and is not empty; otherwise double-quoted with `\"`, `\\`, `\n`, `\t`.
pub fn meatl_value(value: &str) -> String {
    let bare = !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\' | '='));
    if bare {
        value.to_string()
    } else {
        meatl_quoted(value)
    }
}

/// Always-quoted form of [`meatl_value`], for `q` and `p`.
pub fn meatl_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => {}
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The score a MEATL `@ok` line carries.
#[derive(Debug, Clone, Copy)]
pub enum MeatlScore {
    /// `score=12.34` (BM25).
    Score(f64),
    /// `rrf=0.1234` (fused rank).
    Rrf(f64),
}

/// One `@ok` evidence line.
#[derive(Debug, Default)]
pub struct MeatlOk<'a> {
    /// `path:line`, `path:start-end`, or what the surface cites.
    pub loc: &'a str,
    pub score: Option<MeatlScore>,
    pub kind: Option<&'a str>,
    /// Licence on a corpus hit, a short reason elsewhere.
    pub why: Option<&'a str>,
    /// Other lines of the same file that also matched.
    pub more: &'a [String],
    pub weak: bool,
    pub archived: bool,
    /// The short passage. `None` is the locator-only line.
    pub passage: Option<&'a str>,
}

/// `@ok f=<loc>[ score=..|rrf=..][ kind=..][ why=..][ more=..][ weak][ archived][ p=".."]`
/// with the trailing newline.
pub fn meatl_ok_line(ok: &MeatlOk) -> String {
    let mut out = format!("@ok f={}", meatl_value(ok.loc));
    match ok.score {
        Some(MeatlScore::Score(s)) => out.push_str(&format!(" score={s:.2}")),
        Some(MeatlScore::Rrf(s)) => out.push_str(&format!(" rrf={s:.4}")),
        None => {}
    }
    if let Some(kind) = ok.kind.filter(|k| !k.is_empty()) {
        out.push_str(&format!(" kind={}", meatl_value(kind)));
    }
    if let Some(why) = ok.why.filter(|w| !w.is_empty()) {
        out.push_str(&format!(" why={}", meatl_value(why)));
    }
    if !ok.more.is_empty() {
        out.push_str(&format!(" more={}", meatl_value(&ok.more.join(","))));
    }
    if ok.weak {
        out.push_str(" weak");
    }
    if ok.archived {
        out.push_str(" archived");
    }
    if let Some(p) = ok.passage.filter(|p| !p.is_empty()) {
        out.push_str(&format!(" p={}", meatl_quoted(p)));
    }
    out.push('\n');
    out
}

/// `@no q="<query>" why=<slug>` with the trailing newline.
pub fn meatl_no_line(query: &str, why: &str) -> String {
    format!("@no q={} why={}\n", meatl_quoted(query), meatl_value(why))
}

/// `@weak why=<slug>[ fix="<command>"]` with the trailing newline: the
/// answer may be wrong for a stated reason (a stale index, a thin corpus).
pub fn meatl_weak_line(why: &str, fix: Option<&str>) -> String {
    let mut out = format!("@weak why={}", meatl_value(why));
    if let Some(fix) = fix.filter(|f| !f.is_empty()) {
        out.push_str(&format!(" fix={}", meatl_quoted(fix)));
    }
    out.push('\n');
    out
}

/// Check one line against the MEATL grammar in `tools/xerj-code/MEATL.md`.
/// `Err` names what is wrong. A trailing newline is not part of the line.
pub fn meatl_check(line: &str) -> Result<(), String> {
    let Some(rest) = line.strip_prefix('@') else {
        return Err("a MEATL line starts with '@'".into());
    };
    // `@mode <text>`: a note on how the answer was produced, free text.
    if let Some(note) = rest.strip_prefix("mode ") {
        return if note.trim().is_empty() {
            Err("@mode needs text".into())
        } else {
            Ok(())
        };
    }
    let (verb, mut tail) = match rest.split_once(' ') {
        Some((v, t)) => (v, t),
        None => (rest, ""),
    };
    let Some((_, required)) = MEATL_VERBS.iter().find(|(v, _)| *v == verb) else {
        return Err(format!("unknown verb '@{verb}'"));
    };
    let mut seen: Vec<&str> = Vec::new();
    while !tail.is_empty() {
        if tail.starts_with(' ') {
            return Err("fields are separated by exactly one space".into());
        }
        let key_end = tail.find(['=', ' ']).unwrap_or(tail.len());
        let key = &tail[..key_end];
        if tail[key_end..].starts_with('=') {
            if !MEATL_KEYS.contains(&key) {
                return Err(format!("unknown key '{key}'"));
            }
            if seen.contains(&key) {
                return Err(format!("key '{key}' is repeated"));
            }
            seen.push(key);
            let value = &tail[key_end + 1..];
            let used = if let Some(quoted) = value.strip_prefix('"') {
                let mut end = None;
                let mut escaped = false;
                for (i, c) in quoted.char_indices() {
                    if escaped {
                        if !matches!(c, '"' | '\\' | 'n' | 't') {
                            return Err(format!("bad escape '\\{c}' in '{key}'"));
                        }
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        end = Some(i);
                        break;
                    }
                }
                let Some(end) = end else {
                    return Err(format!("unterminated quote in '{key}'"));
                };
                end + 2
            } else {
                let end = value.find(' ').unwrap_or(value.len());
                let bare = &value[..end];
                if bare.is_empty() {
                    return Err(format!("key '{key}' has no value"));
                }
                if bare.contains(['"', '\\', '=']) {
                    return Err(format!("value of '{key}' must be quoted"));
                }
                end
            };
            tail = &value[used..];
        } else {
            if !MEATL_FLAGS.contains(&key) {
                return Err(format!("unknown flag '{key}'"));
            }
            tail = &tail[key_end..];
        }
        if let Some(next) = tail.strip_prefix(' ') {
            if next.is_empty() {
                return Err("trailing space".into());
            }
            tail = next;
        } else if !tail.is_empty() {
            return Err("fields are separated by one space".into());
        }
    }
    if !required.is_empty() && !seen.contains(required) {
        return Err(format!("@{verb} requires '{required}'"));
    }
    Ok(())
}

// ───────────────────────── LeanT wire (one writer) ──────────────────────────
//
// Spec: `https://leant.org/spec` (`tools/xerj-code/LEANT.md`). LeanT replaces
// MEATL's quoted `p="..."` attribute (which broke BPE merges on escaped `\n`
// newlines) with 1-space verbatim continuation lines and `in <dir>/` prefix
// factoring.

/// Sanitize a single-line LeanT header segment so outside text (paths,
/// notes, kinds) can never inject a newline or control character into the
/// structured stream.
fn leane_clean_inline(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Split `loc` into `(Some(dir_without_trailing_slash), filename_and_suffix)`
/// when `loc` is a repo-relative path with at least one `/` and no whitespace
/// in the directory portion. Paths with spaces, brackets (`[index] ...`) or no
/// `/` return `(None, loc)`.
fn leane_split_dir(loc: &str) -> (Option<&str>, &str) {
    // Strip any `:line` / `#locator` / ` page N` suffix before finding the last
    // path separator so `#foo/bar` never looks like a directory.
    let path_end = loc.find([':', '#', ' ']).unwrap_or(loc.len());
    let path_part = &loc[..path_end];
    let Some(slash) = path_part.rfind('/') else {
        return (None, loc);
    };
    let dir = &loc[..slash];
    if dir.is_empty() || dir.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return (None, loc);
    }
    let rel = &loc[slash + 1..];
    if rel.is_empty() {
        return (None, loc);
    }
    (Some(dir), rel)
}

/// Format sibling lines (`hit.more`, typically `[":131", ":214"]`) onto `loc`:
/// when `loc` already ends with `:<digits>` and every sibling starts with `:`,
/// attach them as `path:20,131,214` (one compact locator token); otherwise
/// append them as `,l1,l2`.
fn leane_loc_with_more(loc: &str, more: &[String]) -> String {
    let base = leane_clean_inline(loc);
    if more.is_empty() {
        return base;
    }
    let mut extras: Vec<String> = Vec::with_capacity(more.len());
    for m in more {
        let cleaned = leane_clean_inline(m);
        let stripped = cleaned.strip_prefix(':').unwrap_or(&cleaned);
        if !stripped.is_empty() {
            extras.push(stripped.to_string());
        }
    }
    if extras.is_empty() {
        return base;
    }
    let ends_with_line = base
        .rsplit_once(':')
        .is_some_and(|(_, tail)| !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()));
    if ends_with_line {
        format!("{base},{}", extras.join(","))
    } else {
        format!("{base} (+{})", extras.join(","))
    }
}

/// `no "<query>" : <why>` with the trailing newline.
pub fn leane_no_line(query: &str, why: &str) -> String {
    let slug = leane_clean_inline(why);
    let slug = if slug.is_empty() { "zero-hits" } else { &slug };
    format!("no {} : {slug}\n", meatl_quoted(query))
}

/// `weak <why>[ | fix: <command>]` with the trailing newline.
pub fn leane_weak_line(why: &str, fix: Option<&str>) -> String {
    let slug = leane_clean_inline(why);
    let mut out = format!("weak {slug}");
    if let Some(fix) = fix.map(leane_clean_inline).filter(|f| !f.is_empty()) {
        out.push_str(&format!(" | fix: {fix}"));
    }
    out.push('\n');
    out
}

/// `weak <path> : <why>[ | fix: <command>]` with the trailing newline (#3818).
pub fn leane_weak_path_line(path: &str, why: &str, fix: Option<&str>) -> String {
    let path = leane_clean_inline(path);
    let slug = leane_clean_inline(why);
    let mut out = if path.is_empty() {
        format!("weak {slug}")
    } else {
        format!("weak {path} : {slug}")
    };
    if let Some(fix) = fix.map(leane_clean_inline).filter(|f| !f.is_empty()) {
        out.push_str(&format!(" | fix: {fix}"));
    }
    out.push('\n');
    out
}

/// Optional folder-level context note file (#3802).
pub const FOLDER_CONTEXT_FILE: &str = ".xerj-context";

/// Maximum display length (in Unicode scalar values, including ellipsis) of a
/// `.xerj-context` note.
pub const MAX_FOLDER_CONTEXT_CHARS: usize = 200;

/// Maximum bytes read from a single `.xerj-context` file.
const FOLDER_CONTEXT_READ_CAP: u64 = 4096;

/// A folder-level context note loaded from `.xerj-context` (#3802).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderContext {
    /// Directory prefix without trailing `/` (e.g. `"src/billing"`, or `"."`
    /// for the project root).
    pub dir: String,
    /// Trimmed, control-character-free, length-capped context note.
    pub note: String,
}

/// Sanitize raw `.xerj-context` file text into a single-line note safe for
/// LeanT wire and terminal output: strips ANSI CSI/OSC escape sequences and
/// control characters, collapses whitespace, and caps at
/// [`MAX_FOLDER_CONTEXT_CHARS`] characters. Returns `None` when nothing
/// printable remains.
pub fn sanitize_folder_context_note(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_FOLDER_CONTEXT_CHARS + 32));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... <0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for esc in chars.by_ref() {
                        if ('@'..='~').contains(&esc) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ] ... (BEL | ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(esc) = chars.next() {
                        if esc == '\x07' {
                            break;
                        }
                        if esc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        match c {
            '\n' | '\r' | '\t' => cleaned.push(' '),
            ch if ch.is_control() => {}
            ch => cleaned.push(ch),
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() > MAX_FOLDER_CONTEXT_CHARS {
        let mut cut: String = collapsed
            .chars()
            .take(MAX_FOLDER_CONTEXT_CHARS.saturating_sub(1))
            .collect();
        while cut.ends_with(char::is_whitespace) {
            cut.pop();
        }
        cut.push('…');
        Some(cut)
    } else {
        Some(collapsed)
    }
}

fn clean_context_dir(dir: &str) -> String {
    let cleaned = leane_clean_inline(dir);
    let trimmed = cleaned.trim_end_matches('/');
    if trimmed.is_empty() {
        ".".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `ctx <dir>/ : <note>` with the trailing newline (#3802).
pub fn leane_ctx_line(dir: &str, note: &str) -> String {
    let Some(note) = sanitize_folder_context_note(note) else {
        return String::new();
    };
    let dir = clean_context_dir(dir);
    format!("ctx {dir}/ : {note}\n")
}

/// Render deduplicated folder context lines for `format` (#3802). Returns an
/// empty string when `contexts` is empty so responses with no `.xerj-context`
/// files are byte-identical to before.
pub fn render_folder_contexts(contexts: &[FolderContext], format: AnswerFormat) -> String {
    if contexts.is_empty() {
        return String::new();
    }
    let mut seen = HashSet::new();
    let mut out = String::new();
    for ctx in contexts {
        let dir = clean_context_dir(&ctx.dir);
        let Some(note) = sanitize_folder_context_note(&ctx.note) else {
            continue;
        };
        if !seen.insert(dir.clone()) {
            continue;
        }
        match format {
            AnswerFormat::Leane | AnswerFormat::LeanePassage => {
                out.push_str(&format!("ctx {dir}/ : {note}\n"));
            }
            AnswerFormat::Cli | AnswerFormat::Lean => {
                out.push_str(&format!("context {dir}/: {note}\n"));
            }
            AnswerFormat::Meatl | AnswerFormat::MeatlPassage => {
                out.push_str(&format!("@mode ctx {dir}/: {note}\n"));
            }
        }
    }
    out
}

/// Read a single regular `.xerj-context` file under `dir` (never following
/// symlinks), bounded to [`FOLDER_CONTEXT_READ_CAP`] bytes.
fn read_dir_context_file(dir: &Path) -> Option<String> {
    let candidate = dir.join(FOLDER_CONTEXT_FILE);
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = fs::File::open(&candidate).ok()?;
    let mut bytes = Vec::new();
    file.take(FOLDER_CONTEXT_READ_CAP)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    sanitize_folder_context_note(&text)
}

/// Collect deduplicated `.xerj-context` notes for `rel_paths` under local
/// directory `root` (#3802).
///
/// For each relative path, walks from its immediate parent directory up to
/// `root` (never escaping above `root`). The nearest non-empty `.xerj-context`
/// wins (child overrides parent). Results are deduplicated by owning directory
/// prefix in first-seen hit order.
pub fn collect_folder_contexts(root: &Path, rel_paths: &[&str]) -> Vec<FolderContext> {
    if rel_paths.is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let mut dir_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for &rel in rel_paths {
        let trimmed = rel.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
            continue;
        }
        let mut parts: Vec<&str> = Vec::new();
        let mut valid = true;
        for seg in trimmed.split(['/', '\\']) {
            match seg {
                "" | "." => continue,
                ".." => {
                    valid = false;
                    break;
                }
                s if s.contains(':') => {
                    valid = false;
                    break;
                }
                s => parts.push(s),
            }
        }
        if !valid || parts.is_empty() {
            continue;
        }
        // Walk from the hit's immediate parent directory up to project root (depth 0).
        let max_depth = parts.len().saturating_sub(1);
        for depth in (0..=max_depth).rev() {
            let mut dir_abs = root.to_path_buf();
            for seg in &parts[..depth] {
                dir_abs.push(seg);
            }
            let note = dir_cache
                .entry(dir_abs.clone())
                .or_insert_with(|| read_dir_context_file(&dir_abs));
            if let Some(note) = note {
                let dir = if depth == 0 {
                    ".".to_string()
                } else {
                    parts[..depth].join("/")
                };
                if seen_dirs.insert(dir.clone()) {
                    out.push(FolderContext {
                        dir,
                        note: note.clone(),
                    });
                }
                break;
            }
        }
    }
    out
}

/// Render optional deduplicated folder context lines followed by
/// [`render_answer`]. Identical to [`render_answer`] when `contexts` is empty.
pub fn render_answer_with_contexts(
    hits: &[AnswerHit],
    opts: &AnswerOpts,
    contexts: &[FolderContext],
) -> String {
    if contexts.is_empty() {
        return render_answer(hits, opts);
    }
    let mut out = render_folder_contexts(contexts, opts.format);
    out.push_str(&render_answer(hits, opts));
    out
}

/// Check a LeanT wire stream (one or more lines) against
/// `https://leant.org/spec` (`tools/xerj-code/LEANT.md`).
/// Verifies headers (`in`, `ok`, `no`, `weak`, `mode`, `ctx`) and that
/// 1-space-indented verbatim passage lines only appear after an `ok` header.
pub fn leane_check(text: &str) -> Result<(), String> {
    let mut after_ok = false;
    for (idx, raw) in text.lines().enumerate() {
        let lineno = idx + 1;
        if raw.starts_with(' ') {
            if !after_ok {
                return Err(format!(
                    "line {lineno}: indented verbatim line must follow an `ok` header"
                ));
            }
            continue;
        }
        if raw.is_empty() {
            return Err(format!(
                "line {lineno}: unexpected blank line in LeanT stream"
            ));
        }
        if let Some(rest) = raw.strip_prefix("in ") {
            let dir = rest.trim();
            if dir.is_empty() || dir.contains(' ') {
                return Err(format!("line {lineno}: invalid `in` directory '{rest}'"));
            }
            after_ok = false;
        } else if let Some(rest) = raw.strip_prefix("ok ") {
            if rest.trim().is_empty() {
                return Err(format!("line {lineno}: `ok` requires a locator"));
            }
            after_ok = true;
        } else if let Some(rest) = raw.strip_prefix("no ") {
            if !rest.starts_with('"') || !rest.contains(" : ") {
                return Err(format!(
                    "line {lineno}: `no` must be `no \"<query>\" : <reason>`"
                ));
            }
            after_ok = false;
        } else if let Some(rest) = raw.strip_prefix("weak ") {
            if rest.trim().is_empty() {
                return Err(format!("line {lineno}: `weak` requires a reason"));
            }
            after_ok = false;
        } else if let Some(rest) = raw.strip_prefix("mode ") {
            if rest.trim().is_empty() {
                return Err(format!("line {lineno}: `mode` requires text"));
            }
            after_ok = false;
        } else if let Some(rest) = raw.strip_prefix("ctx ") {
            let Some((dir, note)) = rest.split_once(" : ") else {
                return Err(format!(
                    "line {lineno}: `ctx` must be `ctx <dir>/ : <note>`"
                ));
            };
            if dir.trim().is_empty() || !dir.ends_with('/') || note.trim().is_empty() {
                return Err(format!(
                    "line {lineno}: `ctx` must be `ctx <dir>/ : <note>`"
                ));
            }
            after_ok = false;
        } else {
            return Err(format!("line {lineno}: unknown LeanT wire head '{raw}'"));
        }
    }
    Ok(())
}

// ─────────────── local-index answers (`xerj search` / `xerj def`) ───────────
//
// `xerj search`, `xerj def` and the MCP tools `xerj_search` / `xerj_def`
// print the same hit list through [`render_answer`]. The CLI layout is the
// text those commands have always printed. The lean layout is what an MCP
// answer carries: no indent, no score, one hit per file.

/// One hit of a local-index answer, already resolved to what is cited.
#[derive(Debug, Clone, Default)]
pub struct AnswerHit {
    /// `path:line`, `path page N`, `path#locator` or a bare path.
    pub loc: String,
    /// The file, for [`AnswerOpts::one_per_file`]. Empty: never merged.
    pub path: String,
    /// `loc` ends in a line an agent can cite.
    pub has_line: bool,
    pub kind: Option<String>,
    /// What the freshness or reference pass said about the hit.
    pub notes: Vec<String>,
    pub score: Option<f64>,
    pub archived: bool,
    /// Passage or declaration, uncut.
    pub text: Option<String>,
    /// The line of `text` (0-based) that `loc` cites. A passage that has to be
    /// cut is cut around it, so the cited line is always on screen.
    pub focus: Option<usize>,
    /// Filled by [`one_hit_per_file`]: other matched lines of the same file.
    pub more: Vec<String>,
    /// Filled by [`mark_weak_hits`]: scores well below the page's best hit.
    /// The lean and CLI layouts print a quarter of its passage; MEATL adds
    /// `weak`.
    pub weak: bool,
}

/// Mark every hit whose score is below half of the best score on the page,
/// the rule `xerj code` marks a passage `weak` by. A page with no scores
/// marks nothing.
pub fn mark_weak_hits(hits: &mut [AnswerHit]) {
    let top = hits.iter().filter_map(|h| h.score).fold(0.0, f64::max);
    for hit in hits {
        hit.weak = hit.score.is_some_and(|s| passage_is_score_weak(s, top));
    }
}

/// The layout of a local-index answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerFormat {
    /// `xerj search` / `xerj def` legacy prose text: blank line, header, indented snippet.
    Cli,
    /// Legacy compact header (`─── path:line`) and snippet with no indent, no score and no blank lines.
    Lean,
    /// One `@ok` MEATL locator line per hit.
    Meatl,
    /// MEATL `@ok` lines that carry the short passage in `p`.
    MeatlPassage,
    /// One LeanT `ok <loc> [: <kind>]` locator line per hit with `in <dir>/` prefix factoring.
    Leane,
    /// LeanT `ok` headers followed by 1-space-indented verbatim passage lines.
    LeanePassage,
}

impl AnswerFormat {
    pub fn is_meatl(self) -> bool {
        matches!(self, Self::Meatl | Self::MeatlPassage)
    }

    pub fn is_leane(self) -> bool {
        matches!(self, Self::Leane | Self::LeanePassage)
    }

    pub fn is_structured(self) -> bool {
        self.is_meatl() || self.is_leane()
    }
}

/// How [`render_answer`] prints.
#[derive(Debug, Clone)]
pub struct AnswerOpts {
    pub format: AnswerFormat,
    /// Characters of each passage to print.
    pub snippet_chars: usize,
    /// Print `(score N.NN)` in a CLI header, `score=` on a MEATL line.
    pub show_score: bool,
    /// CLI layout: what follows `… (` when a passage was cut, e.g.
    /// `--full 1200 to see more`. `None` prints no cut line.
    pub more_hint: Option<String>,
    /// CLI layout: most lines of each passage, on top of `snippet_chars`.
    /// A weak hit gets a quarter of both. `None` cuts by characters alone.
    pub max_lines: Option<usize>,
}

/// How many sibling lines `more` lists for one file.
const MORE_LINES_PER_FILE: usize = 3;

/// Keep one hit per file, in rank order, and at most `max_hits` files.
///
/// The hit kept for a file is its first hit with a citable line, else its
/// first hit. The other matched lines of that file are listed on it
/// (`more`, at most three), so nothing found is hidden: the agent gets five
/// files instead of five windows into one.
pub fn one_hit_per_file(hits: Vec<AnswerHit>, max_hits: usize) -> Vec<AnswerHit> {
    let mut out: Vec<AnswerHit> = Vec::new();
    let mut slot: HashMap<String, usize> = HashMap::new();
    for hit in hits {
        if hit.path.is_empty() {
            if out.len() < max_hits {
                out.push(hit);
            }
            continue;
        }
        match slot.get(&hit.path) {
            Some(&i) => {
                let kept = &mut out[i];
                if !kept.has_line && hit.has_line {
                    let mut replacement = hit;
                    replacement.more = std::mem::take(&mut kept.more);
                    *kept = replacement;
                } else if hit.has_line {
                    let line = hit
                        .loc
                        .strip_prefix(kept.path.as_str())
                        .unwrap_or(&hit.loc)
                        .to_string();
                    let own = kept.loc.strip_prefix(kept.path.as_str()).unwrap_or("");
                    if line != own
                        && kept.more.len() < MORE_LINES_PER_FILE
                        && !kept.more.contains(&line)
                    {
                        kept.more.push(line);
                    }
                }
            }
            None => {
                if out.len() < max_hits {
                    slot.insert(hit.path.clone(), out.len());
                    out.push(hit);
                }
            }
        }
    }
    out
}

/// The first `chars` characters of `text`, and whether anything was cut.
fn cut_chars(text: &str, chars: usize) -> (String, bool) {
    let mut it = text.chars();
    let cut: String = it.by_ref().take(chars).collect();
    (cut, it.next().is_some())
}

/// A passage for the lean layouts: blank edge lines and trailing spaces
/// dropped, then the first `chars` characters, cut back to a whole line when
/// that keeps at least half of them.
fn lean_snippet(text: &str, chars: usize) -> (String, bool) {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let first = lines.iter().position(|l| !l.is_empty()).unwrap_or(0);
    let last = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(0, |i| i + 1);
    let joined = lines.get(first..last).unwrap_or(&[]).join("\n");
    let (mut cut, was_cut) = cut_chars(&joined, chars);
    if was_cut {
        if let Some(nl) = cut.rfind('\n') {
            if cut[..nl].chars().count() * 2 >= chars {
                cut.truncate(nl);
            }
        }
    }
    (cut, was_cut)
}

/// Where a passage that does not fit starts: at the cited line, moved up while
/// everything from there to the end still fits. 0 when the text fits whole.
fn focus_offset(text: &str, focus: Option<usize>, chars: usize, max_lines: usize) -> usize {
    let Some(focus) = focus.filter(|f| *f > 0 && chars > 0) else {
        return 0;
    };
    // (byte offset, characters with the newline) of every line.
    let mut at = 0;
    let lines: Vec<(usize, usize)> = text
        .split_inclusive('\n')
        .map(|l| {
            let here = (at, l.chars().count());
            at += l.len();
            here
        })
        .collect();
    let total: usize = lines.iter().map(|l| l.1).sum();
    if focus >= lines.len() || (total <= chars && lines.len() <= max_lines) {
        return 0;
    }
    let mut start = focus;
    let mut used: usize = lines[focus..].iter().map(|l| l.1).sum();
    while start > 0 && used + lines[start - 1].1 <= chars && lines.len() - start < max_lines {
        start -= 1;
        used += lines[start].1;
    }
    lines[start].0
}

/// `text` from [`focus_offset`] on, and whether leading lines were left out.
fn focused<'a>(
    text: &'a str,
    focus: Option<usize>,
    chars: usize,
    max_lines: Option<usize>,
) -> (&'a str, bool) {
    let from = focus_offset(text, focus, chars, max_lines.unwrap_or(usize::MAX));
    (&text[from..], from > 0)
}

/// Render the hit blocks of a local-index answer. Headers, snippets, LeanT
/// blocks and MEATL lines only: the caller adds its own notes and footer.
pub fn render_answer(hits: &[AnswerHit], opts: &AnswerOpts) -> String {
    let mut out = String::new();
    if opts.format.is_leane() {
        let mut active_dir: Option<&str> = None;
        for (idx, hit) in hits.iter().enumerate() {
            let (dir, rel) = leane_split_dir(&hit.loc);
            // Open an `in <dir>/` block only when >= 2 consecutive hits share
            // that exact parent directory (so single hits pay 0 extra tokens).
            let loc_display = match (active_dir, dir) {
                (Some(cur), Some(d)) if cur == d => rel,
                (_, Some(d)) => {
                    let next_same = hits
                        .get(idx + 1)
                        .and_then(|n| leane_split_dir(&n.loc).0)
                        .is_some_and(|nd| nd == d);
                    if next_same {
                        out.push_str(&format!("in {d}/\n"));
                        active_dir = Some(d);
                        rel
                    } else {
                        active_dir = None;
                        &hit.loc
                    }
                }
                (Some(_), None) => {
                    // Bare root filename after an `in <dir>/` block needs `in .`
                    // so it cannot be resolved relative to the previous directory.
                    if !hit.loc.contains('/') {
                        out.push_str("in .\n");
                    }
                    active_dir = None;
                    &hit.loc
                }
                (None, None) => &hit.loc,
            };

            let loc_str = leane_loc_with_more(loc_display, &hit.more);
            out.push_str(&format!("ok {loc_str}"));
            if let Some(kind) = hit
                .kind
                .as_deref()
                .map(leane_clean_inline)
                .filter(|k| !k.is_empty())
            {
                out.push_str(&format!(" : {kind}"));
            }
            if opts.show_score {
                if let Some(score) = hit.score {
                    out.push_str(&format!(" #{score:.2}"));
                }
            }
            if hit.weak {
                out.push_str(" weak");
            }
            if hit.archived {
                out.push_str(" archived");
            }
            let notes: Vec<String> = hit
                .notes
                .iter()
                .map(|n| leane_clean_inline(n))
                .filter(|n| !n.is_empty())
                .collect();
            if !notes.is_empty() {
                out.push_str(&format!(" | {}", notes.join(", ")));
            }
            out.push('\n');

            if opts.format == AnswerFormat::LeanePassage && opts.snippet_chars > 0 {
                if let Some(text) = hit.text.as_deref() {
                    let quarter = |n: usize| if hit.weak { (n / 4).max(n.min(1)) } else { n };
                    let chars = quarter(opts.snippet_chars);
                    let (text, skipped) =
                        focused(text, hit.focus, chars, opts.max_lines.map(quarter));
                    let (snippet, mut was_cut) = lean_snippet(text, chars);
                    was_cut |= skipped;
                    if !snippet.is_empty() {
                        let line_cap = opts.max_lines.map_or(usize::MAX, quarter);
                        for (i, line) in snippet.lines().enumerate() {
                            if i == line_cap {
                                was_cut = true;
                                break;
                            }
                            out.push(' ');
                            out.push_str(line);
                            out.push('\n');
                        }
                        if was_cut {
                            if let Some(hint) = &opts.more_hint {
                                out.push_str(&format!(" … ({hint})\n"));
                            } else {
                                out.push_str(" …\n");
                            }
                        }
                    }
                }
            }
        }
        return out;
    }
    for hit in hits {
        let mut tags: Vec<&str> = Vec::new();
        if let Some(kind) = hit.kind.as_deref().filter(|k| !k.is_empty()) {
            tags.push(kind);
        }
        tags.extend(hit.notes.iter().map(String::as_str));
        match opts.format {
            AnswerFormat::Cli => {
                let tag = if tags.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", tags.join(", "))
                };
                out.push_str(&format!("\n─── {}{tag}", hit.loc));
                if !hit.more.is_empty() {
                    out.push_str(&format!(" (also {})", hit.more.join(" ")));
                }
                if opts.show_score {
                    let archived = if hit.archived { ", archived" } else { "" };
                    out.push_str(&format!(
                        "  (score {:.2}{archived})",
                        hit.score.unwrap_or(0.0)
                    ));
                }
                out.push('\n');
                if let Some(text) = hit.text.as_deref() {
                    let quarter = |n: usize| if hit.weak { (n / 4).max(n.min(1)) } else { n };
                    let chars = quarter(opts.snippet_chars);
                    let (text, skipped) =
                        focused(text, hit.focus, chars, opts.max_lines.map(quarter));
                    let (snippet, mut was_cut) = cut_chars(text, chars);
                    was_cut |= skipped;
                    let lines = opts.max_lines.map_or(usize::MAX, quarter);
                    for (i, line) in snippet.lines().enumerate() {
                        if i == lines {
                            was_cut = true;
                            break;
                        }
                        out.push_str(&format!("    {line}\n"));
                    }
                    if was_cut {
                        if let Some(hint) = &opts.more_hint {
                            out.push_str(&format!("    … ({hint})\n"));
                        }
                    }
                }
            }
            AnswerFormat::Lean => {
                out.push_str(&format!("─── {}", hit.loc));
                if !tags.is_empty() {
                    out.push_str(&format!(" [{}]", tags.join(", ")));
                }
                if hit.archived {
                    out.push_str(" (archived)");
                }
                if !hit.more.is_empty() {
                    out.push_str(&format!(" (also {})", hit.more.join(" ")));
                }
                out.push('\n');
                // A weak hit keeps its place and a quarter of its passage:
                // a one-line declaration still prints whole.
                let chars = if hit.weak {
                    opts.snippet_chars / 4
                } else {
                    opts.snippet_chars
                };
                if chars > 0 {
                    if let Some(text) = hit.text.as_deref() {
                        let (text, skipped) = focused(text, hit.focus, chars, None);
                        let (snippet, was_cut) = lean_snippet(text, chars);
                        let was_cut = was_cut || skipped;
                        if !snippet.is_empty() {
                            out.push_str(&snippet);
                            out.push_str(if was_cut { "\n…\n" } else { "\n" });
                        }
                    }
                }
            }
            AnswerFormat::Meatl | AnswerFormat::MeatlPassage => {
                let why = hit.notes.join("; ");
                let chars = if hit.weak {
                    opts.snippet_chars / 4
                } else {
                    opts.snippet_chars
                };
                let passage = match (opts.format, hit.text.as_deref()) {
                    (AnswerFormat::MeatlPassage, Some(text)) if chars > 0 => {
                        Some(lean_snippet(focused(text, hit.focus, chars, None).0, chars).0)
                    }
                    _ => None,
                };
                out.push_str(&meatl_ok_line(&MeatlOk {
                    loc: &hit.loc,
                    score: hit.score.filter(|_| opts.show_score).map(MeatlScore::Score),
                    kind: hit.kind.as_deref(),
                    why: (!why.is_empty()).then_some(why.as_str()),
                    more: &hit.more,
                    weak: hit.weak,
                    archived: hit.archived,
                    passage: passage.as_deref(),
                }));
            }
            AnswerFormat::Leane | AnswerFormat::LeanePassage => {
                unreachable!("handled above")
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identical_copies_cite_the_live_name_not_the_backup() {
        // #2402: the four names of one byte-identical file. The canonical
        // (lowest path) is the archived backup; the hit must cite docs/.
        let mut resp = json!({"hits":{"hits":[{"_source":{
            "ax_path":"archive/backup-cn/root-bak-20261001/models.md",
            "path":"archive/backup-cn/root-bak-20261001/models.md",
            "ax_paths":[
                "archive/backup-cn/root-bak-20261001/models.md",
                "docs/models.md",
                "docs/models.md.orig",
                "evidence/backups/models.md.bak"
            ],
            "ax_file":"axf2-x"
        }}]}});
        assert!(prefer_live_alias_paths(&mut resp));
        let src = &resp["hits"]["hits"][0]["_source"];
        assert_eq!(src["ax_path"], "docs/models.md");
        assert_eq!(src["path"], "docs/models.md");
        assert_eq!(src["ax_paths"].as_array().unwrap().len(), 4);
        assert_eq!(src["ax_file"], "axf2-x");
        assert!(!source_looks_archived(src));
    }

    #[test]
    fn live_canonical_or_all_copies_are_left_alone() {
        let mut live = json!({"hits":{"hits":[{"_source":{
            "ax_path":"docs/a.md","ax_paths":["docs/a.md","backups/a.md"]}}]}});
        assert!(!prefer_live_alias_paths(&mut live));
        assert_eq!(live["hits"]["hits"][0]["_source"]["ax_path"], "docs/a.md");
        let mut copies = json!({"hits":{"hits":[{"_source":{
            "ax_path":"backups/a.md","ax_paths":["backups/a.md","old/a.md.bak"]}}]}});
        assert!(!prefer_live_alias_paths(&mut copies));
        let mut single = json!({"hits":{"hits":[{"_source":{"ax_path":"backups/a.md"}}]}});
        assert!(!prefer_live_alias_paths(&mut single));
    }

    #[test]
    fn search_bodies_fetch_every_alias_name() {
        // Without `ax_paths` in `_source` the hit never sees the live name
        // and keeps citing the backup copy (#2402).
        for body in [
            crate::code_query::search_query_body("GGUF quantized weights", 5),
            crate::code_query::search_query_body_for_mapping("GGUF", 5, None, None),
        ] {
            let source = body["_source"].as_array().expect("_source list");
            assert!(source.iter().any(|f| f == "ax_paths"), "{body}");
            assert!(source.iter().any(|f| f == "ax_path"), "{body}");
        }
    }

    #[test]
    fn copy_names_are_recognised_without_catching_ordinary_code() {
        for p in [
            "evidence/backups/x.md.bak",
            "a/备份/root-bak-20261001/x.md",
            "notes.md~",
            "src/lib.rs.orig",
            "archive/x.md",
        ] {
            assert!(path_looks_like_copy(p), "{p}");
        }
        for p in [
            "src/backup.rs",
            "docs/models.md",
            "crates/bakery/src/lib.rs",
            "src/old_api.rs",
        ] {
            assert!(!path_looks_like_copy(p), "{p}");
        }
    }

    fn hit(loc_fields: Value, body: &str, symbols: Value, score: f64) -> Value {
        let mut src = loc_fields;
        src["body"] = json!(body);
        if !symbols.is_null() {
            src["symbols"] = symbols;
        }
        json!({ "_source": src, "_score": score })
    }

    fn apache_hit() -> Value {
        hit(
            json!({ "ax_path": "tantivy/src/reader.rs", "line": 30 }),
            "impl SegmentReader {\n    pub fn rebuild(&self) {}\n}\n",
            json!([{ "name": "rebuild", "kind": "method", "line": 2 }]),
            12.345,
        )
    }

    fn agpl_hit() -> Value {
        hit(
            json!({ "ax_path": "elasticsearch/server/src/main/Node.java", "line": 80 }),
            "class Node {\n    void start() {}\n}\n",
            json!([{ "name": "start", "kind": "method", "line": 2 }]),
            9.01,
        )
    }

    fn licences() -> HashMap<String, String> {
        HashMap::from([
            ("tantivy".to_string(), "Apache-2.0/MIT".to_string()),
            ("elasticsearch".to_string(), "AGPL".to_string()),
        ])
    }

    #[test]
    fn prose_hits_carry_loc_score_licence_passage_and_footer() {
        let hits = vec![apache_hit()];
        let text = render(
            &hits,
            &licences(),
            &RenderOpts {
                corpus: "xerj-search",
                query: "rebuild segment reader",
                full: 800,
                no_symbol: false,
                meatl: false,
                rrf_scores: false,
                age_days: Some(3),
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            text.starts_with("\n─── tantivy/src/reader.rs:30  (score 12.35, Apache-2.0/MIT)\n"),
            "{text}"
        );
        assert!(text.contains("    [method rebuild @ line 2 — "), "{text}");
        assert!(
            text.contains("1 passages from 'xerj-search' (index 3d old)"),
            "{text}"
        );
        assert!(text.ends_with("Cite file:line for anything you rely on.\n"));
        // Compatible licence: no warning line.
        assert!(!text.contains("!!"), "{text}");
    }

    #[test]
    fn restricted_hits_carry_the_warning_under_the_passage() {
        let text = render(
            &[agpl_hit()],
            &licences(),
            &RenderOpts {
                corpus: "xerj-search",
                query: "start node",
                full: 800,
                no_symbol: false,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        let passage_at = text.find("void start()").expect("passage present");
        let warn_at = text
            .find("    !! AGPL: adapt the APPROACH, do not copy the code")
            .expect("warning");
        assert!(warn_at > passage_at, "the warning sits UNDER the passage");
        assert!(text.contains("(score 9.01, AGPL)"), "{text}");
    }

    /// #2339: an own corpus keeps UNKNOWN / NONE-FOUND in the header and drops
    /// the do-not-copy banner. A named restricted licence still warns, and
    /// strict mode still withholds that named licence's passage. Strict mode
    /// does not withhold the owner's unidentified passage.
    #[test]
    fn own_corpus_omits_the_banner_for_an_unidentified_licence_only() {
        let unknown = hit(
            json!({ "ax_path": "mine/src/lib.rs", "line": 4 }),
            "fn mine() {}\n",
            json!(null),
            3.5,
        );
        let map = HashMap::from([("mine".to_string(), "NONE-FOUND".to_string())]);
        let mut opts = RenderOpts {
            corpus: "mine",
            query: "fn mine",
            full: 800,
            no_symbol: true,
            meatl: false,
            rrf_scores: false,
            age_days: None,
            strict_licence: false,
            own: true,
            lexical_lines: false,
            checkout: None,
        };
        let text = render(std::slice::from_ref(&unknown), &map, &opts, None);
        assert!(text.contains("(score 3.50, NONE-FOUND)"), "{text}");
        assert!(text.contains("fn mine()"), "{text}");
        assert!(!text.contains("!!"), "{text}");
        assert!(!text.contains("do not copy"), "{text}");

        opts.own = false;
        let warned = render(std::slice::from_ref(&unknown), &map, &opts, None);
        assert!(warned.contains("(score 3.50, NONE-FOUND)"), "{warned}");
        assert!(
            warned.contains("!! NONE-FOUND: adapt the APPROACH, do not copy the code"),
            "{warned}"
        );

        opts.own = true;
        opts.strict_licence = true;
        let strict_own = render(std::slice::from_ref(&unknown), &map, &opts, None);
        assert!(strict_own.contains("fn mine()"), "{strict_own}");
        assert!(!strict_own.contains("!!"), "{strict_own}");

        opts.strict_licence = true;
        let strict_agpl = render(&[agpl_hit()], &licences(), &opts, None);
        assert!(!strict_agpl.contains("void start()"), "{strict_agpl}");
        assert!(
            strict_agpl.contains("!! AGPL: adapt the APPROACH, do not copy the code"),
            "{strict_agpl}"
        );
        assert!(strict_agpl.contains("(score 9.01, AGPL)"), "{strict_agpl}");
    }

    /// #1158: a raw-JSON record has neither `body` nor `text` — its content
    /// lives in schema-named fields. The passage must come from the longest
    /// string field (the advisory's `details`), and a tie on length goes to
    /// the alphabetically first name so the passage is stable regardless of
    /// key order on the wire.
    #[test]
    fn a_raw_json_hit_renders_its_longest_string_field_as_the_passage() {
        let raw_hit = json!({
            "_score": 7.5,
            "_source": {
                "ax_path": "ghsa-db/advisories/GHSA-9j.json",
                "id": "GHSA-9j",
                "summary": "lodash command injection",
                "details": "Applications using lodash are vulnerable to command injection via the template function."
            }
        });
        let text = render(
            &[raw_hit],
            &HashMap::new(),
            &RenderOpts {
                corpus: "ghsa-db",
                query: "command injection",
                full: 800,
                no_symbol: true,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            text.contains("vulnerable to command injection"),
            "the passage is `details`, the longest field: {text}"
        );
        assert!(
            !text.contains("[0 of 0 chars"),
            "no empty-passage shape: {text}"
        );

        // Tie: two fields of equal length — the alphabetically first wins.
        let tie = json!({
            "_score": 1.0,
            "_source": {
                "ax_path": "x/y.json",
                "zzz_field": "same length exactly",
                "aaa_field": "same length exactly"
            }
        });
        let text = render(
            &[tie],
            &HashMap::new(),
            &RenderOpts {
                corpus: "kv",
                query: "length",
                full: 800,
                no_symbol: true,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(text.contains("aaa_field") || text.contains("same length exactly"));
        // Both same content here — the deterministic pick is still ONE field.
        assert!(text.contains("same length exactly"), "{text}");
    }

    #[test]
    fn symbol_index_hit_and_short_raw_json_hit_never_render_ax_provenance_as_passage() {
        // Autoindex `*-symbols` records store the declaration in `code` (with
        // no `body`, `text`, or `symbols` array) alongside a 42-char `ax_file`
        // provenance digest (`axf2-<32-hex>-<size-hex>`).
        let sym_hit = json!({
            "_score": 11.2,
            "_source": {
                "ax_file": "axf2-1fbdaa51d7231323867e3200dc599463-1075",
                "ax_path": "tantivy/src/error.rs",
                "title": "enum TantivyError — error.rs",
                "path": "tantivy/src/error.rs",
                "language": "rust",
                "name": "TantivyError",
                "kind": "enum",
                "line": 15,
                "code": "pub enum TantivyError {"
            }
        });
        let text = render(
            &[sym_hit],
            &licences(),
            &RenderOpts {
                corpus: "tantivy",
                query: "TantivyError",
                full: 800,
                no_symbol: false,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            text.contains("─── tantivy/src/error.rs:15  (score 11.20, Apache-2.0/MIT)\n"),
            "{text}"
        );
        assert!(
            text.contains("pub enum TantivyError {"),
            "symbol hit must render `code`, not `ax_file`: {text}"
        );
        assert!(
            !text.contains("axf2-"),
            "internal `ax_file` digest must never be rendered as passage: {text}"
        );

        // A raw-JSON record whose content field is shorter than the 42-char
        // `ax_file` digest must still render the content field, never `ax_*`.
        let short_raw = json!({
            "_score": 4.0,
            "_source": {
                "ax_file": "axf2-1fbdaa51d7231323867e3200dc599463-1075",
                "ax_path": "notes/short.json",
                "summary": "short advisory note"
            }
        });
        let raw_text = render(
            &[short_raw],
            &HashMap::new(),
            &RenderOpts {
                corpus: "notes",
                query: "advisory",
                full: 800,
                no_symbol: true,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            raw_text.contains("short advisory note"),
            "short raw-JSON record must render `summary`, not `ax_file`: {raw_text}"
        );
        assert!(
            !raw_text.contains("axf2-"),
            "internal `ax_file` digest must never win longest_string_field: {raw_text}"
        );
    }

    /// #1158 must survive the symbol-`code` passage source: a raw-JSON
    /// record with its OWN short `code` field (here a CWE id) still renders
    /// its longest content field, not the code.
    #[test]
    fn a_raw_json_hit_with_a_short_code_field_still_renders_its_content() {
        let raw_hit = json!({
            "_score": 3.0,
            "_source": {
                "ax_file": "axf2-1fbdaa51d7231323867e3200dc599463-1075",
                "ax_path": "cwe/records/79.json",
                "code": "CWE-79",
                "name": "XSS",
                "details": "Improper neutralization of input during web page generation allows cross-site scripting."
            }
        });
        let text = render(
            &[raw_hit],
            &HashMap::new(),
            &RenderOpts {
                corpus: "cwe",
                query: "cross-site scripting",
                full: 800,
                no_symbol: true,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            text.contains("allows cross-site scripting"),
            "the passage is `details`, not the short `code`: {text}"
        );
        assert!(!text.contains("axf2-"), "{text}");
    }

    #[test]
    fn strict_licence_strips_the_passage_but_keeps_provenance_and_warning() {
        let text = render(
            &[agpl_hit()],
            &licences(),
            &RenderOpts {
                corpus: "xerj-search",
                query: "start node",
                full: 800,
                no_symbol: false,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: true,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            !text.contains("void start()"),
            "no code handed over: {text}"
        );
        assert!(
            text.contains("─── elasticsearch/server/src/main/Node.java:80"),
            "{text}"
        );
        assert!(text.contains("!! AGPL"), "{text}");
        // Compatible corpora are untouched by strict mode.
        let ok = render(
            &[apache_hit()],
            &licences(),
            &RenderOpts {
                corpus: "xerj-search",
                query: "rebuild",
                full: 800,
                no_symbol: false,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: true,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(ok.contains("pub fn rebuild"), "{ok}");
    }

    #[test]
    fn full_zero_is_the_labelled_file_head() {
        let text = render(
            &[apache_hit()],
            &licences(),
            &RenderOpts {
                corpus: "c",
                query: "rebuild",
                full: 0,
                no_symbol: false,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            text.contains(
                "[file head; 58 of 58 chars — pass --full N for the matching definition]"
            ) || text.contains("impl SegmentReader {"),
            "{text}"
        );
        // head only, no definition chase
        assert!(!text.contains("@ line"), "{text}");
    }

    #[test]
    fn meatl_is_one_line_per_hit_with_licence_and_mode_notes() {
        let hits = vec![agpl_hit(), apache_hit()];
        let text = render(
            &hits,
            &licences(),
            &RenderOpts {
                corpus: "xerj-search",
                query: "start",
                full: 800,
                no_symbol: false,
                meatl: true,
                rrf_scores: false,
                age_days: Some(2),
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            Some("hybrid RRF(k=60) — BM25 over 9 index(es), vector over 3 of 9"),
        );
        assert!(
            text.starts_with(
                "@mode hybrid RRF(k=60) — BM25 over 9 index(es), vector over 3 of 9\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("@ok f=elasticsearch/server/src/main/Node.java:80 score=9.01 why=AGPL\n"),
            "{text}"
        );
        assert!(
            text.contains("@ok f=tantivy/src/reader.rs:30 score=12.35 why=Apache-2.0/MIT\n"),
            "{text}"
        );
        assert!(
            !text.contains("passages from"),
            "no footer in meatl: {text}"
        );
    }

    #[test]
    fn rrf_scores_render_four_decimals_without_per_leg_ranks() {
        let text = render(
            &[agpl_hit()],
            &licences(),
            &RenderOpts {
                corpus: "c",
                query: "q",
                full: 800,
                no_symbol: false,
                meatl: false,
                rrf_scores: true,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(text.contains("(rrf 9.0100, AGPL)"), "{text}");
        assert!(!text.contains("[bm25 #"), "per-leg ranks are gone: {text}");
    }

    #[test]
    fn no_match_prose_and_meatl_shapes_are_verbatim() {
        assert_eq!(
            no_match_text("kv", "two-way substring", false),
            "No passage in 'kv' matches: two-way substring\n\
             The corpus is likely wrong for this task — fall back to normal work rather \
             than forcing a bad match.\n"
        );
        assert_eq!(
            no_match_text("kv", "xyzzy", true),
            "@no q=\"xyzzy\" why=no-match-in-corpus\n"
        );
    }

    #[test]
    fn a_bm25_body_hit_cites_the_passage_line_and_a_bare_path_says_unknown() {
        let whole_file = json!({
            "_score": 4.2,
            "_source": { "ax_path": "pr-agent/pr_agent/algo/inline_comment_dedup.py", "body": "def dedupe():\n    pass\n" },
            "fields": { "_passage": [{
                "field": "body",
                "ordinal": 41,
                "start_offset": 1200,
                "end_offset": 1300,
                "text": "def dedupe():\n    pass"
            }]}
        });
        assert_eq!(
            citation(&whole_file, true),
            "pr-agent/pr_agent/algo/inline_comment_dedup.py:42"
        );
        let text = render(
            &[whole_file],
            &HashMap::new(),
            &RenderOpts {
                corpus: "qabot-review",
                query: "dedupe",
                full: 0,
                no_symbol: true,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: true,
                checkout: None,
            },
            None,
        );
        assert!(
            text.contains("─── pr-agent/pr_agent/algo/inline_comment_dedup.py:42"),
            "{text}"
        );

        let bare = json!({ "_source": { "ax_path": "readme.md", "body": "hello" } });
        assert_eq!(citation(&bare, true), line_unknown("readme.md", true));

        // A semantic chunk ordinal is not a file line, even with start_offset.
        let semantic = json!({
            "_source": { "ax_path": "readme.md" },
            "fields": { "_passage": [{
                "field": "body",
                "ordinal": 3,
                "start_offset": 10,
                "text": "chunk"
            }]}
        });
        assert_eq!(citation(&semantic, false), line_unknown("readme.md", true));

        let defs = json!({
            "_source": { "ax_path": "a.rs" },
            "fields": { "_passage": [{
                "field": "defs",
                "ordinal": 0,
                "start_offset": 0,
                "text": "fn commit"
            }]}
        });
        assert_eq!(citation(&defs, true), line_unknown("a.rs", true));
    }

    #[test]
    fn prose_section_cites_the_file_line_from_the_checkout() {
        // issue #1892: Markdown sections printed `(line unknown)`, or `:1` from a
        // section-relative passage ordinal, while the footer asked for file:line.
        let dir = std::env::temp_dir().join(format!("xc-prose-lines-{}", std::process::id()));
        let doc = dir.join("book/Concurrency.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(
            &doc,
            "# Concurrency\n\nIntro paragraph.\n\n```swift\nasync let firstPhoto = downloadPhoto(named: photoNames[0])\n```\n",
        )
        .unwrap();
        let hit = json!({
            "_source": { "ax_path": "book/Concurrency.md", "ax_locator": "s3", "section": 3,
                         "body": "Intro paragraph.\n\nasync let firstPhoto = downloadPhoto(named: photoNames[0])" },
            "fields": { "_passage": [{ "field": "body", "ordinal": 0, "start_offset": 18,
                         "text": "async let firstPhoto = downloadPhoto(named: photoNames[0])" }]}
        });
        assert_eq!(
            citation_in(&hit, true, Some(&dir), ""),
            "book/Concurrency.md:6"
        );
        // without the checkout a section-relative ordinal is never passed off as a line
        assert_eq!(
            citation_in(&hit, true, None, ""),
            line_unknown("book/Concurrency.md", true)
        );
        // a single-section file (locator s0, no `section` field) is prose too
        let single = json!({
            "_source": { "ax_path": "book/Concurrency.md", "ax_locator": "s0", "body": "Intro paragraph that is long." },
            "fields": { "_passage": [{ "field": "body", "ordinal": 0, "start_offset": 0, "text": "Intro paragraph." }]}
        });
        assert_eq!(
            citation_in(&single, true, Some(&dir), ""),
            "book/Concurrency.md:3"
        );
        // a path that would leave the checkout is not opened, and the header
        // does not suggest rebuilding to cite it
        let escape = json!({ "_source": { "ax_path": "../etc/passwd", "ax_locator": "s0", "body": "root:x:0:0:root:/root" } });
        assert_eq!(
            citation_in(&escape, true, Some(&dir), ""),
            "../etc/passwd (line unknown)"
        );
        // code records keep the lexical ordinal line
        let code = json!({
            "_source": { "ax_path": "a.rs", "ax_locator": "code" },
            "fields": { "_passage": [{ "field": "body", "ordinal": 41, "start_offset": 9, "text": "fn x()" }]}
        });
        assert_eq!(citation_in(&code, true, Some(&dir), ""), "a.rs:42");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// issue #2195: a hub-corpus Python hit whose winning passage is the
    /// synthetic `defs` list printed `(line unknown)` even though the same
    /// record stores `symbols[].line` and the checkout holds the source.
    #[test]
    fn python_passage_cites_a_real_start_line() {
        let body =
            "class EC2:\n    pass\n\ndef get_permissions(self):\n    return ['ec2:Describe']\n";
        let defs_hit = json!({
            "_source": {
                "ax_path": "c7n/resources/ec2.py",
                "ax_locator": "code",
                "language": "python",
                "defs": "class EC2\nfunction get_permissions",
                "body": body,
                "symbols": [
                    {"name": "EC2", "kind": "class", "line": 1, "end_line": 2},
                    {"name": "get_permissions", "kind": "function", "line": 4, "end_line": 5}
                ]
            },
            "fields": { "_passage": [{
                "field": "defs",
                "ordinal": 1,
                "start_offset": 10,
                "text": "function get_permissions"
            }]}
        });
        assert_eq!(
            citation_in(&defs_hit, true, None, "get_permissions webhook"),
            "c7n/resources/ec2.py:4"
        );
        // A body passage line stays the passage start, not the symbol the
        // query names. ordinal 3 is the `def` line.
        let precise = json!({
            "_source": {
                "ax_path": "c7n/resources/ec2.py",
                "ax_locator": "code",
                "language": "python",
                "body": body,
                "symbols": [{"name": "EC2", "kind": "class", "line": 1, "end_line": 2}]
            },
            "fields": { "_passage": [{
                "field": "body",
                "ordinal": 3,
                "start_offset": 18,
                "text": "def get_permissions(self):"
            }]}
        });
        assert_eq!(
            citation_in(&precise, true, None, "EC2"),
            "c7n/resources/ec2.py:4"
        );
        // No symbol table: a semantic ordinal is not a line, but the passage
        // text is in the checkout.
        let dir = std::env::temp_dir().join(format!("xc-py-lines-{}", std::process::id()));
        let file = dir.join("c7n/resources/ec2.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, body).unwrap();
        let semantic = json!({
            "_source": {
                "ax_path": "c7n/resources/ec2.py",
                "ax_locator": "code",
                "language": "python",
                "body": body
            },
            "fields": { "_passage": [{
                "field": "body",
                "ordinal": 0,
                "start_offset": 20,
                "text": "def get_permissions(self):"
            }]}
        });
        assert_eq!(
            citation_in(&semantic, false, Some(&dir), "get_permissions"),
            "c7n/resources/ec2.py:4"
        );
        // A declaration record whose `line` field was dropped still cites the
        // line baked into `code:<line>:<name>`.
        let located = json!({
            "_source": {
                "ax_path": "c7n/resources/ec2.py",
                "ax_locator": "code:4:get_permissions",
                "language": "python",
                "name": "get_permissions",
                "kind": "function"
            }
        });
        assert_eq!(
            citation_in(&located, true, None, ""),
            "c7n/resources/ec2.py:4"
        );
        // Body omitted from the hit: the defs passage still names the symbol,
        // and that symbol's stored line is the file line.
        let no_body = json!({
            "_source": {
                "ax_path": "c7n/resources/ec2.py",
                "ax_locator": "code",
                "symbols": [
                    {"name": "per", "kind": "function", "line": 9},
                    {"name": "get_permissions", "kind": "function", "line": 4}
                ]
            },
            "fields": { "_passage": [{
                "field": "defs",
                "ordinal": 1,
                "start_offset": 10,
                "text": "helper get_permissions"
            }]}
        });
        assert_eq!(
            citation_in(&no_body, true, None, ""),
            "c7n/resources/ec2.py:4"
        );
        // Genuinely no line anywhere: say so, and how to get one.
        let old = json!({
            "_source": {
                "ax_path": "c7n/resources/ec2.py",
                "ax_locator": "code",
                "body": "x = 1\n"
            },
            "fields": { "_passage": [{
                "field": "defs",
                "ordinal": 0,
                "start_offset": 0,
                "text": "function missing"
            }]}
        });
        let msg = citation_in(&old, true, None, "missing");
        assert_eq!(msg, line_unknown("c7n/resources/ec2.py", true), "{msg}");
        assert!(
            msg.contains("re-pull") && msg.contains("xerj corpus index"),
            "{msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn prose_opts<'a>(query: &'a str, rrf: bool) -> RenderOpts<'a> {
        RenderOpts {
            corpus: "recommenders",
            query,
            full: 800,
            no_symbol: true,
            meatl: false,
            rrf_scores: rrf,
            age_days: None,
            strict_licence: false,
            own: false,
            lexical_lines: false,
            checkout: None,
        }
    }

    fn doc(path: &str, score: f64, body: &str) -> Value {
        json!({
            "_score": score,
            "_source": { "ax_path": path, "line": 10, "body": body }
        })
    }

    /// Issue #1986: a hybrid page of nearest neighbours carries the same RRF
    /// magnitude as a real hit (rank 1 on both legs is `2/(k+1)` either way)
    /// and used to render as five confident passages.
    #[test]
    fn nearest_neighbour_page_is_labelled_weak_and_a_covering_page_is_not() {
        let query = "combine multiple recall channel results into one final ranked list";
        let misses = vec![
            doc(
                "scann/tune.md",
                2.0 / 61.0,
                "ScaNN recall@k improves when the number of leaves is about 200.",
            ),
            doc(
                "scann/other.md",
                2.0 / 65.0,
                "More notes on ANN leaf size and how recall moves with it.",
            ),
        ];
        let opts = prose_opts(query, true);
        let top = top_score(&misses);
        assert!(
            page_is_weak_match(&misses, &opts, top),
            "one shared stem (recall) is under half the content terms"
        );
        let text = render(
            &misses,
            &HashMap::new(),
            &opts,
            Some("hybrid RRF(k=60) — BM25 over 1 index(es), vector over 1 of 1"),
        );
        assert!(
            text.starts_with(
                "[hybrid RRF(k=60) — BM25 over 1 index(es), vector over 1 of 1]\n\
                 weak match: the corpus may not cover this\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("─── scann/tune.md:10  (rrf 0.0328, weak)\n"),
            "{text}"
        );
        assert!(text.contains(", weak)"), "{text}");
        assert!(text.contains("2 passages from 'recommenders'\n"), "{text}");

        // The same scores, with the passage actually covering the need, stay
        // a strong page: no banner, no per-hit marker.
        let covered = vec![doc(
            "docs/ranking.md",
            2.0 / 61.0,
            "Combine multiple recall channel results into one final ranked list \
             by a second-stage scorer.",
        )];
        let covered_opts = prose_opts(query, true);
        assert!(
            !page_is_weak_match(&covered, &covered_opts, top_score(&covered)),
            "a passage that contains the query terms is coverage"
        );
        let strong = render(&covered, &HashMap::new(), &covered_opts, None);
        assert!(!strong.contains("weak"), "{strong}");
        assert!(strong.contains("(rrf 0.0328)\n"), "{strong}");
    }

    #[test]
    fn coverage_uses_the_best_hit_and_half_the_terms_is_enough() {
        // 4 content terms. 2/4 is half (`matched * 2 < 4` is false). The
        // first hit covers one term; the second covers two. The page follows
        // the best hit.
        let query = "lazy dfa cache eviction";
        let hits = vec![
            doc("a.rs", 10.0, "unrelated buffer pooling notes"),
            doc("b.rs", 9.0, "the cache eviction policy lives here"),
        ];
        let opts = prose_opts(query, false);
        assert_eq!(content_terms(query), ["lazy", "dfa", "cache", "eviction"]);
        assert!(
            !page_is_weak_match(&hits, &opts, top_score(&hits)),
            "two of four terms on the best hit is half, which still stands"
        );
        let only_one = vec![doc("a.rs", 10.0, "a cache of buffers")];
        assert!(
            page_is_weak_match(&only_one, &opts, 10.0),
            "one of four terms is under half"
        );
        // A two-term query never takes the coverage path.
        let short = prose_opts("start node", false);
        let miss = vec![doc("a.rs", 9.0, "nothing relevant here at all")];
        assert!(!page_is_weak_match(&miss, &short, 9.0));
    }

    #[test]
    fn stopwords_do_not_count_as_coverage() {
        let query = "the and for with cold start users";
        assert_eq!(content_terms(query), ["cold", "start", "users"]);
        let prose = vec![doc("a.md", 5.0, "the and for with something else")];
        let opts = prose_opts(query, false);
        assert!(page_is_weak_match(&prose, &opts, 5.0));
        let hit = vec![doc("a.md", 5.0, "Cold-start users receive a prior.")];
        assert!(!page_is_weak_match(&hit, &opts, 5.0));
    }

    /// #2327: synthetic TypeScript symbol + Markdown. The one-word `Token`
    /// type outscores the note that answers the question; after the pass it
    /// does not. `xerj def Token` (one term) keeps the type first.
    #[test]
    fn one_term_definition_does_not_outrank_a_multi_term_hit() {
        let query = "session token refresh handler";
        let token = json!({
            "_score": 180.0,
            "_source": {
                "ax_path": "src/types.ts",
                "name": "Token",
                "kind": "type",
                "line": 4,
                "code": "export type Token = string;"
            }
        });
        let refresh = json!({
            "_score": 12.0,
            "_source": {
                "ax_path": "src/session.ts",
                "name": "refreshSession",
                "kind": "function",
                "line": 20,
                "code": "export function refreshSession(token: Token, handler: Handler): Session"
            }
        });
        let note = json!({
            "_score": 6.0,
            "_source": {
                "ax_path": "docs/session-token.md",
                "title": "Refreshing a session token",
                "body": "The refresh handler exchanges a session token for a new session."
            }
        });
        let mut hits = vec![token, refresh, note];
        demote_sparse_definition_hits(&mut hits, query);
        let names: Vec<&str> = hits
            .iter()
            .map(|h| {
                h["_source"]
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(h["_source"]["ax_path"].as_str().unwrap())
            })
            .collect();
        assert_eq!(
            names,
            vec!["refreshSession", "docs/session-token.md", "Token"],
            "{names:?}"
        );

        let mut exact = vec![
            json!({
                "_score": 40.0,
                "_source": { "name": "Token", "kind": "type", "line": 4, "code": "export type Token = string;", "ax_path": "src/types.ts" }
            }),
            json!({
                "_score": 11.0,
                "_source": { "name": "TokenStore", "kind": "class", "line": 8, "code": "export class TokenStore { token: Token }", "ax_path": "src/store.ts" }
            }),
        ];
        let before = exact.clone();
        demote_sparse_definition_hits(&mut exact, "Token");
        assert_eq!(exact, before, "a one-term lookup keeps engine order");

        // Nothing on the page covers a second term: leave the order alone.
        let mut only = vec![
            json!({
                "_score": 90.0,
                "_source": { "name": "Token", "kind": "type", "code": "export type Token = string" }
            }),
            json!({
                "_score": 40.0,
                "_source": { "name": "Handler", "kind": "type", "code": "export type Handler = object" }
            }),
        ];
        let only_before = only.clone();
        demote_sparse_definition_hits(&mut only, query);
        assert_eq!(only, only_before);
    }

    #[test]
    fn archived_path_is_marked_on_the_header() {
        let current = doc(
            "docs/session-token.md",
            8.0,
            "The refresh handler exchanges a session token.",
        );
        let archived = doc(
            "docs/archive/session-token.md",
            9.0,
            "The refresh handler exchanges a session token.",
        );
        let text = render(
            &[archived, current],
            &HashMap::new(),
            &prose_opts("session token refresh", false),
            None,
        );
        assert!(
            text.contains("docs/archive/session-token.md:10  (score 9.00, archived)"),
            "{text}"
        );
        assert!(
            text.contains("docs/session-token.md:10  (score 8.00)\n"),
            "{text}"
        );
        assert!(!text.contains("session-token.md:10  (score 8.00, archived)"));
        assert!(!source_looks_archived(
            &json!({ "ax_path": "src/archive.ts" })
        ));
        assert!(source_looks_archived(
            &json!({ "path": "notes/today.md", "keep_archived": true })
        ));
    }

    #[test]
    fn a_passage_below_half_the_top_score_is_marked_and_the_top_is_not() {
        assert!(
            !passage_is_score_weak(6.0, 12.0),
            "exactly half stays a hit"
        );
        assert!(passage_is_score_weak(5.99, 12.0));
        assert!(!passage_is_score_weak(0.0, 0.0));

        let mut tail = apache_hit();
        tail["_score"] = json!(4.0);
        tail["_source"]["ax_path"] = json!("tantivy/src/other.rs");
        tail["_source"]["line"] = json!(3);
        let hits = vec![apache_hit(), tail];
        let text = render(
            &hits,
            &licences(),
            &RenderOpts {
                corpus: "xerj-search",
                query: "rebuild segment reader",
                full: 800,
                no_symbol: false,
                meatl: false,
                rrf_scores: false,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            None,
        );
        assert!(
            text.contains("─── tantivy/src/reader.rs:30  (score 12.35, Apache-2.0/MIT)\n"),
            "the strong hit is unchanged: {text}"
        );
        assert!(
            text.contains("─── tantivy/src/other.rs:3  (score 4.00, Apache-2.0/MIT, weak)\n"),
            "{text}"
        );
        assert!(
            !text.contains("weak match"),
            "a covered top hit means the corpus has the need: {text}"
        );
    }

    #[test]
    fn rrf_below_one_leg_at_rank_one_is_weak_even_when_the_terms_match() {
        // k = 60. Rank 1 on one leg is 1/61. Rank 2 on one leg is 1/62,
        // which is under half of the two-leg rank-1 score 2/61.
        let rank1 = 1.0 / 61.0;
        let rank2 = 1.0 / 62.0;
        let body = "pub fn rebuild_segment_reader() {}";
        let strong = vec![doc("a.rs", rank1, body)];
        let weak = vec![doc("a.rs", rank2, body)];
        let opts = prose_opts("rebuild segment reader", true);
        assert!(!page_is_weak_match(&strong, &opts, rank1));
        assert!(page_is_weak_match(&weak, &opts, rank2));
        let text = render(&weak, &HashMap::new(), &opts, None);
        assert!(
            text.contains("weak match: the corpus may not cover this\n"),
            "{text}"
        );
        assert!(text.contains(", weak)\n"), "{text}");
        let ok = render(&strong, &HashMap::new(), &opts, None);
        assert!(!ok.contains("weak"), "{ok}");
    }

    #[test]
    fn meatl_marks_a_weak_page_on_its_own_record() {
        let hits = vec![doc(
            "scann/tune.md",
            2.0 / 61.0,
            "ScaNN recall@k improves when leaves grow.",
        )];
        let text = render(
            &hits,
            &HashMap::new(),
            &RenderOpts {
                corpus: "tfrs",
                query: "combine multiple recall channel results into one final ranked list",
                full: 800,
                no_symbol: true,
                meatl: true,
                rrf_scores: true,
                age_days: None,
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            Some("hybrid RRF(k=60)"),
        );
        assert_eq!(
            text,
            "@mode hybrid RRF(k=60)\n\
             @weak why=corpus-may-not-cover\n\
             @ok f=scann/tune.md:10 rrf=0.0328 weak\n"
        );
    }

    /// #2426: `LabPanoAdapter` returned `MapAdapter`, which only shares the
    /// `Adapter` part. The definition named in the query goes first.
    #[test]
    fn an_exact_compound_identifier_definition_ranks_first() {
        let map = json!({
            "_score": 9.0,
            "_source": {
                "ax_path": "refsec/routing.js",
                "symbols": [{ "name": "MapAdapter", "kind": "class", "line": 3 }],
                "body": "class MapAdapter { route() {} }"
            }
        });
        let lab = json!({
            "_score": 4.0,
            "_source": {
                "ax_path": "app/labpano-core.js",
                "symbols": [{ "name": "LabPanoAdapter", "kind": "class", "line": 7201 }],
                "body": "class LabPanoAdapter { load() {} }"
            }
        });
        let sym = json!({
            "_score": 3.0,
            "_source": { "name": "LabPanoAdapter", "kind": "class", "ax_path": "app/b.js" }
        });
        let mut hits = vec![map.clone(), lab.clone(), sym.clone()];
        promote_exact_identifier_hits(&mut hits, " LabPanoAdapter ");
        assert_eq!(hits, vec![lab.clone(), sym.clone(), map.clone()]);
        assert_eq!(exact_identifier_miss(&hits, "LabPanoAdapter"), None);

        // Case matters for the promotion, and a plain word is left alone.
        let mut lower = vec![map.clone(), lab.clone()];
        promote_exact_identifier_hits(&mut lower, "labpanoadapter");
        assert_eq!(lower, vec![map.clone(), lab.clone()]);
        let mut plain = vec![map.clone(), lab.clone()];
        promote_exact_identifier_hits(&mut plain, "Adapter");
        assert_eq!(plain, vec![map.clone(), lab.clone()]);
        let mut words = vec![map.clone(), lab.clone()];
        promote_exact_identifier_hits(&mut words, "LabPanoAdapter load");
        assert_eq!(words, vec![map, lab]);
    }

    #[test]
    fn a_compound_identifier_found_nowhere_on_the_page_warns() {
        let map = json!({
            "_score": 9.0,
            "_source": { "ax_path": "refsec/routing.js", "body": "class MapAdapter {}" }
        });
        let warn = exact_identifier_miss(std::slice::from_ref(&map), "LabPanoAdapter")
            .expect("a partial-name page warns");
        assert!(warn.contains("`LabPanoAdapter`"), "{warn}");
        assert_eq!(exact_identifier_miss(&[], "LabPanoAdapter"), None);
        assert_eq!(
            exact_identifier_miss(std::slice::from_ref(&map), "adapter"),
            None
        );
        assert_eq!(
            exact_identifier_miss(std::slice::from_ref(&map), "map adapter"),
            None
        );
    }

    #[test]
    fn compound_identifiers_are_camel_or_snake_names_only() {
        for q in [
            "LabPanoAdapter",
            "svgTrend",
            "resolve_exports",
            "$scopeId",
            "open_price",
        ] {
            assert_eq!(compound_identifier(q), Some(q), "{q}");
        }
        for q in [
            "Token", "token", "TOKEN", "_private", "a b", "foo.bar", "9lives", "", "x-y",
        ] {
            assert_eq!(compound_identifier(q), None, "{q}");
        }
    }

    fn scored(path: &str, score: f64) -> Value {
        json!({ "_index": "ax-code", "_score": score, "_source": { "ax_path": path } })
    }

    fn paths(hits: &[Value]) -> Vec<String> {
        hits.iter()
            .map(|h| h["_source"]["ax_path"].as_str().unwrap_or("").to_string())
            .collect()
    }

    #[test]
    fn doc_like_paths_cover_readmes_docs_demos_and_icons() {
        for doc in [
            "README.md",
            "README.zh-CN.md",
            "docs/i18n/README.ja.md",
            "engine/docs/wal.md",
            "Readme.rst",
            "demo/app.js",
            "trader_broker_demo/orders.py",
            "examples/samples/x.rs",
            "sample/run.go",
            "packages/icons/src/IconUser.tsx",
            "assets/logo.svg",
            "docs\\guide.md",
            "user-feedback/2026-11-03-agent.md",
            "tools/xerj-code/SKILL.md",
            "CHANGELOG.md",
            "crates/xerj-wal/DESIGN.rst",
            "site/pages/wal.mdx",
            "notes/merge.adoc",
        ] {
            assert!(path_is_doc_like(doc), "{doc}");
        }
        for code in [
            "src/wal.rs",
            "engine/crates/xerj-wal/src/rotate.rs",
            "src/readme_parser.rs",
            "src/doc_values.rs",
            "lib/document.rs",
            "src/markdown.rs",
            "src/md/parser.rs",
            "tools/release.py",
            "CMakeLists.txt",
            "",
        ] {
            assert!(!path_is_doc_like(code), "{code}");
        }
        assert!(index_is_icon_dataset("ax-packages-icons"));
        assert!(!index_is_icon_dataset("ax-iconography"));
    }

    #[test]
    fn questions_prefer_implementation_and_lookups_do_not() {
        for q in [
            "WAL rotation",
            "getUserInfo user info api",
            "when is a worktree path allowed",
            "query live orders",
            "how are segments merged?",
        ] {
            assert!(query_prefers_implementation(q), "{q}");
        }
        for q in [
            "WAL",
            "getUserInfo",
            "Tree::flush",
            "QueryOrders live",
            "README install",
            "docs for WAL rotation",
            "demo of live orders",
            "svg icon for user",
            "changelog for WAL rotation",
            "markdown table rendering",
            "",
        ] {
            assert!(!query_prefers_implementation(q), "{q}");
        }
    }

    /// #2513: translated READMEs that barely outscore the implementation
    /// fall behind it; one that scores more than twice as high stays first.
    /// A lookup is untouched, and nothing leaves the page.
    #[test]
    fn readme_translations_fall_behind_the_implementation_for_a_question() {
        let page = || {
            vec![
                scored("README.zh-CN.md", 14.0),
                scored("README.ja.md", 13.0),
                scored("docs/wal.md", 12.0),
                scored("engine/crates/xerj-wal/src/rotate.rs", 10.0),
                scored("README.md", 25.0),
            ]
        };
        let mut hits = page();
        demote_doc_hits_for_question(&mut hits, "WAL rotation");
        assert_eq!(
            paths(&hits),
            vec![
                "README.md",
                "engine/crates/xerj-wal/src/rotate.rs",
                "README.zh-CN.md",
                "README.ja.md",
                "docs/wal.md",
            ]
        );
        assert_eq!(hits[0]["_score"], json!(12.5));
        assert_eq!(hits[1]["_score"], json!(10.0));

        let mut lookup = page();
        demote_doc_hits_for_question(&mut lookup, "rotate_segment");
        assert_eq!(paths(&lookup), paths(&page()));

        let mut asked = page();
        demote_doc_hits_for_question(&mut asked, "README for WAL rotation");
        assert_eq!(paths(&asked), paths(&page()));

        let mut all_docs = vec![scored("docs/a.md", 3.0), scored("README.md", 2.0)];
        demote_doc_hits_for_question(&mut all_docs, "WAL rotation");
        assert_eq!(
            all_docs[0]["_score"],
            json!(3.0),
            "an all-docs page keeps its scores"
        );
    }

    /// The TickBoarding shape (#2513/#2426): an old broker demo beside the
    /// current `src/` order path, and an icon dataset beside the API code.
    #[test]
    fn a_demo_directory_ranks_behind_src_and_icon_indices_behind_code() {
        let mut hits = vec![
            scored("trader_broker_demo/query_orders.py", 9.0),
            scored("src/orders/live.rs", 6.0),
        ];
        demote_doc_hits_for_question(&mut hits, "query live orders");
        assert_eq!(
            paths(&hits),
            vec!["src/orders/live.rs", "trader_broker_demo/query_orders.py"]
        );

        let mut icons = vec![
            json!({ "_index": "ax-packages-icons", "_score": 8.0, "_source": { "ax_path": "src/UserInfo.tsx" } }),
            scored("src/api/user.ts", 5.0),
        ];
        demote_doc_hits_for_question(&mut icons, "getUserInfo user info api");
        assert_eq!(paths(&icons), vec!["src/api/user.ts", "src/UserInfo.tsx"]);
    }

    /// #2513 follow-up: markdown outside a docs folder (`user-feedback/`,
    /// `tools/`) sat above the implementation for a question, because only
    /// README names and the listed directories were demoted.
    #[test]
    fn markdown_outside_docs_folders_falls_behind_the_implementation() {
        let mut hits = vec![
            scored("user-feedback/2026-11-03-autoindex-resume.md", 11.0),
            scored("tools/xerj-code/SKILL.md", 10.5),
            scored("engine/crates/xerj-autoindex/src/state.rs", 8.0),
            scored("tools/release.py", 4.0),
        ];
        demote_doc_hits_for_question(&mut hits, "autoindex resume journal");
        assert_eq!(
            paths(&hits),
            vec![
                "engine/crates/xerj-autoindex/src/state.rs",
                "user-feedback/2026-11-03-autoindex-resume.md",
                "tools/xerj-code/SKILL.md",
                "tools/release.py",
            ]
        );
        let mut asked = vec![scored("CHANGELOG.md", 11.0), scored("src/wal.rs", 8.0)];
        demote_doc_hits_for_question(&mut asked, "changelog for WAL rotation");
        assert_eq!(paths(&asked), vec!["CHANGELOG.md", "src/wal.rs"]);
    }

    /// `demote_sparse_definition_hits` is the combined search pass; the
    /// sparse-only pass leaves doc paths alone (`xerj def`, `xerj code`).
    #[test]
    fn the_sparse_only_pass_does_not_touch_doc_paths() {
        let mut only = vec![scored("README.md", 14.0), scored("src/wal.rs", 10.0)];
        demote_sparse_definitions(&mut only, "WAL rotation");
        assert_eq!(paths(&only), vec!["README.md", "src/wal.rs"]);
        let mut combined = vec![scored("README.md", 14.0), scored("src/wal.rs", 10.0)];
        demote_sparse_definition_hits(&mut combined, "WAL rotation");
        assert_eq!(paths(&combined), vec!["src/wal.rs", "README.md"]);
    }

    // ── MEATL grammar and the local-index answer renderer ──────────────────

    fn answer_hit(path: &str, line: Option<u64>, kind: &str, text: &str) -> AnswerHit {
        AnswerHit {
            loc: match line {
                Some(n) => format!("{path}:{n}"),
                None => path.to_string(),
            },
            path: path.to_string(),
            has_line: line.is_some(),
            kind: (!kind.is_empty()).then(|| kind.to_string()),
            score: Some(12.345),
            text: (!text.is_empty()).then(|| text.to_string()),
            ..AnswerHit::default()
        }
    }

    /// The spec (`tools/xerj-code/MEATL.md`) and the renderer are one
    /// grammar: every line any surface ships parses under [`meatl_check`].
    #[test]
    fn every_shipped_meatl_line_parses_under_the_spec_grammar() {
        let mut lines: Vec<String> = Vec::new();
        // `xerj code --meatl`: mode note, weak page, licence, flags, rrf.
        let corpus = render(
            &[agpl_hit(), apache_hit()],
            &licences(),
            &RenderOpts {
                corpus: "xerj-search",
                query: "start",
                full: 800,
                no_symbol: false,
                meatl: true,
                rrf_scores: false,
                age_days: Some(2),
                strict_licence: false,
                own: false,
                lexical_lines: false,
                checkout: None,
            },
            Some("hybrid RRF(k=60) — BM25 over 9 index(es), vector over 3 of 9"),
        );
        lines.extend(corpus.lines().map(str::to_string));
        lines.push(WEAK_PAGE_MEATL.to_string());
        lines.push("@ok f=scann/tune.md:10 rrf=0.0328 weak".to_string());
        lines.push("@ok f=old/a.rs:3 score=1.00 why=MIT weak archived".to_string());
        lines.extend(
            no_match_text("kv", "say \"hi\" \\ twice", true)
                .lines()
                .map(str::to_string),
        );
        // `xerj search --meatl` / `xerj def --meatl` and the MCP formats.
        let mut local = vec![
            answer_hit(
                "src/a.rs",
                Some(21),
                "struct",
                "pub struct A {\n\tx: u8,\n}",
            ),
            answer_hit("docs/guide.pdf page 3", None, "", "a \"quoted\" line"),
        ];
        local[0].more = vec![":93".into(), ":131".into()];
        local[0].notes = vec!["reanchored, indexed at line 20".into()];
        local[1].archived = true;
        for format in [AnswerFormat::Meatl, AnswerFormat::MeatlPassage] {
            for show_score in [false, true] {
                let text = render_answer(
                    &local,
                    &AnswerOpts {
                        format,
                        snippet_chars: 80,
                        show_score,
                        more_hint: None,
                        max_lines: None,
                    },
                );
                lines.extend(text.lines().map(str::to_string));
            }
        }
        lines.extend(
            meatl_weak_line("index-stale", Some("xerj autoindex /repo --prefix tv"))
                .lines()
                .map(str::to_string),
        );
        // The spec's own examples.
        for example in [
            "@need q=\"graceful shutdown broadcast channel\" k=3 corpus=async-rust",
            "@ok f=tokio/src/sync/broadcast.rs:412-448 why=cancel-safe-recv score=0.81",
            "@no q=\"io_uring submission queue\" why=not-in-corpus",
            "@edit f=src/server.rs:88 why=adopt-broadcast-shutdown",
            "@fail e=type-mismatch f=src/server.rs:91 why=recv-returns-result",
            "@done f=src/server.rs why=shutdown-path-tested",
            "@done",
        ] {
            lines.push(example.to_string());
        }
        assert!(lines.len() > 15, "{lines:?}");
        for line in &lines {
            assert_eq!(meatl_check(line), Ok(()), "{line}");
        }
    }

    /// The spec page is checked, not trusted: every `@` line inside a code
    /// fence of `tools/xerj-code/MEATL.md` parses under [`meatl_check`].
    #[test]
    fn every_meatl_line_in_the_spec_page_parses() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .expect("crate manifest dir is <repo>/engine/crates/xerj-common")
            .join("tools/xerj-code/MEATL.md");
        let spec = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let mut in_fence = false;
        let mut checked = 0;
        for line in spec.lines() {
            if line.starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence && line.starts_with('@') {
                assert_eq!(meatl_check(line), Ok(()), "{line}");
                checked += 1;
            }
        }
        assert!(
            checked >= 15,
            "only {checked} MEATL lines found in the spec"
        );
        // The spec names the keys, flags and verbs the checker admits.
        for key in MEATL_KEYS {
            assert!(
                spec.contains(&format!("| `{key}` |")),
                "key `{key}` is not in the spec"
            );
        }
        for flag in MEATL_FLAGS {
            assert!(
                spec.contains(&format!("| `{flag}` |")),
                "flag `{flag}` is not in the spec"
            );
        }
        for (verb, _) in MEATL_VERBS {
            assert!(
                spec.contains(&format!("| `@{verb}` |")),
                "verb `@{verb}` is not in the spec"
            );
        }
    }

    #[test]
    fn meatl_check_refuses_what_the_spec_refuses() {
        for (line, why) in [
            ("ok f=a.rs:1", "starts with '@'"),
            ("@found f=a.rs:1", "unknown verb"),
            ("@ok f=a.rs:1 colour=red", "unknown key"),
            ("@ok score=1.0", "requires 'f'"),
            ("@no why=x", "requires 'q'"),
            ("@ok f=a.rs:1 maybe", "unknown flag"),
            ("@ok f=a.rs:1  kind=fn", "one space"),
            ("@ok f=a.rs:1 p=\"open", "unterminated"),
            ("@ok f=a.rs:1 p=\"a\\qb\"", "bad escape"),
            ("@ok f=a.rs:1 f=b.rs:2", "repeated"),
            ("@ok f=", "no value"),
            ("@mode ", "needs text"),
        ] {
            let err = meatl_check(line).expect_err(line);
            assert!(err.contains(why), "{line}: {err}");
        }
    }

    #[test]
    fn meatl_values_quote_only_when_they_must() {
        assert_eq!(meatl_value("src/a.rs:21"), "src/a.rs:21");
        assert_eq!(meatl_value("Apache-2.0/MIT"), "Apache-2.0/MIT");
        assert_eq!(meatl_value("doc.pdf page 3"), "\"doc.pdf page 3\"");
        assert_eq!(meatl_value(""), "\"\"");
        assert_eq!(
            meatl_quoted("a\n\tb \"c\" \\"),
            "\"a\\n\\tb \\\"c\\\" \\\\\""
        );
    }

    #[test]
    fn the_passage_variant_carries_the_snippet_on_the_same_line() {
        let hits = vec![answer_hit(
            "src/a.rs",
            Some(21),
            "struct",
            "#[derive(Debug)]\npub struct A",
        )];
        let opts = |format| AnswerOpts {
            format,
            snippet_chars: 400,
            show_score: false,
            more_hint: None,
            max_lines: None,
        };
        assert_eq!(
            render_answer(&hits, &opts(AnswerFormat::Meatl)),
            "@ok f=src/a.rs:21 kind=struct\n"
        );
        assert_eq!(
            render_answer(&hits, &opts(AnswerFormat::MeatlPassage)),
            "@ok f=src/a.rs:21 kind=struct p=\"#[derive(Debug)]\\npub struct A\"\n"
        );
    }

    #[test]
    fn one_hit_per_file_keeps_rank_order_and_lists_the_other_lines() {
        let hits = vec![
            answer_hit("src/a.rs", None, "", "defs catalog"),
            answer_hit("src/a.rs", Some(21), "struct", "pub struct A"),
            answer_hit("src/b.rs", Some(7), "function", "fn b()"),
            answer_hit("src/a.rs", Some(93), "", "impl A"),
            answer_hit("src/a.rs", Some(21), "", "same line again"),
            answer_hit("src/a.rs", Some(131), "function", "fn default()"),
            answer_hit("src/c.rs", Some(1), "", "c"),
            answer_hit("src/d.rs", Some(1), "", "d"),
        ];
        let kept = one_hit_per_file(hits, 3);
        let locs: Vec<&str> = kept.iter().map(|h| h.loc.as_str()).collect();
        assert_eq!(locs, vec!["src/a.rs:21", "src/b.rs:7", "src/c.rs:1"]);
        assert_eq!(kept[0].more, vec![":93".to_string(), ":131".to_string()]);
        assert_eq!(kept[0].text.as_deref(), Some("pub struct A"));
        let paths: std::collections::HashSet<&str> = kept.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths.len(), kept.len(), "a file appears once");
    }

    #[test]
    fn a_weak_hit_keeps_its_place_with_a_shorter_passage() {
        let long = "let value = compute();\n".repeat(40);
        let mut hits = vec![
            answer_hit("src/a.rs", Some(1), "struct", "pub struct A"),
            answer_hit("tests/a.rs", Some(9), "", &long),
            answer_hit("src/b.rs", Some(2), "type", "pub type B = A;"),
        ];
        hits[0].score = Some(146.5);
        hits[1].score = Some(55.6);
        hits[2].score = Some(80.0);
        mark_weak_hits(&mut hits);
        assert_eq!(
            hits.iter().map(|h| h.weak).collect::<Vec<_>>(),
            vec![false, true, false],
            "below half of the best score is weak"
        );
        let opts = |format| AnswerOpts {
            format,
            snippet_chars: 400,
            show_score: false,
            more_hint: None,
            max_lines: None,
        };
        let lean = render_answer(&hits, &opts(AnswerFormat::Lean));
        let weak_block = lean
            .split("─── ")
            .find(|b| b.starts_with("tests/a.rs:9"))
            .unwrap();
        assert!(weak_block.len() <= 140, "{weak_block}");
        assert!(weak_block.ends_with("…\n"), "{weak_block}");
        assert!(lean.contains("pub type B = A;"), "{lean}");
        let meatl = render_answer(&hits, &opts(AnswerFormat::Meatl));
        assert_eq!(
            meatl,
            "@ok f=src/a.rs:1 kind=struct\n@ok f=tests/a.rs:9 weak\n@ok f=src/b.rs:2 kind=type\n"
        );
        // No scores, nothing marked.
        let mut unscored = vec![answer_hit("a", None, "", "x")];
        unscored[0].score = None;
        mark_weak_hits(&mut unscored);
        assert!(!unscored[0].weak);
    }

    #[test]
    fn the_cli_layout_is_the_text_xerj_search_and_def_print() {
        let mut hit = answer_hit(
            "src/a.rs",
            Some(21),
            "struct",
            "line one\n  line two\nline three",
        );
        hit.archived = true;
        let search = render_answer(
            std::slice::from_ref(&hit),
            &AnswerOpts {
                format: AnswerFormat::Cli,
                snippet_chars: 12,
                show_score: true,
                more_hint: Some("--full 24 to see more".into()),
                max_lines: None,
            },
        );
        assert_eq!(
            search,
            "\n─── src/a.rs:21  [struct]  (score 12.35, archived)\n    line one\n      l\n    … (--full 24 to see more)\n"
        );
        hit.notes = vec!["reanchored".into()];
        let def = render_answer(
            &[hit],
            &AnswerOpts {
                format: AnswerFormat::Cli,
                snippet_chars: usize::MAX,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(
            def,
            "\n─── src/a.rs:21  [struct, reanchored]\n    line one\n      line two\n    line three\n"
        );
    }

    /// `xerj search` prints each file once: the other matched lines go on
    /// the header, a passage stops at `max_lines`, a weak hit keeps a quarter.
    #[test]
    fn the_cli_layout_names_other_lines_and_cuts_by_lines() {
        let text: String = (1..=8).map(|i| format!("l{i}\n")).collect();
        let mut strong = answer_hit("src/a.rs", Some(4), "function", &text);
        strong.more = vec![":1".into(), ":30".into()];
        let mut weak = answer_hit("src/b.rs", Some(2), "", &text);
        weak.weak = true;
        let out = render_answer(
            &[strong, weak],
            &AnswerOpts {
                format: AnswerFormat::Cli,
                snippet_chars: 600,
                show_score: false,
                more_hint: Some("--full 1200 to see more".into()),
                max_lines: Some(4),
            },
        );
        assert_eq!(
            out,
            "\n─── src/a.rs:4  [function] (also :1 :30)\n    l1\n    l2\n    l3\n    l4\n    … (--full 1200 to see more)\n\
             \n─── src/b.rs:2\n    l1\n    … (--full 1200 to see more)\n"
        );
    }

    #[test]
    fn the_lean_layout_has_no_indent_no_score_and_marks_a_cut() {
        let mut hit = answer_hit(
            "src/a.rs",
            Some(21),
            "function",
            "\nfn a() {   \n    let x = 1;\n    let y = 2;\n}\n\n",
        );
        hit.more = vec![":40".into()];
        let opts = |snippet_chars| AnswerOpts {
            format: AnswerFormat::Lean,
            snippet_chars,
            show_score: false,
            more_hint: None,
            max_lines: None,
        };
        assert_eq!(
            render_answer(std::slice::from_ref(&hit), &opts(600)),
            "─── src/a.rs:21 [function] (also :40)\nfn a() {\n    let x = 1;\n    let y = 2;\n}\n"
        );
        // Cut back to a whole line, with the cut marked.
        assert_eq!(
            render_answer(std::slice::from_ref(&hit), &opts(30)),
            "─── src/a.rs:21 [function] (also :40)\nfn a() {\n    let x = 1;\n…\n"
        );
        // Zero characters is the locator alone.
        assert_eq!(
            render_answer(&[hit], &opts(0)),
            "─── src/a.rs:21 [function] (also :40)\n"
        );
    }

    #[test]
    fn leane_factors_shared_directories_and_keeps_single_hits_flat() {
        let mut h1 = answer_hit(
            "src/indexer/log_merge_policy.rs",
            Some(20),
            "struct",
            "pub struct LogMergePolicy {\n    pub min_merge: usize,\n}\n",
        );
        h1.more = vec![":131".into(), ":214".into()];
        let h2 = answer_hit(
            "src/indexer/mod.rs",
            Some(50),
            "type",
            "pub type Policy = LogMergePolicy;",
        );
        let h3 = answer_hit("Cargo.toml", Some(1), "toml", "[package]\nname = \"demo\"");
        let h4 = answer_hit(
            "src/auth/webhook.rs",
            Some(4),
            "function",
            "pub fn verify() {}",
        );

        let locs = render_answer(
            &[h1.clone(), h2.clone(), h3.clone(), h4.clone()],
            &AnswerOpts {
                format: AnswerFormat::Leane,
                snippet_chars: 0,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(
            locs,
            "in src/indexer/\n\
             ok log_merge_policy.rs:20,131,214 : struct\n\
             ok mod.rs:50 : type\n\
             in .\n\
             ok Cargo.toml:1 : toml\n\
             ok src/auth/webhook.rs:4 : function\n"
        );
        assert_eq!(leane_check(&locs), Ok(()));

        // Single hit pays zero `in` header overhead.
        let single = render_answer(
            std::slice::from_ref(&h4),
            &AnswerOpts {
                format: AnswerFormat::Leane,
                snippet_chars: 0,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(single, "ok src/auth/webhook.rs:4 : function\n");
        assert_eq!(leane_check(&single), Ok(()));

        // Passage mode emits 1-space verbatim lines with zero quote/newline escaping.
        let pass = render_answer(
            &[h1, h2],
            &AnswerOpts {
                format: AnswerFormat::LeanePassage,
                snippet_chars: 400,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(
            pass,
            "in src/indexer/\n\
             ok log_merge_policy.rs:20,131,214 : struct\n \
             pub struct LogMergePolicy {\n     \
             pub min_merge: usize,\n \
             }\n\
             ok mod.rs:50 : type\n \
             pub type Policy = LogMergePolicy;\n"
        );
        assert!(!pass.contains("\\n"), "{pass}");
        assert_eq!(leane_check(&pass), Ok(()));
    }

    #[test]
    fn leane_passage_shows_the_cited_line_when_it_is_past_the_first_cut() {
        let mut lines = vec![
            "# Deploy guide".to_string(),
            String::new(),
            "## Rollout".to_string(),
        ];
        lines.extend(
            (1..=14).map(|i| format!("Step {i}: check the dashboard panel number {i} and note the value in the shared sheet.")),
        );
        lines.push(
            "If the canary error budget is exhausted, freeze the rollout and page the release captain."
                .to_string(),
        );
        let body = lines.join("\n");
        // Section starts at file line 1; the matched line is file line 18 (0-based index 17).
        let mut hit = answer_hit("docs/deploy.md", Some(18), "", &body);
        hit.focus = Some(17);
        let out = render_answer(
            &[hit],
            &AnswerOpts {
                format: AnswerFormat::LeanePassage,
                snippet_chars: 400,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert!(out.starts_with("ok docs/deploy.md:18\n"), "{out}");
        assert!(
            out.contains("If the canary error budget is exhausted"),
            "{out}"
        );
        assert_eq!(leane_check(&out), Ok(()));
    }

    #[test]
    fn leane_and_meatl_passage_both_quarter_weak_hit_snippets() {
        let long_body = "line_1234567890\n".repeat(30);
        let strong = answer_hit("src/a.rs", Some(1), "function", &long_body);
        let mut weak = answer_hit("src/b.rs", Some(2), "function", &long_body);
        weak.weak = true;

        let leane = render_answer(
            &[strong.clone(), weak.clone()],
            &AnswerOpts {
                format: AnswerFormat::LeanePassage,
                snippet_chars: 400,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(leane_check(&leane), Ok(()));
        let blocks: Vec<&str> = leane.split("ok ").skip(1).collect();
        assert_eq!(blocks.len(), 2);
        assert!(blocks[1].len() < blocks[0].len() / 2, "{leane}");
        assert!(blocks[1].contains(" weak\n"), "{leane}");

        let meatl = render_answer(
            &[strong, weak],
            &AnswerOpts {
                format: AnswerFormat::MeatlPassage,
                snippet_chars: 400,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        let mlines: Vec<&str> = meatl.lines().collect();
        assert_eq!(mlines.len(), 2);
        assert!(mlines[1].len() < mlines[0].len() / 2, "{meatl}");
        for line in mlines {
            assert_eq!(meatl_check(line), Ok(()));
        }
    }

    #[test]
    fn a_cut_passage_shows_the_line_it_cites() {
        let text = (1..=40).map(|n| format!("line {n}\n")).collect::<String>();
        let show = |focus, chars, max_lines| {
            render_answer(
                &[AnswerHit {
                    loc: "a.rs:30".into(),
                    path: "a.rs".into(),
                    text: Some(text.clone()),
                    focus,
                    ..AnswerHit::default()
                }],
                &AnswerOpts {
                    format: AnswerFormat::LeanePassage,
                    snippet_chars: chars,
                    show_score: false,
                    more_hint: None,
                    max_lines,
                },
            )
        };
        let cut = show(Some(29), 600, Some(3));
        assert_eq!(cut, "ok a.rs:30\n line 30\n line 31\n line 32\n …\n");
        assert_eq!(leane_check(&cut), Ok(()));
        // Near the end the room left goes to the lines above.
        assert_eq!(
            show(Some(39), 600, Some(3)),
            "ok a.rs:30\n line 38\n line 39\n line 40\n …\n"
        );
        // The same size budget, and nothing moves when the text fits or no
        // line is known.
        assert!(show(Some(29), 30, None).contains(" line 30\n"));
        assert!(show(Some(29), 10_000, None).starts_with("ok a.rs:30\n line 1\n"));
        assert!(show(None, 600, Some(3)).starts_with("ok a.rs:30\n line 1\n"));
    }

    #[test]
    fn leane_check_accepts_wire_lines_and_rejects_malformed_input() {
        let valid = format!(
            "{}{}{}{}",
            leane_weak_line("index-stale", Some("xerj autoindex /repo --prefix ax")),
            leane_weak_path_line("src/lib.rs", "index-stale", None),
            leane_ctx_line("src/billing", "Use Decimal, never f64"),
            leane_no_line("CircuitBreakerQuorum99", "zero-hits")
        );
        assert_eq!(leane_check(&valid), Ok(()));
        assert!(leane_check(" orphan indented line\n").is_err());
        assert!(leane_check("ok\n").is_err());
        assert!(leane_check("no bare : zero-hits\n").is_err());
        assert!(leane_check("ctx src/billing : missing trailing slash\n").is_err());
        assert!(leane_check("ctx src/billing/ : \n").is_err());
        let blank_err = leane_check("ok src/lib.rs:1\n\n").unwrap_err();
        assert!(blank_err.contains("in LeanT stream"), "{blank_err}");
        let head_err = leane_check("unknown something\n").unwrap_err();
        assert!(head_err.contains("unknown LeanT wire head"), "{head_err}");
    }

    #[test]
    fn folder_context_inherits_from_parent_and_deduplicates_per_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/billing/v2/deep")).unwrap();
        fs::create_dir_all(root.join("src/auth")).unwrap();
        fs::write(
            root.join("src/billing/.xerj-context"),
            "Billing domain: always use Decimal, never f64.\n",
        )
        .unwrap();

        let contexts = collect_folder_contexts(
            root,
            &[
                "src/billing/v2/deep/invoice.rs",
                "src/billing/tax.rs",
                "src/auth/login.rs",
            ],
        );
        assert_eq!(
            contexts,
            vec![FolderContext {
                dir: "src/billing".into(),
                note: "Billing domain: always use Decimal, never f64.".into(),
            }]
        );

        let hits = vec![
            answer_hit(
                "src/billing/v2/deep/invoice.rs",
                Some(12),
                "function",
                "pub fn invoice() {}",
            ),
            answer_hit("src/billing/tax.rs", Some(5), "function", "pub fn tax() {}"),
        ];
        let leane = render_answer_with_contexts(
            &hits,
            &AnswerOpts {
                format: AnswerFormat::LeanePassage,
                snippet_chars: 200,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
            &contexts,
        );
        assert_eq!(
            leane.matches("ctx src/billing/ : ").count(),
            1,
            "context line must appear once per unique directory: {leane}"
        );
        assert!(
            leane
                .starts_with("ctx src/billing/ : Billing domain: always use Decimal, never f64.\n"),
            "{leane}"
        );
        assert_eq!(leane_check(&leane), Ok(()));

        let cli = render_answer_with_contexts(
            &hits,
            &AnswerOpts {
                format: AnswerFormat::Cli,
                snippet_chars: 200,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
            &contexts,
        );
        assert!(
            cli.starts_with(
                "context src/billing/: Billing domain: always use Decimal, never f64.\n"
            ),
            "{cli}"
        );
    }

    #[test]
    fn folder_context_nearest_child_overrides_parent_and_stops_at_root() {
        // Put a .xerj-context ABOVE project root to prove walk never escapes root.
        let outer = tempfile::tempdir().unwrap();
        fs::write(outer.path().join(".xerj-context"), "MUST NOT LEAK").unwrap();
        let root = outer.path().join("project");
        fs::create_dir_all(root.join("src/billing/v2")).unwrap();
        fs::create_dir_all(root.join("src/other")).unwrap();
        fs::write(
            root.join("src/billing/.xerj-context"),
            "Parent billing note",
        )
        .unwrap();
        fs::write(
            root.join("src/billing/v2/.xerj-context"),
            "Child v2 experimental override",
        )
        .unwrap();

        let contexts = collect_folder_contexts(
            &root,
            &[
                "src/billing/v2/new.rs",
                "src/billing/old.rs",
                "src/other/lib.rs",
                "../escape.rs",
            ],
        );
        assert_eq!(
            contexts,
            vec![
                FolderContext {
                    dir: "src/billing/v2".into(),
                    note: "Child v2 experimental override".into(),
                },
                FolderContext {
                    dir: "src/billing".into(),
                    note: "Parent billing note".into(),
                },
            ]
        );
        assert!(
            !contexts.iter().any(|c| c.note.contains("MUST NOT LEAK")),
            "{contexts:?}"
        );

        // Root-level .xerj-context uses `.` -> `ctx ./ : ...`.
        fs::write(root.join(".xerj-context"), "Project root guidance").unwrap();
        let root_ctx = collect_folder_contexts(&root, &["Cargo.toml", "src/other/lib.rs"]);
        assert_eq!(
            root_ctx,
            vec![FolderContext {
                dir: ".".into(),
                note: "Project root guidance".into(),
            }]
        );
        let rendered = render_folder_contexts(&root_ctx, AnswerFormat::LeanePassage);
        assert_eq!(rendered, "ctx ./ : Project root guidance\n");
        assert_eq!(leane_check(&rendered), Ok(()));
    }

    #[test]
    fn folder_context_sanitizes_control_chars_and_caps_length() {
        let raw = "  \x1b[31mDanger\x1b[0m\x00\x07\nLine two\r\t  with   spaces  ";
        let sanitized = sanitize_folder_context_note(raw).unwrap();
        assert_eq!(sanitized, "Danger Line two with spaces");
        assert!(!sanitized.chars().any(char::is_control));

        // Whitespace / control-only input yields None.
        assert_eq!(sanitize_folder_context_note(" \n\r\t\x00\x1b[31m "), None);

        // Long input is capped strictly to MAX_FOLDER_CONTEXT_CHARS with ellipsis.
        let long = "word ".repeat(80);
        let capped = sanitize_folder_context_note(&long).unwrap();
        assert!(
            capped.chars().count() <= MAX_FOLDER_CONTEXT_CHARS,
            "len={} > {MAX_FOLDER_CONTEXT_CHARS}: {capped}",
            capped.chars().count()
        );
        assert!(capped.ends_with('…'), "{capped}");

        // Wire line with hostile input still validates cleanly under leane_check.
        let line = leane_ctx_line("src/ops\nfake", raw);
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert_eq!(leane_check(&line), Ok(()));
    }

    #[test]
    fn folder_context_zero_output_change_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

        let contexts = collect_folder_contexts(root, &["src/lib.rs"]);
        assert!(contexts.is_empty());

        let hits = vec![answer_hit(
            "src/lib.rs",
            Some(1),
            "function",
            "pub fn ok() {}",
        )];
        for format in [
            AnswerFormat::LeanePassage,
            AnswerFormat::Leane,
            AnswerFormat::Cli,
            AnswerFormat::Lean,
            AnswerFormat::Meatl,
        ] {
            let opts = AnswerOpts {
                format,
                snippet_chars: 200,
                show_score: false,
                more_hint: None,
                max_lines: None,
            };
            assert_eq!(
                render_answer_with_contexts(&hits, &opts, &contexts),
                render_answer(&hits, &opts),
                "format {format:?} changed when no .xerj-context exists"
            );
        }
    }
}
