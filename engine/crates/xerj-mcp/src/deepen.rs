//! Answer-ready lines for the first files of a compact `xerj_search` reply.
//!
//! The compact reply gave every file one six-line window around its single
//! best-scoring line. On the rc.106 rank eval the truth file was in the
//! first three files for 81 of 126 queries, and a truth line was on screen
//! for 38 to 55: the agent was pointed at the right file and then had to
//! Grep and Read it anyway. Each of those calls replays the conversation.
//!
//! For the first [`TIERS`]`.len()` file entries this reads the indexed text
//! of those files (one extra `_search`) and replaces `lines` with the lines
//! [`xerj_common::answer_lines`] picks: for code, the declaration and the
//! best matching lines of the definitions that contain the query's terms;
//! for prose, several short windows. `loc` is unchanged. Any failure leaves
//! the entry exactly as it was.

use serde_json::{json, Value};
use xerj_common::answer_lines::{self, FileLines, Symbol, TIERS};

use crate::Ctx;

/// Longest line kept, in characters (the compact reply's own limit).
const MAX_LINE_CHARS: usize = 160;
/// Most documents read for the deepened files. A code file is one document;
/// a prose file is one per section.
const MAX_DOCS: usize = 400;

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

/// The request that reads the indexed text of `paths`: every prose window
/// of a file, but of a source file only the code document (or, for a long
/// file indexed as sections, the one section) that holds the entry's line.
/// Without that, three long files could be 400+ sections and megabytes.
pub(crate) fn text_request(paths: &[(&str, Option<u32>)]) -> Value {
    let on_path = |p: &str| {
        json!({"bool": {"should": [
            {"term": {"ax_path": p}},
            {"term": {"ax_paths": p}}
        ], "minimum_should_match": 1}})
    };
    let code_locator = || {
        json!([
            {"term": {"ax_locator": "code"}},
            {"prefix": {"ax_locator": "code@"}}
        ])
    };
    let mut per_path = Vec::new();
    for &(p, line) in paths {
        // Prose (and any other non-code record of the file): all of it.
        per_path.push(json!({"bool": {
            "filter": [on_path(p)],
            "must_not": code_locator()
        }}));
        match line {
            Some(l) => {
                per_path.push(json!({"bool": {"filter": [
                    on_path(p),
                    {"bool": {"should": code_locator(), "minimum_should_match": 1}},
                    {"range": {"start_line": {"lte": l}}},
                    {"range": {"end_line": {"gte": l}}}
                ]}}));
                // An older index stored no span on the code document.
                per_path.push(json!({"bool": {
                    "filter": [on_path(p), {"term": {"ax_locator": "code"}}],
                    "must_not": [{"exists": {"field": "end_line"}}]
                }}));
            }
            None => per_path.push(json!({"bool": {"filter": [
                on_path(p),
                {"term": {"ax_locator": "code"}}
            ]}})),
        }
    }
    json!({
        "size": MAX_DOCS,
        "query": {"bool": {"filter": [
            {"bool": {"should": per_path, "minimum_should_match": 1}},
            {"exists": {"field": "body"}}
        ]}},
        "_source": ["ax_path", "ax_paths", "ax_locator", "body", "symbols", "start_line", "end_line"]
    })
}

/// Rewrite the first entries of `hits` from the documents in `docs`.
/// Returns how many entries changed.
pub(crate) fn apply(hits: &mut [Value], docs: &[Value], query: &str) -> usize {
    let terms = answer_lines::query_terms(query);
    if terms.is_empty() {
        return 0;
    }
    let mut changed = 0;
    let mut tier = 0;
    for entry in hits.iter_mut() {
        if tier >= TIERS.len() {
            break;
        }
        let Some((path, line)) = loc_parts(entry).map(|(p, l)| (p.to_string(), l)) else {
            continue;
        };
        let depth = &TIERS[tier];
        tier += 1;
        let index = entry
            .get("index")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut file = FileLines::default();
        let mut symbols: Vec<Symbol> = Vec::new();
        for doc in docs {
            let Some(source) = doc.get("_source") else {
                continue;
            };
            if !doc_is(source, &path) {
                continue;
            }
            if index
                .as_deref()
                .is_some_and(|i| doc.get("_index").and_then(Value::as_str) != Some(i))
            {
                continue;
            }
            if is_code_doc(source) && !code_doc_holds(source, line) {
                continue;
            }
            let Some(body) = source.get("body").and_then(Value::as_str) else {
                continue;
            };
            let start = source
                .get("start_line")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1);
            file.add(start, body);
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
        let shown = answer_lines::pick(&file, &symbols, &terms, depth);
        if shown.is_empty() {
            continue;
        }
        let lines = answer_lines::render(&file, &shown, MAX_LINE_CHARS);
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("lines".into(), json!(lines));
            // The lines `also` pointed at are on screen now.
            obj.remove("also");
            changed += 1;
        }
    }
    changed
}

/// Deepen the first file entries of a compact reply in place.
pub(crate) async fn run(ctx: &Ctx, value: &mut Value, query: &str, index: &str) {
    let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) else {
        return;
    };
    let paths: Vec<(String, Option<u32>)> = hits
        .iter()
        .filter_map(loc_parts)
        .take(TIERS.len())
        .map(|(p, l)| (p.to_string(), l))
        .collect();
    if paths.is_empty() {
        return;
    }
    let refs: Vec<(&str, Option<u32>)> = paths.iter().map(|(p, l)| (p.as_str(), *l)).collect();
    let Ok(resp) = crate::hybrid::post_json(
        ctx,
        &format!("/{index}/_search?ignore_unavailable=true"),
        &text_request(&refs),
    )
    .await
    else {
        return;
    };
    let docs = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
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
        let req = text_request(&[("src/index.rs", Some(4)), ("docs/a.md", None)]);
        let s = req.to_string();
        assert!(s.contains(r#"{"range":{"start_line":{"lte":4}}}"#), "{s}");
        assert!(s.contains(r#"{"range":{"end_line":{"gte":4}}}"#), "{s}");
        assert!(s.contains(r#""prefix":{"ax_locator":"code@"}"#), "{s}");
        assert_eq!(req["_source"].as_array().unwrap().len(), 7);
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
