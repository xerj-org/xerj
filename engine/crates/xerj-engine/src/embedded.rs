//! Embeddable, zero-HTTP in-process search index for IR experiments and library use (#1798).
//!
//! [`EmbeddedIndex`] wraps `xerj-fts` segments, analyzers, index-wide
//! [`CollectionStats`], swappable [`ScoringProfile`]s (BM25 `k1`/`b` and
//! per-field weights), and pluggable [`CustomScorer`] hooks behind a small,
//! synchronous Rust API — no HTTP listener, no Tokio runtime, and no server
//! process required.
//!
//! # Example
//!
//! ```rust
//! use std::collections::BTreeMap;
//! use serde_json::json;
//! use xerj_engine::embedded::{EmbeddedIndex, ScoringProfile};
//!
//! let mut idx = EmbeddedIndex::in_memory().unwrap();
//! idx.index_doc("doc-1", json!({
//!     "title": "BM25 field weighting",
//!     "body": "BM25 ranks code and documentation with per-field weights."
//! })).unwrap();
//! idx.index_doc("doc-2", json!({
//!     "title": "Storage layout",
//!     "body": "Segment files and posting lists for BM25 retrieval."
//! })).unwrap();
//!
//! let mut weights = BTreeMap::new();
//! weights.insert("title".to_string(), 3.0);
//! weights.insert("body".to_string(), 1.0);
//! let profile = ScoringProfile::bm25_weighted(1.2, 0.75, weights);
//!
//! let hits = idx.search_with_scorer("BM25", 5, Some(&profile), None).unwrap();
//! assert_eq!(hits[0].id, "doc-1");
//!
//! let explained = idx.explain("BM25", 5, Some(&profile), None).unwrap();
//! let expl = explained[0].explanation.as_ref().unwrap();
//! assert!(expl.fields["title"] > expl.fields["body"]);
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use xerj_fts::analyzer::AnalyzerRegistry;
use xerj_fts::bm25::CollectionStats;
use xerj_fts::index::{FieldValues, FtsIndexReader, FtsIndexWriter};
use xerj_fts::search::{BoolQuery, FtsSearcher, Query, TermQuery};

pub use xerj_fts::bm25::{CustomScorer, ScoringProfile, TermScoreCtx, DEFAULT_B, DEFAULT_K1};

const MANIFEST_FILE: &str = "embedded_manifest.json";
const DOCS_FILE: &str = "embedded_docs.jsonl";

/// A single search hit returned by [`EmbeddedIndex`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddedHit {
    /// External document identifier passed to [`EmbeddedIndex::index_doc`].
    pub id: String,
    /// Total relevance score computed by the active scorer.
    pub score: f32,
    /// Original JSON document source.
    pub source: Value,
    /// Per-field and per-term score explanation (populated by [`EmbeddedIndex::explain`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<EmbeddedExplanation>,
}

/// Additive per-field and per-term explanation of an [`EmbeddedHit`]'s score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddedExplanation {
    /// Total score for this document (`Σ fields.values()`).
    pub total_score: f32,
    /// Name of the scorer that produced this score.
    pub scorer: String,
    /// Per-field score contributions (`field_name -> score`).
    pub fields: BTreeMap<String, f32>,
    /// Detailed per-(field, term) breakdowns.
    pub terms: Vec<FieldTermBreakdown>,
}

/// Detailed score breakdown for one `(field, term)` contribution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldTermBreakdown {
    pub field: String,
    pub term: String,
    pub field_weight: f32,
    pub score: f32,
    pub idf: f32,
    pub tf_norm: f32,
    pub term_freq: u32,
    pub doc_freq: u64,
    pub doc_length: u32,
    pub avg_dl: f32,
    pub total_docs: u64,
    pub k1: f32,
    pub b: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSegment {
    name: String,
    doc_ids: Vec<String>,
    fields: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct EmbeddedManifest {
    next_segment_id: u64,
    fields: Vec<String>,
    segments: Vec<PersistedSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDoc {
    id: String,
    source: Value,
}

struct EmbeddedSegment {
    name: String,
    reader: Arc<FtsIndexReader>,
    doc_ids: Vec<String>,
    fields: Vec<String>,
}

/// Zero-HTTP, in-process full-text index backed by `xerj-fts` segments.
pub struct EmbeddedIndex {
    dir: PathBuf,
    /// Owning temp directory when created via [`Self::in_memory`]; dropped on cleanup.
    _temp_dir: Option<tempfile::TempDir>,
    persistent: bool,
    registry: Arc<AnalyzerRegistry>,
    segments: Vec<EmbeddedSegment>,
    pending: Vec<(String, Value)>,
    docs: HashMap<String, Value>,
    /// Maps live external `doc_id -> (segment_idx, segment_local_doc_id)`.
    live_location: HashMap<String, (usize, u32)>,
    field_names: BTreeSet<String>,
    next_segment_id: u64,
}

impl EmbeddedIndex {
    /// Create an ephemeral in-process index (cleaned up automatically on drop).
    pub fn in_memory() -> Result<Self> {
        let temp = tempfile::tempdir().context("create tempdir for EmbeddedIndex::in_memory")?;
        let dir = temp.path().to_path_buf();
        Ok(Self {
            dir,
            _temp_dir: Some(temp),
            persistent: false,
            registry: Arc::new(AnalyzerRegistry::default()),
            segments: Vec::new(),
            pending: Vec::new(),
            docs: HashMap::new(),
            live_location: HashMap::new(),
            field_names: BTreeSet::new(),
            next_segment_id: 0,
        })
    }

    /// Open or create a persistent on-disk embedded index at `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)
            .with_context(|| format!("create embedded index dir {}", dir.display()))?;

        let manifest_path = dir.join(MANIFEST_FILE);
        let docs_path = dir.join(DOCS_FILE);

        let mut index = Self {
            dir: dir.clone(),
            _temp_dir: None,
            persistent: true,
            registry: Arc::new(AnalyzerRegistry::default()),
            segments: Vec::new(),
            pending: Vec::new(),
            docs: HashMap::new(),
            live_location: HashMap::new(),
            field_names: BTreeSet::new(),
            next_segment_id: 0,
        };

        if manifest_path.is_file() {
            let raw = fs::read_to_string(&manifest_path)
                .with_context(|| format!("read {}", manifest_path.display()))?;
            let manifest: EmbeddedManifest = serde_json::from_str(&raw)
                .with_context(|| format!("parse {}", manifest_path.display()))?;
            index.next_segment_id = manifest.next_segment_id;
            for f in manifest.fields {
                index.field_names.insert(f);
            }
            for (seg_idx, seg) in manifest.segments.into_iter().enumerate() {
                let field_refs: Vec<&str> = seg.fields.iter().map(String::as_str).collect();
                let reader = Arc::new(
                    FtsIndexReader::open(&dir, &seg.name, &field_refs)
                        .with_context(|| format!("open segment {}", seg.name))?,
                );
                for (local_id, ext_id) in seg.doc_ids.iter().enumerate() {
                    index
                        .live_location
                        .insert(ext_id.clone(), (seg_idx, local_id as u32));
                }
                index.segments.push(EmbeddedSegment {
                    name: seg.name,
                    reader,
                    doc_ids: seg.doc_ids,
                    fields: seg.fields,
                });
            }
        }

        if docs_path.is_file() {
            let file = fs::File::open(&docs_path)
                .with_context(|| format!("open {}", docs_path.display()))?;
            for (line_no, line) in BufReader::new(file).lines().enumerate() {
                let line = line.with_context(|| format!("read docs line {}", line_no + 1))?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let rec: PersistedDoc = serde_json::from_str(trimmed)
                    .with_context(|| format!("parse docs line {}", line_no + 1))?;
                index.docs.insert(rec.id, rec.source);
            }
        }

        Ok(index)
    }

    /// Stage a document for indexing. Buffered documents are flushed
    /// automatically before the next search or explicitly via [`Self::commit`].
    ///
    /// Re-indexing an existing `id` supersedes the prior version.
    pub fn index_doc(&mut self, id: impl Into<String>, source: Value) -> Result<()> {
        let id = id.into();
        self.docs.insert(id.clone(), source.clone());
        self.pending.push((id, source));
        Ok(())
    }

    /// Stage a batch of `(id, source)` documents and commit them into one segment.
    pub fn index_docs<I>(&mut self, docs: I) -> Result<usize>
    where
        I: IntoIterator<Item = (String, Value)>,
    {
        let mut count = 0usize;
        for (id, source) in docs {
            self.index_doc(id, source)?;
            count += 1;
        }
        self.commit()?;
        Ok(count)
    }

    /// Flush buffered documents into an immutable `xerj-fts` segment and
    /// persist metadata if this index was opened with [`Self::open`].
    pub fn commit(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }

        // Deduplicate within the pending batch, preserving last write per id.
        let pending = std::mem::take(&mut self.pending);
        let mut keep = vec![false; pending.len()];
        {
            let mut last_idx_by_id: HashMap<&str, usize> = HashMap::with_capacity(pending.len());
            for (idx, (id, _)) in pending.iter().enumerate() {
                last_idx_by_id.insert(id.as_str(), idx);
            }
            for idx in last_idx_by_id.into_values() {
                keep[idx] = true;
            }
        }
        let unique_count = keep.iter().filter(|&&k| k).count();

        let seg_name = format!("seg_{}", self.next_segment_id);
        self.next_segment_id += 1;

        let mut writer = FtsIndexWriter::new(&self.dir, &seg_name, Arc::clone(&self.registry));
        let mut seg_doc_ids = Vec::with_capacity(unique_count);
        let mut seg_fields: BTreeSet<String> = BTreeSet::new();
        let mut committed_docs: Vec<(String, Value)> = Vec::with_capacity(unique_count);

        for (idx, (doc_id, source)) in pending.into_iter().enumerate() {
            if !keep[idx] {
                continue;
            }
            let local_id = seg_doc_ids.len() as u32;
            let field_map = extract_text_fields(&source);
            for field in field_map.keys() {
                seg_fields.insert(field.clone());
                self.field_names.insert(field.clone());
            }
            writer.add_document(local_id, &field_map);
            seg_doc_ids.push(doc_id.clone());
            committed_docs.push((doc_id, source));
        }

        writer.finish().context("finish embedded FTS segment")?;

        let seg_fields_vec: Vec<String> = seg_fields.into_iter().collect();
        let field_refs: Vec<&str> = seg_fields_vec.iter().map(String::as_str).collect();
        let reader = Arc::new(
            FtsIndexReader::open(&self.dir, &seg_name, &field_refs)
                .with_context(|| format!("reopen segment {seg_name}"))?,
        );

        let seg_idx = self.segments.len();
        for (local_id, ext_id) in seg_doc_ids.iter().enumerate() {
            self.live_location
                .insert(ext_id.clone(), (seg_idx, local_id as u32));
        }
        self.segments.push(EmbeddedSegment {
            name: seg_name,
            reader,
            doc_ids: seg_doc_ids,
            fields: seg_fields_vec,
        });

        if self.persistent {
            self.persist_state(&committed_docs)?;
        }
        Ok(())
    }

    fn persist_state(&self, newly_committed: &[(String, Value)]) -> Result<()> {
        let docs_path = self.dir.join(DOCS_FILE);
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&docs_path)
            .with_context(|| format!("open {} for append", docs_path.display()))?;
        for (id, source) in newly_committed {
            let line = serde_json::to_string(&PersistedDoc {
                id: id.clone(),
                source: source.clone(),
            })?;
            writeln!(f, "{line}")?;
        }
        f.flush()?;

        let manifest = EmbeddedManifest {
            next_segment_id: self.next_segment_id,
            fields: self.field_names.iter().cloned().collect(),
            segments: self
                .segments
                .iter()
                .map(|s| PersistedSegment {
                    name: s.name.clone(),
                    doc_ids: s.doc_ids.clone(),
                    fields: s.fields.clone(),
                })
                .collect(),
        };
        let manifest_path = self.dir.join(MANIFEST_FILE);
        let tmp_path = self.dir.join(format!("{MANIFEST_FILE}.tmp"));
        fs::write(&tmp_path, serde_json::to_vec_pretty(&manifest)?)
            .with_context(|| format!("write {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &manifest_path)
            .with_context(|| format!("rename manifest into {}", manifest_path.display()))?;
        Ok(())
    }

    /// Number of unique live documents in the index (committed + buffered).
    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    /// Sorted list of indexed text field names observed across committed segments.
    pub fn fields(&self) -> Vec<String> {
        self.field_names.iter().cloned().collect()
    }

    /// Fetch the stored JSON document for `id`, if present.
    pub fn get_doc(&self, id: &str) -> Option<&Value> {
        self.docs.get(id)
    }

    /// Search with default Elasticsearch-compatible BM25 (`k1 = 1.2, b = 0.75`).
    pub fn search(&mut self, query: &str, limit: usize) -> Result<Vec<EmbeddedHit>> {
        self.search_with_scorer(query, limit, None, None)
    }

    /// Search with a [`ScoringProfile`] (custom BM25 `k1`/`b` and/or per-field weights).
    pub fn search_with_profile(
        &mut self,
        query: &str,
        limit: usize,
        profile: &ScoringProfile,
    ) -> Result<Vec<EmbeddedHit>> {
        self.search_with_scorer(query, limit, Some(profile), None)
    }

    /// Search with an optional [`ScoringProfile`] and/or [`CustomScorer`] hook.
    pub fn search_with_scorer(
        &mut self,
        query: &str,
        limit: usize,
        profile: Option<&ScoringProfile>,
        custom_scorer: Option<Arc<dyn CustomScorer>>,
    ) -> Result<Vec<EmbeddedHit>> {
        self.run_search(query, limit, profile, custom_scorer, false)
    }

    /// Search and attach exact additive per-field + per-term [`EmbeddedExplanation`]s.
    pub fn explain(
        &mut self,
        query: &str,
        limit: usize,
        profile: Option<&ScoringProfile>,
        custom_scorer: Option<Arc<dyn CustomScorer>>,
    ) -> Result<Vec<EmbeddedHit>> {
        self.run_search(query, limit, profile, custom_scorer, true)
    }

    /// Explain the score of one specific document `doc_id` for `query`, or
    /// `None` if the document does not exist or does not match `query`.
    pub fn explain_doc(
        &mut self,
        query: &str,
        doc_id: &str,
        profile: Option<&ScoringProfile>,
        custom_scorer: Option<Arc<dyn CustomScorer>>,
    ) -> Result<Option<EmbeddedExplanation>> {
        self.commit()?;
        let Some(&(seg_idx, local_id)) = self.live_location.get(doc_id) else {
            return Ok(None);
        };
        let tokens = self.analyze_query(query);
        if tokens.is_empty() {
            return Ok(None);
        }
        let target_fields = self.target_fields(profile);
        if target_fields.is_empty() {
            return Ok(None);
        }
        let collection = Arc::new(self.build_collection_stats(&target_fields, &tokens));
        let profile_arc = profile.cloned().map(Arc::new);
        let mut wanted = HashSet::new();
        wanted.insert(local_id);
        let map = self.explain_segment_hits(
            seg_idx,
            &wanted,
            &target_fields,
            &tokens,
            &collection,
            profile_arc.as_ref(),
            custom_scorer.as_ref(),
        )?;
        Ok(map.into_iter().next().map(|(_, expl)| expl))
    }

    fn analyze_query(&self, query: &str) -> Vec<String> {
        self.registry
            .standard()
            .analyze(query)
            .into_iter()
            .map(|t| t.text)
            .filter(|t| !t.is_empty())
            .collect()
    }

    fn target_fields(&self, profile: Option<&ScoringProfile>) -> Vec<String> {
        self.field_names
            .iter()
            .filter(|f| profile.is_none_or(|p| p.field_weight(f) > 0.0))
            .cloned()
            .collect()
    }

    fn build_collection_stats(&self, fields: &[String], tokens: &[String]) -> CollectionStats {
        let mut cs = CollectionStats::new();
        let unique_tokens: BTreeSet<&str> = tokens.iter().map(String::as_str).collect();
        for seg in &self.segments {
            for field in fields {
                if let Some(fs) = seg.reader.field_stats(field) {
                    cs.add_field(field, fs);
                }
                for &tok in &unique_tokens {
                    if let Some(df) = seg.reader.term_doc_freq(field, tok) {
                        cs.add_doc_freq(field, tok, u64::from(df));
                    }
                }
            }
        }
        cs
    }

    fn run_search(
        &mut self,
        query: &str,
        limit: usize,
        profile: Option<&ScoringProfile>,
        custom_scorer: Option<Arc<dyn CustomScorer>>,
        with_explain: bool,
    ) -> Result<Vec<EmbeddedHit>> {
        self.commit()?;
        if self.segments.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let tokens = self.analyze_query(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let target_fields = self.target_fields(profile);
        if target_fields.is_empty() {
            return Ok(Vec::new());
        }

        let collection = Arc::new(self.build_collection_stats(&target_fields, &tokens));
        let profile_arc = profile.cloned().map(Arc::new);

        let mut bq = BoolQuery::new();
        for field in &target_fields {
            for tok in &tokens {
                bq = bq.should(Query::Term(TermQuery::new(field.clone(), tok.clone())));
            }
        }
        let fts_query = Query::Bool(Box::new(bq));

        let mut candidates: Vec<(String, usize, u32, f32)> = Vec::new();
        for (seg_idx, seg) in self.segments.iter().enumerate() {
            let searcher = FtsSearcher::new(Arc::clone(&seg.reader), Arc::clone(&self.registry))
                .with_collection_stats(Some(Arc::clone(&collection)))
                .with_scoring_profile(profile_arc.clone())
                .with_custom_scorer(custom_scorer.clone());
            let seg_hits = searcher.search(&fts_query, usize::MAX, false)?;
            for hit in seg_hits {
                let Some(ext_id) = seg.doc_ids.get(hit.doc_id as usize) else {
                    continue;
                };
                if self.live_location.get(ext_id.as_str()).copied() != Some((seg_idx, hit.doc_id)) {
                    continue;
                }
                candidates.push((ext_id.clone(), seg_idx, hit.doc_id, hit.score));
            }
        }

        candidates.sort_by(|a, b| b.3.total_cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        candidates.truncate(limit);

        let mut explanations: HashMap<(usize, u32), EmbeddedExplanation> = HashMap::new();
        if with_explain && !candidates.is_empty() {
            let mut by_seg: BTreeMap<usize, HashSet<u32>> = BTreeMap::new();
            for &(_, seg_idx, local_id, _) in &candidates {
                by_seg.entry(seg_idx).or_default().insert(local_id);
            }
            for (seg_idx, wanted) in by_seg {
                let seg_expl = self.explain_segment_hits(
                    seg_idx,
                    &wanted,
                    &target_fields,
                    &tokens,
                    &collection,
                    profile_arc.as_ref(),
                    custom_scorer.as_ref(),
                )?;
                for (local_id, expl) in seg_expl {
                    explanations.insert((seg_idx, local_id), expl);
                }
            }
        }

        let mut out = Vec::with_capacity(candidates.len());
        for (id, seg_idx, local_id, score) in candidates {
            let source = self.docs.get(&id).cloned().unwrap_or(Value::Null);
            let explanation = if with_explain {
                explanations.remove(&(seg_idx, local_id))
            } else {
                None
            };
            out.push(EmbeddedHit {
                id,
                score,
                source,
                explanation,
            });
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn explain_segment_hits(
        &self,
        seg_idx: usize,
        wanted_local_ids: &HashSet<u32>,
        target_fields: &[String],
        tokens: &[String],
        collection: &Arc<CollectionStats>,
        profile: Option<&Arc<ScoringProfile>>,
        custom_scorer: Option<&Arc<dyn CustomScorer>>,
    ) -> Result<HashMap<u32, EmbeddedExplanation>> {
        let seg = &self.segments[seg_idx];
        let scorer_name = if let Some(cs) = custom_scorer {
            cs.name().to_string()
        } else if let Some(p) = profile {
            p.name().to_string()
        } else {
            "bm25".to_string()
        };

        let mut per_doc_fields: HashMap<u32, BTreeMap<String, f32>> = HashMap::new();
        let mut per_doc_terms: HashMap<u32, Vec<FieldTermBreakdown>> = HashMap::new();

        for field in target_fields {
            let mut bq = BoolQuery::new();
            for tok in tokens {
                bq = bq.should(Query::Term(TermQuery::new(field.clone(), tok.clone())));
            }
            let searcher = FtsSearcher::new(Arc::clone(&seg.reader), Arc::clone(&self.registry))
                .with_collection_stats(Some(Arc::clone(collection)))
                .with_scoring_profile(profile.cloned())
                .with_custom_scorer(custom_scorer.cloned());
            let field_hits = searcher.search(&Query::Bool(Box::new(bq)), usize::MAX, true)?;
            let weight = profile.map_or(1.0, |p| p.field_weight(field));
            for hit in field_hits {
                if !wanted_local_ids.contains(&hit.doc_id) {
                    continue;
                }
                *per_doc_fields
                    .entry(hit.doc_id)
                    .or_default()
                    .entry(field.clone())
                    .or_insert(0.0) += hit.score;
                if let Some(expl) = hit.explanation {
                    let terms_out = per_doc_terms.entry(hit.doc_id).or_default();
                    for bd in expl.term_breakdowns {
                        terms_out.push(FieldTermBreakdown {
                            field: field.clone(),
                            term: bd.term,
                            field_weight: weight,
                            score: bd.score,
                            idf: bd.idf,
                            tf_norm: bd.tf_norm,
                            term_freq: bd.term_freq,
                            doc_freq: bd.doc_freq,
                            doc_length: bd.doc_length,
                            avg_dl: bd.avg_dl,
                            total_docs: bd.total_docs,
                            k1: bd.k1,
                            b: bd.b,
                        });
                    }
                }
            }
        }

        let mut out = HashMap::new();
        for &local_id in wanted_local_ids {
            let fields = per_doc_fields.remove(&local_id).unwrap_or_default();
            let terms = per_doc_terms.remove(&local_id).unwrap_or_default();
            if fields.is_empty() && terms.is_empty() {
                continue;
            }
            let total_score: f32 = fields.values().copied().sum();
            out.insert(
                local_id,
                EmbeddedExplanation {
                    total_score,
                    scorer: scorer_name.clone(),
                    fields,
                    terms,
                },
            );
        }
        Ok(out)
    }
}

/// Extract searchable text fields from a JSON document, skipping metadata keys
/// starting with `_` (such as `_id`). Nested objects are flattened with dotted
/// field names (`"meta.title"`).
fn extract_text_fields(value: &Value) -> HashMap<String, FieldValues> {
    fn walk(prefix: &str, v: &Value, acc: &mut HashMap<String, Vec<String>>) {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if prefix.is_empty() && k.starts_with('_') {
                        continue;
                    }
                    let path = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    walk(&path, child, acc);
                }
            }
            Value::String(s) if !prefix.is_empty() && !s.is_empty() => {
                acc.entry(prefix.to_string()).or_default().push(s.clone());
            }
            Value::Array(items) if !prefix.is_empty() => {
                for item in items {
                    walk(prefix, item, acc);
                }
            }
            _ => {}
        }
    }

    let mut raw: HashMap<String, Vec<String>> = HashMap::new();
    walk("", value, &mut raw);
    raw.into_iter()
        .map(|(k, vals)| (k, FieldValues::from_values(vals)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn in_memory_index_search_and_field_weights() {
        let mut idx = EmbeddedIndex::in_memory().unwrap();
        idx.index_doc(
            "d_title",
            json!({
                "title": "hnsw graph builder",
                "body": "vector index implementation notes"
            }),
        )
        .unwrap();
        idx.index_doc(
            "d_body",
            json!({
                "title": "release changelog",
                "body": "hnsw hnsw hnsw graph graph builder builder mentions"
            }),
        )
        .unwrap();

        assert_eq!(idx.doc_count(), 2);

        // Default BM25: body has more occurrences, so verify search returns both.
        let default_hits = idx.search("hnsw graph", 10).unwrap();
        assert_eq!(default_hits.len(), 2);

        // Strongly weighting title puts d_title first.
        let mut weights = BTreeMap::new();
        weights.insert("title".to_string(), 6.0);
        weights.insert("body".to_string(), 0.5);
        let profile = ScoringProfile::FieldWeights(weights);
        let weighted_hits = idx
            .search_with_scorer("hnsw graph", 10, Some(&profile), None)
            .unwrap();
        assert_eq!(weighted_hits[0].id, "d_title");

        // Zeroing out title disables it completely -> d_body wins on body matches.
        let mut body_only = BTreeMap::new();
        body_only.insert("title".to_string(), 0.0);
        body_only.insert("body".to_string(), 1.0);
        let body_profile = ScoringProfile::FieldWeights(body_only);
        let body_hits = idx
            .search_with_profile("hnsw graph", 10, &body_profile)
            .unwrap();
        assert_eq!(body_hits.len(), 1);
        assert_eq!(body_hits[0].id, "d_body");
    }

    #[test]
    fn open_persists_across_reopen_and_supersedes_updates() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut idx = EmbeddedIndex::open(dir.path()).unwrap();
            idx.index_doc("doc1", json!({"title": "alpha", "body": "initial version"}))
                .unwrap();
            idx.index_doc("doc2", json!({"title": "beta", "body": "second document"}))
                .unwrap();
            idx.commit().unwrap();
            // Overwrite doc1 in a second segment.
            idx.index_doc("doc1", json!({"title": "gamma", "body": "updated content"}))
                .unwrap();
            idx.commit().unwrap();
        }

        let mut reopened = EmbeddedIndex::open(dir.path()).unwrap();
        assert_eq!(reopened.doc_count(), 2);
        // Old text ("alpha") must no longer return superseded doc1.
        assert!(reopened.search("alpha", 10).unwrap().is_empty());
        // New text ("gamma") returns updated doc1.
        let hits = reopened.search("gamma", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "doc1");
        assert_eq!(hits[0].source["title"], json!("gamma"));
    }

    #[test]
    fn explain_is_additive_and_matches_search_scores() {
        let mut idx = EmbeddedIndex::in_memory().unwrap();
        idx.index_doc(
            "a",
            json!({
                "title": "rust search engine",
                "body": "fast rust bm25 scoring engine"
            }),
        )
        .unwrap();
        idx.index_doc(
            "b",
            json!({
                "title": "python notes",
                "body": "search notes for engine evaluation"
            }),
        )
        .unwrap();

        let mut w = BTreeMap::new();
        w.insert("title".to_string(), 2.5);
        w.insert("body".to_string(), 1.0);
        let profile = ScoringProfile::bm25_weighted(1.5, 0.5, w);

        let plain = idx
            .search_with_scorer("rust engine", 10, Some(&profile), None)
            .unwrap();
        let explained = idx
            .explain("rust engine", 10, Some(&profile), None)
            .unwrap();

        assert_eq!(plain.len(), explained.len());
        for (p, e) in plain.iter().zip(explained.iter()) {
            assert_eq!(p.id, e.id);
            assert_eq!(p.score.to_bits(), e.score.to_bits());
            let expl = e.explanation.as_ref().expect("explanation present");
            let sum_fields: f32 = expl.fields.values().copied().sum();
            assert!(
                (sum_fields - e.score).abs() < 1e-4,
                "field sum {sum_fields} != hit score {}",
                e.score
            );
            assert!(!expl.terms.is_empty());
        }

        // Single-doc explain matches too.
        let doc_expl = idx
            .explain_doc("rust engine", "a", Some(&profile), None)
            .unwrap()
            .expect("doc a matches");
        assert!(doc_expl.fields.contains_key("title"));
        assert!(doc_expl.fields.contains_key("body"));
    }

    #[test]
    fn custom_scorer_hook_runs_in_embedded_index() {
        struct ConstantFieldWeightScorer;
        impl CustomScorer for ConstantFieldWeightScorer {
            fn score_term(&self, ctx: &TermScoreCtx<'_>) -> f32 {
                let field_mult = if ctx.field == "title" { 10.0 } else { 1.0 };
                field_mult * (ctx.term_freq as f32)
            }
            fn name(&self) -> &str {
                "constant_field_tf"
            }
        }

        let mut idx = EmbeddedIndex::in_memory().unwrap();
        idx.index_doc("t", json!({"title": "needle", "body": "haystack"}))
            .unwrap();
        idx.index_doc(
            "b",
            json!({"title": "other", "body": "needle needle needle"}),
        )
        .unwrap();

        let custom: Arc<dyn CustomScorer> = Arc::new(ConstantFieldWeightScorer);
        let hits = idx.explain("needle", 10, None, Some(custom)).unwrap();
        assert_eq!(hits[0].id, "t");
        assert!((hits[0].score - 10.0).abs() < 1e-6);
        assert_eq!(
            hits[0].explanation.as_ref().unwrap().scorer,
            "constant_field_tf"
        );
        assert_eq!(hits[1].id, "b");
        assert!((hits[1].score - 3.0).abs() < 1e-6);
    }

    #[test]
    fn bm25_k1_and_b_parameters_change_length_and_tf_ranking() {
        let mut idx = EmbeddedIndex::in_memory().unwrap();
        // Long doc with higher TF vs short doc with TF=1.
        let long_body = format!("target target target {}", "filler ".repeat(120));
        idx.index_doc("long_high_tf", json!({"body": long_body}))
            .unwrap();
        idx.index_doc("short_low_tf", json!({"body": "target brief"}))
            .unwrap();

        // With b = 0.0 (no length penalty) and k1 = 2.0 (slow TF saturation),
        // the doc with 3 occurrences outranks the doc with 1 occurrence.
        let no_len_norm = ScoringProfile::bm25(2.0, 0.0);
        let hits_b0 = idx.search_with_profile("target", 10, &no_len_norm).unwrap();
        assert_eq!(hits_b0[0].id, "long_high_tf");

        // With b = 1.0 (strong length penalty) and k1 = 0.5 (fast TF saturation),
        // the short doc outranks the 120-word doc.
        let strong_len_norm = ScoringProfile::bm25(0.5, 1.0);
        let hits_b1 = idx
            .search_with_profile("target", 10, &strong_len_norm)
            .unwrap();
        assert_eq!(hits_b1[0].id, "short_low_tf");
    }

    #[test]
    fn metadata_underscore_fields_are_not_indexed_as_text() {
        let mut idx = EmbeddedIndex::in_memory().unwrap();
        idx.index_doc(
            "secret_id_token",
            json!({"_id": "secret_id_token", "body": "ordinary prose"}),
        )
        .unwrap();
        assert!(idx.search("secret_id_token", 10).unwrap().is_empty());
        assert_eq!(idx.search("ordinary", 10).unwrap().len(), 1);
    }
}
