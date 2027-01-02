//! Hybrid retrieval for the plain-string `xerj_search` (rc.106).
//!
//! When the searched indexes embed with a trained model (`neural`, `proxy`
//! or `onnx-experimental` in `GET /v1/embedding/identity?index=<searched>`,
//! which answers `lexical` for a selector holding any lexical index), a
//! natural-language query runs two legs over the same index pattern: the
//! definition-first BM25 query `xerj_search` always sent, and a `semantic`
//! (kNN) query on each index's `semantic_text` field. The two ranked lists are fused here
//! with Reciprocal Rank Fusion (k = 60).
//!
//! Fusion is client-side on purpose. The engine's native `hybrid` query
//! fuses per index, and a multi-index search then merges indices by
//! `_score`: rank 1 of a ten-document dataset ties rank 1 of the code index.
//! Each leg here is merged across indices first (BM25 by BM25 score,
//! semantic by cosine — one model, one scale), then the two global ranks are
//! fused.
//!
//! The lexical feature-hash embedder (the default through rc.105, and what
//! every index built then keeps) is never treated as semantic: with it,
//! `mode: "auto"` stays BM25. An identifier-shaped query (one or two
//! words, `snake_case`, `CamelCase`, `a::b`) also stays BM25 — exact lookups
//! are what BM25 and the definition boosts already rank first. A query with
//! no lexical match anywhere is reported as a miss: nearest neighbours exist
//! for any input and are not, alone, evidence of a match.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::Ctx;

/// Reciprocal Rank Fusion constant (Cormack, Clarke & Buettcher, 2009),
/// the value `xerj code --mode hybrid` and the engine's `hybrid` use.
pub(crate) const RRF_K: f64 = 60.0;

/// Hint code the engine adds when BM25 scored a `semantic_text` field. It is
/// moot once the semantic leg ran.
pub(crate) const LEXICAL_ON_SEMANTIC: &str = "lexical_on_semantic_text";

/// Embedder backends whose vectors come from a trained model.
pub(crate) fn real_model(backend: Option<&str>) -> bool {
    matches!(backend, Some("neural" | "proxy" | "onnx-experimental"))
}

/// The `mode` argument of `xerj_search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Auto,
    Bm25,
    Hybrid,
}

pub(crate) fn opt_mode(args: &Value) -> Result<Mode, String> {
    match args.get("mode") {
        None | Some(Value::Null) => Ok(Mode::Auto),
        Some(Value::String(s)) => match s.as_str() {
            "auto" => Ok(Mode::Auto),
            "bm25" => Ok(Mode::Bm25),
            "hybrid" => Ok(Mode::Hybrid),
            other => Err(format!(
                "`mode` must be \"auto\", \"bm25\" or \"hybrid\", not \"{other}\""
            )),
        },
        Some(_) => Err("`mode` must be a string: \"auto\", \"bm25\" or \"hybrid\"".into()),
    }
}

pub(crate) fn mode_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["auto", "bm25", "hybrid"],
        "description": "Plain-string queries only. auto (default): BM25 + semantic kNN fused \
         by RRF when the searched indexes embed with a real model (neural/proxy) and the \
         query reads as a sentence; BM25 for identifiers or lexical indexes. bm25: lexical \
         only. hybrid: always add the semantic leg."
    })
}

/// Does this plain-string search add the semantic leg?
pub(crate) fn wanted(mode: Mode, backend: Option<&str>, query: &str, args: &Value) -> bool {
    // These own the order (or need the engine-side query): BM25 path.
    if ["sort", "rerank", "judge"]
        .iter()
        .any(|k| args.get(*k).is_some_and(|v| !v.is_null()))
    {
        return false;
    }
    match mode {
        Mode::Bm25 => false,
        Mode::Hybrid => true,
        Mode::Auto => real_model(backend) && xerj_common::code_query::looks_natural_language(query),
    }
}

/// Indices of `pattern` pinned to the lexical embedder by the
/// `index.xerj_embedding_backend` setting (rc.106: `xerj autoindex` pins an
/// index it keeps on lexical when the node's default moved to neural). Their
/// vectors are feature hashes whatever the node identity says, so they take
/// no semantic leg. An unreadable settings response pins nothing.
pub(crate) fn lexical_pinned(settings: &Value) -> HashSet<String> {
    let Some(map) = settings.as_object() else {
        return HashSet::new();
    };
    map.iter()
        .filter(|(_, v)| {
            let s = v.get("settings");
            let backend = s
                .and_then(|s| s.pointer("/index/xerj_embedding_backend"))
                .or_else(|| s.and_then(|s| s.get("index.xerj_embedding_backend")));
            backend.and_then(Value::as_str) == Some("lexical")
        })
        .map(|(k, _)| k.clone())
        .collect()
}

/// Drop lexical-pinned indices from the semantic groups; a group left with
/// no index is dropped.
pub(crate) fn without_lexical(
    groups: Vec<(String, Vec<String>)>,
    pinned: &HashSet<String>,
) -> Vec<(String, Vec<String>)> {
    groups
        .into_iter()
        .filter_map(|(field, indices)| {
            let kept: Vec<String> = indices
                .into_iter()
                .filter(|i| !pinned.contains(i))
                .collect();
            (!kept.is_empty()).then_some((field, kept))
        })
        .collect()
}

/// `GET /{pattern}/_settings`, then [`lexical_pinned`].
pub(crate) async fn fetch_lexical_pinned(ctx: &Ctx, pattern: &str) -> HashSet<String> {
    match crate::status::get(ctx, &format!("/{pattern}/_settings")).await {
        Ok((code, text)) if (200..300).contains(&code) => serde_json::from_str::<Value>(&text)
            .map(|v| lexical_pinned(&v))
            .unwrap_or_default(),
        _ => HashSet::new(),
    }
}

fn key(hit: &Value) -> (String, String) {
    let s = |k: &str| hit.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    (s("_index"), s("_id"))
}

pub(crate) fn hits_of(resp: &Value) -> Vec<Value> {
    resp.pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The unit RRF ranks: a file (index + path), or a record without a path.
fn unit(hit: &Value) -> (String, String) {
    match path_of(hit) {
        Some(p) => (
            hit.get("_index")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            p,
        ),
        None => {
            let (i, id) = key(hit);
            (i, format!("\u{0}{id}"))
        }
    }
}

/// RRF over two ranked lists, by FILE. A hit in both keeps its BM25 copy
/// (the lexical passage carries a file line); the flag marks semantic-only
/// hits.
///
/// Each leg is first reduced to its ranked list of distinct files (a file's
/// rank is that of its best hit), and the file ranks are fused. Long files
/// are indexed as several documents (`code@<line>` sections, 40-line text
/// windows), and the BM25 and semantic legs often pick different sections
/// of the right file: fused per document, that file got two single-leg
/// scores while a short file found by both legs got their sum. The compact
/// reply shows one entry per file, so the file is also the unit it ranks.
/// Inside a file, hits keep their per-document fused order, so the entry
/// shows the passage both legs agree on when there is one. `_score` is the
/// file's fused score.
pub(crate) fn rrf(bm25: &[Value], semantic: &[Value]) -> Vec<(Value, bool)> {
    let mut doc_score: HashMap<(String, String), f64> = HashMap::new();
    let mut file_score: HashMap<(String, String), f64> = HashMap::new();
    let mut best: HashMap<(String, String), usize> = HashMap::new();
    let mut order: Vec<(String, String)> = Vec::new();
    let mut copy: HashMap<(String, String), (Value, bool)> = HashMap::new();
    let mut file_of: HashMap<(String, String), (String, String)> = HashMap::new();
    for (leg, hits) in [bm25, semantic].into_iter().enumerate() {
        let mut files_seen: HashSet<(String, String)> = HashSet::new();
        for (rank, hit) in hits.iter().enumerate() {
            let k = key(hit);
            *doc_score.entry(k.clone()).or_insert(0.0) += 1.0 / (RRF_K + rank as f64 + 1.0);
            let u = unit(hit);
            if files_seen.insert(u.clone()) {
                let file_rank = files_seen.len() - 1;
                *file_score.entry(u.clone()).or_insert(0.0) +=
                    1.0 / (RRF_K + file_rank as f64 + 1.0);
                let b = best.entry(u.clone()).or_insert(usize::MAX);
                *b = (*b).min(file_rank);
            }
            if let std::collections::hash_map::Entry::Vacant(slot) = copy.entry(k.clone()) {
                order.push(k.clone());
                file_of.insert(k, u);
                slot.insert((hit.clone(), leg == 1));
            }
        }
    }
    let first_seen: HashMap<(String, String), usize> = order
        .iter()
        .enumerate()
        .map(|(i, k)| (k.clone(), i))
        .collect();
    let mut keys = order;
    // Stable: equal file scores keep the better single-leg file rank; inside
    // a file, the better per-document score, then BM25 first-seen order.
    keys.sort_by(|a, b| {
        let (fa, fb) = (&file_of[a], &file_of[b]);
        file_score[fb]
            .total_cmp(&file_score[fa])
            .then_with(|| best[fa].cmp(&best[fb]))
            .then_with(|| fa.cmp(fb))
            .then_with(|| doc_score[b].total_cmp(&doc_score[a]))
            .then_with(|| first_seen[a].cmp(&first_seen[b]))
    });
    keys.into_iter()
        .map(|k| {
            let (mut hit, semantic_only) = copy.remove(&k).expect("seen");
            if let Some(obj) = hit.as_object_mut() {
                obj.insert("_score".into(), json!(file_score[&file_of[&k]]));
            }
            (hit, semantic_only)
        })
        .collect()
}

/// BM25's first files that keep a place near the top of a hybrid page.
pub(crate) const LEXICAL_TOP: usize = 3;
/// The file position (0-based) BM25 file `i < LEXICAL_TOP` is lifted to,
/// at worst: `LEXICAL_AT + i`.
pub(crate) const LEXICAL_AT: usize = 3;

/// The rg floor inside hybrid fusion: a file BM25 ranks among its first
/// [`LEXICAL_TOP`] is never pushed below file position
/// `LEXICAL_AT + i` by RRF.
///
/// Why: file-level RRF sums two legs, so a file both legs place mid-list
/// (research Markdown that talks about the topic) outscores the file only
/// BM25 places first. Lane 4's rc.106 rank work measured it on the dev set:
/// for the `q11` keyword queries BM25 alone ranks the truth file 1-3 and the
/// hybrid reply dropped it out of the top 10 — below where `rg` lists it.
/// Files are moved whole (every hit of the file, in order); nothing else
/// changes order.
pub(crate) fn lexical_floor(fused: &mut Vec<(Value, bool)>, bm25: &[Value]) {
    let mut lexical: Vec<(String, String)> = Vec::new();
    for hit in bm25 {
        let u = unit(hit);
        if !lexical.contains(&u) {
            lexical.push(u);
            if lexical.len() == LEXICAL_TOP {
                break;
            }
        }
    }
    for (i, u) in lexical.iter().enumerate() {
        let files: Vec<(String, String)> = {
            let mut seen: Vec<(String, String)> = Vec::new();
            for (h, _) in fused.iter() {
                let f = unit(h);
                if !seen.contains(&f) {
                    seen.push(f);
                }
            }
            seen
        };
        let target = LEXICAL_AT + i;
        let Some(pos) = files.iter().position(|f| f == u) else {
            continue;
        };
        if pos <= target {
            continue;
        }
        let (moved, rest): (Vec<_>, Vec<_>) = std::mem::take(fused)
            .into_iter()
            .partition(|(h, _)| &unit(h) == u);
        let at_file = &files[target];
        let at = rest
            .iter()
            .position(|(h, _)| &unit(h) == at_file)
            .unwrap_or(rest.len());
        *fused = rest;
        for (k, m) in moved.into_iter().enumerate() {
            fused.insert(at + k, m);
        }
    }
}

fn path_of(hit: &Value) -> Option<String> {
    let src = hit.get("_source")?;
    ["ax_path", "path"]
        .iter()
        .find_map(|k| src.get(*k).and_then(Value::as_str))
        .map(str::to_string)
}

/// Re-anchor a semantic passage on file lines.
///
/// A semantic `_passage.ordinal` is the chunk number, not a line, so
/// `annotate_search_match_lines` would cite the wrong line. With the stored
/// field text, the line index of `start_offset` replaces it, and
/// `match_line` starts at the chunk's first line (the annotation refines it
/// when a query word occurs in the chunk). `false` when the text does not
/// cover the offset.
fn anchor_semantic_passage(hit: &mut Value, stored: &Value) -> bool {
    let Some(p) = hit.pointer("/fields/_passage/0").cloned() else {
        return false;
    };
    let (Some(field), Some(start)) = (
        p.get("field").and_then(Value::as_str),
        p.get("start_offset").and_then(Value::as_u64),
    ) else {
        return false;
    };
    let Some(text) = stored.get(field).and_then(Value::as_str) else {
        return false;
    };
    let start = start as usize;
    if start > text.len() || !text.is_char_boundary(start) {
        return false;
    }
    let idx = text[..start].bytes().filter(|&b| b == b'\n').count() as u64;
    if let Some(slot) = hit.pointer_mut("/fields/_passage/0/ordinal") {
        *slot = json!(idx);
    }
    // Only a stored `start_line` says which file line the field's first
    // line is. A record without one (a JSONL row, a CSV row) has no file
    // line: citing `1 + idx` named a line of the dump that was not the row,
    // and the bogus line also hid the row from the data-row ordering
    // (`compact::rows_after_text` keys on "no line").
    if let Some(base) = hit
        .pointer("/_source/start_line")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
    {
        if let Some(obj) = hit.as_object_mut() {
            obj.insert("match_line".into(), json!(base + idx));
        }
    }
    true
}

/// The index list the re-anchoring lookup reads: the `_index` of every
/// needed hit, comma-joined and deduplicated, or `pattern` when a hit does
/// not name its index (the lookup then covers the pattern, as before).
fn anchor_indices(fused: &[(Value, bool)], need: &[usize], pattern: &str) -> String {
    let mut indices: Vec<&str> = Vec::new();
    for &i in need {
        match fused[i].0.get("_index").and_then(Value::as_str) {
            Some(index) if !index.is_empty() && !index.contains(',') => {
                if !indices.contains(&index) {
                    indices.push(index);
                }
            }
            _ => return pattern.to_string(),
        }
    }
    if indices.is_empty() {
        return pattern.to_string();
    }
    indices.join(",")
}

pub(crate) async fn post(ctx: &Ctx, path: &str, body: &Value) -> Result<Value, String> {
    let text = post_text(ctx, path, body).await?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// [`post`], the 2xx answer as the node sent it.
async fn post_text(ctx: &Ctx, path: &str, body: &Value) -> Result<String, String> {
    let url = format!("{}{}", ctx.base_url, path);
    let mut req = ctx.client.post(&url).json(body);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let mut t = crate::trace::span("http");
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if crate::trace::on() {
        let what = body
            .pointer("/query")
            .and_then(|q| q.as_object())
            .and_then(|o| o.keys().next().cloned())
            .unwrap_or_default();
        t.note(format!(
            "POST {} q={what} {} bytes={}",
            path.chars().take(90).collect::<String>(),
            crate::trace::took_of(&text),
            text.len()
        ));
    }
    t.end();
    if !status.is_success() {
        return Err(format!(
            "HTTP {status}: {}",
            text.chars().take(300).collect::<String>()
        ));
    }
    Ok(text)
}

/// Vector coverage of the semantic leg's indices, from
/// `GET /{indices}/_xerj_vectors`, when it is not complete: an index created
/// with `index.xerj_vectors: deferred` is keyword-searchable before its
/// vectors exist, and the kNN leg sees only the documents already embedded.
/// `None` when every vector is present, or the node predates the endpoint.
pub(crate) async fn fetch_vector_coverage(ctx: &Ctx, indices: &[&str]) -> Option<Value> {
    vector_coverage(&fetch_vector_status(ctx, indices).await?)
}

/// `GET /{indices}/_xerj_vectors`, raw. `None` on any error or an old node.
pub(crate) async fn fetch_vector_status(ctx: &Ctx, indices: &[&str]) -> Option<Value> {
    if indices.is_empty() {
        return None;
    }
    let (code, text) = crate::status::get(ctx, &format!("/{}/_xerj_vectors", indices.join(",")))
        .await
        .ok()?;
    if !(200..300).contains(&code) {
        return None;
    }
    serde_json::from_str::<Value>(&text).ok()
}

/// Deferred-vector indices whose backfill is not complete. `mode: "auto"`
/// leaves them out of the semantic leg: with part of an index embedded, the
/// kNN leg ranks only that part, and fusing it measured no better than BM25
/// alone (6 code questions on an 8.6 MB subset: top-5 3/6 at 0.2% and at 50%
/// coverage, BM25 alone 3/6, full vectors 5/6; top-1 0/6 at 0.2% against 2/6
/// for BM25). `mode: "hybrid"` still asks it, and the reply says how much
/// was embedded.
///
/// An index the node lists only because it is re-scanning ([`vectors_whole`])
/// keeps its leg.
pub(crate) fn backfilling_indices(status: &Value) -> HashSet<String> {
    let per_index = status.get("indices");
    status
        .pointer("/totals/backfilling")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|name| !vectors_whole(per_index.and_then(|m| m.get(*name))))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `true` when an index's `_xerj_vectors` entry has an exact count with every
/// semantic document accounted for (embedded, or permanently skipped by
/// backfill such as oversized >8 MiB docs) and nothing pending, whatever its
/// `state`. An index where every semantic document was skipped (`with == 0 &&
/// semantic > 0`) still returns `false` because zero documents actually carry
/// vectors. The node lists an index in `totals.backfilling` whenever its state
/// is not `complete`, and a complete index re-scans: once 60 s after every
/// all-clear pass, so on every node start. During that pass its state is
/// `scanning` while its counts are the last pass's (exact, nothing pending).
/// Leaving it out dropped the code index's semantic leg for the whole pass,
/// 135 s from a minute after a restart (ax-docs, 6,509 documents, under
/// queries): on the 55 hybrid-shaped code prompts of the rg gate's dev set,
/// prefetch top-1 fell from .56 to .45 and top-10 from .87 to .74 while the
/// reply said "vectors 100% backfilled". A write makes `docs_pending` non-zero
/// and the first pass after a start has no exact count, so both still leave
/// the index out.
fn vectors_whole(status: Option<&Value>) -> bool {
    let Some(st) = status else {
        return false;
    };
    let n = |k: &str| st.get(k).and_then(Value::as_u64);
    let skipped = n("docs_skipped").unwrap_or(0);
    st.get("counts_exact").and_then(Value::as_bool) == Some(true)
        && n("docs_pending") == Some(0)
        && matches!(
            (n("docs_with_vectors"), n("semantic_docs")),
            (Some(with), Some(semantic))
                if (semantic == 0 || with > 0) && with.saturating_add(skipped) >= semantic
        )
}

/// [`fetch_vector_coverage`]'s reading of the response.
pub(crate) fn vector_coverage(resp: &Value) -> Option<Value> {
    let totals = resp.get("totals")?;
    let semantic = totals.get("semantic_docs").and_then(Value::as_u64)?;
    let with = totals.get("docs_with_vectors").and_then(Value::as_u64)?;
    let pending = totals
        .get("docs_pending")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let skipped = totals
        .get("docs_skipped")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            resp.get("indices")
                .and_then(Value::as_object)
                .map(|m| {
                    m.values()
                        .filter(|st| st.get("mode").and_then(Value::as_str) != Some("inline"))
                        .filter_map(|st| st.get("docs_skipped").and_then(Value::as_u64))
                        .fold(0u64, u64::saturating_add)
                })
                .unwrap_or(0)
        });
    let per_index = resp.get("indices");
    let backfilling: Vec<Value> = totals
        .get("backfilling")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|v| {
                    v.as_str()
                        .is_none_or(|name| !vectors_whole(per_index.and_then(|m| m.get(name))))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if semantic == 0 || (with >= semantic && backfilling.is_empty() && pending == 0) {
        return None;
    }
    let pct = totals
        .get("coverage_pct")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| (with as f64 * 1000.0 / semantic as f64).floor() / 10.0);
    let still_backfilling =
        pending > 0 || !backfilling.is_empty() || with.saturating_add(skipped) < semantic;
    let note = if still_backfilling {
        "vectors are still being computed in the background: the semantic leg \
         ranks only documents that already have one; every document is \
         keyword-searchable"
    } else {
        "some documents were permanently skipped by vector backfill (e.g. oversized): \
         the semantic leg ranks all embedded documents; every document is \
         keyword-searchable"
    };
    let mut out = json!({
        "coverage_pct": pct,
        "docs_with_vectors": with,
        "semantic_docs": semantic,
        "backfilling": backfilling,
        "note": note,
    });
    if skipped > 0 {
        out["docs_skipped"] = json!(skipped);
    }
    Some(out)
}

/// What [`run`] needs besides the context.
pub(crate) struct Plan<'a> {
    /// The index pattern `xerj_search` resolved.
    pub index: &'a str,
    /// The BM25 request `xerj_search` built (its `size` / `from` are reset).
    pub bm25_body: Value,
    /// `(semantic field, indices)` groups from the mapping.
    pub groups: Vec<(String, Vec<String>)>,
    pub query: &'a str,
    pub page: usize,
    pub from: usize,
    /// Apply the code-corpus ranking passes (test/example penalty,
    /// sparse-definition and doc demotion) to the legs.
    pub code_corpus: bool,
    /// Return every fused hit from `from` on (the compact reply collapses
    /// by file and cuts to `page` itself), instead of `from..from+page`.
    pub keep_tail: bool,
    pub embedder: Option<&'a str>,
}

/// What [`run`] produced.
pub(crate) enum Ran {
    /// Both legs, fused (or the BM25 response unchanged when BM25 found
    /// nothing).
    Hybrid(Value),
    /// The BM25 leg's answer as the node sent it: the semantic leg missed
    /// the call's deadline ([`crate::budget`]). The caller finishes it
    /// exactly like the BM25-only request, which sends the same body.
    Bm25(String),
}

/// The semantic leg's `_source`: the BM25 projection plus the leg's own
/// semantic field, so a semantic-only hit is re-anchored on file lines from
/// the leg's answer instead of a second lookup. `true` when that field had
/// to be added (it is removed again before fusion).
fn source_with_field(source: &Value, field: &str) -> (Value, bool) {
    match source.as_array() {
        Some(list) if !list.iter().any(|v| v.as_str() == Some(field)) => {
            let mut list = list.clone();
            list.push(json!(field));
            (Value::Array(list), true)
        }
        _ => (source.clone(), false),
    }
}

/// The field a semantic hit's passage was cut from.
fn passage_field(hit: &Value) -> Option<&str> {
    hit.pointer("/fields/_passage/0/field")
        .and_then(Value::as_str)
}

/// Run both legs and fuse them. `None` means the BM25 leg itself failed and
/// the caller should take the ordinary single-request path, which reports
/// the failure the way it always has. A BM25 miss comes back as the BM25
/// response, unchanged.
pub(crate) async fn run(ctx: &Ctx, plan: Plan<'_>) -> Option<Ran> {
    let fetch = xerj_autoindex::search::search_fetch_size(plan.from + plan.page.max(1));
    let mut bm25_body = plan.bm25_body.clone();
    if let Some(obj) = bm25_body.as_object_mut() {
        obj.remove("from");
        obj.insert("size".into(), json!(fetch));
    }
    let started = std::time::Instant::now();
    // The BM25 leg and every semantic field group go out together: the
    // legs are independent until fusion, so the reply waits for the slowest
    // one instead of their sum (rc.106 sent them one after another — ten
    // field groups on the XERJ snapshot, about 1 s of serial round trips on
    // a loaded host). The node embeds the question once for all of them
    // (`Embedder::embed_query`).
    let source = bm25_body.get("_source").cloned().unwrap_or(json!(true));
    let bm25_path = format!("/{}/_search", plan.index);
    let semantic_legs = plan.groups.iter().map(|(field, indices)| {
        let (leg_source, added) = source_with_field(&source, field);
        let body = json!({
            "size": fetch,
            "query": {"semantic": {"field": field, "query": plan.query, "k": fetch}},
            "_source": leg_source,
            "fields": ["_passage"]
        });
        let path = format!("/{}/_search", indices.join(","));
        async move { (field.clone(), added, post(ctx, &path, &body).await) }
    });
    let mut semantic_indices: Vec<&str> = plan
        .groups
        .iter()
        .flat_map(|(_, indices)| indices.iter().map(String::as_str))
        .collect();
    semantic_indices.sort_unstable();
    semantic_indices.dedup();
    let legs = crate::trace::span("hybrid-legs");
    // Under a prefetch's time budget the semantic leg may be cut (see
    // `budget`); the BM25 leg is never cut here.
    let (bm25_result, semantic_side) = tokio::join!(
        post_text(ctx, &bm25_path, &bm25_body),
        crate::budget::semantic(async {
            tokio::join!(
                futures_util::future::join_all(semantic_legs),
                fetch_vector_coverage(ctx, &semantic_indices)
            )
        })
    );
    legs.end();
    let bm25_text = bm25_result.ok()?;
    let Some((semantic_results, coverage)) = semantic_side else {
        return Some(Ran::Bm25(bm25_text));
    };
    let fuse_span = crate::trace::span("hybrid-fuse");
    let mut bm25_resp: Value = serde_json::from_str(&bm25_text).ok()?;
    let mut bm25 = hits_of(&bm25_resp);
    if bm25.is_empty() {
        return Some(Ran::Hybrid(bm25_resp));
    }
    if plan.code_corpus {
        // The order the BM25-only request gets (`apply_search_path_demotion`,
        // #3878): a question whose page is mostly code is ordered by what
        // each passage holds; otherwise the test/example penalty and the
        // sparse-definition pass.
        if !xerj_common::code_rank::rerank_question_hits(&mut bm25, plan.query) {
            xerj_autoindex::def::penalize_demoted_paths(&mut bm25);
            xerj_common::xccode::render::demote_sparse_definition_hits(&mut bm25, plan.query);
        }
    }

    let mut semantic: Vec<Value> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    // The semantic field text of each semantic hit, by (index, id), for the
    // re-anchoring below.
    let mut texts: HashMap<(String, String), serde_json::Map<String, Value>> = HashMap::new();
    for (field, added, result) in semantic_results {
        match result {
            Ok(resp) => {
                let mut hits = hits_of(&resp);
                for hit in hits.iter_mut() {
                    let k = key(hit);
                    let Some(src) = hit.get_mut("_source").and_then(Value::as_object_mut) else {
                        continue;
                    };
                    let Some(text) = src.get(&field).cloned() else {
                        continue;
                    };
                    if added {
                        // Rebuilt rather than `remove`d: with serde_json's
                        // `preserve_order`, `remove` swaps the last key into
                        // the hole, and the hit's `_source` must read as it
                        // did before the field was asked for.
                        *src = std::mem::take(src)
                            .into_iter()
                            .filter(|(k, _)| *k != field)
                            .collect();
                    }
                    texts.entry(k).or_default().insert(field.clone(), text);
                }
                semantic.extend(hits);
                fields.push(field);
            }
            Err(e) => failures.push(format!("{field}: {e}")),
        }
    }
    // One model, one cosine scale: merge the groups by score.
    semantic.sort_by(|a, b| {
        let s = |h: &Value| h.get("_score").and_then(Value::as_f64).unwrap_or(f64::MIN);
        s(b).total_cmp(&s(a))
    });
    semantic.truncate(fetch);
    if plan.code_corpus {
        xerj_autoindex::def::penalize_demoted_paths(&mut semantic);
    }
    let semantic_count = semantic.len();
    let mut fused = rrf(&bm25, &semantic);
    lexical_floor(&mut fused, &bm25);

    // Re-anchor the semantic-only hits that can reach the reply: the first
    // `from + page` positions, and the first hit of each of the first
    // `from + page` files (the compact reply shows one entry per file).
    let window = plan.from + plan.page.max(1);
    let mut need: Vec<usize> = Vec::new();
    let mut files: HashSet<String> = HashSet::new();
    for (i, (hit, semantic_only)) in fused.iter().enumerate() {
        let first_of_file = match path_of(hit) {
            Some(p) if files.len() < window => files.insert(p),
            Some(_) => false,
            None => true,
        };
        if *semantic_only && (i < window || first_of_file) && need.len() < 3 * window {
            need.push(i);
        }
    }
    fuse_span.end();
    let mut anchored: HashSet<usize> = HashSet::new();
    // The field text came back with the semantic leg (`source_with_field`):
    // no lookup. Before, this was one `ids` search per reply over the
    // indices holding the hits, and an `ids` query is not served from the
    // term index — on the XERJ snapshot it walked ax-docs' 49,257 stored
    // documents: p50 1.58 s over 52 code prefetches (rc.106 candidate 2,
    // host load ~7), after both legs and before the answer lines.
    let mut missing: Vec<usize> = Vec::new();
    for &i in &need {
        let k = key(&fused[i].0);
        let held = passage_field(&fused[i].0)
            .zip(texts.get(&k))
            .is_some_and(|(f, t)| t.contains_key(f));
        if !held {
            missing.push(i);
            continue;
        }
        let stored = Value::Object(texts.get(&k).cloned().unwrap_or_default());
        if anchor_semantic_passage(&mut fused[i].0, &stored) {
            anchored.insert(i);
        }
    }
    // A projection that excluded the field (a caller's own `_source`): the
    // stored text is looked up, as before, for those hits only.
    if !missing.is_empty() {
        let _t = crate::trace::span("anchor");
        let ids: Vec<Value> = missing
            .iter()
            .filter_map(|&i| fused[i].0.get("_id").cloned())
            .collect();
        let mut wanted_fields: Vec<String> = missing
            .iter()
            .filter_map(|&i| passage_field(&fused[i].0).map(str::to_string))
            .collect();
        wanted_fields.sort();
        wanted_fields.dedup();
        let body = json!({
            "size": ids.len(),
            "query": {"ids": {"values": ids}},
            "_source": wanted_fields
        });
        // Only the indices that hold these hits: the ids are known per
        // index, and the pattern fanned a three-document lookup out to every
        // index under it (30 on the XERJ snapshot), each paying its own
        // query parse and segment walk — 640-770 ms measured for three ids.
        let path = format!("/{}/_search", anchor_indices(&fused, &missing, plan.index));
        let looked_up =
            crate::budget::until(crate::budget::RENDER_RESERVE, post(ctx, &path, &body)).await;
        if let Some(Ok(resp)) = looked_up {
            let stored: HashMap<(String, String), Value> = hits_of(&resp)
                .into_iter()
                .map(|h| (key(&h), h.get("_source").cloned().unwrap_or(Value::Null)))
                .collect();
            for &i in &missing {
                let k = key(&fused[i].0);
                if let Some(src) = stored.get(&k) {
                    if anchor_semantic_passage(&mut fused[i].0, src) {
                        anchored.insert(i);
                    }
                }
            }
        }
    }
    // A semantic-only hit without a file line is dropped rather than cited
    // at a chunk number.
    let fused: Vec<Value> = fused
        .into_iter()
        .enumerate()
        .filter(|(i, (_, semantic_only))| !semantic_only || anchored.contains(i))
        .map(|(_, (hit, _))| hit)
        .collect();
    let page: Vec<Value> = if plan.keep_tail {
        fused.into_iter().skip(plan.from).collect()
    } else {
        fused.into_iter().skip(plan.from).take(plan.page).collect()
    };

    let took = started.elapsed().as_millis() as u64;
    let max_score = page.first().and_then(|h| h.get("_score")).cloned();
    if let Some(obj) = bm25_resp.as_object_mut() {
        obj.insert("took".into(), json!(took));
        obj.remove("_shards");
        if let Some(hits) = obj.get_mut("hits").and_then(Value::as_object_mut) {
            hits.insert("hits".into(), json!(page));
            hits.insert("max_score".into(), max_score.unwrap_or(Value::Null));
        }
        let xerj = obj.entry("_xerj").or_insert_with(|| json!({}));
        if let Some(hints) = xerj.get_mut("hints").and_then(Value::as_array_mut) {
            hints.retain(|h| h.get("code").and_then(Value::as_str) != Some(LEXICAL_ON_SEMANTIC));
            if hints.is_empty() {
                if let Some(x) = xerj.as_object_mut() {
                    x.remove("hints");
                }
            }
        }
        let mut retrieval = json!({
            "mode": "hybrid",
            "fusion": {"method": "rrf", "k": RRF_K as u64},
            "bm25_hits": bm25.len(),
            "semantic_hits": semantic_count,
            "semantic_fields": fields,
        });
        if let Some(e) = plan.embedder {
            retrieval["embedder"] = json!(e);
            if !real_model(Some(e)) {
                retrieval["note"] =
                    json!("the semantic leg used lexical feature hashing, not a trained model");
            }
        }
        if !failures.is_empty() {
            retrieval["semantic_failed"] = json!(failures);
        }
        if let Some(vectors) = coverage {
            retrieval["vectors"] = vectors;
        }
        xerj["retrieval"] = retrieval;
    }
    Some(Ran::Hybrid(bm25_resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(index: &str, id: &str, path: &str) -> Value {
        json!({"_index": index, "_id": id, "_score": 1.0, "_source": {"ax_path": path}})
    }

    #[test]
    fn only_trained_model_backends_count_as_semantic() {
        assert!(real_model(Some("neural")));
        assert!(real_model(Some("proxy")));
        assert!(real_model(Some("onnx-experimental")));
        assert!(!real_model(Some("lexical")));
        assert!(!real_model(None));
    }

    #[test]
    fn auto_mode_needs_a_real_model_and_a_sentence() {
        let args = json!({"query": "x"});
        let q = "where is the rerank provider key configured";
        assert!(wanted(Mode::Auto, Some("neural"), q, &args));
        assert!(!wanted(Mode::Auto, Some("lexical"), q, &args));
        assert!(!wanted(
            Mode::Auto,
            Some("neural"),
            "DEFAULT_MAX_TOKENS",
            &args
        ));
        assert!(!wanted(Mode::Auto, None, q, &args));
        assert!(wanted(Mode::Hybrid, Some("lexical"), "x", &args));
        assert!(!wanted(Mode::Bm25, Some("neural"), q, &args));
        // rerank / judge / sort keep the engine-side BM25 query.
        assert!(!wanted(
            Mode::Hybrid,
            Some("neural"),
            q,
            &json!({"rerank": true})
        ));
        assert!(!wanted(
            Mode::Auto,
            Some("neural"),
            q,
            &json!({"sort": [{"x": "asc"}]})
        ));
    }

    #[test]
    fn a_lexical_pinned_index_takes_no_semantic_leg() {
        let settings = json!({
            "ax-old": {"settings": {"index": {"xerj_embedding_backend": "lexical"}}},
            "ax-flat": {"settings": {"index.xerj_embedding_backend": "lexical"}},
            "ax-new": {"settings": {"index": {"xerj_embedding_backend": "neural"}}},
            "ax-auto": {"settings": {"index": {"number_of_shards": "1"}}}
        });
        let pinned = lexical_pinned(&settings);
        assert_eq!(pinned.len(), 2);
        let groups = vec![
            (
                "body".to_string(),
                vec!["ax-old".to_string(), "ax-new".to_string()],
            ),
            ("text".to_string(), vec!["ax-flat".to_string()]),
        ];
        assert_eq!(
            without_lexical(groups, &pinned),
            vec![("body".to_string(), vec!["ax-new".to_string()])]
        );
        assert!(lexical_pinned(&json!("not an object")).is_empty());
    }

    #[test]
    fn vector_coverage_is_reported_only_while_incomplete() {
        let partial = json!({"indices": {}, "totals": {"semantic_docs": 200,
            "docs_with_vectors": 50, "docs_pending": 150, "backfilling": ["ax-code"],
            "coverage_pct": 25.0}});
        let v = vector_coverage(&partial).unwrap();
        assert_eq!(v["coverage_pct"], 25.0);
        assert_eq!(v["backfilling"], json!(["ax-code"]));
        let done = json!({"totals": {"semantic_docs": 200, "docs_with_vectors": 200,
            "docs_pending": 0, "backfilling": [], "coverage_pct": 100.0}});
        assert!(vector_coverage(&done).is_none());
        assert!(vector_coverage(&json!({"error": "no handler"})).is_none());
        let inline_empty = json!({"totals": {"semantic_docs": 0, "docs_with_vectors": 0,
            "docs_pending": 0, "backfilling": []}});
        assert!(vector_coverage(&inline_empty).is_none());
        assert_eq!(
            backfilling_indices(&partial),
            HashSet::from(["ax-code".to_string()])
        );
        assert!(backfilling_indices(&done).is_empty());
        // The auto-mode filter reuses `without_lexical`.
        let groups = vec![(
            "body".to_string(),
            vec!["ax-code".to_string(), "ax-docs".to_string()],
        )];
        assert_eq!(
            without_lexical(groups, &backfilling_indices(&partial)),
            vec![("body".to_string(), vec!["ax-docs".to_string()])]
        );
    }

    #[test]
    fn a_whole_index_rescanning_keeps_its_semantic_leg() {
        // ax-docs: the pass 60 s after an all-clear (every node start runs
        // one); ax-new: the first pass after a start (no exact count yet);
        // ax-mid: vectors still being computed; ax-old: no per-index entry.
        let status = json!({
            "indices": {
                "ax-docs": {"mode": "deferred", "state": "scanning", "counts_exact": true,
                    "semantic_docs": 6509, "docs_with_vectors": 6509, "docs_pending": 0},
                "ax-new": {"mode": "deferred", "state": "scanning", "counts_exact": false,
                    "semantic_docs": 0, "docs_with_vectors": 0, "docs_pending": 0},
                "ax-mid": {"mode": "deferred", "state": "embedding", "counts_exact": true,
                    "semantic_docs": 100, "docs_with_vectors": 40, "docs_pending": 60},
                "ax-wait": {"mode": "deferred", "state": "scanning", "counts_exact": true,
                    "semantic_docs": 101, "docs_with_vectors": 100, "docs_pending": 1}
            },
            "totals": {"semantic_docs": 6710, "docs_with_vectors": 6649, "docs_pending": 61,
                "backfilling": ["ax-docs", "ax-mid", "ax-new", "ax-old", "ax-wait"]}
        });
        assert_eq!(
            backfilling_indices(&status),
            HashSet::from(["ax-mid", "ax-new", "ax-old", "ax-wait"].map(str::to_string))
        );
    }

    #[test]
    fn permanently_skipped_docs_do_not_block_auto_semantic_mode() {
        let whole_with_skipped = json!({
            "mode": "deferred", "state": "incomplete", "counts_exact": true,
            "semantic_docs": 25_293, "docs_with_vectors": 25_291,
            "docs_skipped": 2, "docs_pending": 0
        });
        assert!(vectors_whole(Some(&whole_with_skipped)));

        // Every semantic document skipped (0 embedded) must still return false.
        let all_skipped = json!({
            "mode": "deferred", "state": "incomplete", "counts_exact": true,
            "semantic_docs": 2, "docs_with_vectors": 0,
            "docs_skipped": 2, "docs_pending": 0
        });
        assert!(!vectors_whole(Some(&all_skipped)));

        // Partial backfill (docs_pending > 0) must still return false.
        let partial_pending = json!({
            "mode": "deferred", "state": "embedding", "counts_exact": true,
            "semantic_docs": 25_293, "docs_with_vectors": 25_290,
            "docs_skipped": 2, "docs_pending": 1
        });
        assert!(!vectors_whole(Some(&partial_pending)));

        // Unconfirmed counts still return false even with skipped docs.
        let not_exact = json!({
            "mode": "deferred", "state": "scanning", "counts_exact": false,
            "semantic_docs": 25_293, "docs_with_vectors": 25_291,
            "docs_skipped": 2, "docs_pending": 0
        });
        assert!(!vectors_whole(Some(&not_exact)));

        let status = json!({
            "indices": {
                "ax-code": whole_with_skipped,
                "ax-all-skipped": all_skipped,
                "ax-partial": partial_pending
            },
            "totals": {
                "semantic_docs": 50_588,
                "docs_with_vectors": 50_581,
                "docs_skipped": 6,
                "docs_pending": 1,
                "backfilling": ["ax-code", "ax-all-skipped", "ax-partial"]
            }
        });
        assert_eq!(
            backfilling_indices(&status),
            HashSet::from(["ax-all-skipped", "ax-partial"].map(str::to_string))
        );
    }

    #[test]
    fn vector_coverage_surfaces_skipped_docs_cleanly() {
        let with_totals_skipped = json!({
            "indices": {
                "ax-code": {
                    "mode": "deferred", "state": "incomplete", "counts_exact": true,
                    "semantic_docs": 25_293, "docs_with_vectors": 25_291,
                    "docs_skipped": 2, "docs_pending": 0
                }
            },
            "totals": {
                "semantic_docs": 25_293, "docs_with_vectors": 25_291,
                "docs_skipped": 2, "docs_pending": 0,
                "backfilling": ["ax-code"], "coverage_pct": 99.9
            }
        });
        let v = vector_coverage(&with_totals_skipped).unwrap();
        assert_eq!(v["coverage_pct"], 99.9);
        assert_eq!(v["docs_with_vectors"], 25_291);
        assert_eq!(v["docs_skipped"], 2);
        assert_eq!(v["semantic_docs"], 25_293);
        assert_eq!(v["backfilling"], json!([]));
        let note = v["note"].as_str().unwrap();
        assert!(
            note.contains("permanently skipped") && !note.contains("still being computed"),
            "{note}"
        );

        // Falls back to per-index `docs_skipped` when `totals` omits it.
        let per_index_only = json!({
            "indices": {
                "ax-code": {
                    "mode": "deferred", "state": "complete", "counts_exact": true,
                    "semantic_docs": 25_293, "docs_with_vectors": 25_291,
                    "docs_skipped": 2, "docs_pending": 0
                }
            },
            "totals": {
                "semantic_docs": 25_293, "docs_with_vectors": 25_291,
                "docs_pending": 0, "backfilling": []
            }
        });
        let v = vector_coverage(&per_index_only).unwrap();
        assert_eq!(v["coverage_pct"], 99.9);
        assert_eq!(v["docs_skipped"], 2);
        assert!(v["note"].as_str().unwrap().contains("permanently skipped"));

        // While backfill is still running, both pending note and skipped count surface.
        let partial_with_skipped = json!({
            "indices": {
                "ax-code": {
                    "mode": "deferred", "state": "embedding", "counts_exact": true,
                    "semantic_docs": 25_293, "docs_with_vectors": 10_000,
                    "docs_skipped": 2, "docs_pending": 15_291
                }
            },
            "totals": {
                "semantic_docs": 25_293, "docs_with_vectors": 10_000,
                "docs_skipped": 2, "docs_pending": 15_291,
                "backfilling": ["ax-code"], "coverage_pct": 39.5
            }
        });
        let v = vector_coverage(&partial_with_skipped).unwrap();
        assert_eq!(v["docs_skipped"], 2);
        assert_eq!(v["backfilling"], json!(["ax-code"]));
        assert!(v["note"].as_str().unwrap().contains("still being computed"));
    }

    #[test]
    fn mode_is_validated() {
        assert_eq!(opt_mode(&json!({})), Ok(Mode::Auto));
        assert_eq!(opt_mode(&json!({"mode": "bm25"})), Ok(Mode::Bm25));
        assert!(opt_mode(&json!({"mode": "semantic"})).is_err());
        assert!(opt_mode(&json!({"mode": 1})).is_err());
    }

    #[test]
    fn a_top_bm25_file_keeps_a_place_whatever_rrf_says() {
        // BM25 puts only.rs first; the semantic leg agrees with BM25 on six
        // other files, which all outscore it after RRF.
        let bm25: Vec<Value> = std::iter::once(hit("i", "o", "only.rs"))
            .chain((0..6).map(|n| hit("i", &format!("b{n}"), &format!("m{n}.md"))))
            .collect();
        let semantic: Vec<Value> = (0..6)
            .map(|n| hit("i", &format!("s{n}"), &format!("m{n}.md")))
            .collect();
        let mut fused = rrf(&bm25, &semantic);
        let pos = |f: &Vec<(Value, bool)>| {
            let mut files: Vec<String> = Vec::new();
            for (h, _) in f {
                let p = path_of(h).unwrap();
                if !files.contains(&p) {
                    files.push(p);
                }
            }
            files.iter().position(|p| p == "only.rs").unwrap()
        };
        assert!(pos(&fused) > LEXICAL_AT, "{}", pos(&fused));
        lexical_floor(&mut fused, &bm25);
        assert_eq!(pos(&fused), LEXICAL_AT);
        assert_eq!(fused.len(), 13);
    }

    #[test]
    fn rrf_rewards_agreement_and_keeps_the_bm25_copy() {
        let bm25 = vec![hit("i", "a", "a.rs"), hit("i", "b", "b.rs")];
        let mut sem_b = hit("i", "b", "b.rs");
        sem_b["fields"] = json!({"_passage": [{"field": "body", "ordinal": 9}]});
        let semantic = vec![sem_b, hit("i", "c", "c.rs")];
        let fused = rrf(&bm25, &semantic);
        let ids: Vec<&str> = fused
            .iter()
            .map(|(h, _)| h["_id"].as_str().unwrap())
            .collect();
        // b is in both lists (1/62 + 1/61) and beats a (1/61) and c (1/62).
        assert_eq!(ids, ["b", "a", "c"]);
        assert!(!fused[0].1, "b came from BM25 too");
        assert!(fused[0].0.get("fields").is_none(), "the BM25 copy is kept");
        assert!(fused[2].1, "c is semantic-only");
        let expected = 1.0 / 62.0 + 1.0 / 61.0;
        assert!((fused[0].0["_score"].as_f64().unwrap() - expected).abs() < 1e-12);
    }

    /// Two sections of one long file, one per leg, rank that file above a
    /// file each leg puts second, and the file's sections stay together.
    #[test]
    fn rrf_fuses_files_so_two_sections_of_one_file_count_as_agreement() {
        let bm25 = vec![
            hit("i", "big@1", "big.rs"),
            hit("i", "small", "small.rs"),
            hit("i", "other", "other.rs"),
        ];
        let semantic = vec![
            hit("i", "big@500", "big.rs"),
            hit("i", "small", "small.rs"),
            hit("i", "other", "other.rs"),
        ];
        let fused = rrf(&bm25, &semantic);
        let ids: Vec<&str> = fused
            .iter()
            .map(|(h, _)| h["_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["big@1", "big@500", "small", "other"]);
        let expected = 2.0 / 61.0;
        assert!((fused[0].0["_score"].as_f64().unwrap() - expected).abs() < 1e-12);
        assert_eq!(fused[0].0["_score"], fused[1].0["_score"]);
        assert!(
            fused[1].1,
            "the second section came from the semantic leg only"
        );
        // A path in another index is another unit.
        let fused = rrf(&[hit("i", "a", "a.rs")], &[hit("j", "a2", "a.rs")]);
        assert!((fused[0].0["_score"].as_f64().unwrap() - 1.0 / 61.0).abs() < 1e-12);
    }

    #[test]
    fn the_anchor_lookup_reads_only_the_indices_that_hold_the_hits() {
        let fused = vec![
            (hit("ax-docs", "a", "a.rs"), true),
            (hit("ax-logs", "b", "b.log"), false),
            (hit("ax-docs", "c", "c.rs"), true),
            (hit("ax-notes", "d", "d.md"), true),
        ];
        assert_eq!(
            anchor_indices(&fused, &[0, 2, 3], "ax-*"),
            "ax-docs,ax-notes"
        );
        assert_eq!(anchor_indices(&fused, &[], "ax-*"), "ax-*");
        let unnamed = vec![(json!({"_id": "x", "_source": {"ax_path": "x.rs"}}), true)];
        assert_eq!(anchor_indices(&unnamed, &[0], "ax-*"), "ax-*");
    }

    #[test]
    fn a_semantic_passage_is_re_anchored_on_file_lines() {
        let mut h = json!({
            "_index": "i", "_id": "a",
            "_source": {"ax_path": "a.rs", "start_line": 1},
            "fields": {"_passage": [{"field": "body", "ordinal": 3, "start_offset": 12, "end_offset": 20, "text": "fn b() {}"}]}
        });
        let stored = json!({"body": "line1\nline2\nfn b() {}\n"});
        assert!(anchor_semantic_passage(&mut h, &stored));
        assert_eq!(h["fields"]["_passage"][0]["ordinal"], 2);
        assert_eq!(h["match_line"], 3);
        // A record with no `start_line` keeps its passage but cites no line.
        let mut row = h.clone();
        row["_source"] = json!({"ax_path": "rows.jsonl"});
        row.as_object_mut().unwrap().remove("match_line");
        assert!(anchor_semantic_passage(&mut row, &stored));
        assert!(row.get("match_line").is_none());
        // An offset past the stored text is not guessed.
        let mut far = h.clone();
        far["fields"]["_passage"][0]["start_offset"] = json!(999);
        assert!(!anchor_semantic_passage(&mut far, &stored));
    }
}
