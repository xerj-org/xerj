//! BM25 relevance scoring — identical constants and formula to Elasticsearch/Lucene.
//!
//! ## Formula
//!
//! ```text
//! score(q, d) = Σ_t [ IDF(t) * TF(t, d) ]
//!
//! IDF(t) = ln(1 + (N - n_t + 0.5) / (n_t + 0.5))
//!
//! TF(t, d) = (tf * (k1 + 1)) / (tf + k1 * (1 - b + b * (dl / avgdl)))
//! ```
//!
//! Where:
//! - `N`    = total number of documents in the segment
//! - `n_t`  = number of documents containing term `t` (doc frequency)
//! - `tf`   = term frequency in document `d`
//! - `dl`   = document length (number of tokens in the field)
//! - `avgdl`= average document length across the segment
//! - `k1`   = 1.2  (term frequency saturation parameter)
//! - `b`    = 0.75 (length normalization parameter)
//!
//! These defaults match Elasticsearch's `BM25Similarity` exactly.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Default term-frequency saturation constant (ES default = 1.2).
pub const DEFAULT_K1: f32 = 1.2;
/// Default length normalization constant (ES default = 0.75).
pub const DEFAULT_B: f32 = 0.75;

// ── Scorer ────────────────────────────────────────────────────────────────────

/// Stateless BM25 scorer seeded with per-segment statistics.
///
/// Create one instance per field per segment and reuse it for every query term.
#[derive(Debug, Clone)]
pub struct Bm25Scorer {
    /// Term frequency saturation (k₁ in the BM25 formula).
    pub k1: f32,
    /// Length normalization factor (b in the BM25 formula).
    pub b: f32,
    /// Average field length across all documents in the segment.
    pub avg_dl: f32,
    /// Total number of documents in the segment (for IDF).
    pub total_docs: u64,
}

impl Bm25Scorer {
    /// Creates a scorer with Elasticsearch-compatible defaults.
    pub fn new(avg_dl: f32, total_docs: u64) -> Self {
        Self {
            k1: DEFAULT_K1,
            b: DEFAULT_B,
            avg_dl,
            total_docs,
        }
    }

    /// Creates a scorer with custom k1/b parameters.
    pub fn with_params(k1: f32, b: f32, avg_dl: f32, total_docs: u64) -> Self {
        Self {
            k1,
            b,
            avg_dl,
            total_docs,
        }
    }

    /// Compute IDF for a term.
    ///
    /// Uses the Lucene smoothed IDF formula:
    /// `IDF = ln(1 + (N - n + 0.5) / (n + 0.5))`
    ///
    /// This is always positive and never zero, even for very common terms.
    #[inline]
    pub fn idf(&self, doc_freq: u64) -> f32 {
        let n = self.total_docs as f32;
        let df = doc_freq as f32;
        ((1.0 + (n - df + 0.5) / (df + 0.5)).ln()).max(0.0)
    }

    /// Compute the TF normalization factor.
    ///
    /// `TF_norm = (tf * (k1 + 1)) / (tf + k1 * (1 - b + b * dl/avgdl))`
    #[inline]
    pub fn tf_norm(&self, term_freq: u32, doc_length: u32) -> f32 {
        let tf = term_freq as f32;
        let dl = doc_length as f32;
        let avg = self.avg_dl.max(1.0);
        let norm = self.k1 * (1.0 - self.b + self.b * (dl / avg));
        (tf * (self.k1 + 1.0)) / (tf + norm)
    }

    /// Score a single (term, document) pair.
    ///
    /// # Arguments
    /// * `doc_freq`    — number of documents in the segment containing this term
    /// * `term_freq`   — occurrences of the term in the candidate document
    /// * `doc_length`  — field length of the candidate document (in tokens)
    #[inline]
    pub fn score_term(&self, doc_freq: u64, term_freq: u32, doc_length: u32) -> f32 {
        self.idf(doc_freq) * self.tf_norm(term_freq, doc_length)
    }

    /// Score a single `(term, document)` pair using a precomputed `idf` (from
    /// [`Self::idf`]), hoisting the transcendental `ln()` out of hot postings
    /// loops while remaining bit-identical to [`Self::score_term`].
    #[inline]
    pub fn score_term_with_idf(&self, idf: f32, term_freq: u32, doc_length: u32) -> f32 {
        idf * self.tf_norm(term_freq, doc_length)
    }

    /// Score with a full explanation breakdown.
    pub fn score_term_explain(
        &self,
        term: &str,
        doc_freq: u64,
        term_freq: u32,
        doc_length: u32,
    ) -> ScoreBreakdown {
        let idf = self.idf(doc_freq);
        let tf = self.tf_norm(term_freq, doc_length);
        let score = idf * tf;

        ScoreBreakdown {
            score,
            term: term.to_owned(),
            idf,
            tf_norm: tf,
            term_freq,
            doc_freq,
            doc_length,
            avg_dl: self.avg_dl,
            total_docs: self.total_docs,
            k1: self.k1,
            b: self.b,
        }
    }
}

// ── Explanation ───────────────────────────────────────────────────────────────

/// Detailed breakdown of how a BM25 score was computed.
///
/// Matches the structure of Elasticsearch's `_explain` API response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    /// Final BM25 score = `idf * tf_norm`.
    pub score: f32,
    /// The term that generated this contribution.
    pub term: String,
    /// Inverse document frequency component.
    pub idf: f32,
    /// Normalized term frequency component.
    pub tf_norm: f32,
    /// Raw term frequency in the document.
    pub term_freq: u32,
    /// Number of documents containing this term in the segment.
    pub doc_freq: u64,
    /// Length of the field in the document (tokens).
    pub doc_length: u32,
    /// Average field length across the segment.
    pub avg_dl: f32,
    /// Total documents in the segment.
    pub total_docs: u64,
    /// k1 parameter used.
    pub k1: f32,
    /// b parameter used.
    pub b: f32,
}

impl ScoreBreakdown {
    /// Render a human-readable description similar to ES `_explain`.
    pub fn describe(&self) -> String {
        format!(
            "score({term}) = {score:.6} = idf({idf:.6}) * tf_norm({tf_norm:.6})\n\
             idf = ln(1 + ({N} - {n} + 0.5) / ({n} + 0.5))\n\
             tf_norm = ({tf} * ({k1} + 1)) / ({tf} + {k1} * (1 - {b} + {b} * ({dl} / {avgdl})))",
            term = self.term,
            score = self.score,
            idf = self.idf,
            tf_norm = self.tf_norm,
            N = self.total_docs,
            n = self.doc_freq,
            tf = self.term_freq,
            k1 = self.k1,
            b = self.b,
            dl = self.doc_length,
            avgdl = self.avg_dl,
        )
    }
}

/// Aggregated score explanation for a multi-term query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryExplanation {
    /// Sum of all per-term scores.
    pub total_score: f32,
    /// Per-term breakdowns.
    pub term_breakdowns: Vec<ScoreBreakdown>,
}

impl QueryExplanation {
    pub fn new(breakdowns: Vec<ScoreBreakdown>) -> Self {
        let total_score = breakdowns.iter().map(|b| b.score).sum();
        Self {
            total_score,
            term_breakdowns: breakdowns,
        }
    }
}

// ── Field stats (per segment, per field) ─────────────────────────────────────

/// Aggregated field-level statistics needed to construct a `Bm25Scorer`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FieldStats {
    /// Total number of documents that have this field.
    pub total_docs: u64,
    /// Sum of all field lengths (in tokens) across all documents.
    pub total_field_length: u64,
}

impl FieldStats {
    pub fn avg_field_length(&self) -> f32 {
        if self.total_docs == 0 {
            return 0.0;
        }
        self.total_field_length as f32 / self.total_docs as f32
    }

    pub fn to_scorer(&self) -> Bm25Scorer {
        Bm25Scorer::new(self.avg_field_length(), self.total_docs)
    }

    pub fn to_scorer_with_params(&self, k1: f32, b: f32) -> Bm25Scorer {
        Bm25Scorer::with_params(k1, b, self.avg_field_length(), self.total_docs)
    }
}

/// `FieldStats` is additive: the union of two arms' statistics is the sum of
/// their doc counts and their total field lengths.  This is what makes an
/// index-wide [`CollectionStats`] a plain fold over the segments plus the
/// memtable (Lucene does the same fold in `IndexSearcher.fieldStats`, summing
/// `docCount`/`sumTotalTermFreq` over `reader.leaves()`).
impl std::ops::AddAssign<&FieldStats> for FieldStats {
    fn add_assign(&mut self, rhs: &FieldStats) {
        self.total_docs += rhs.total_docs;
        self.total_field_length += rhs.total_field_length;
    }
}

// ── Collection stats (index-wide: every segment + the memtable) ──────────────

/// Index-wide BM25 collection statistics — the union over every live scoring
/// arm (all segments **and** the memtable), for exactly the (field, term)
/// pairs one query needs.
///
/// ## Why this exists (#188)
///
/// BM25 is only comparable between two documents when both were scored
/// against the *same* `N`, `avgdl` and `doc_freq`.  Before this type each arm
/// scored against its own local statistics: every segment used its own
/// `FieldStats`, and the memtable used the union over its shards.  Two
/// consequences, both user-visible:
///
///  * **Overwriting a document promoted it.**  An overwrite moves the live
///    copy into the memtable; if it is the only doc there, `N = 1`,
///    `df = 1` and `dl/avgdl = 1`, so `idf = ln(4/3) = 0.2877` and
///    `tf_norm = 1.0` — a fixed 0.2877 that outranks almost any correctly
///    scored segment hit, regardless of the document's real length or the
///    corpus.
///  * **Scores depended on segment topology.**  The same corpus flushed into
///    1 segment vs 16 gave the same document scores differing by >3×,
///    because `avgdl`/`N` were per-segment.
///
/// Feeding one `CollectionStats` to every arm makes the score a function of
/// the index, not of where a document happens to be sitting.
///
/// ## Semantics
///
/// Statistics are **physical / ghost-inclusive** — tombstoned and superseded
/// versions still count until a merge purges them.  That matches Lucene (which
/// counts deleted docs in `docFreq`/`docCount` until they are merged away) and
/// the memtable's existing delete-aware aggregation.
///
/// `N` is the per-field *docs-with-field* count, not the index doc count —
/// the same pairing Lucene's `BM25Similarity.idfExplain` uses
/// (`fieldStats.docCount()` with `termStats.docFreq()`).
#[derive(Debug, Clone, Default)]
pub struct CollectionStats {
    /// Per-field union over every live arm.
    fields: rustc_hash::FxHashMap<String, FieldStats>,
    /// Index-wide doc_freq for exactly the (field, term) pairs the query needs,
    /// keyed as `field -> term -> df` so `df(field, term)` and `add_doc_freq`
    /// never allocate temporary `String`s on lookup/update.
    doc_freq: rustc_hash::FxHashMap<String, rustc_hash::FxHashMap<String, u64>>,
}

impl CollectionStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one arm's `FieldStats` for `field` into the union.
    pub fn add_field(&mut self, field: &str, stats: &FieldStats) {
        if stats.total_docs == 0 && stats.total_field_length == 0 {
            return;
        }
        match self.fields.get_mut(field) {
            Some(acc) => *acc += stats,
            None => {
                self.fields.insert(field.to_owned(), stats.clone());
            }
        }
    }

    /// Fold one arm's doc_freq for `(field, term)` into the union.
    pub fn add_doc_freq(&mut self, field: &str, term: &str, df: u64) {
        if df == 0 {
            return;
        }
        if let Some(terms) = self.doc_freq.get_mut(field) {
            if let Some(acc) = terms.get_mut(term) {
                *acc += df;
                return;
            }
            terms.insert(term.to_owned(), df);
            return;
        }
        let mut terms = rustc_hash::FxHashMap::default();
        terms.insert(term.to_owned(), df);
        self.doc_freq.insert(field.to_owned(), terms);
    }

    /// The union `FieldStats` for `field`, if any arm indexed it.
    #[inline]
    pub fn field(&self, field: &str) -> Option<&FieldStats> {
        self.fields.get(field)
    }

    /// A scorer seeded with the index-wide `avgdl` + `N` for `field`.
    ///
    /// `None` when no arm reported the field — callers must then fall back to
    /// their local statistics rather than score against `N = 0` (which would
    /// clamp every IDF to zero).
    #[inline]
    pub fn scorer(&self, field: &str) -> Option<Bm25Scorer> {
        self.fields
            .get(field)
            .filter(|s| s.total_docs > 0)
            .map(|s| s.to_scorer())
    }

    /// A scorer seeded with the index-wide `avgdl` + `N` for `field` and
    /// caller-chosen BM25 `(k1, b)` parameters (#1798).
    #[inline]
    pub fn scorer_with_params(&self, field: &str, k1: f32, b: f32) -> Option<Bm25Scorer> {
        self.fields
            .get(field)
            .filter(|s| s.total_docs > 0)
            .map(|s| s.to_scorer_with_params(k1, b))
    }

    /// Index-wide doc_freq for `(field, term)`; `None` when the pair was not
    /// collected (caller falls back to its local df).
    #[inline]
    pub fn df(&self, field: &str, term: &str) -> Option<u64> {
        self.doc_freq
            .get(field)
            .and_then(|terms| terms.get(term))
            .copied()
    }

    /// True when no arm contributed anything — the caller should use its
    /// local statistics unchanged.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.doc_freq.is_empty()
    }

    /// Per-field union view (used by the memtable arm, which needs `N` and
    /// `avgdl` separately from a `Bm25Scorer`).
    pub fn field_iter(&self) -> impl Iterator<Item = (&String, &FieldStats)> {
        self.fields.iter()
    }

    /// The `(field, term)` pairs this instance carries a df for — lets a
    /// caller that folded one arm's stats discover which terms that arm
    /// analysed, so the same set can be collected from the others.
    pub fn term_keys(&self) -> impl Iterator<Item = (&String, &String)> {
        self.doc_freq
            .iter()
            .flat_map(|(f, terms)| terms.keys().map(move |t| (f, t)))
    }
}

// ── Swappable scorer profile & custom scorer hook (#1798) ────────────────────

/// Per-posting context handed to a [`CustomScorer`] for a single
/// `(field, term, document)` match.
#[derive(Debug, Clone, Copy)]
pub struct TermScoreCtx<'a> {
    /// Name of the indexed field being scored.
    pub field: &'a str,
    /// Analyzed term text being scored.
    pub term: &'a str,
    /// Document frequency of `term` in `field` (index-wide when available).
    pub doc_freq: u64,
    /// Raw term frequency in the candidate document's `field`.
    pub term_freq: u32,
    /// Field length of the candidate document (in tokens).
    pub doc_length: u32,
    /// Average field length across documents containing `field`.
    pub avg_doc_length: f32,
    /// Total number of documents containing `field`.
    pub total_docs: u64,
    /// Effective query-level boost on this clause (`1.0` when unboosted).
    pub query_boost: f32,
}

/// Pluggable term-scoring hook for custom ranking functions and IR experiments (#1798).
///
/// Implementations must be `Send + Sync` so they can execute across rayon
/// segment workers and be shared across concurrent searches.
pub trait CustomScorer: Send + Sync {
    /// Score a single `(field, term, document)` posting match.
    fn score_term(&self, ctx: &TermScoreCtx<'_>) -> f32;

    /// Human-readable scorer identifier surfaced in explanations and eval reports.
    fn name(&self) -> &str {
        "custom"
    }
}

/// Configurable scoring profile for FTS queries (#1798).
///
/// Supports tuning BM25 `(k1, b)` saturation/length-normalization constants,
/// assigning per-field multiplicative weights, or combining both. The default
/// profile (`Bm25 { k1: 1.2, b: 0.75 }`) is bit-for-bit identical to
/// Elasticsearch-compatible [`Bm25Scorer::new`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ScoringProfile {
    /// BM25 with custom `(k1, b)` parameters and uniform field weights (`1.0`).
    Bm25 { k1: f32, b: f32 },
    /// Default BM25 (`k1 = 1.2, b = 0.75`) with per-field multiplicative weights.
    /// Fields absent from the map default to weight `1.0`.
    FieldWeights(BTreeMap<String, f32>),
    /// Combined custom BM25 `(k1, b)` and per-field multiplicative weights.
    Bm25Weighted {
        k1: f32,
        b: f32,
        field_weights: BTreeMap<String, f32>,
    },
}

impl Default for ScoringProfile {
    fn default() -> Self {
        Self::Bm25 {
            k1: DEFAULT_K1,
            b: DEFAULT_B,
        }
    }
}

impl ScoringProfile {
    /// Standard Elasticsearch-compatible BM25 (`k1 = 1.2, b = 0.75`).
    pub fn default_bm25() -> Self {
        Self::default()
    }

    /// BM25 with custom `(k1, b)` parameters.
    pub fn bm25(k1: f32, b: f32) -> Self {
        Self::Bm25 { k1, b }
    }

    /// Default BM25 with per-field weights.
    pub fn field_weights(weights: BTreeMap<String, f32>) -> Self {
        Self::FieldWeights(weights)
    }

    /// Combined custom BM25 `(k1, b)` and per-field weights.
    pub fn bm25_weighted(k1: f32, b: f32, field_weights: BTreeMap<String, f32>) -> Self {
        if field_weights.is_empty() {
            Self::Bm25 { k1, b }
        } else if k1.to_bits() == DEFAULT_K1.to_bits() && b.to_bits() == DEFAULT_B.to_bits() {
            Self::FieldWeights(field_weights)
        } else {
            Self::Bm25Weighted {
                k1,
                b,
                field_weights,
            }
        }
    }

    /// BM25 `k1` parameter for this profile.
    #[inline]
    pub fn k1(&self) -> f32 {
        match self {
            Self::Bm25 { k1, .. } | Self::Bm25Weighted { k1, .. } => *k1,
            Self::FieldWeights(_) => DEFAULT_K1,
        }
    }

    /// BM25 `b` parameter for this profile.
    #[inline]
    pub fn b(&self) -> f32 {
        match self {
            Self::Bm25 { b, .. } | Self::Bm25Weighted { b, .. } => *b,
            Self::FieldWeights(_) => DEFAULT_B,
        }
    }

    /// Multiplicative weight for `field` (`1.0` when not explicitly overridden).
    #[inline]
    pub fn field_weight(&self, field: &str) -> f32 {
        match self {
            Self::Bm25 { .. } => 1.0,
            Self::FieldWeights(w)
            | Self::Bm25Weighted {
                field_weights: w, ..
            } => w.get(field).copied().unwrap_or(1.0),
        }
    }

    /// Explicit per-field weight map, if any.
    #[inline]
    pub fn field_weights_map(&self) -> Option<&BTreeMap<String, f32>> {
        match self {
            Self::Bm25 { .. } => None,
            Self::FieldWeights(w)
            | Self::Bm25Weighted {
                field_weights: w, ..
            } => Some(w),
        }
    }

    /// True when this profile matches default BM25 (`k1 = 1.2, b = 0.75`) with
    /// no non-unit field weight overrides.
    pub fn is_default_bm25(&self) -> bool {
        self.k1().to_bits() == DEFAULT_K1.to_bits()
            && self.b().to_bits() == DEFAULT_B.to_bits()
            && self
                .field_weights_map()
                .is_none_or(|w| w.values().all(|&v| v.to_bits() == 1.0f32.to_bits()))
    }

    /// Construct a [`Bm25Scorer`] configured with this profile's `(k1, b)`.
    #[inline]
    pub fn scorer_for(&self, avg_dl: f32, total_docs: u64) -> Bm25Scorer {
        Bm25Scorer::with_params(self.k1(), self.b(), avg_dl, total_docs)
    }
}

impl CustomScorer for ScoringProfile {
    fn score_term(&self, ctx: &TermScoreCtx<'_>) -> f32 {
        let scorer = self.scorer_for(ctx.avg_doc_length, ctx.total_docs);
        let base = scorer.score_term(ctx.doc_freq, ctx.term_freq, ctx.doc_length);
        let w = self.field_weight(ctx.field);
        let mult = if w.to_bits() == 1.0f32.to_bits() {
            ctx.query_boost
        } else {
            ctx.query_boost * w
        };
        if mult.to_bits() == 1.0f32.to_bits() {
            base
        } else {
            base * mult
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Bm25 { .. } => "bm25",
            Self::FieldWeights(_) => "bm25_field_weights",
            Self::Bm25Weighted { .. } => "bm25_weighted",
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify against known Elasticsearch output for a simple scenario.
    /// ES 8.x with default BM25 settings on a 3-doc index:
    ///   doc1: "the quick brown fox" (length=4, tf=1 for "fox")
    ///   doc2: "the fox" (length=2, tf=1 for "fox")
    ///   doc3: "the quick brown fox jumps" (length=5, tf=1 for "fox")
    /// All 3 docs have "fox": n=3, N=3
    #[test]
    fn idf_all_docs_contain_term() {
        let scorer = Bm25Scorer::new(3.67, 3);
        // IDF = ln(1 + (3 - 3 + 0.5) / (3 + 0.5)) = ln(1 + 0.5/3.5) = ln(1.1428...) ≈ 0.1335
        let idf = scorer.idf(3);
        assert!((idf - 0.1335).abs() < 0.001, "idf = {}", idf);
    }

    #[test]
    fn idf_rare_term() {
        let scorer = Bm25Scorer::new(100.0, 1_000_000);
        // 1 doc contains it out of 1M
        // IDF = ln(1 + (1_000_000 - 1 + 0.5) / (1 + 0.5)) ≈ ln(666667) ≈ 13.41
        let idf = scorer.idf(1);
        assert!(idf > 13.0 && idf < 14.0, "idf = {}", idf);
    }

    #[test]
    fn score_increases_with_term_freq() {
        let scorer = Bm25Scorer::new(10.0, 1000);
        let s1 = scorer.score_term(10, 1, 10);
        let s2 = scorer.score_term(10, 3, 10);
        let s3 = scorer.score_term(10, 10, 10);
        assert!(s1 < s2, "score should increase with tf");
        assert!(s2 < s3, "score should increase with tf");
    }

    #[test]
    fn score_decreases_with_doc_length() {
        let scorer = Bm25Scorer::new(10.0, 1000);
        let s_short = scorer.score_term(10, 2, 5);
        let s_long = scorer.score_term(10, 2, 100);
        assert!(s_short > s_long, "shorter docs score higher for same tf");
    }

    #[test]
    fn explain_format() {
        let scorer = Bm25Scorer::new(10.0, 100);
        let breakdown = scorer.score_term_explain("fox", 5, 2, 8);
        let desc = breakdown.describe();
        assert!(desc.contains("fox"));
        assert!(desc.contains("score"));
        assert!(desc.contains("idf"));
    }

    #[test]
    fn idf_never_negative() {
        // When all docs contain the term, IDF approaches 0 but stays non-negative
        let scorer = Bm25Scorer::new(1.0, 100);
        for n in 1u64..=100 {
            let idf = scorer.idf(n);
            assert!(
                idf >= 0.0,
                "IDF must not be negative, got {} for n={}",
                idf,
                n
            );
        }
    }

    #[test]
    fn field_stats_avg() {
        let stats = FieldStats {
            total_docs: 4,
            total_field_length: 20,
        };
        assert_eq!(stats.avg_field_length(), 5.0);
    }

    // ── #188: index-wide collection statistics ───────────────────────────

    #[test]
    fn field_stats_add_assign_is_the_union() {
        let mut a = FieldStats {
            total_docs: 2,
            total_field_length: 20,
        };
        let b = FieldStats {
            total_docs: 3,
            total_field_length: 60,
        };
        a += &b;
        assert_eq!(a.total_docs, 5);
        assert_eq!(a.total_field_length, 80);
        assert_eq!(a.avg_field_length(), 16.0);
    }

    #[test]
    fn collection_stats_folds_arms_and_answers_per_field() {
        let mut cs = CollectionStats::new();
        // Two "segments" and a "memtable", the shape the engine folds.
        cs.add_field(
            "body",
            &FieldStats {
                total_docs: 300,
                total_field_length: 300_000,
            },
        );
        cs.add_field(
            "body",
            &FieldStats {
                total_docs: 65,
                total_field_length: 1_300,
            },
        );
        cs.add_field(
            "body",
            &FieldStats {
                total_docs: 1,
                total_field_length: 87,
            },
        );
        cs.add_doc_freq("body", "quicklist", 300);
        cs.add_doc_freq("body", "quicklist", 65);
        cs.add_doc_freq("body", "quicklist", 1);

        let fs = cs.field("body").expect("body present");
        assert_eq!(fs.total_docs, 366);
        assert_eq!(fs.total_field_length, 301_387);
        assert_eq!(cs.df("body", "quicklist"), Some(366));
        // Unknown field / term fall back to the caller's local stats.
        assert!(cs.scorer("title").is_none());
        assert_eq!(cs.df("body", "absent"), None);

        let scorer = cs.scorer("body").expect("scorer");
        assert_eq!(scorer.total_docs, 366);
        assert!((scorer.avg_dl - 301_387.0 / 366.0).abs() < 0.01);
    }

    /// The single-arm identity: folding exactly ONE arm must produce a scorer
    /// bit-identical to that arm's own `FieldStats::to_scorer()`.  This is the
    /// property the engine's single-arm gate relies on being true.
    #[test]
    fn collection_stats_of_one_arm_is_that_arm() {
        let only = FieldStats {
            total_docs: 365,
            total_field_length: 416_960,
        };
        let mut cs = CollectionStats::new();
        cs.add_field("body", &only);
        let a = cs.scorer("body").unwrap();
        let b = only.to_scorer();
        assert_eq!(a.total_docs, b.total_docs);
        assert_eq!(a.avg_dl.to_bits(), b.avg_dl.to_bits());
        assert_eq!(a.k1.to_bits(), b.k1.to_bits());
        assert_eq!(a.b.to_bits(), b.b.to_bits());
    }

    /// An arm that reported the field but has zero documents must not produce
    /// a scorer: `N = 0` drives `idf` negative and the `.max(0.0)` clamp would
    /// silently zero every score.
    #[test]
    fn collection_stats_declines_an_empty_field() {
        let mut cs = CollectionStats::new();
        cs.add_field(
            "body",
            &FieldStats {
                total_docs: 0,
                total_field_length: 0,
            },
        );
        assert!(cs.scorer("body").is_none());
        assert!(cs.is_empty());
    }

    /// The concrete #188 arithmetic: the memtable-alone statistics that made
    /// an overwritten document jump to first place, versus the index-wide
    /// statistics that put it back where it belongs.
    #[test]
    fn index_wide_stats_demote_the_lone_memtable_document() {
        // weak001: one occurrence of the term in an 87-token field.
        let (tf, dl) = (1u32, 87u32);

        // BEFORE — memtable alone: N = 1, df = 1, avgdl = 87.
        let lone = FieldStats {
            total_docs: 1,
            total_field_length: 87,
        };
        let before = lone.to_scorer().score_term(1, tf, dl);
        assert!(
            (before - 0.28768212).abs() < 1e-6,
            "the reported failure value should reproduce exactly, got {before}"
        );

        // AFTER — index-wide: 366 physical docs, df = 366, Σ len = 417 047.
        let union = FieldStats {
            total_docs: 366,
            total_field_length: 417_047,
        };
        let scorer = union.to_scorer();
        let weak = scorer.score_term(366, tf, dl);
        // strong0: 10 occurrences in a 10-token field.
        let strong = scorer.score_term(366, 10, 10);
        assert!(
            strong > weak,
            "the short, term-dense document must outrank the long, buried one \
             (strong={strong}, weak={weak})"
        );
        assert!(
            before > strong,
            "sanity: it is precisely because the lone-memtable score ({before}) beat the \
             correctly-scored top hit ({strong}) that an overwrite promoted the document"
        );
    }

    // ── #1798: swappable scorer profile & CustomScorer ───────────────────

    #[test]
    fn default_scoring_profile_is_bit_identical_to_default_bm25() {
        let profile = ScoringProfile::default();
        assert!(profile.is_default_bm25());
        assert_eq!(profile.k1().to_bits(), DEFAULT_K1.to_bits());
        assert_eq!(profile.b().to_bits(), DEFAULT_B.to_bits());

        let base = Bm25Scorer::new(42.5, 500);
        for &(df, tf, dl) in &[(1u64, 1u32, 10u32), (25, 4, 42), (500, 10, 200)] {
            let expected = base.score_term(df, tf, dl);
            let ctx = TermScoreCtx {
                field: "body",
                term: "rust",
                doc_freq: df,
                term_freq: tf,
                doc_length: dl,
                avg_doc_length: 42.5,
                total_docs: 500,
                query_boost: 1.0,
            };
            let actual = profile.score_term(&ctx);
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "default profile must be bit-identical to Bm25Scorer::new"
            );
        }
    }

    #[test]
    fn scoring_profile_k1_b_and_field_weights_affect_scores() {
        let mut weights = BTreeMap::new();
        weights.insert("title".to_string(), 3.0);
        weights.insert("body".to_string(), 1.0);
        let weighted = ScoringProfile::bm25_weighted(1.8, 0.3, weights);
        assert!(!weighted.is_default_bm25());
        assert_eq!(weighted.field_weight("title"), 3.0);
        assert_eq!(weighted.field_weight("body"), 1.0);
        assert_eq!(weighted.field_weight("unlisted"), 1.0);

        let ctx_title = TermScoreCtx {
            field: "title",
            term: "search",
            doc_freq: 10,
            term_freq: 2,
            doc_length: 5,
            avg_doc_length: 20.0,
            total_docs: 100,
            query_boost: 1.0,
        };
        let ctx_body = TermScoreCtx {
            field: "body",
            ..ctx_title
        };
        let s_title = weighted.score_term(&ctx_title);
        let s_body = weighted.score_term(&ctx_body);
        assert!((s_title - s_body * 3.0).abs() < 1e-5);

        // Lower b reduces length penalty on long documents compared to b=0.75.
        let low_b = ScoringProfile::bm25(1.2, 0.1);
        let high_b = ScoringProfile::bm25(1.2, 0.9);
        let long_doc = TermScoreCtx {
            field: "body",
            term: "search",
            doc_freq: 10,
            term_freq: 2,
            doc_length: 200,
            avg_doc_length: 20.0,
            total_docs: 100,
            query_boost: 1.0,
        };
        assert!(low_b.score_term(&long_doc) > high_b.score_term(&long_doc));
    }

    #[test]
    fn custom_scorer_trait_is_object_safe_and_send_sync() {
        struct TfIdfScorer;
        impl CustomScorer for TfIdfScorer {
            fn score_term(&self, ctx: &TermScoreCtx<'_>) -> f32 {
                let tf = (ctx.term_freq as f32).sqrt();
                let idf = ((ctx.total_docs as f32 + 1.0) / (ctx.doc_freq as f32 + 1.0)).ln() + 1.0;
                tf * idf * ctx.query_boost
            }
            fn name(&self) -> &str {
                "tfidf"
            }
        }

        let scorer: std::sync::Arc<dyn CustomScorer> = std::sync::Arc::new(TfIdfScorer);
        assert_eq!(scorer.name(), "tfidf");
        let ctx = TermScoreCtx {
            field: "body",
            term: "engine",
            doc_freq: 4,
            term_freq: 9,
            doc_length: 50,
            avg_doc_length: 40.0,
            total_docs: 99,
            query_boost: 2.0,
        };
        let expected = 3.0 * ((100.0f32 / 5.0).ln() + 1.0) * 2.0;
        assert!((scorer.score_term(&ctx) - expected).abs() < 1e-5);
    }
}
