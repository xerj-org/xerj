//! A `must_not` `range` inside a scoring `should` clause must keep that clause
//! from matching — and from scoring — the excluded documents.
//!
//! Reported shape (reproduced on two nodes):
//!
//! ```json
//! {"bool": {"should": [
//!   {"multi_match": {"query": "…", "type": "most_fields"}},
//!   {"constant_score": {"boost": 1000, "filter": {"bool": {
//!     "filter":   [{"multi_match": {"query": "…", "operator": "and"}}],
//!     "must_not": [{"range": {"end_line": {"gt": 8000}}}]}}}}]}}
//! ```
//!
//! returned a document with `end_line: 10089` scored `13 + 1000`. A `range`
//! has no postings, so on a flushed segment the FTS projection skips the
//! `must_not` and relies on the residual gate (`doc_matches_query` over the
//! whole query) to re-exclude. That gate only decides MEMBERSHIP of the whole
//! query; the document matches through the other `should`, so it survives —
//! carrying the boost of a clause it does not match.
//!
//! ES semantics: a `bool` sums the scores of the clauses a document actually
//! matches; `constant_score` matches exactly what its filter matches.

use std::collections::HashMap;

use serde_json::{json, Value};
use tempfile::TempDir;
use xerj_common::config::Config;
use xerj_common::types::{FieldConfig, FieldType, Schema};
use xerj_engine::{Engine, Index};
use xerj_query::parse_request;

async fn seed(name: &str, flush: bool) -> (TempDir, std::sync::Arc<Index>) {
    let dir = TempDir::new().unwrap();
    let mut config = Config::default();
    config.server.data_dir = dir.path().to_str().unwrap().to_string();
    let engine = Engine::new(config).expect("engine::new");
    let mut schema = Schema::empty();
    schema.fields.push(FieldConfig::new("t", FieldType::Text));
    schema.fields.push(FieldConfig::new("n", FieldType::Long));
    schema
        .fields
        .push(FieldConfig::new("k", FieldType::Keyword));
    engine.create_index(name, schema).unwrap();
    let idx = engine.get_index(name).unwrap();
    for (id, t, n, k) in [
        ("big", "alpha beta", 10089, "x"),
        ("small", "alpha beta", 5, "y"),
        ("plain", "alpha", 5, "y"),
    ] {
        idx.index_document(Some(id.to_string()), json!({ "t": t, "n": n, "k": k }))
            .await
            .unwrap();
    }
    if flush {
        idx.flush().await.unwrap();
    }
    (dir, idx)
}

async fn scores(idx: &Index, query: Value) -> HashMap<String, f32> {
    let req = parse_request(&json!({"query": query, "size": 10})).expect("parse_request");
    idx.search(&req)
        .await
        .unwrap()
        .hits
        .into_iter()
        .map(|h| (h.id, h.score))
        .collect()
}

fn alpha() -> Value {
    json!({"match": {"t": "alpha"}})
}

fn gated_beta(exclusion: Value) -> Value {
    json!({"constant_score": {
        "filter": {"bool": {
            "filter": [{"match": {"t": {"query": "alpha beta", "operator": "and"}}}],
            "must_not": [exclusion]
        }},
        "boost": 1000
    }})
}

fn assert_close(label: &str, actual: Option<&f32>, expected: f32) {
    let actual = *actual.unwrap_or_else(|| panic!("{label}: missing hit"));
    assert!(
        (actual - expected).abs() < 1e-3,
        "{label}: _score is {actual}, expected {expected}"
    );
}

/// `big` and `small` hold the same text, so whatever `alpha` scores them is
/// equal; the only score gap ES allows is the constant clause's boost, which
/// `small` matches and `big` (excluded) does not. Every path also scores the
/// `alpha` clause with the same exact BM25 as `alpha` alone: `big` scores
/// exactly its `alpha`-only score and `small` that plus 1000, flushed or not
/// (the stored-doc scan that answers the memtable and the residual shapes
/// used to score text without IDF — see `bm25_flush_state_parity.rs`).
async fn check(flush: bool, exclusion: Value) {
    let label = format!("flush={flush} must_not={exclusion}");
    let (_dir, idx) = seed("mn-range-should", flush).await;
    let base = scores(&idx, alpha()).await;
    assert_eq!(base.len(), 3, "{label}: {base:?}");

    // The clause alone: the exclusion holds.
    let alone = scores(&idx, gated_beta(exclusion.clone())).await;
    assert_eq!(alone.len(), 1, "{label}: clause alone {alone:?}");
    assert_close(&format!("{label}: alone small"), alone.get("small"), 1000.0);

    // Beside a scoring `should` (or `must`): the excluded doc is still a hit
    // (through `alpha`) but must NOT carry the constant clause's boost.
    for (shape, query) in [
        (
            "should",
            json!({"bool": {"should": [alpha(), gated_beta(exclusion.clone())]}}),
        ),
        (
            "must+should",
            json!({"bool": {"must": [alpha()], "should": [gated_beta(exclusion.clone())]}}),
        ),
    ] {
        let got = scores(&idx, query).await;
        assert_eq!(got.len(), 3, "{label} {shape}: {got:?}");
        let big = *got.get("big").expect("big");
        let small = *got.get("small").expect("small");
        assert!(
            big < 1000.0,
            "{label} {shape}: excluded doc carries the boost: {got:?}"
        );
        assert_close(
            &format!("{label} {shape}: small - big"),
            Some(&(small - big)),
            1000.0,
        );
        assert_close(&format!("{label} {shape}: big"), Some(&big), base["big"]);
        assert_close(
            &format!("{label} {shape}: small"),
            Some(&small),
            base["small"] + 1000.0,
        );
        assert_close(
            &format!("{label} {shape}: plain"),
            got.get("plain"),
            base["plain"],
        );
    }
}

#[tokio::test]
async fn must_not_range_in_should_after_flush() {
    check(true, json!({"range": {"n": {"gt": 8000}}})).await;
}

#[tokio::test]
async fn must_not_range_in_should_memtable() {
    check(false, json!({"range": {"n": {"gt": 8000}}})).await;
}

/// The control the report names: a `must_not` `term` projects to postings and
/// was already honoured.
#[tokio::test]
async fn must_not_term_in_should_after_flush() {
    check(true, json!({"term": {"k": "x"}})).await;
}

/// Any other non-projecting exclusion takes the same residual path.
#[tokio::test]
async fn must_not_bool_range_in_should_after_flush() {
    check(
        true,
        json!({"bool": {"filter": [{"range": {"n": {"gte": 8000, "lte": 20000}}}]}}),
    )
    .await;
}

#[tokio::test]
async fn must_not_term_in_should_memtable() {
    check(false, json!({"term": {"k": "x"}})).await;
}
