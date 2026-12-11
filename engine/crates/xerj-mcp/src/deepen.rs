//! Answer-ready lines for the first files of a compact `xerj_search` reply.
//!
//! The compact reply gave every file one six-line window around its single
//! best-scoring line. On the rc.106 rank eval the truth file was in the
//! first three files for 81 of 126 queries, and a truth line was on screen
//! for 38 to 55: the agent was pointed at the right file and then had to
//! Grep and Read it anyway. Each of those calls replays the conversation.
//!
//! For the first file entries this reads the indexed text of those files
//! (one `_search` per file, concurrently, sections ranked by the query) and
//! replaces `lines` with the lines [`xerj_common::answer_lines`] picks: for
//! code (first [`TIERS`]`.len()` entries), the declaration and the best
//! matching lines of the definitions that contain the query's terms; for
//! prose (first [`PROSE_BUDGETS`]`.len()` entries), the paragraphs and items
//! that answer under their heading trail, within a byte budget per entry.
//! When a long prose file was read in part and a picked line's heading was
//! not among the sections read, one more read per such file fetches the
//! sections above it. `loc` is unchanged. Any failure leaves the entry
//! exactly as it was.

use serde_json::{json, Value};
use xerj_common::answer_lines::{self, FileLines, Symbol, PROSE_BUDGETS, TIERS};

use crate::Ctx;

/// Longest line kept, in characters (the compact reply's own limit).
const MAX_LINE_CHARS: usize = 160;
/// Most documents read for the deepened files. Sections are ranked by the
/// query, so 48 covers the best matching sections across the deepened files
/// without transferring 1.2–1.6 MB of unrelated changelog sections.
const MAX_DOCS: usize = 48;
/// Lines above a picked line read to find its heading in a long file, and
/// the most sections that read returns (sections overlap, about 22 new lines
/// each on CHANGELOG.md: 60 cover about 1,300 lines).
const TRAIL_REACH: u32 = 1000;
const TRAIL_DOCS: usize = 60;
/// Picked lines per file whose heading is looked for, and files.
const TRAIL_LINES: usize = 4;
const TRAIL_FILES: usize = 4;

/// `path` of a compact entry's `loc` (`path:line` or `path`).
#[cfg(test)]
fn loc_path(entry: &Value) -> Option<&str> {
    loc_parts(entry).map(|(path, _)| path)
}

/// `(path, line)` of a compact entry's `loc`; `line` is `None` for `path`.
fn loc_parts(entry: &Value) -> Option<(&str, Option<u32>)> {
    let loc = entry.get("loc")?.as_str()?;
    match loc.rsplit_once(':') {
        Some((path, line)) if !path.is_empty() => match line.parse::<u32>() {
            Ok(n) => Some((path, Some(n))),
            Err(_) => Some((loc, None)),
        },
        _ => Some((loc, None)),
    }
}

/// Is this stored document a source-code document (`code`, or a section
/// `code@<start_line>` of a long file, rc.106)?
fn is_code_doc(source: &Value) -> bool {
    source
        .get("ax_locator")
        .and_then(Value::as_str)
        .is_some_and(|l| l == "code" || l.starts_with("code@"))
}

/// Does a code document hold `line`? A long source file is indexed as
/// sections of about 500 lines; the entry's cited line picks the section
/// whose definitions are read. With no cited line, the first section. A
/// document without a stored span (an older index) holds every line.
fn code_doc_holds(source: &Value, line: Option<u32>) -> bool {
    let num = |key: &str| source.get(key).and_then(Value::as_u64);
    match line {
        Some(l) => match (num("start_line"), num("end_line")) {
            (Some(lo), Some(hi)) => (lo..=hi).contains(&u64::from(l)),
            _ => true,
        },
        None => source.get("ax_locator").and_then(Value::as_str) == Some("code"),
    }
}

fn symbols_of(source: &Value) -> Vec<Symbol> {
    let line = |s: &Value, key: &str| {
        s.get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    source
        .get("symbols")
        .and_then(Value::as_array)
        .map(|symbols| {
            symbols
                .iter()
                .filter_map(|s| {
                    let start = line(s, "start_line").or_else(|| line(s, "line"))?;
                    Some(Symbol {
                        name: s.get("name")?.as_str()?.to_string(),
                        kind: s
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        start,
                        end: line(s, "end_line").unwrap_or(start).max(start),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Does a stored document belong to `path`?
fn doc_is(source: &Value, path: &str) -> bool {
    source.get("ax_path").and_then(Value::as_str) == Some(path)
        || source
            .get("ax_paths")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|p| p.as_str() == Some(path)))
}

/// The documents of file `p`.
fn on_path(p: &str) -> Value {
    json!({"bool": {"should": [
        {"term": {"ax_path": p}},
        {"term": {"ax_paths": p}}
    ], "minimum_should_match": 1}})
}

fn code_locator() -> Value {
    json!([
        {"term": {"ax_locator": "code"}},
        {"prefix": {"ax_locator": "code@"}}
    ])
}

/// The clauses that select one reply entry's documents: every prose section
/// (and any other non-code record) of the file, and, for the first
/// [`TIERS`] entries of a source file, only the code document (or, for a
/// long file indexed as sections, the one section) that holds the entry's
/// line. Without that, a long file could be hundreds of sections and
/// megabytes.
fn entry_clauses(p: &str, line: Option<u32>, code: bool) -> Vec<Value> {
    let mut out = vec![json!({"bool": {
        "filter": [on_path(p)],
        "must_not": code_locator()
    }})];
    if code {
        match line {
            Some(l) => {
                out.push(json!({"bool": {"filter": [
                    on_path(p),
                    {"bool": {"should": code_locator(), "minimum_should_match": 1}},
                    {"range": {"start_line": {"lte": l}}},
                    {"range": {"end_line": {"gte": l}}}
                ]}}));
                // An older index stored no span on the code document.
                out.push(json!({"bool": {
                    "filter": [on_path(p), {"term": {"ax_locator": "code"}}],
                    "must_not": [{"exists": {"field": "end_line"}}]
                }}));
            }
            None => out.push(json!({"bool": {"filter": [
                on_path(p),
                {"term": {"ax_locator": "code"}}
            ]}})),
        }
    }
    out
}

/// The one request that reads the indexed text of the reply's first
/// entries, `(path, cited line, read code)` each.
///
/// The documents are ranked by the query (a `should` beside the filters),
/// so when the files hold more than [`MAX_DOCS`] documents, a changelog
/// among them, the cap drops sections that match nothing rather than an
/// arbitrary set. One request, not one per file: on the rank-eval node
/// each `_search` over the `corp-*` pattern costs about 0.4 s whatever its
/// size, and ten concurrent ones took 3 s.
pub(crate) fn text_request(entries: &[(&str, Option<u32>, bool)], query: &str) -> Value {
    let clauses: Vec<Value> = entries
        .iter()
        .flat_map(|&(p, line, code)| entry_clauses(p, line, code))
        .collect();
    json!({
        "size": MAX_DOCS,
        "query": {"bool": {
            "filter": [
                {"bool": {"should": clauses, "minimum_should_match": 1}},
                {"exists": {"field": "body"}}
            ],
            "should": [{"match": {"body": {"query": query}}}]
        }},
        "_source": ["ax_path", "ax_paths", "ax_locator", "body", "symbols", "start_line", "end_line"]
    })
}

/// The request that reads the sections above the picked lines of prose
/// files that were read in part, `(path, lines)` each, so the headings those
/// lines sit under are known.
pub(crate) fn trail_request(wanted: &[(String, Vec<u32>)]) -> Value {
    let clauses: Vec<Value> = wanted
        .iter()
        .flat_map(|(path, lines)| {
            lines.iter().map(move |&l| {
                json!({"bool": {"filter": [
                    on_path(path),
                    {"range": {"start_line": {
                        "gte": l.saturating_sub(TRAIL_REACH),
                        "lte": l
                    }}}
                ]}})
            })
        })
        .collect();
    json!({
        "size": TRAIL_DOCS * wanted.len().max(1),
        "query": {"bool": {
            "filter": [
                {"exists": {"field": "body"}},
                {"bool": {"should": clauses, "minimum_should_match": 1}}
            ],
            "must_not": code_locator()
        }},
        "sort": [{"start_line": {"order": "desc"}}],
        "_source": ["ax_path", "ax_paths", "ax_locator", "body", "start_line", "end_line"]
    })
}

/// What one reply entry's file is, from the documents read for it.
enum Text {
    /// Source code: its text and its definitions.
    Code(FileLines, Vec<Symbol>),
    /// Prose sections with line numbers.
    Prose(FileLines),
    /// Anything else with a body (no line numbers on its sections).
    Other(FileLines),
}

/// The file of entry `(path, line, index)` from `docs`, or `None` when no
/// document of it has a body.
fn text_of(
    docs: &[Value],
    path: &str,
    line: Option<u32>,
    index: Option<&str>,
) -> Option<(Text, u32)> {
    let mut file = FileLines::default();
    let mut symbols: Vec<Symbol> = Vec::new();
    let (mut code, mut numbered, mut unnumbered) = (false, false, false);
    let mut max_end_line: u32 = 0;
    for doc in docs {
        let Some(source) = doc.get("_source") else {
            continue;
        };
        if !doc_is(source, path) {
            continue;
        }
        if index.is_some_and(|i| doc.get("_index").and_then(Value::as_str) != Some(i)) {
            continue;
        }
        if let Some(el) = source
            .get("end_line")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
        {
            max_end_line = max_end_line.max(el);
        }
        let is_code = is_code_doc(source);
        if is_code && !code_doc_holds(source, line) {
            continue;
        }
        let Some(body) = source.get("body").and_then(Value::as_str) else {
            continue;
        };
        let start = source
            .get("start_line")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let doc_lines = body.lines().count() as u32;
        if doc_lines > 0 {
            let inferred_end = start
                .unwrap_or(1)
                .saturating_add(doc_lines)
                .saturating_sub(1);
            max_end_line = max_end_line.max(inferred_end);
        }
        code |= is_code;
        if !is_code {
            if start.is_some() {
                numbered = true;
            } else {
                unnumbered = true;
            }
        }
        file.add(start.unwrap_or(1), body);
        // A section lists only its own definitions; a whole file or a
        // prose window repeats the file's. Keep each span once.
        for symbol in symbols_of(source) {
            if !symbols
                .iter()
                .any(|s| s.start == symbol.start && s.name == symbol.name)
            {
                symbols.push(symbol);
            }
        }
    }
    if file.is_empty() {
        None
    } else if code {
        Some((Text::Code(file, symbols), max_end_line))
    } else if numbered && !unnumbered {
        Some((Text::Prose(file), max_end_line))
    } else {
        Some((Text::Other(file), max_end_line))
    }
}

/// `(path, cited line, index)` of the first entries that carry a `loc`.
fn entries(hits: &[Value]) -> Vec<(String, Option<u32>, Option<String>)> {
    hits.iter()
        .filter_map(|entry| {
            let (path, line) = loc_parts(entry)?;
            let index = entry
                .get("index")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some((path.to_string(), line, index))
        })
        .take(PROSE_BUDGETS.len())
        .collect()
}

/// For each prose entry whose picked lines sit under a heading that was not
/// read (a long file read in part), the path and those lines.
pub(crate) fn trails_wanted(
    hits: &[Value],
    docs: &[Value],
    query: &str,
) -> Vec<(String, Vec<u32>)> {
    let terms = answer_lines::query_terms(query);
    let mut out = Vec::new();
    if terms.is_empty() {
        return out;
    }
    for (k, (path, line, index)) in entries(hits).into_iter().enumerate() {
        let Some((Text::Prose(file), _)) = text_of(docs, &path, line, index.as_deref()) else {
            continue;
        };
        let shown = answer_lines::pick_prose(&file, &terms, PROSE_BUDGETS[k], MAX_LINE_CHARS);
        let mut lines: Vec<u32> = Vec::new();
        for l in shown {
            if !answer_lines::section_known(&file, l)
                && !lines.iter().any(|&x| x <= l && l - x < TRAIL_REACH / 2)
            {
                lines.push(l);
            }
        }
        lines.truncate(TRAIL_LINES);
        if !lines.is_empty() {
            out.push((path, lines));
        }
    }
    out
}

/// Rewrite the first entries of `hits` from the documents in `docs`.
/// Returns how many entries changed.
pub(crate) fn apply(hits: &mut [Value], docs: &[Value], query: &str) -> usize {
    let terms = answer_lines::query_terms(query);
    if terms.is_empty() {
        return 0;
    }
    let mut changed = 0;
    let mut k = 0;
    for entry in hits.iter_mut() {
        if k >= PROSE_BUDGETS.len() {
            break;
        }
        let Some((path, line)) = loc_parts(entry).map(|(p, l)| (p.to_string(), l)) else {
            continue;
        };
        let rank = k;
        k += 1;
        let index = entry
            .get("index")
            .and_then(Value::as_str)
            .map(str::to_string);
        let (lines, total_lines) = match text_of(docs, &path, line, index.as_deref()) {
            Some((Text::Prose(file), total)) => {
                let shown =
                    answer_lines::pick_prose(&file, &terms, PROSE_BUDGETS[rank], MAX_LINE_CHARS);
                (
                    (!shown.is_empty())
                        .then(|| answer_lines::render_prose(&file, &shown, MAX_LINE_CHARS)),
                    total,
                )
            }
            Some((Text::Code(file, symbols), total)) if rank < TIERS.len() => {
                let shown = answer_lines::pick(&file, &symbols, &terms, &TIERS[rank]);
                (
                    (!shown.is_empty())
                        .then(|| answer_lines::render(&file, &shown, MAX_LINE_CHARS)),
                    total,
                )
            }
            Some((Text::Other(file), total)) if rank < TIERS.len() => {
                let shown = answer_lines::pick(&file, &[], &terms, &TIERS[rank]);
                (
                    (!shown.is_empty())
                        .then(|| answer_lines::render(&file, &shown, MAX_LINE_CHARS)),
                    total,
                )
            }
            _ => (None, 0),
        };
        let Some(lines) = lines else {
            continue;
        };
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("lines".into(), json!(lines));
            if total_lines > 0 {
                obj.insert("total_lines".into(), json!(total_lines));
            }
            // The lines `also` pointed at are on screen now.
            obj.remove("also");
            changed += 1;
        }
    }
    changed
}

/// The `hits` of one `_search` answer (empty on a failure).
async fn read(ctx: &Ctx, index: &str, body: &Value) -> Vec<Value> {
    crate::hybrid::post_json(
        ctx,
        &format!("/{index}/_search?ignore_unavailable=true"),
        body,
    )
    .await
    .ok()
    .and_then(|resp| {
        resp.pointer("/hits/hits")
            .and_then(Value::as_array)
            .cloned()
    })
    .unwrap_or_default()
}

/// Deepen the first file entries of a compact reply in place.
pub(crate) async fn run(ctx: &Ctx, value: &mut Value, query: &str, index: &str) {
    let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) else {
        return;
    };
    let wanted = entries(hits);
    if wanted.is_empty() {
        return;
    }
    let refs: Vec<(&str, Option<u32>, bool)> = wanted
        .iter()
        .enumerate()
        .map(|(k, (path, line, _))| (path.as_str(), *line, k < TIERS.len()))
        .collect();
    let target_index: String = {
        let mut idxs: Vec<&str> = wanted
            .iter()
            .filter_map(|(_, _, idx)| idx.as_deref())
            .collect();
        idxs.sort_unstable();
        idxs.dedup();
        if idxs.is_empty() || wanted.iter().any(|(_, _, idx)| idx.is_none()) {
            index.to_string()
        } else {
            idxs.join(",")
        }
    };
    let t = crate::trace::span("deepen-text");
    let text_started = std::time::Instant::now();
    let mut docs = read(ctx, &target_index, &text_request(&refs, query)).await;
    let text_elapsed_ms = text_started.elapsed().as_millis();
    t.end();
    if docs.is_empty() {
        return;
    }
    // Under a time-budgeted prefetch, skip the optional second `deepen-trail`
    // round-trip when the primary `deepen-text` read already took >= 80 ms
    // (large multi-segment corpus), avoiding a ~200 ms latency spike.
    let allow_trail = crate::budget::deadline().is_none() || text_elapsed_ms < 80;
    if allow_trail {
        let mut trails = trails_wanted(hits, &docs, query);
        trails.truncate(TRAIL_FILES);
        if !trails.is_empty() {
            let _t = crate::trace::span("deepen-trail");
            docs.extend(read(ctx, &target_index, &trail_request(&trails)).await);
        }
    }
    let _t = crate::trace::span("deepen-apply");
    apply(hits, &docs, query);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_file_gets_its_definitions_and_keeps_its_loc() {
        let body = "/// Exit code for a run that needs a decision.\npub const EXIT_NEEDS_DECISION: i32 = 4;\n\nfn other() {\n    let x = 1;\n}\n";
        let docs = vec![json!({
            "_index": "ax-docs",
            "_source": {
                "ax_path": "src/gate.rs",
                "body": body,
                "start_line": 1,
                "symbols": [
                    {"name": "EXIT_NEEDS_DECISION", "kind": "const", "line": 2, "start_line": 2, "end_line": 2},
                    {"name": "other", "kind": "function", "line": 4, "start_line": 4, "end_line": 6}
                ]
            }
        })];
        let mut hits = vec![
            json!({"loc": "src/gate.rs:5", "lines": "5: let x = 1;", "also": [2]}),
            json!({"id": "ax-logs/1", "text": "a record"}),
            json!({"loc": "src/missing.rs:1", "lines": "1: kept"}),
        ];
        assert_eq!(
            apply(&mut hits, &docs, "which exit code needs a decision"),
            1
        );
        assert_eq!(hits[0]["loc"], "src/gate.rs:5");
        assert_eq!(
            hits[0]["lines"],
            "1: /// Exit code for a run that needs a decision.\n2: pub const EXIT_NEEDS_DECISION: i32 = 4;"
        );
        assert!(hits[0].get("also").is_none());
        // A record entry and a file the read did not return are untouched.
        assert_eq!(hits[1]["text"], "a record");
        assert_eq!(hits[2]["lines"], "1: kept");
    }

    #[test]
    fn prose_sections_are_joined_by_line_number() {
        let docs = vec![
            json!({"_index": "corp-docs", "_source": {"ax_path": "sec/soc2.md", "start_line": 1, "body": "# SOC 2\n\nIntro text."}}),
            json!({"_index": "corp-docs", "_source": {"ax_path": "sec/soc2.md", "start_line": 40, "body": "The Type II audit was completed in March.\nThe firm was Example LLP."}}),
            json!({"_index": "corp-docs", "_source": {"ax_path": "other.md", "start_line": 1, "body": "audit audit audit"}}),
        ];
        let mut hits = vec![json!({"loc": "sec/soc2.md:1", "lines": "1: # SOC 2"})];
        assert_eq!(
            apply(&mut hits, &docs, "when was the audit completed, which firm"),
            1
        );
        let lines = hits[0]["lines"].as_str().unwrap();
        assert!(
            lines.contains("40: The Type II audit was completed in March."),
            "{lines}"
        );
        assert!(lines.contains("41: The firm was Example LLP."), "{lines}");
        assert!(!lines.contains("audit audit"), "{lines}");
    }

    #[test]
    fn an_entry_that_names_its_index_reads_only_that_index() {
        let doc = |index: &str, body: &str| json!({"_index": index, "_source": {"ax_path": "a.md", "start_line": 1, "body": body}});
        let docs = vec![doc("one", "alpha retention"), doc("two", "beta retention")];
        let mut hits = vec![json!({"loc": "a.md:1", "index": "two", "lines": "1: x"})];
        apply(&mut hits, &docs, "retention");
        assert_eq!(hits[0]["lines"], "1: beta retention");
    }

    #[test]
    fn a_long_file_reads_only_the_section_that_holds_the_cited_line() {
        let section = |loc: &str, start: u64, end: u64, body: &str, sym: (&str, u64)| {
            json!({"_index": "ax-docs", "_source": {
                "ax_path": "src/index.rs", "ax_locator": loc,
                "start_line": start, "end_line": end, "body": body,
                "symbols": [{"name": sym.0, "kind": "function", "start_line": sym.1, "end_line": sym.1 + 1}]
            }})
        };
        let docs = vec![
            section(
                "code",
                1,
                2,
                "fn flush_segment() {\n}",
                ("flush_segment", 1),
            ),
            section("code@3", 3, 4, "fn flush_wal() {\n}", ("flush_wal", 3)),
        ];
        let mut hits = vec![json!({"loc": "src/index.rs:4", "lines": "4: }"})];
        assert_eq!(apply(&mut hits, &docs, "flush"), 1);
        let lines = hits[0]["lines"].as_str().unwrap();
        assert!(lines.contains("3: fn flush_wal() {"), "{lines}");
        assert!(!lines.contains("flush_segment"), "{lines}");
        // No cited line: the first section.
        let mut hits = vec![json!({"loc": "src/index.rs", "lines": "x"})];
        apply(&mut hits, &docs, "flush");
        let lines = hits[0]["lines"].as_str().unwrap();
        assert!(lines.contains("1: fn flush_segment() {"), "{lines}");
        assert!(!lines.contains("flush_wal"), "{lines}");
    }

    #[test]
    fn the_text_request_narrows_code_to_the_cited_section() {
        let req = text_request(&[("src/index.rs", Some(4), true)], "flush wal");
        let s = req.to_string();
        assert!(s.contains(r#"{"range":{"start_line":{"lte":4}}}"#), "{s}");
        assert!(s.contains(r#"{"range":{"end_line":{"gte":4}}}"#), "{s}");
        assert!(s.contains(r#""prefix":{"ax_locator":"code@"}"#), "{s}");
        assert_eq!(req["_source"].as_array().unwrap().len(), 7);
        // Sections are ranked by the query, so a long file returns the
        // ones that match.
        assert_eq!(
            req["query"]["bool"]["should"][0]["match"]["body"]["query"],
            "flush wal"
        );
        // Past the first three entries only prose is read.
        let s = text_request(&[("docs/a.md", None, false)], "q").to_string();
        assert!(!s.contains(r#"{"term":{"ax_locator":"code"}}]}}"#), "{s}");
        assert!(!s.contains(r#""range""#), "{s}");
    }

    #[test]
    fn the_trail_request_reads_the_lines_above() {
        let req = trail_request(&[("CHANGELOG.md".to_string(), vec![5000, 300])]);
        let s = req.to_string();
        assert!(
            s.contains(r#"{"range":{"start_line":{"gte":4000,"lte":5000}}}"#),
            "{s}"
        );
        assert!(
            s.contains(r#"{"range":{"start_line":{"gte":0,"lte":300}}}"#),
            "{s}"
        );
        assert_eq!(req["sort"][0]["start_line"]["order"], "desc");
        assert_eq!(req["size"], TRAIL_DOCS);
    }

    #[test]
    fn a_long_prose_file_read_in_part_asks_for_its_headings_then_shows_them() {
        // The matching paragraph was read; the release heading 300 lines up
        // was not.
        let section = |start: u64, body: &str| json!({"_index": "corp-docs", "_source": {"ax_path": "CHANGELOG.md", "ax_locator": format!("s{start}"), "start_line": start, "body": body}});
        let mut docs = vec![section(
            400,
            "- The proposed name lane was dropped because it\n  cost +135% took p50.",
        )];
        let query = "which ranking lane was dropped";
        let hits = vec![json!({"loc": "CHANGELOG.md:400", "lines": "400: x"})];
        let wanted = trails_wanted(&hits, &docs, query);
        assert_eq!(wanted, vec![("CHANGELOG.md".to_string(), vec![400])]);
        // The trail read returns the sections above, heading included.
        docs.push(section(
            100,
            "## [1.0.0-rc.104] - 2026-11-30\n\n### Changed\n",
        ));
        let mut filler = String::new();
        for _ in 103..400 {
            filler.push_str("other text\n");
        }
        docs.push(section(103, &filler));
        let mut hits = hits;
        assert!(trails_wanted(&hits, &docs, query).is_empty());
        assert_eq!(apply(&mut hits, &docs, query), 1);
        let lines = hits[0]["lines"].as_str().unwrap();
        assert!(lines.starts_with("100: ## [1.0.0-rc.104] - 2026-11-30\n102: ### Changed\n400: - The proposed name lane was dropped"), "{lines}");
    }

    #[test]
    fn prose_past_the_third_entry_is_picked_and_code_is_not() {
        let docs = vec![
            json!({"_index": "corp-docs", "_source": {"ax_path": "d.md", "start_line": 1, "body": "# Retention\n\nLogs are kept 30 days."}}),
            json!({"_index": "corp-docs", "_source": {"ax_path": "e.rs", "ax_locator": "code", "start_line": 1, "end_line": 1, "body": "fn retention() {}"}}),
        ];
        let mut hits: Vec<Value> = (0..3)
            .map(|i| json!({"loc": format!("x{i}.md:1"), "lines": "1: x"}))
            .collect();
        hits.push(json!({"loc": "d.md:3", "lines": "3: Logs are kept 30 days."}));
        hits.push(json!({"loc": "e.rs:1", "lines": "1: fn retention() {}"}));
        assert_eq!(apply(&mut hits, &docs, "how long is retention for logs"), 1);
        assert_eq!(
            hits[3]["lines"],
            "1: # Retention\n3: Logs are kept 30 days."
        );
        assert_eq!(hits[4]["lines"], "1: fn retention() {}");
    }

    #[test]
    fn no_terms_or_no_text_changes_nothing() {
        let mut hits = vec![json!({"loc": "a.rs:3", "lines": "3: kept", "also": [9]})];
        assert_eq!(apply(&mut hits, &[], "retention"), 0);
        assert_eq!(apply(&mut hits, &[], "the of"), 0);
        assert_eq!(hits[0]["lines"], "3: kept");
        assert_eq!(hits[0]["also"], json!([9]));
    }

    #[test]
    fn loc_without_a_line_is_the_whole_path() {
        assert_eq!(loc_path(&json!({"loc": "docs/a.md"})), Some("docs/a.md"));
        assert_eq!(loc_path(&json!({"loc": "docs/a.md:12"})), Some("docs/a.md"));
        assert_eq!(loc_path(&json!({"id": "x/1"})), None);
    }
}
