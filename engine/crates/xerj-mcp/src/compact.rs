//! Compact replies for the agent-facing search tools (rc.106).
//!
//! Measured over 21 coding-agent calls against a neural-indexed checkout of
//! this repository, 79.5% of the bytes the search tools returned were the
//! matched passage text (a 2–4 KB window per hit), and most of the rest was
//! ingest bookkeeping (`ax_file`, `ax_run`, `ax_locator`, …), `_index` /
//! `_id` / `_score`, passage byte offsets, shard statistics, and several hits
//! of one file. An agent acts on `path:line` and a few lines of source.
//!
//! The default reply of the plain-string `xerj_search`, `xerj_def` and
//! `xerj_batch_search` is therefore one entry per file: `loc` (`path:line`),
//! `lines` (the matched line with one line before it and four after, each
//! numbered and clipped), and `def` when the hit is a symbol definition.
//! Other lines of the same file that matched are listed in `also`.
//! `verbose: true` returns the engine-shaped response, unchanged.

use serde_json::{json, Map, Value};

use crate::token_budget;

/// Lines shown before the matched line.
const BEFORE: u64 = 1;
/// Lines shown after the matched line.
const AFTER: u64 = 4;
/// Longest line kept in a snippet, in characters.
const MAX_LINE_CHARS: usize = 160;
/// Longest text excerpt for a hit with no file path (a data record).
const MAX_EXCERPT_CHARS: usize = 300;
/// Most extra matched lines listed per file.
const MAX_ALSO: usize = 4;

/// The `verbose` argument: absent or null is `false`.
pub(crate) fn opt_verbose(args: &Value) -> Result<bool, String> {
    match args.get("verbose") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err("`verbose` must be a boolean, for example {\"verbose\": true}".into()),
    }
}

/// JSON Schema for `verbose`, shared by the tools that reply compactly.
pub(crate) fn verbose_schema() -> Value {
    json!({
        "type": "boolean",
        "description": "Default false: one entry per file with `loc` (path:line) and a short \
         numbered snippet. true returns the full engine response (all hits, `_source`, \
         `_passage` offsets, scores)."
    })
}

/// The file a hit cites: `ax_path` (the live alias after
/// `prefer_live_alias_paths`), else `path`.
fn hit_path(hit: &Value) -> Option<&str> {
    let src = hit.get("_source")?;
    ["ax_path", "path", "file"]
        .iter()
        .find_map(|k| src.get(*k).and_then(Value::as_str))
        .filter(|p| !p.is_empty())
}

fn positive(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64).filter(|n| *n > 0)
}

/// The line a hit points at: `match_line`, else the stored `line` /
/// `start_line`.
fn hit_line(hit: &Value) -> Option<u64> {
    positive(hit.get("match_line"))
        .or_else(|| positive(hit.pointer("/_source/line")))
        .or_else(|| positive(hit.pointer("/_source/start_line")))
}

fn clip(line: &str, max: usize) -> String {
    let line = line.trim_end();
    if line.chars().count() <= max {
        return line.to_string();
    }
    let mut out: String = line.chars().take(max).collect();
    out.push('…');
    out
}

/// Is `line` (trimmed) a comment or attribute line, not code?
fn is_comment(line: &str, prose: bool) -> bool {
    let t = line.trim_start();
    ["//", "/*", "* ", "*/", "--", "\"\"\"", "'''", "@"]
        .iter()
        .any(|p| t.starts_with(p))
        || t == "*"
        || (!prose && t.starts_with('#'))
}

/// Does `line` open a declaration (or, in prose, a heading)? A lexical
/// keyword heuristic: it only picks which extra line a snippet shows, never
/// what is cited.
fn is_declaration(line: &str, prose: bool) -> bool {
    let t = line.trim_start();
    if prose {
        let hashes = t.chars().take_while(|c| *c == '#').count();
        return (1..=6).contains(&hashes) && t[hashes..].starts_with(' ');
    }
    const MODIFIERS: &[&str] = &[
        "pub",
        "async",
        "unsafe",
        "extern",
        "export",
        "default",
        "public",
        "private",
        "protected",
        "abstract",
        "final",
        "override",
    ];
    const KEYWORDS: &[&str] = &[
        "fn",
        "struct",
        "enum",
        "trait",
        "impl",
        "type",
        "mod",
        "macro_rules!",
        "class",
        "def",
        "function",
        "interface",
        "func",
        "const",
        "static",
    ];
    let words = t
        .split(|c: char| c.is_whitespace() || matches!(c, '<' | '{' | ':'))
        .filter(|w| !w.is_empty());
    for w in words {
        if MODIFIERS.contains(&w) || w.starts_with("pub(") {
            continue;
        }
        return KEYWORDS.contains(&w) || w.starts_with("fn(") || w.starts_with("def(");
    }
    false
}

/// The 0-based passage line of the declaration that owns line `rel`: the
/// first code line below the comment block `rel` sits in, when it declares
/// something (a match in a doc comment belongs to the item under it), else
/// the nearest declaration at or above `rel`.
fn owning_declaration(lines: &[&str], rel: usize, prose: bool) -> Option<usize> {
    if !prose && is_comment(lines[rel], prose) {
        let below = (rel + 1..lines.len()).find(|&i| !is_comment(lines[i], prose));
        if let Some(i) = below.filter(|&i| is_declaration(lines[i], prose)) {
            return Some(i);
        }
    }
    (0..=rel).rev().find(|&i| is_declaration(lines[i], prose))
}

/// Lines `focus - BEFORE ..= focus + AFTER` of `text` (whose first line is
/// file line `origin`), dedented, clipped, and prefixed `N: `. When the
/// declaration (or heading) that owns the focus line lies outside that
/// window, its line is added in order, so the snippet names its item.
fn numbered_window(text: &str, origin: u64, focus: u64, prose: bool) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() || origin == 0 || focus < origin {
        return None;
    }
    let rel = (focus - origin) as usize;
    if rel >= lines.len() {
        return None;
    }
    let start = rel.saturating_sub(BEFORE as usize);
    let end = (rel + AFTER as usize + 1).min(lines.len());
    let mut idx: Vec<usize> = (start..end).collect();
    // Trailing blank lines carry nothing.
    while idx.len() > 1 && idx.last().is_some_and(|&i| lines[i].trim().is_empty()) {
        idx.pop();
    }
    if let Some(d) = owning_declaration(&lines, rel, prose) {
        if !idx.contains(&d) {
            idx.push(d);
            idx.sort_unstable();
        }
    }
    let indent = idx
        .iter()
        .map(|&i| lines[i])
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let rendered: Vec<String> = idx
        .iter()
        .map(|&i| {
            let l = lines[i];
            let body = if l.len() >= indent && l.is_char_boundary(indent) {
                &l[indent..]
            } else {
                l.trim_start()
            };
            format!("{}: {}", origin + i as u64, clip(body, MAX_LINE_CHARS))
        })
        .collect();
    Some(rendered.join("\n"))
}

/// Markdown-like files, where `#` opens a heading rather than a comment.
fn is_prose_path(path: Option<&str>) -> bool {
    path.and_then(|p| p.rsplit_once('.'))
        .is_some_and(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "mdx" | "rst" | "txt" | "adoc"
            )
        })
}

fn is_source_passage(field: Option<&str>) -> bool {
    !matches!(field, Some("defs" | "defs_expanded" | "title" | "name"))
}

/// Compute the 1-based file line of line 0 of a symbol's `code` block.
///
/// `_source.line` is the line of the declaration name/signature, whereas
/// `_source.code` starts at the first attached attribute, decorator, or doc
/// comment above it (`declaration_head`). Subtracting the 0-based index of the
/// declaration line keeps attribute/decorator lines at their true earlier line
/// numbers instead of shifting the whole block down.
fn declaration_origin(code: &str, sym_line: u64, name: Option<&str>) -> u64 {
    let lines: Vec<&str> = code.lines().collect();
    if lines.len() <= 1 {
        return sym_line;
    }
    let is_word_match = |line: &str, nm: &str| -> bool {
        let mut search = line;
        while let Some(pos) = search.find(nm) {
            let before_ok = pos == 0
                || !search[..pos]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let after = &search[pos + nm.len()..];
            let after_ok = after
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            if before_ok && after_ok {
                return true;
            }
            let step = pos + nm.len();
            search = &search[step..];
        }
        false
    };
    let mut bracket_depth: i32 = 0;
    let mut in_block_comment = false;
    let mut first_code_idx: Option<usize> = None;
    for (idx, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if in_block_comment {
            if t.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if bracket_depth > 0 {
            for b in t.bytes() {
                if b == b'[' || b == b'(' {
                    bracket_depth += 1;
                } else if b == b']' || b == b')' {
                    bracket_depth = (bracket_depth - 1).max(0);
                }
            }
            continue;
        }
        if t.is_empty()
            || t.starts_with("//")
            || t.starts_with("///")
            || t.starts_with("//!")
            || t.starts_with('*')
        {
            continue;
        }
        if t.starts_with("/*") {
            if !t.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if t.starts_with("#[") || t.starts_with("#![") || t.starts_with('@') {
            let mut depth = 0i32;
            for b in t.bytes() {
                if b == b'[' || b == b'(' {
                    depth += 1;
                } else if b == b']' || b == b')' {
                    depth -= 1;
                }
            }
            bracket_depth = depth.max(0);
            continue;
        }
        if first_code_idx.is_none() {
            first_code_idx = Some(idx);
        }
        if let Some(nm) = name.filter(|s| !s.is_empty()) {
            if is_word_match(t, nm) {
                return sym_line.saturating_sub(idx as u64).max(1);
            }
        } else {
            return sym_line.saturating_sub(idx as u64).max(1);
        }
    }
    first_code_idx
        .map(|idx| sym_line.saturating_sub(idx as u64).max(1))
        .unwrap_or(sym_line)
}

/// The numbered snippet for a hit, or `None` when it has no source text.
///
/// A symbol record shows its `code` anchored so its declaration line aligns
/// with `_source.line` (keeping leading attributes/decorators on their true
/// earlier lines). A passage hit shows the window around `match_line`; the
/// passage's first file line is recovered from the same deterministic line
/// match `annotate_search_match_lines` used to stamp `match_line`, so the
/// numbers are the file's.
fn snippet(hit: &Value, terms: &[String]) -> Option<String> {
    let src = hit.get("_source");
    let prose = is_prose_path(hit_path(hit));
    let code = src.and_then(|s| s.get("code")).and_then(Value::as_str);
    let sym_line = positive(src.and_then(|s| s.get("line")));
    let passage = hit.pointer("/fields/_passage/0");
    let passage_text = passage
        .filter(|p| is_source_passage(p.get("field").and_then(Value::as_str)))
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty());
    if let Some(text) = passage_text {
        if let Some(focus) = positive(hit.get("match_line")) {
            let rel = xerj_common::xccode::passage::matched_source_lines(text, 1, terms)
                .map(|m| m.match_line)
                .unwrap_or(1);
            if let Some(origin) = focus.checked_sub(rel - 1).filter(|o| *o > 0) {
                if let Some(s) = numbered_window(text, origin, focus, prose) {
                    return Some(s);
                }
            }
        }
    }
    if let (Some(code), Some(line)) = (code, sym_line) {
        let name = src.and_then(|s| s.get("name")).and_then(Value::as_str);
        let origin = declaration_origin(code, line, name);
        let focus = positive(hit.get("match_line")).unwrap_or(line);
        return numbered_window(code, origin, focus.max(origin), prose)
            .or_else(|| numbered_window(code, origin, origin, prose));
    }
    None
}

/// A short excerpt for a hit with no file path, so a record index still
/// answers with its text.
fn excerpt(hit: &Value) -> Option<String> {
    let text = hit
        .pointer("/fields/_passage/0/text")
        .and_then(Value::as_str)
        .or_else(|| {
            let src = hit.get("_source")?;
            ["title", "body", "text", "content", "message", "description"]
                .iter()
                .find_map(|k| src.get(*k).and_then(Value::as_str))
        })?;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!flat.is_empty()).then(|| clip(&flat, MAX_EXCERPT_CHARS))
}

/// One compact entry for a hit.
pub(crate) fn hit_entry(hit: &Value, terms: &[String]) -> Value {
    let mut out = Map::new();
    let src = hit.get("_source");
    match hit_path(hit) {
        Some(path) => {
            let loc = match hit_line(hit) {
                Some(line) => format!("{path}:{line}"),
                None => path.to_string(),
            };
            out.insert("loc".into(), json!(loc));
        }
        None => {
            let index = hit.get("_index").and_then(Value::as_str).unwrap_or("");
            let id = hit.get("_id").and_then(Value::as_str).unwrap_or("");
            out.insert("id".into(), json!(format!("{index}/{id}")));
        }
    }
    let name = src.and_then(|s| s.get("name")).and_then(Value::as_str);
    let kind = src.and_then(|s| s.get("kind")).and_then(Value::as_str);
    if let (Some(name), Some(kind)) = (name, kind) {
        out.insert("def".into(), json!(format!("{kind} {name}")));
    }
    // Freshness and provenance flags `xerj_def` sets (#3268), and a
    // document's page or cell.
    for key in [
        "reanchored",
        "indexed_line",
        "unindexed",
        "reference",
        "page",
        "cell",
    ] {
        if let Some(v) = hit
            .get(key)
            .or_else(|| src.and_then(|s| s.get(key)))
            .filter(|v| !v.is_null() && *v != &Value::Bool(false))
        {
            out.insert(key.into(), v.clone());
        }
    }
    match snippet(hit, terms) {
        Some(lines) => {
            out.insert("lines".into(), json!(lines));
        }
        None if hit_path(hit).is_none() => {
            if let Some(text) = excerpt(hit) {
                out.insert("text".into(), json!(text));
            }
        }
        None => {}
    }
    Value::Object(out)
}

/// Extra lines of an entry's file: the hit's own `match_lines` and the
/// lines of later hits of the same file, minus the line already shown.
fn push_also(entry: &mut Map<String, Value>, shown: Option<u64>, lines: &[u64]) {
    let mut also: Vec<u64> = entry
        .get("also")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    for &line in lines {
        let near_shown = shown.is_some_and(|s| line + BEFORE >= s && line <= s + AFTER);
        if !near_shown && !also.contains(&line) && also.len() < MAX_ALSO {
            also.push(line);
        }
    }
    if !also.is_empty() {
        entry.insert("also".into(), json!(also));
    }
}

/// One entry per file, in rank order, at most `page` entries. Hits with no
/// file path are kept one per hit.
///
/// A file is `(index, path)`: two indices (two repositories) can hold the
/// same relative path, and those stay separate entries, each naming its
/// `index` so the two `loc`s can be told apart.
/// Formats whose records are rows of a data file, not passages of a text.
const RECORD_FORMATS: &[&str] = &["jsonl", "ndjson", "csv", "tsv", "json", "parquet"];

/// Distinct data files that may lead a page before every text/code hit.
pub(crate) const RECORD_FILES_FIRST: usize = 1;

/// A row of a data file: a record format and no file line to cite.
fn is_record_hit(hit: &Value) -> bool {
    hit.pointer("/_source/ax_format")
        .and_then(Value::as_str)
        .is_some_and(|f| RECORD_FORMATS.contains(&f))
        && hit_line(hit).is_none()
}

/// Keep at most [`RECORD_FILES_FIRST`] data file ahead of the text and
/// code hits; the other data-file rows follow them, in their own order.
///
/// A folder that holds both documents and data dumps (a docs tree with
/// JSONL exports beside it) answered a prose question with a page of rows
/// from the dumps: short records win BM25 on length, and each dump file is
/// its own index with its own statistics, so their raw scores are not
/// comparable to a long Markdown section's. rc.106 rank eval on the
/// corp-brain corpus: in 25 of 39 agents' first results the top hit was a
/// `corp-user-feedback-kibana*` row, and `read-under-write` ranked
/// `demo/playbooks/SCORECARD.md` behind 15 dump files. Nothing is dropped:
/// a page that is only rows keeps its order, and the rows stay on the page
/// when there is room.
pub(crate) fn rows_after_text(hits: &[Value]) -> Vec<Value> {
    if !hits.iter().any(|h| !is_record_hit(h)) {
        return hits.to_vec();
    }
    let mut lead: Vec<Value> = Vec::with_capacity(hits.len());
    let mut late: Vec<Value> = Vec::new();
    let mut files: Vec<&str> = Vec::new();
    for hit in hits {
        if !is_record_hit(hit) {
            lead.push(hit.clone());
            continue;
        }
        let path = hit_path(hit).unwrap_or("");
        if files.contains(&path) || files.len() < RECORD_FILES_FIRST {
            if !files.contains(&path) {
                files.push(path);
            }
            lead.push(hit.clone());
        } else {
            late.push(hit.clone());
        }
    }
    lead.extend(late);
    lead
}

pub(crate) fn collapse_hits(hits: &[Value], terms: &[String], page: usize) -> Vec<Value> {
    let mut entries: Vec<Value> = Vec::new();
    let mut by_path: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    let mut indices_of_path: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for hit in hits {
        let index = hit
            .get("_index")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let own_lines: Vec<u64> = hit
            .get("match_lines")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        match hit_path(hit) {
            Some(path) => {
                let file = (index.clone(), path.to_string());
                if let Some(&at) = by_path.get(&file) {
                    let shown = entries[at]
                        .get("loc")
                        .and_then(Value::as_str)
                        .and_then(|l| l.rsplit_once(':'))
                        .and_then(|(_, n)| n.parse::<u64>().ok());
                    let mut lines: Vec<u64> = hit_line(hit).into_iter().collect();
                    lines.extend(own_lines);
                    if let Some(obj) = entries[at].as_object_mut() {
                        push_also(obj, shown, &lines);
                    }
                    continue;
                }
                if entries.len() >= page {
                    continue;
                }
                by_path.insert(file, entries.len());
                let seen = indices_of_path.entry(path.to_string()).or_default();
                seen.push(index.clone());
                let mut entry = hit_entry(hit, terms);
                let shown = hit_line(hit);
                if let Some(obj) = entry.as_object_mut() {
                    push_also(obj, shown, &own_lines);
                }
                entries.push(entry);
            }
            None => {
                if entries.len() < page {
                    entries.push(hit_entry(hit, terms));
                }
            }
        }
    }
    // Name the index only where a path is shared by several indices.
    for ((index, path), at) in by_path {
        if indices_of_path.get(&path).is_some_and(|v| v.len() > 1) && !index.is_empty() {
            if let Some(obj) = entries[at].as_object_mut() {
                obj.insert("index".into(), json!(index));
            }
        }
    }
    for entry in entries.iter_mut().skip(FULL_SNIPPETS) {
        if let Some(obj) = entry.as_object_mut() {
            cited_line_only(obj);
        }
    }
    entries
}

/// Entries that keep the whole numbered window; later entries keep only
/// their cited line.
///
/// rc.106 rank eval (126 queries, 30 questions): cutting entries 6-10 to the
/// cited line took the average compact reply from 4,311 to 3,137 bytes and
/// lost 1 of 50 truth lines shown; an agent reads the first entries and
/// treats the rest as candidates to open by `loc`.
pub(crate) const FULL_SNIPPETS: usize = 5;

/// Reduce an entry's `lines` to the line its `loc` cites (or the first line
/// when the cited one is not in the window).
fn cited_line_only(entry: &mut Map<String, Value>) {
    let Some(lines) = entry.get("lines").and_then(Value::as_str) else {
        return;
    };
    let cited = entry
        .get("loc")
        .and_then(Value::as_str)
        .and_then(|l| l.rsplit_once(':'))
        .map(|(_, n)| format!("{n}:"));
    let keep = cited
        .as_deref()
        .and_then(|prefix| lines.lines().find(|l| l.starts_with(prefix)))
        .or_else(|| lines.lines().next())
        .unwrap_or("")
        .to_string();
    entry.insert("lines".into(), json!(keep));
}

/// `_xerj.hints` as `{code, reason}` pairs (request bodies and other
/// machine detail dropped), minus the codes in `skip`.
fn compact_hints(xerj: Option<&Value>, skip: &[&str]) -> Vec<Value> {
    xerj.and_then(|x| x.get("hints"))
        .and_then(Value::as_array)
        .map(|hints| {
            hints
                .iter()
                .filter(|h| {
                    !h.get("code")
                        .and_then(Value::as_str)
                        .is_some_and(|c| skip.contains(&c))
                })
                .map(|h| {
                    let mut out = Map::new();
                    for key in ["code", "reason", "command", "cli"] {
                        if let Some(v) = h.get(key).filter(|v| !v.is_null()) {
                            out.insert(key.into(), v.clone());
                        }
                    }
                    Value::Object(out)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// How a compact search was retrieved, for the `search` field.
pub(crate) struct Retrieval<'a> {
    /// `bm25` or `hybrid`.
    pub mode: &'a str,
    /// The node's embedder backend, when known.
    pub embedder: Option<&'a str>,
    /// Hint codes made moot by the retrieval that ran.
    pub skip_hints: &'a [&'a str],
    /// Vector coverage when the semantic leg was left out because the
    /// index's deferred vectors are still being backfilled.
    pub vectors: Option<&'a Value>,
}

/// The top-level folder of a hit's path (`fjall` of `fjall/src/db.rs`),
/// lowercased. `None` for a file at the root.
fn top_folder(hit: &Value) -> Option<String> {
    top_folder_of(hit_path(hit)?)
}

/// The top-level folder of a relative path, lowercased.
fn top_folder_of(path: &str) -> Option<String> {
    let p = path.trim_start_matches("./");
    let (first, rest) = p.split_once('/')?;
    (!rest.is_empty() && !first.is_empty()).then(|| first.to_lowercase())
}

/// The top-level folder of a compact entry's `loc` (`path:line` or `path`).
fn entry_top_folder(entry: &Value) -> Option<String> {
    let loc = entry.get("loc")?.as_str()?;
    let path = match loc.rsplit_once(':') {
        Some((p, n)) if !p.is_empty() && n.parse::<u64>().is_ok() => p,
        _ => loc,
    };
    top_folder_of(path)
}

/// Put the hits under a top-level folder the query names first, keeping
/// order inside each group (a stable partition).
///
/// The BM25 request already scores such a hit up
/// ([`xerj_common::code_query::named_folder_clause`]); this pass applies the
/// same scoping after hybrid fusion, whose semantic leg knows nothing of
/// paths: on the rc.106 ref_code prompts the neural leg put tantivy and
/// usearch files second and third on a prompt about fjall. A folder counts
/// as named when a query word equals it
/// ([`xerj_common::code_query::folder_name_candidates`]: layout words such
/// as `docs` and `src` never do). Nothing moves when no hit or every hit is
/// under a named folder.
pub(crate) fn named_folders_first(hits: &mut Vec<Value>, query: &str) {
    named_first_by(hits, query, top_folder);
}

/// [`named_folders_first`] over the compact entries of a reply (`loc` paths).
///
/// Run after the rg floor fuses its literal files into the page
/// (`floor::fuse`): the floor may promote or interleave a file from another
/// project, and the project the query names must still come first. Order
/// inside each group is the floor's.
pub(crate) fn named_folders_first_entries(value: &mut Value, query: &str) {
    if let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) {
        named_first_by(hits, query, entry_top_folder);
    }
}

/// Extract the file path of a compact entry's `loc` (`path:line` or `path`).
fn entry_path(entry: &Value) -> Option<&str> {
    let loc = entry.get("loc")?.as_str()?;
    Some(match loc.rsplit_once(':') {
        Some((p, n)) if !p.is_empty() && n.parse::<u64>().is_ok() => p,
        _ => loc,
    })
}

/// True when `path` is a high-volume noise-sponge file (raw logs, JSONL
/// scrapes, wordlists/dictionaries, lockfiles, or dissected data dumps) that
/// should not crowd out source code or documentation unless explicitly asked
/// for.
pub(crate) fn path_is_noise_sponge(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    let file = low.rsplit('/').next().unwrap_or(&low);
    low.ends_with(".log")
        || low.ends_with(".jsonl")
        || low.ends_with(".ndjson")
        || low.ends_with(".lock")
        || low.ends_with(".arb")
        || low.ends_with(".min.js")
        || low.ends_with(".min.css")
        || file == "dissections.json"
        || file == "package-lock.json"
        || file == "cargo.lock"
        || file == "yarn.lock"
        || file.contains("english_words")
        || file.contains("wordlist")
        || file.contains("dictionary")
        || (low.ends_with(".json") && (low.contains("grafana") || low.contains("dashboards/")))
        || (file.starts_with("raw.") && low.ends_with(".json"))
}

/// Demote noise-sponge entries behind source and documentation entries unless
/// the query explicitly asks for logs/jsonl/wordlists or names that file.
pub(crate) fn demote_noise_sponges_entries(value: &mut Value, query: &str) {
    let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) else {
        return;
    };
    if hits.len() <= 1 {
        return;
    }
    let q_low = query.to_ascii_lowercase();
    let wants_logs = q_low.contains(".log")
        || q_low.contains(".jsonl")
        || q_low.contains("jsonl")
        || q_low.contains("ndjson")
        || q_low.contains("wordlist")
        || q_low.contains("english_words")
        || q_low.contains("dissections")
        || q_low.contains("cargo.lock");
    if wants_logs {
        return;
    }
    let is_sponge = |h: &Value| {
        let Some(p) = entry_path(h) else {
            return false;
        };
        if !path_is_noise_sponge(p) {
            return false;
        }
        let fname = p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase();
        let stem = fname.split('.').next().unwrap_or(&fname);
        !(stem.len() >= 4 && q_low.contains(stem))
    };
    if !hits.iter().any(is_sponge) || hits.iter().all(is_sponge) {
        return;
    }
    let (sponges, mut keep): (Vec<Value>, Vec<Value>) = hits.drain(..).partition(is_sponge);
    keep.extend(sponges);
    *hits = keep;
}

/// Promote compact entries whose filename or stem matches an explicit query
/// token (>= 4 chars, case-insensitive) ahead of non-matching entries, keeping
/// relative order inside each group.
pub(crate) fn boost_filename_matches_entries(value: &mut Value, query: &str) {
    let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) else {
        return;
    };
    if hits.len() <= 1 {
        return;
    }
    let tokens: Vec<String> = query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .map(|t| t.trim_matches('.').to_ascii_lowercase())
        .filter(|t| t.len() >= 4)
        .collect();
    if tokens.is_empty() {
        return;
    }
    let match_tier = |h: &Value| -> u8 {
        let Some(p) = entry_path(h) else {
            return 0;
        };
        let fname = p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase();
        let stem = fname.rsplit_once('.').map_or(fname.as_str(), |(s, _)| s);
        if tokens.iter().any(|t| t == &fname || t == stem) {
            2
        } else if tokens
            .iter()
            .any(|t| t.len() >= 8 && (stem.starts_with(t.as_str()) || stem.contains(t.as_str())))
        {
            1
        } else {
            0
        }
    };
    if hits.iter().all(|h| match_tier(h) == 0) {
        return;
    }
    let mut exact: Vec<Value> = Vec::new();
    let mut partial: Vec<Value> = Vec::new();
    let mut rest: Vec<Value> = Vec::new();
    for h in hits.drain(..) {
        match match_tier(&h) {
            2 => exact.push(h),
            1 => partial.push(h),
            _ => rest.push(h),
        }
    }
    exact.extend(partial);
    exact.extend(rest);
    *hits = exact;
}

/// Rare code/config identifiers explicitly named in a query (CamelCase with
/// >= 2 humps, snake_case, or SCREAMING_SNAKE >= 7 chars).
fn explicit_rare_identifiers(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in query.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if raw.len() < 7 {
            continue;
        }
        let has_snake = raw.contains('_')
            && raw.chars().any(|c| c.is_ascii_alphabetic())
            && !raw.starts_with('_')
            && !raw.ends_with('_');
        let has_camel = raw
            .as_bytes()
            .windows(2)
            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
            && raw.chars().any(|c| c.is_ascii_lowercase());
        if has_snake || has_camel {
            let low = raw.to_ascii_lowercase();
            if !out.contains(&low) {
                out.push(low);
            }
        }
    }
    out
}

/// Stamp explicit `not_found: true` when a compact reply has no trustworthy
/// evidence — either `hits` is already empty, or the query names explicit rare
/// code/config identifiers and zero returned hits actually contain any of them
/// (preventing semantic/OR-match noise from masquerading as a hit).
pub(crate) fn apply_not_found_abstention(value: &mut Value, query: &str) {
    let ids = explicit_rare_identifiers(query);
    if !ids.is_empty() {
        let any_hit_matches_id = value
            .get("hits")
            .and_then(Value::as_array)
            .is_some_and(|hits| {
                hits.iter().any(|h| {
                    let fields = [
                        h.get("loc").and_then(Value::as_str).unwrap_or(""),
                        h.get("def").and_then(Value::as_str).unwrap_or(""),
                        h.get("lines").and_then(Value::as_str).unwrap_or(""),
                        h.get("text").and_then(Value::as_str).unwrap_or(""),
                    ];
                    let joined = fields.join("\n").to_ascii_lowercase();
                    ids.iter().any(|id| joined.contains(id.as_str()))
                })
            });
        if !any_hit_matches_id {
            if let Some(obj) = value.as_object_mut() {
                obj.insert("hits".into(), json!([]));
                obj.remove("more");
                obj.insert("not_found".into(), json!(true));
                obj.insert(
                    "reason".into(),
                    json!(format!(
                        "none of the requested identifier(s) ({}) matched any indexed document",
                        ids.join(", ")
                    )),
                );
            }
            return;
        }
    }
    let is_empty = value
        .get("hits")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if is_empty {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("not_found".into(), json!(true));
            obj.entry("reason")
                .or_insert_with(|| json!("no matching documents found for query"));
        }
    }
}

fn named_first_by(hits: &mut Vec<Value>, query: &str, folder: fn(&Value) -> Option<String>) {
    // A one-word query is a lookup; its ranking stays the engine's.
    if query.split_whitespace().nth(1).is_none() {
        return;
    }
    let candidates = xerj_common::code_query::folder_name_candidates(query);
    if candidates.is_empty() {
        return;
    }
    let inside = |h: &Value| folder(h).is_some_and(|f| candidates.contains(&f));
    if hits.iter().all(inside) || !hits.iter().any(inside) {
        return;
    }
    let (mut named, rest): (Vec<Value>, Vec<Value>) = hits.drain(..).partition(inside);
    named.extend(rest);
    *hits = named;
}

/// The compact form of an engine search response: `{search, total, hits,
/// hints?, _token_budget?}`. Keys outside `hits` / `_xerj` / shard
/// statistics are carried over unchanged.
pub(crate) fn compact_search(resp: &Value, query: &str, page: usize, how: &Retrieval) -> Value {
    let terms = xerj_common::xccode::passage::match_query_terms(query);
    let hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Map::new();
    // A deferred-vector index still backfilling: say how much of the
    // semantic leg existed. With no vector at all it served nothing, so the
    // reply was BM25 alone and says so.
    let vectors = resp
        .pointer("/_xerj/retrieval/vectors")
        .or(how.vectors)
        .filter(|v| v.is_object());
    let pct = vectors
        .and_then(|v| v.get("coverage_pct"))
        .and_then(Value::as_f64);
    let mode = match pct {
        Some(p) if p <= 0.0 && how.mode == "hybrid" => "bm25",
        _ => how.mode,
    };
    let mut search = mode.to_string();
    if let Some(e) = how.embedder {
        search.push_str(&format!(", embedder {e}"));
    }
    if let Some(p) = pct {
        search.push_str(&format!(", vectors {p}% backfilled"));
    }
    out.insert("search".into(), json!(search));
    if let Some(v) = vectors {
        out.insert("vectors".into(), v.clone());
    }
    if let Some(total) = resp
        .pointer("/hits/total/value")
        .or_else(|| resp.pointer("/hits/total"))
        .filter(|v| v.is_u64())
    {
        out.insert("total".into(), total.clone());
    }
    if resp.get("timed_out") == Some(&Value::Bool(true)) {
        out.insert("timed_out".into(), json!(true));
    }
    let mut hits = rows_after_text(&hits);
    named_folders_first(&mut hits, query);
    out.insert("hits".into(), json!(collapse_hits(&hits, &terms, page)));
    // A hybrid reply whose semantic leg failed (a 429 under load, a model
    // error) is BM25 only; say so instead of dropping it with `retrieval`.
    if let Some(failed) = resp
        .pointer("/_xerj/retrieval/semantic_failed")
        .filter(|v| !v.is_null())
    {
        out.insert("semantic_failed".into(), failed.clone());
    }
    let hints = compact_hints(resp.get("_xerj"), how.skip_hints);
    if !hints.is_empty() {
        out.insert("hints".into(), json!(hints));
    }
    if let Some(x) = resp.get("_xerj").and_then(Value::as_object) {
        for (k, v) in x {
            if !matches!(k.as_str(), "hints" | "embed_mode" | "retrieval") {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(obj) = resp.as_object() {
        for (k, v) in obj {
            if !matches!(
                k.as_str(),
                "hits" | "_xerj" | "took" | "timed_out" | "_shards" | "_savings" | "max_score"
            ) {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// Serialise a compact reply inside `max_tokens`: entries that do not fit
/// move, last first, to `more` as bare locators; the hard word cut is the
/// last resort.
pub(crate) fn budget_compact(mut value: Value, max_tokens: usize) -> String {
    let fits = |v: &Value| token_budget::count_tokens(&v.to_string()) <= max_tokens;
    if fits(&value) {
        return value.to_string();
    }
    let mut more: Vec<Value> = Vec::new();
    loop {
        let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) else {
            break;
        };
        let Some(last) = hits.pop() else {
            break;
        };
        let locator = last
            .get("loc")
            .or_else(|| last.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        more.insert(0, locator);
        if let Some(obj) = value.as_object_mut() {
            obj.insert("more".into(), json!(more));
        }
        if fits(&value) {
            return value.to_string();
        }
    }
    token_budget::truncate_to_budget(&value.to_string(), max_tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(q: &str) -> Vec<String> {
        xerj_common::xccode::passage::match_query_terms(q)
    }

    #[test]
    fn entries_after_the_first_five_keep_only_the_cited_line() {
        let hits: Vec<Value> = (0..7)
            .map(|i| {
                json!({
                    "_index": "ax-docs",
                    "_id": format!("f{i}"),
                    "match_line": 11,
                    "_source": {"ax_path": format!("src/f{i}.rs"), "start_line": 10},
                    "fields": {"_passage": [{"field": "body", "ordinal": 9, "text": "fn a() {\n    let budget = 1;\n    b();\n}\n"}]}
                })
            })
            .collect();
        let out = collapse_hits(&hits, &terms("budget"), 10);
        assert_eq!(out.len(), 7);
        let full = out[0]["lines"].as_str().unwrap();
        assert!(full.lines().count() > 1, "{full:?}");
        let cited = full.lines().find(|l| l.starts_with("11:")).unwrap();
        for (i, e) in out.iter().enumerate() {
            let lines = e["lines"].as_str().unwrap();
            if i < FULL_SNIPPETS {
                assert_eq!(lines, full, "{i}");
            } else {
                assert_eq!(lines, cited, "{i}");
            }
        }
    }

    #[test]
    fn data_rows_beyond_the_first_file_follow_the_text_hits() {
        let row = |p: &str| json!({"_index": "corp-dump", "_id": p, "_source": {"ax_path": p, "ax_format": "jsonl"}});
        let doc = |p: &str| json!({"_index": "corp-docs", "_id": p, "_source": {"ax_path": p, "ax_format": "txt-prose", "start_line": 5}});
        let hits = vec![
            row("a.jsonl"),
            row("a.jsonl"),
            row("b.jsonl"),
            row("c.jsonl"),
            row("d.jsonl"),
            doc("SCORECARD.md"),
            row("b.jsonl"),
            doc("README.md"),
        ];
        let order: Vec<String> = rows_after_text(&hits)
            .iter()
            .map(|h| h["_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            order,
            [
                "a.jsonl",
                "a.jsonl",
                "SCORECARD.md",
                "README.md",
                "b.jsonl",
                "c.jsonl",
                "d.jsonl",
                "b.jsonl"
            ]
        );
        // Only rows: unchanged.
        let rows = vec![row("x.jsonl"), row("y.jsonl"), row("z.jsonl")];
        assert_eq!(rows_after_text(&rows), rows);
        // A JSON record with a file line is a passage, not a row.
        let anchored = json!({"_source": {"ax_path": "c.json", "ax_format": "json", "line": 3}});
        assert!(!is_record_hit(&anchored));
    }

    #[test]
    fn a_passage_hit_becomes_path_line_and_a_numbered_window() {
        // Passage starts at file line 48; the match is on its third line.
        let hit = json!({
            "_index": "ax-docs", "_id": "a", "_score": 3.0,
            "_source": {"ax_path": "src/mod.rs", "ax_file": "axf2-x", "ax_locator": "code", "start_line": 1},
            "fields": {"_passage": [{"field": "body", "ordinal": 47, "start_offset": 9, "end_offset": 90,
                "text": "    /// one\n    /// two\n    /// Reciprocal Rank Fusion constant\n    pub const RRF_K: u64 = 60;\n\n"}]},
            "match_line": 50, "match_lines": [50]
        });
        let e = hit_entry(&hit, &terms("reciprocal rank fusion constant"));
        assert_eq!(e["loc"], "src/mod.rs:50");
        assert_eq!(
            e["lines"],
            "49: /// two\n50: /// Reciprocal Rank Fusion constant\n51: pub const RRF_K: u64 = 60;"
        );
        assert!(e.get("_id").is_none() && e.get("ax_file").is_none());
    }

    #[test]
    fn the_owning_declaration_joins_the_window() {
        let text = "fn parse_hybrid(p: &Value) {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let fusion = rrf;\n    x\n}\n";
        // Match on line 5 (`fusion`) of a passage starting at file line 100.
        assert_eq!(
            numbered_window(text, 100, 104, false).unwrap(),
            "100: fn parse_hybrid(p: &Value) {\n103:     let c = 3;\n104:     let fusion = rrf;\n105:     x\n106: }"
        );
        // A match in a doc comment belongs to the item under the comment.
        let doc = "fn other() {}\n\n/// Ranking penalty.\n///\n/// Demoted paths keep half.\n/// more\n/// more\n/// more\npub fn penalize(h: &mut [Value]) {\n";
        let out = numbered_window(doc, 1, 3, false).unwrap();
        assert!(
            out.ends_with("9: pub fn penalize(h: &mut [Value]) {"),
            "{out}"
        );
        assert!(!out.contains("fn other"), "{out}");
        // Markdown: the heading above, `#` is not a comment.
        let md = "## Auto-start\n\nOne.\nTwo.\nThree.\nSet XERJ_NO_AUTOSTART=1 to turn it off.\n";
        assert!(numbered_window(md, 40, 45, true)
            .unwrap()
            .starts_with("40: ## Auto-start"));
        assert!(!is_declaration("let fusion = rrf;", false));
        assert!(is_declaration("pub(crate) async fn run(", false));
        assert!(is_declaration("pub const RRF_K: f64 = 60.0;", false));
    }

    #[test]
    fn a_symbol_hit_names_its_definition() {
        let hit = json!({
            "_source": {"ax_path": "src/b.rs", "name": "RRF_K", "kind": "const", "line": 54,
                         "code": "pub const RRF_K: u64 = 60;"},
            "fields": {"_passage": [{"field": "code", "ordinal": 0, "text": "pub const RRF_K: u64 = 60;"}]},
            "match_line": 54
        });
        let e = hit_entry(&hit, &terms("RRF_K"));
        assert_eq!(e["loc"], "src/b.rs:54");
        assert_eq!(e["def"], "const RRF_K");
        assert_eq!(e["lines"], "54: pub const RRF_K: u64 = 60;");
    }

    #[test]
    fn one_entry_per_file_and_later_lines_go_to_also() {
        let a = json!({"_source": {"ax_path": "a.rs", "line": 10, "name": "x", "kind": "fn", "code": "fn x() {}"}});
        let b = json!({"_source": {"ax_path": "b.rs", "line": 3}});
        let a2 = json!({"_source": {"ax_path": "a.rs", "line": 90}});
        let out = collapse_hits(&[a, b, a2], &[], 10);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["loc"], "a.rs:10");
        assert_eq!(out[0]["also"], json!([90]));
        assert_eq!(out[1]["loc"], "b.rs:3");
        // `page` counts files, not hits.
        assert_eq!(collapse_hits(&[out[0].clone()], &[], 0).len(), 0);
    }

    #[test]
    fn the_same_path_in_two_indices_stays_two_entries() {
        let a = json!({"_index": "repo-0", "_source": {"ax_path": "shared.txt", "line": 1}});
        let b = json!({"_index": "repo-1", "_source": {"ax_path": "shared.txt", "line": 1}});
        let a2 = json!({"_index": "repo-0", "_source": {"ax_path": "shared.txt", "line": 30}});
        let out = collapse_hits(&[a, b, a2], &[], 10);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["index"], "repo-0");
        assert_eq!(out[0]["also"], json!([30]));
        assert_eq!(out[1]["index"], "repo-1");
        // One index: no `index` field.
        let c = json!({"_index": "ax", "_source": {"ax_path": "x.rs", "line": 1}});
        assert!(collapse_hits(&[c], &[], 10)[0].get("index").is_none());
    }

    #[test]
    fn a_record_without_a_path_keeps_an_id_and_an_excerpt() {
        let hit = json!({"_index": "kb", "_id": "7", "_source": {"title": "VPN drops every hour"}});
        let e = hit_entry(&hit, &[]);
        assert_eq!(e["id"], "kb/7");
        assert_eq!(e["text"], "VPN drops every hour");
    }

    #[test]
    fn a_failed_semantic_leg_is_reported_in_the_compact_reply() {
        let resp = json!({
            "hits": {"total": {"value": 1}, "hits": []},
            "_xerj": {"retrieval": {"mode": "hybrid", "semantic_failed": ["body: HTTP 429"]}}
        });
        let how = Retrieval {
            mode: "hybrid",
            embedder: Some("neural"),
            skip_hints: &[],
            vectors: None,
        };
        let out = compact_search(&resp, "q", 10, &how);
        assert_eq!(out["semantic_failed"], json!(["body: HTTP 429"]));
        let ok = json!({"hits": {"hits": []}, "_xerj": {"retrieval": {"mode": "hybrid"}}});
        assert!(compact_search(&ok, "q", 10, &how)
            .get("semantic_failed")
            .is_none());
    }

    #[test]
    fn hits_under_a_named_top_folder_come_first_in_order() {
        let hit = |p: &str| json!({"_index": "i", "_source": {"ax_path": p}});
        let paths = |h: &[Value]| -> Vec<String> {
            h.iter()
                .map(|x| x["_source"]["ax_path"].as_str().unwrap().to_string())
                .collect()
        };
        let page = vec![
            hit("tantivy/src/directory/ram_directory.rs"),
            hit("fjall/src/db.rs"),
            hit("redb/src/db.rs"),
            hit("fjall/src/keyspace/mod.rs"),
            hit("README.md"),
        ];
        let mut hits = page.clone();
        named_folders_first(
            &mut hits,
            "the write backpressure of the peer project fjall (checkout under fjall/)",
        );
        assert_eq!(
            paths(&hits),
            [
                "fjall/src/db.rs",
                "fjall/src/keyspace/mod.rs",
                "tantivy/src/directory/ram_directory.rs",
                "redb/src/db.rs",
                "README.md"
            ]
        );
        // A layout word is not a project name, and an unnamed page is unchanged.
        let docs = vec![hit("engine/src/a.rs"), hit("docs/guide.md")];
        let mut same = docs.clone();
        named_folders_first(&mut same, "what do the docs say about a");
        assert_eq!(same, docs);
        let mut same = page.clone();
        named_folders_first(&mut same, "write backpressure");
        assert_eq!(same, page);
    }

    #[test]
    fn compact_entries_under_a_named_folder_stay_first_after_floor_fusion() {
        // The rg floor promoted a tantivy file to the top; the prompt names fjall.
        let mut value = json!({"hits": [
            {"loc": "tantivy/src/indexer/mod.rs:12"},
            {"loc": "fjall/src/db.rs:40"},
            {"loc": "fjall/README.md"},
            {"loc": "Cargo.toml:3"}
        ]});
        named_folders_first_entries(&mut value, "backpressure in fjall keyspaces");
        let locs: Vec<&str> = value["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["loc"].as_str().unwrap())
            .collect();
        assert_eq!(
            locs,
            [
                "fjall/src/db.rs:40",
                "fjall/README.md",
                "tantivy/src/indexer/mod.rs:12",
                "Cargo.toml:3"
            ]
        );
    }

    #[test]
    fn a_backfilling_index_reports_its_vector_coverage() {
        let how = Retrieval {
            mode: "hybrid",
            embedder: Some("neural"),
            skip_hints: &[],
            vectors: None,
        };
        let partial = json!({"hits": {"hits": []}, "_xerj": {"retrieval": {"mode": "hybrid",
            "vectors": {"coverage_pct": 63.4, "docs_with_vectors": 634, "semantic_docs": 1000}}}});
        let out = compact_search(&partial, "q", 10, &how);
        assert_eq!(
            out["search"],
            "hybrid, embedder neural, vectors 63.4% backfilled"
        );
        assert_eq!(out["vectors"]["docs_with_vectors"], 634);
        // No vector yet: the semantic leg served nothing, so this was BM25.
        let none = json!({"hits": {"hits": []}, "_xerj": {"retrieval": {"mode": "hybrid",
            "vectors": {"coverage_pct": 0.0, "docs_with_vectors": 0, "semantic_docs": 1000}}}});
        assert_eq!(
            compact_search(&none, "q", 10, &how)["search"],
            "bm25, embedder neural, vectors 0% backfilled"
        );
        let full = json!({"hits": {"hits": []}, "_xerj": {"retrieval": {"mode": "hybrid"}}});
        let out = compact_search(&full, "q", 10, &how);
        assert_eq!(out["search"], "hybrid, embedder neural");
        assert!(out.get("vectors").is_none());
    }

    #[test]
    fn compact_search_drops_engine_bookkeeping_and_keeps_hints() {
        let resp = json!({
            "took": 3, "timed_out": false, "_shards": {"total": 1},
            "hits": {"total": {"value": 2, "relation": "eq"}, "max_score": 1.0, "hits": [
                {"_index": "i", "_id": "1", "_score": 1.0, "_source": {"ax_path": "a.rs", "line": 2}}
            ]},
            "_xerj": {"embed_mode": "neural", "hints": [
                {"code": "index_stale", "reason": "re-run autoindex", "try": {"body": {}}},
                {"code": "lexical_on_semantic_text", "reason": "long"}
            ]}
        });
        let how = Retrieval {
            mode: "hybrid",
            embedder: Some("neural"),
            skip_hints: &["lexical_on_semantic_text"],
            vectors: None,
        };
        let out = compact_search(&resp, "q", 10, &how);
        assert_eq!(out["search"], "hybrid, embedder neural");
        assert_eq!(out["total"], 2);
        assert_eq!(out["hits"][0]["loc"], "a.rs:2");
        assert_eq!(
            out["hints"],
            json!([{"code": "index_stale", "reason": "re-run autoindex"}])
        );
        for gone in ["took", "_shards", "timed_out", "_xerj", "max_score"] {
            assert!(out.get(gone).is_none(), "{gone}");
        }
    }

    #[test]
    fn the_budget_moves_tail_entries_to_locators() {
        let hits: Vec<Value> = (0..30)
            .map(|i| json!({"loc": format!("f{i}.rs:1"), "lines": "1: word ".repeat(20)}))
            .collect();
        let out = budget_compact(json!({"search": "bm25", "hits": hits}), 200);
        assert!(token_budget::count_tokens(&out) <= 200, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["more"].as_array().is_some_and(|m| !m.is_empty()));
        assert_eq!(v["hits"][0]["loc"], "f0.rs:1");
    }

    #[test]
    fn verbose_must_be_a_boolean() {
        assert_eq!(opt_verbose(&json!({})), Ok(false));
        assert_eq!(opt_verbose(&json!({"verbose": true})), Ok(true));
        assert!(opt_verbose(&json!({"verbose": "yes"})).is_err());
    }

    #[test]
    fn attribute_and_decorator_declarations_keep_true_line_numbers() {
        let rust_hit = json!({
            "_source": {
                "ax_path": "src/cache.rs",
                "name": "ResponseCacheConfig",
                "kind": "struct",
                "line": 6,
                "code": "#[derive(Debug, Clone)]\n#[allow(dead_code)]\npub struct ResponseCacheConfig {\n    pub cap: usize,\n}"
            }
        });
        let s = snippet(&rust_hit, &[]).expect("rust snippet");
        assert_eq!(
            declaration_origin(
                rust_hit["_source"]["code"].as_str().unwrap(),
                6,
                Some("ResponseCacheConfig")
            ),
            4
        );
        assert!(s.contains("5: #[allow(dead_code)]"), "{s}");
        assert!(s.contains("6: pub struct ResponseCacheConfig {"), "{s}");

        let py_hit = json!({
            "_source": {
                "ax_path": "src/limiter.py",
                "name": "refill_bucket",
                "kind": "function",
                "line": 9,
                "code": "@trace_call\ndef refill_bucket(tokens: float) -> float:\n    return tokens"
            }
        });
        let p = snippet(&py_hit, &[]).expect("python snippet");
        assert!(p.contains("8: @trace_call"), "{p}");
        assert!(p.contains("9: def refill_bucket"), "{p}");
    }
}
