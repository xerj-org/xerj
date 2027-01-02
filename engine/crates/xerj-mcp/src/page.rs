//! The searches behind the evidence page of `xerj prefetch`
//! ([`xerj_autoindex::evidence::page`]): a keyword search of the sections, a
//! semantic search of their passages, and where the names on the page are
//! defined. The lines themselves are read from the files on disk.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};

use serde_json::{json, Value};
use xerj_autoindex::evidence::page::{self, Region};
use xerj_autoindex::evidence::{names, words, Sym};

use crate::hybrid::{self, Mode};
use crate::Ctx;

/// Sections asked of the keyword search.
const KEYWORD_HITS: usize = 40;
/// Sections asked of the semantic search, and how many of those the keyword
/// search did not find are read too.
const SEMANTIC_HITS: usize = 60;
const SEMANTIC_ONLY: usize = 40;
/// A larger file is not read.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// The first line of the page. Of four wordings tried on 32 questions this
/// one was followed by the fewest further calls (1.59 against 2.00 for the
/// line before it): it says what the numbers are and that the lines count as
/// opened.
pub(crate) const HEAD: &str = "XERJ searched this project for the request just now and read these \
     files from disk. `N: text` is line N, word for word, so this counts as having opened the \
     file: cite path:N. Answer from it now when it is enough; open or search only for something \
     it does not show.";

/// What the page is made for.
pub(crate) struct Ask {
    /// The indices searched, and the prefix whose folders hold the files.
    pub pattern: String,
    pub prefix: String,
    pub query: String,
    pub budget: usize,
    pub mode: Mode,
}

fn source() -> Value {
    json!([
        "ax_path",
        "start_line",
        "end_line",
        "symbols.name",
        "symbols.kind",
        "symbols.line",
        "symbols.start_line",
        "symbols.end_line"
    ])
}

/// The text of an indexed path under the first folder that has it. `..` and
/// absolute paths are never followed.
fn read(roots: &[String], path: &str) -> Option<String> {
    let rel = Path::new(path);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    roots.iter().find_map(|r| {
        let full = Path::new(r).join(rel);
        let meta = std::fs::metadata(&full).ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return None;
        }
        std::fs::read_to_string(&full).ok()
    })
}

fn number(v: &Value, key: &str) -> Option<usize> {
    v.get(key).and_then(Value::as_u64).map(|n| n as usize)
}

fn symbols(source: &Value) -> Vec<Sym> {
    let list = match source.get("symbols") {
        Some(Value::Array(a)) => a.as_slice(),
        Some(one @ Value::Object(_)) => std::slice::from_ref(one),
        _ => &[],
    };
    list.iter()
        .filter_map(|s| {
            let start = number(s, "start_line").or_else(|| number(s, "line"))?;
            Some(Sym {
                name: s.get("name")?.as_str()?.to_string(),
                kind: s.get("kind")?.as_str()?.to_string(),
                start,
                end: number(s, "end_line").unwrap_or(start).max(start),
            })
        })
        .collect()
}

/// The section a hit is, with its id. Its passages' lines are counted from
/// the start of its text; here they are lines of the file.
fn region(hit: &Value) -> Option<((String, String), Region)> {
    let s = hit.get("_source")?;
    let start = number(s, "start_line").unwrap_or(1).max(1);
    let passages = hit
        .pointer("/fields/_passages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some((
                start + number(p, "start_line")?,
                start + number(p, "end_line")?,
                p.get("score")?.as_f64()?,
            ))
        })
        .collect();
    let text = |k: &str| hit.get(k).and_then(Value::as_str).unwrap_or_default();
    Some((
        (text("_index").to_string(), text("_id").to_string()),
        Region {
            path: s.get("ax_path")?.as_str()?.to_string(),
            start,
            end: number(s, "end_line"),
            score: hit.get("_score").and_then(Value::as_f64).unwrap_or(0.0),
            symbols: symbols(s),
            passages,
        },
    ))
}

/// The keyword search. `None`: the node did not answer.
async fn keyword_leg(ctx: &Ctx, ask: &Ask, mapping: Option<&Value>) -> Option<Vec<Value>> {
    let content = words::content_words(&ask.query).join(" ");
    let query = if content.is_empty() {
        ask.query.as_str()
    } else {
        content.as_str()
    };
    // Only fields some index maps: an unmapped one empties the result.
    let mapped = xerj_common::xccode::fields::resolve_fields(mapping);
    let has = |f: &str| mapped.iter().any(|m| m == f);
    let mut fields = vec!["body"];
    fields.extend(["defs^2"].into_iter().filter(|_| has("defs")));
    fields.extend(["title", "text"].into_iter().filter(|f| has(f)));
    let texts: Vec<Value> = ["body", "text"]
        .iter()
        .filter(|f| fields.contains(f))
        .map(|f| json!({"exists": {"field": f}}))
        .collect();
    let body = json!({
        "size": KEYWORD_HITS,
        "_source": source(),
        "query": {"bool": {
            "must": [{"multi_match": {"query": query, "fields": fields, "type": "best_fields"}}],
            "filter": [{"bool": {"should": texts, "minimum_should_match": 1}}]
        }}
    });
    let path = format!("/{}/_search?ignore_unavailable=true", ask.pattern);
    let found = hybrid::post(ctx, &path, &body).await.ok()?;
    Some(hybrid::hits_of(&found))
}

/// The semantic search of the indices a trained model embedded, complete ones
/// only. `None`: there is none, or the node gives no passage scores.
async fn semantic_leg(ctx: &Ctx, ask: &Ask, mapping: Option<&Value>) -> Option<Vec<Value>> {
    if ask.mode == Mode::Bm25 {
        return None;
    }
    let mut groups = xerj_common::xccode::fields::semantic_groups(mapping).0;
    let mut indices: Vec<&str> = groups
        .iter()
        .flat_map(|(_, i)| i.iter().map(String::as_str))
        .collect();
    indices.sort_unstable();
    indices.dedup();
    if indices.is_empty() {
        return None;
    }
    let (backend, lexical, status) = tokio::join!(
        crate::node_embed_mode(ctx, Some(&ask.pattern)),
        hybrid::fetch_lexical_pinned(ctx, &ask.pattern),
        hybrid::fetch_vector_status(ctx, &indices)
    );
    if !hybrid::real_model(backend.as_deref()) {
        return None;
    }
    groups = hybrid::without_lexical(groups, &lexical);
    if let Some(status) = status.filter(|_| ask.mode == Mode::Auto) {
        groups = hybrid::without_lexical(groups, &hybrid::backfilling_indices(&status));
    }
    let legs = groups.iter().map(|(field, indices)| {
        let body = json!({
            "size": SEMANTIC_HITS,
            "_source": source(),
            "fields": ["_passages"],
            "query": {"semantic": {"field": field, "query": ask.query, "k": SEMANTIC_HITS}}
        });
        let path = format!("/{}/_search?ignore_unavailable=true", indices.join(","));
        async move { hybrid::post(ctx, &path, &body).await.ok() }
    });
    let mut hits: Vec<Value> = futures_util::future::join_all(legs)
        .await
        .into_iter()
        .flatten()
        .flat_map(|r| hybrid::hits_of(&r))
        .collect();
    let score = |h: &Value| h.get("_score").and_then(Value::as_f64).unwrap_or(f64::MIN);
    hits.sort_by(|a, b| score(b).total_cmp(&score(a)));
    hits.truncate(SEMANTIC_HITS);
    hits.iter()
        .any(|h| h.pointer("/fields/_passages/0").is_some())
        .then_some(hits)
}

/// The sections of both searches: the keyword search's in order, with the
/// passages the semantic search scored in them, then the rest of the latter.
fn merged(keyword: &[Value], semantic: &[Value]) -> Vec<Region> {
    let mut similar: HashMap<(String, String), Region> = HashMap::new();
    let mut order: Vec<(String, String)> = Vec::new();
    for (id, r) in semantic.iter().filter_map(region) {
        order.push(id.clone());
        similar.insert(id, r);
    }
    let mut out: Vec<Region> = Vec::new();
    let mut seen: HashSet<(String, usize)> = HashSet::new();
    for (id, mut r) in keyword.iter().filter_map(region) {
        if let Some(s) = similar.remove(&id) {
            r.passages = s.passages;
        }
        seen.insert((r.path.clone(), r.start));
        out.push(r);
    }
    for id in order.iter().take(SEMANTIC_ONLY) {
        if let Some(mut r) = similar.remove(id) {
            if seen.insert((r.path.clone(), r.start)) {
                r.score = 0.0;
                out.push(r);
            }
        }
    }
    out
}

/// The page, or `None` when the node does not answer, nothing matches, the
/// answer is records, or the files are not on this machine.
pub(crate) async fn page(ctx: &Ctx, ask: &Ask) -> Option<String> {
    let t = crate::trace::span("page-legs");
    let mapping = crate::fetch_mapping(ctx, &ask.pattern).await;
    let (url, key, prefix) = (
        ctx.base_url.clone(),
        crate::api_key_from_header(ctx.auth.clone()),
        ask.prefix.clone(),
    );
    let roots = tokio::task::spawn_blocking(move || {
        crate::floor::folder_roots(&url, key.as_deref(), &prefix)
    });
    let (keyword, semantic, roots) = tokio::join!(
        keyword_leg(ctx, ask, mapping.as_ref()),
        crate::budget::semantic(semantic_leg(ctx, ask, mapping.as_ref())),
        roots
    );
    t.end();
    let roots = roots.ok().flatten()?;
    let semantic = semantic.flatten();
    let regions = merged(&keyword?, semantic.as_deref().unwrap_or_default());

    let t = crate::trace::span("page-select");
    let (query, budget) = (ask.query.clone(), ask.budget);
    let room = budget.checked_sub(HEAD.len() + 2)?;
    let passages = semantic.is_some();
    let folders = roots.clone();
    let selection = tokio::task::spawn_blocking(move || {
        // For fitting the ranker: scripts/bench/evidence-page/.
        let dump = std::env::var_os("XERJ_PREFETCH_FEATURES").is_some();
        page::select(
            &query,
            &regions,
            &|p| read(&folders, p),
            passages,
            room,
            &mut |path, block, unit| {
                if dump {
                    let unit = unit.map(|u| json!([u.name, u.start, u.end]));
                    eprintln!(
                        "{}",
                        json!({"path": path, "start": block.start, "end": block.end,
                               "unit": unit, "features": block.features})
                    );
                }
            },
        )
    })
    .await
    .ok()??;
    t.end();

    let t = crate::trace::span("page-names");
    let wanted = selection.names();
    let lookup = async {
        if wanted.is_empty() {
            return HashMap::new();
        }
        let path = format!("/{}/_search?ignore_unavailable=true", ask.pattern);
        let found = hybrid::post(ctx, &path, &names::query(&wanted)).await;
        names::defs_of(&found.unwrap_or_default(), str::to_string)
    };
    let defs = crate::budget::until(crate::budget::RENDER_RESERVE, lookup)
        .await
        .unwrap_or_default();
    t.end();
    Some(selection.render(HEAD, &defs, &|p| read(&roots, p), budget))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str, path: &str, start: usize, score: f64, passages: Value) -> Value {
        json!({"_index": "ax-docs", "_id": id, "_score": score,
               "_source": {"ax_path": path, "start_line": start, "end_line": start + 50,
                           "symbols": {"name": "f", "kind": "function", "line": start + 2,
                                       "end_line": start + 9}},
               "fields": {"_passages": passages}})
    }

    #[test]
    fn a_hit_becomes_a_section_with_its_passages_on_file_lines() {
        let p = json!([{"ordinal": 0, "score": 0.7, "start_line": 0, "end_line": 9}]);
        let (id, r) = region(&hit("1", "src/a.rs", 101, 3.5, p)).unwrap();
        assert_eq!(id, ("ax-docs".to_string(), "1".to_string()));
        assert_eq!((r.start, r.end, r.score), (101, Some(151), 3.5));
        assert_eq!(r.passages, [(101, 110, 0.7)]);
        assert_eq!((r.symbols[0].start, r.symbols[0].end), (103, 110));
        assert!(region(&json!({"_id": "1", "_source": {}})).is_none());
    }

    #[test]
    fn a_section_both_searches_found_keeps_its_keyword_score_and_gets_passages() {
        let p = || json!([{"score": 0.6, "start_line": 1, "end_line": 2}]);
        let keyword = [
            hit("1", "a.rs", 1, 9.0, json!([])),
            hit("2", "b.rs", 1, 4.0, json!([])),
        ];
        let semantic = [hit("3", "c.rs", 1, 0.8, p()), hit("2", "b.rs", 1, 0.7, p())];
        let got = merged(&keyword, &semantic);
        let want = [("a.rs", 9.0, 0), ("b.rs", 4.0, 1), ("c.rs", 0.0, 1)];
        assert_eq!(got.len(), want.len());
        for (g, (path, score, passages)) in got.iter().zip(want) {
            assert_eq!(
                (g.path.as_str(), g.score, g.passages.len()),
                (path, score, passages)
            );
        }
    }

    #[test]
    fn only_a_plain_path_inside_a_folder_is_read() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/a.rs"), "x").unwrap();
        let roots = [d.path().join("src").to_string_lossy().to_string()];
        assert_eq!(read(&roots, "a.rs").as_deref(), Some("x"));
        assert!(read(&roots, "../src/a.rs").is_none());
        assert!(read(&roots, "/etc/hosts").is_none());
        assert!(read(&roots, "b.rs").is_none());
    }
}
