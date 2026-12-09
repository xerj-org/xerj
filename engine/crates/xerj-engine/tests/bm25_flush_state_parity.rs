//! One corpus, one query, one `_score` — whatever the corpus' flush state.
//!
//! A `match` scored by the segment FTS executor gets ES BM25
//! (`idf × tf_norm` against index-wide statistics). The same `match` on a
//! document still in the memtable, or inside a query shape the projection
//! cannot lower (a scoring `range` beside it, a `must_not` it cannot push
//! down), went through the stored-document scan, whose scorer had no IDF and
//! no length norm (`1 + ln(1 + tf)`), and then through a page-local IDF
//! rescore. So `bool{should:[match, constant_score{…must_not:[range]}]}`
//! scored a buffered doc 1.6931 for `alpha`, the flushed copy 0.2943, and a
//! half-flushed index a third number (0.1234) — a watch index that re-indexes
//! files as an agent edits them re-ranked every document it touched.
//!
//! Two smaller divergences rode along: the memtable-only scorer used every
//! buffered document as `N` (a segment counts the documents that HAVE the
//! field), and it scored the true field length where a segment scores the
//! quantised norm (exact below 24 tokens only).
//!
//! Each shape below runs against four states of the same corpus — all in the
//! memtable, one segment, half flushed, several segments — and must give the
//! same hits, scores (f32 tolerance) and order in every state. The
//! single-segment scores of `match` are also pinned to hand-computed ES BM25.

use serde_json::{json, Value};
use tempfile::TempDir;
use xerj_common::config::Config;
use xerj_common::types::{FieldConfig, FieldType, Schema};
use xerj_engine::Engine;
use xerj_query::parse_request;

/// 45 distinct tokens: long enough that a segment stores a quantised norm.
const LONG: &str = "alpha a01 a02 a03 a04 a05 a06 a07 a08 a09 a10 a11 a12 a13 a14 a15 \
                    a16 a17 a18 a19 a20 a21 a22 a23 a24 a25 a26 a27 a28 a29 a30 a31 a32 \
                    a33 a34 a35 a36 a37 a38 a39 a40 a41 a42 a43 a44";

fn docs() -> Vec<(&'static str, Value)> {
    vec![
        ("big", json!({"t": "alpha beta", "n": 10089, "k": "x"})),
        ("small", json!({"t": "alpha beta", "n": 5, "k": "y"})),
        ("plain", json!({"t": "alpha", "n": 5, "k": "y"})),
        (
            "other",
            json!({"t": "gamma delta epsilon", "n": 1, "k": "z"}),
        ),
        ("nofield", json!({"n": 2, "k": "z"})),
        (
            "long",
            json!({"t": "alpha gamma gamma delta beta epsilon zeta", "n": 50, "k": "x"}),
        ),
        (
            "rep",
            json!({"t": "alpha alpha alpha beta", "n": 7000, "k": "w"}),
        ),
        ("verylong", json!({"t": LONG, "n": 3, "k": "v"})),
        (
            "arr",
            json!({"t": ["beta gamma", "alpha"], "n": 9, "k": "v"}),
        ),
    ]
}

#[derive(Clone, Copy, Debug)]
enum State {
    Memtable,
    OneSegment,
    HalfFlushed,
    Segments,
}

async fn seed(state: State) -> (TempDir, std::sync::Arc<xerj_engine::Index>) {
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
    engine.create_index("parity", schema).unwrap();
    let idx = engine.get_index("parity").unwrap();
    for (i, (id, doc)) in docs().into_iter().enumerate() {
        idx.index_document(Some(id.to_string()), doc).await.unwrap();
        match state {
            State::HalfFlushed if i == 3 => idx.flush().await.unwrap(),
            State::Segments if i % 3 == 2 => idx.flush().await.unwrap(),
            _ => {}
        }
    }
    if matches!(state, State::OneSegment | State::Segments) {
        idx.flush().await.unwrap();
    }
    (dir, idx)
}

async fn ranked(idx: &xerj_engine::Index, query: &Value) -> Vec<(String, f32)> {
    let req = parse_request(&json!({"query": query, "size": 20})).expect("parse_request");
    idx.search(&req)
        .await
        .unwrap()
        .hits
        .into_iter()
        .map(|h| (h.id, h.score))
        .collect()
}

fn gated(exclusion: Value) -> Value {
    json!({"constant_score": {
        "filter": {"bool": {
            "filter": [{"match": {"t": {"query": "alpha beta", "operator": "and"}}}],
            "must_not": [exclusion]
        }},
        "boost": 1000
    }})
}

fn shapes() -> Vec<(&'static str, Value)> {
    let alpha = json!({"match": {"t": "alpha"}});
    vec![
        ("match", alpha.clone()),
        ("match two terms", json!({"match": {"t": "alpha gamma"}})),
        (
            "should match + gated(range)",
            json!({"bool": {"should": [alpha.clone(), gated(json!({"range": {"n": {"gt": 8000}}}))]}}),
        ),
        (
            "should match + gated(term)",
            json!({"bool": {"should": [alpha.clone(), gated(json!({"term": {"k": "x"}}))]}}),
        ),
        (
            "must match + should gated(range)",
            json!({"bool": {"must": [alpha.clone()], "should": [gated(json!({"range": {"n": {"gt": 8000}}}))]}}),
        ),
        (
            "should match + range",
            json!({"bool": {"should": [alpha.clone(), {"range": {"n": {"lt": 100}}}]}}),
        ),
        (
            "must match + should range",
            json!({"bool": {"must": [alpha.clone()], "should": [{"range": {"n": {"lt": 100}}}]}}),
        ),
        (
            "should two matches",
            json!({"bool": {"should": [alpha.clone(), {"match": {"t": "beta"}}]}}),
        ),
        (
            "should two matches + must_not range",
            json!({"bool": {"should": [alpha.clone(), {"match": {"t": "beta"}}],
                             "must_not": [{"range": {"n": {"gt": 8000}}}]}}),
        ),
        (
            "must + should + must_not bool(range)",
            json!({"bool": {"must": [alpha.clone()], "should": [{"match": {"t": "beta"}}],
                             "must_not": [{"bool": {"filter": [{"range": {"n": {"gte": 8000, "lte": 20000}}}]}}]}}),
        ),
        (
            "nested bool + filter",
            json!({"bool": {"must": [{"bool": {"should": [alpha.clone(), {"match": {"t": "gamma"}}]}}],
                             "filter": [{"range": {"n": {"lt": 8000}}}]}}),
        ),
        (
            "should match + prefix",
            json!({"bool": {"should": [alpha.clone(), {"prefix": {"k": "x"}}]}}),
        ),
        (
            "should match + exists",
            json!({"bool": {"should": [alpha.clone(), {"exists": {"field": "k"}}]}}),
        ),
        (
            "boosted match + range",
            json!({"bool": {"should": [{"match": {"t": {"query": "alpha", "boost": 2.0}}},
                                        {"range": {"n": {"lt": 10}}}]}}),
        ),
        (
            "term on text + range",
            json!({"bool": {"should": [{"term": {"t": "gamma"}}, {"range": {"n": {"lt": 10}}}]}}),
        ),
        (
            "dis_max match + filter bool",
            json!({"dis_max": {"queries": [alpha.clone(),
                                           {"bool": {"filter": [{"range": {"n": {"lt": 10}}}]}}]}}),
        ),
        // Doc-values predicates (`range` on a long, `exists`) at depth,
        // the agent deepen read's shape: they project onto the FTS path on
        // flushed segments and must score as the scan does.
        (
            "should match + bool(filter term + range)",
            json!({"bool": {"should": [alpha.clone(),
                                        {"bool": {"filter": [{"term": {"k": "x"}}, {"range": {"n": {"lte": 100}}}]}}]}}),
        ),
        (
            "deepen: filter bool of path clauses + exists, should match",
            json!({"bool": {
                "filter": [
                    {"bool": {"should": [
                        {"bool": {"filter": [{"term": {"k": "y"}}, {"range": {"n": {"gte": 5}}}, {"range": {"n": {"lte": 5}}}]}},
                        {"bool": {"filter": [{"term": {"k": "z"}}], "must_not": [{"exists": {"field": "t"}}]}},
                        {"bool": {"filter": [{"term": {"k": "w"}}], "must_not": [{"prefix": {"k": "q"}}]}}
                    ], "minimum_should_match": 1}},
                    {"exists": {"field": "n"}}
                ],
                "should": [{"match": {"t": "alpha beta"}}]
            }}),
        ),
        (
            "should match + exists text",
            json!({"bool": {"should": [alpha.clone(), {"exists": {"field": "t"}}]}}),
        ),
        (
            "must match + filter range + must_not exists",
            json!({"bool": {"must": [alpha.clone()], "filter": [{"range": {"n": {"gte": 5, "lt": 8000}}}],
                             "must_not": [{"exists": {"field": "nope"}}]}}),
        ),
        (
            "should match + boosted range",
            json!({"bool": {"should": [alpha.clone(), {"range": {"n": {"gte": 9, "boost": 2.5}}}]}}),
        ),
        (
            "multi_match most_fields",
            json!({"multi_match": {"query": "alpha gamma", "fields": ["t"], "type": "most_fields"}}),
        ),
    ]
}

fn assert_same(shape: &str, state: State, got: &[(String, f32)], want: &[(String, f32)]) {
    let ids = |v: &[(String, f32)]| v.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
    assert_eq!(
        ids(got),
        ids(want),
        "{shape}: {state:?} ranks differently from one segment\n got  {got:?}\n want {want:?}"
    );
    for ((id, g), (_, w)) in got.iter().zip(want) {
        assert!(
            (g - w).abs() <= 1e-5 * w.abs().max(1.0),
            "{shape}: {state:?} scores {id} {g}, one segment {w}\n got  {got:?}\n want {want:?}"
        );
    }
}

#[tokio::test]
async fn every_flush_state_scores_the_same() {
    let mut per_state = Vec::new();
    for state in [
        State::OneSegment,
        State::Memtable,
        State::HalfFlushed,
        State::Segments,
    ] {
        let (dir, idx) = seed(state).await;
        let mut out = Vec::new();
        for (name, q) in shapes() {
            out.push((name, ranked(&idx, &q).await));
        }
        per_state.push((state, out, dir));
    }
    let (_, want, _) = &per_state[0];
    for (state, got, _) in &per_state[1..] {
        for ((name, g), (_, w)) in got.iter().zip(want) {
            assert!(!w.is_empty(), "{name}: no hits");
            assert_same(name, *state, g, w);
        }
    }
}

/// ES BM25 (Lucene's legacy `(k1 + 1)` numerator ES keeps): `idf × tf × 2.2 /
/// (tf + 1.2 × (0.25 + 0.75 × dl / avgdl))`, `idf = ln(1 + (N − df + 0.5) /
/// (df + 0.5))`, N = documents with the field.
fn es_bm25(n: f32, df: f32, tf: f32, dl: f32, avgdl: f32) -> f32 {
    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
    idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * dl / avgdl))
}

#[tokio::test]
async fn match_scores_are_es_bm25_in_every_state() {
    // Field `t`: 8 documents have it (not `nofield`); lengths 2, 2, 1, 3, 7,
    // 4, 45, 3 (`arr`: two values of 2 + 1 tokens).
    let sum_dl = (2 + 2 + 1 + 3 + 7 + 4 + 45 + 3) as f32;
    let avgdl = sum_dl / 8.0;
    // `alpha` is in 7 of them. `verylong` (45 tokens) scores with the norm a
    // segment stores for 45: 44 (Lucene's 4-bit-mantissa scale).
    let expect = [
        ("big", es_bm25(8.0, 7.0, 1.0, 2.0, avgdl)),
        ("plain", es_bm25(8.0, 7.0, 1.0, 1.0, avgdl)),
        ("long", es_bm25(8.0, 7.0, 1.0, 7.0, avgdl)),
        ("rep", es_bm25(8.0, 7.0, 3.0, 4.0, avgdl)),
        ("verylong", es_bm25(8.0, 7.0, 1.0, 44.0, avgdl)),
        ("arr", es_bm25(8.0, 7.0, 1.0, 3.0, avgdl)),
    ];
    let alpha = json!({"match": {"t": "alpha"}});
    let should_range =
        json!({"bool": {"should": [alpha.clone(), {"range": {"n": {"gt": 100000}}}]}});
    for state in [
        State::OneSegment,
        State::Memtable,
        State::HalfFlushed,
        State::Segments,
    ] {
        let (_dir, idx) = seed(state).await;
        for q in [&alpha, &should_range] {
            let got = ranked(&idx, q).await;
            for (id, want) in expect {
                let score = got
                    .iter()
                    .find(|(h, _)| h == id)
                    .unwrap_or_else(|| panic!("{state:?} {q}: no {id} in {got:?}"))
                    .1;
                assert!(
                    (score - want).abs() < 1e-5,
                    "{state:?} {q}: {id} scored {score}, ES BM25 {want}"
                );
            }
        }
    }
}
