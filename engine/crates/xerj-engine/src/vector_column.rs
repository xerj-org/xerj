//! Flat `f32` view of one vector field over one immutable segment (#939).
//!
//! The exact kNN scan used to deep-clone every stored `_source` — vectors
//! included, as `serde_json::Value::Number`s — into its candidate list, clone
//! it a second time to evaluate the filter, clone the passage-vector array a
//! third time through `get_field_value`, and then re-walk those JSON numbers
//! into a fresh `Vec<f32>` per passage. All of that ran per document, per
//! query, and none of it was arithmetic: on 5,183 multi-passage documents it
//! was ~400 ms around ~14 ms of model time.
//!
//! This module holds the vectors once, as plain `f32`s, per segment. Segments
//! are immutable, so the column is derived exactly once and then shared; which
//! documents are *live* is still decided per query, by the caller.
//!
//! # Reference designs (approach adapted, no code copied)
//!
//! * **Flattened multi-vector + `dim`.** qdrant stores a multi-vector as one
//!   contiguous buffer and slices it per sub-vector
//!   (`lib/segment/src/data_types/vectors.rs:271`, max-sim at
//!   `lib/segment/src/vector_storage/query_scorer/mod.rs:77`; Apache-2.0,
//!   74f3e85). Ours differs where XERJ's contract differs: one query vector,
//!   best passage wins, lowest ordinal on an exact tie, and passages may be
//!   skipped without renumbering the ones after them.
//! * **Score an address, hydrate the winners.** qdrant ranks
//!   `ScoredPointOffset { idx, score }` and only then retrieves payloads
//!   (`lib/segment/src/segment/read_view/search.rs:222`); tantivy ranks
//!   `DocAddress { segment_ord, doc_id }` and fetches stored documents by
//!   address (`src/lib.rs:338`, `src/core/searcher.rs:88`; MIT, 3a55bc9).
//!
//! # Exactness contract
//!
//! Scores produced from this column are **bit-identical** to the scan it
//! replaces. That is a property of construction, not of tolerance:
//!
//! * elements are converted with the same expression the scan used
//!   (`as_f64()` then `as f32`, non-numbers dropped);
//! * a vector whose converted length differs from the query's is skipped at
//!   query time, exactly as before, and keeps its original passage ordinal;
//! * a document whose `<field>_chunks` is an array with no usable passage is
//!   skipped — it does **not** fall back to the pooled vector, because the old
//!   scan did not;
//! * the dot product and the norms are the same strictly sequential `f64`
//!   reductions ([`dot_f64`], [`norm_f64`]), shared with
//!   `compute_vector_similarity` so the two cannot drift. Precomputing a
//!   document vector's norm stores the value the scan would have recomputed.

use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use xerj_common::types::{FieldType, Schema};
use xerj_query::ast::{QueryNode, SavingsMode, SearchRequest, SourceFilter};
use xerj_storage::doc_values::Column;

use crate::index::get_field_value;

/// Which stored vectors a column holds for each document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ColumnMode {
    /// `<field>_chunks` passage vectors when that companion is an array, the
    /// pooled `<field>` vector otherwise. The default exact scan.
    BestPassage,
    /// Always the pooled `<field>` vector. The `scalar8` scan reads only that.
    PooledOnly,
}

impl ColumnMode {
    /// Distinguishes the two shapes in a cache key.
    pub(crate) fn key_tag(self) -> char {
        match self {
            Self::BestPassage => 'c',
            Self::PooledOnly => 'p',
        }
    }
}

/// One stored vector: where it lives in the flat buffer, which passage it was,
/// and its Euclidean norm.
#[derive(Clone, Copy, Debug)]
struct VectorEntry {
    start: usize,
    len: usize,
    ordinal: u32,
    norm: f64,
}

/// The vectors one document contributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocVectors {
    /// Nothing usable: the scan skips the document.
    Absent,
    /// The pooled vector, reported as passage ordinal 0.
    Pooled(usize),
    /// `count` passage vectors starting at entry `first`. `count == 0` is a
    /// passage array with no usable element, which also skips the document.
    Chunks { first: usize, count: usize },
}

/// A borrowed stored vector handed to the scorer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StoredVector<'a> {
    pub(crate) values: &'a [f32],
    pub(crate) ordinal: u32,
    pub(crate) norm: f64,
}

/// What a document offers the scorer.
pub(crate) enum DocVectorsView<'a> {
    Absent,
    Pooled(StoredVector<'a>),
    Chunks(ChunkIter<'a>),
}

pub(crate) struct ChunkIter<'a> {
    column: &'a SegmentVectorColumn,
    next: usize,
    end: usize,
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = StoredVector<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.end {
            return None;
        }
        let vector = self.column.stored(self.next);
        self.next += 1;
        Some(vector)
    }
}

/// Flat vectors for one field over a run of documents, addressed by position.
#[derive(Debug, Default)]
pub(crate) struct SegmentVectorColumn {
    data: Vec<f32>,
    entries: Vec<VectorEntry>,
    docs: Vec<DocVectors>,
    /// Each position's `_id` and `_seq_no`, when it was pushed as a stored
    /// segment document (#1091). These are the only two fields the exact scan
    /// reads from a document before ranking it, so a column that carries them
    /// lets an unfiltered scan choose its candidates without the segment's
    /// parsed stored documents — which, on a passage-chunked corpus, are tens
    /// of kilobytes each and do not fit the hydration budget.
    identities: Vec<Option<DocIdentity>>,
    /// `Some(dim)` when every document position `p in 0..docs.len()` has an
    /// identity, holds `DocVectors::Pooled(p)` with `ordinal == 0`, and stores
    /// its `dim` floats contiguously at `data[p * dim .. (p + 1) * dim]`.
    uniform_pooled_dim: Option<usize>,
}

/// A stored document's `_id` and `_seq_no`, as the scan reads them.
#[derive(Debug)]
struct DocIdentity {
    id: Box<str>,
    seq_no: Option<u64>,
}

impl SegmentVectorColumn {
    /// Number of document positions covered. A column abandoned part-way (the
    /// request's deadline passed) covers a prefix of its segment.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.docs.len()
    }

    /// `Some(dim)` when every position `p` in `0..self.len()` has a stored
    /// identity and a single pooled vector of length `dim` at `data[p*dim..]`.
    #[inline]
    pub(crate) fn uniform_pooled_dim(&self) -> Option<usize> {
        self.uniform_pooled_dim
    }

    /// Direct pooled `(values, norm)` for `position` on a column where
    /// [`Self::uniform_pooled_dim`] returned `Some(dim)`.
    #[inline(always)]
    pub(crate) fn pooled_vector_at(&self, position: usize, dim: usize) -> (&[f32], f64) {
        let start = position * dim;
        (&self.data[start..start + dim], self.entries[position].norm)
    }

    fn stored(&self, entry: usize) -> StoredVector<'_> {
        let e = &self.entries[entry];
        StoredVector {
            values: &self.data[e.start..e.start + e.len],
            ordinal: e.ordinal,
            norm: e.norm,
        }
    }

    /// The vectors of the document at `position`; `Absent` past the end.
    pub(crate) fn doc(&self, position: usize) -> DocVectorsView<'_> {
        match self.docs.get(position) {
            None | Some(DocVectors::Absent) => DocVectorsView::Absent,
            Some(DocVectors::Pooled(entry)) => DocVectorsView::Pooled(self.stored(*entry)),
            Some(DocVectors::Chunks { first, count }) => DocVectorsView::Chunks(ChunkIter {
                column: self,
                next: *first,
                end: first + count,
            }),
        }
    }

    /// The `_id` and `_seq_no` of the stored document at `position`. `None`
    /// past the end, for a document pushed by source alone (the memtable
    /// scratch), and for a stored document with no string `_id` — the scan
    /// never makes a candidate of that one.
    pub(crate) fn identity(&self, position: usize) -> Option<(&str, Option<u64>)> {
        self.identities
            .get(position)?
            .as_ref()
            .map(|identity| (&*identity.id, identity.seq_no))
    }

    /// Bytes this column keeps alive, for the segment hydration budget.
    pub(crate) fn retained_bytes(&self) -> u64 {
        let id_bytes: usize = self
            .identities
            .iter()
            .flatten()
            .map(|identity| identity.id.len())
            .sum();
        let bytes = self.data.capacity() * std::mem::size_of::<f32>()
            + self.entries.capacity() * std::mem::size_of::<VectorEntry>()
            + self.docs.capacity() * std::mem::size_of::<DocVectors>()
            + self.identities.capacity() * std::mem::size_of::<Option<DocIdentity>>()
            + id_bytes
            + std::mem::size_of::<Self>();
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }
}

/// Builds a [`SegmentVectorColumn`] one document at a time, in position order.
pub(crate) struct ColumnBuilder {
    field: String,
    chunk_field: String,
    mode: ColumnMode,
    column: SegmentVectorColumn,
}

impl ColumnBuilder {
    pub(crate) fn new(field: &str, mode: ColumnMode) -> Self {
        Self {
            field: field.to_string(),
            chunk_field: format!("{field}_chunks"),
            mode,
            column: SegmentVectorColumn::default(),
        }
    }

    /// Like [`Self::new`], pre-sizing the flat vector buffer and per-doc
    /// metadata tables when the segment's row count and vector dimension are
    /// already known (e.g. from typed kNN projection).
    pub(crate) fn with_capacity(
        field: &str,
        mode: ColumnMode,
        doc_capacity: usize,
        float_capacity: usize,
    ) -> Self {
        Self {
            field: field.to_string(),
            chunk_field: format!("{field}_chunks"),
            mode,
            column: SegmentVectorColumn {
                data: Vec::with_capacity(float_capacity),
                entries: Vec::with_capacity(doc_capacity),
                docs: Vec::with_capacity(doc_capacity),
                identities: Vec::with_capacity(doc_capacity),
                uniform_pooled_dim: None,
            },
        }
    }

    /// Forget every document but keep the allocations — the memtable path
    /// reuses one builder as per-document scratch.
    pub(crate) fn clear(&mut self) {
        self.column.data.clear();
        self.column.entries.clear();
        self.column.docs.clear();
        self.column.identities.clear();
        self.column.uniform_pooled_dim = None;
    }

    /// The column built so far.
    pub(crate) fn column(&self) -> &SegmentVectorColumn {
        &self.column
    }

    pub(crate) fn finish(mut self) -> SegmentVectorColumn {
        self.column.data.shrink_to_fit();
        self.column.entries.shrink_to_fit();
        self.column.docs.shrink_to_fit();
        self.column.identities.shrink_to_fit();
        self.column.uniform_pooled_dim = detect_uniform_pooled_dim(&self.column);
        self.column
    }

    /// Append a segment's stored document: `{"_id", "_seq_no", "_source"}`,
    /// or a legacy pre-`_source` document whose fields sit at the top level.
    pub(crate) fn push_stored_doc(&mut self, stored: &Value) {
        self.push_vectors(stored_source_view(stored));
        let identity = stored
            .get("_id")
            .and_then(Value::as_str)
            .map(|id| DocIdentity {
                id: id.into(),
                seq_no: stored.get("_seq_no").and_then(Value::as_u64),
            });
        self.column.identities.push(identity);
    }

    /// Append a document given its source object.
    pub(crate) fn push_source(&mut self, source: &Value) {
        self.push_vectors(source);
        self.column.identities.push(None);
    }

    fn push_vectors(&mut self, source: &Value) {
        let doc = match self.mode {
            ColumnMode::PooledOnly => self.push_pooled(source),
            ColumnMode::BestPassage => match field_value_cow(source, &self.chunk_field) {
                Some(chunks) => match chunks.as_ref() {
                    Value::Array(chunks) => self.push_chunks(chunks),
                    _ => self.push_pooled(source),
                },
                None => self.push_pooled(source),
            },
        };
        self.column.docs.push(doc);
    }

    /// Append one row of a segment's typed kNN projection (#1091): the same
    /// document [`Self::push_stored_doc`] would have read, decoded straight to
    /// `f32` by the storage layer instead of through `serde_json::Value`.
    ///
    /// The storage decoder converts each element with the same `as_f64()` then
    /// `as f32` this builder uses, and refuses a column outright — the caller
    /// falls back to the stored documents — whenever a cell holds anything the
    /// `Value` path would have had to drop or skip (a non-number element, a
    /// non-finite value, a passage that is not an array). So every row it does
    /// hand over yields the entries `push_stored_doc` would have pushed:
    /// `chunks` present wins in [`ColumnMode::BestPassage`], a passage keeps
    /// its array index as its ordinal, and `None` is an absent or null cell.
    pub(crate) fn push_projected(
        &mut self,
        id: Option<&str>,
        seq_no: Option<u64>,
        pooled: Option<&[f32]>,
        chunks: Option<&[Vec<f32>]>,
    ) {
        let chunks = match self.mode {
            ColumnMode::BestPassage => chunks,
            ColumnMode::PooledOnly => None,
        };
        let doc = match (chunks, pooled) {
            (Some(chunks), _) => {
                let first = self.column.entries.len();
                for (position, chunk) in chunks.iter().enumerate() {
                    let Ok(ordinal) = u32::try_from(position) else {
                        continue;
                    };
                    self.push_f32_vector(chunk, ordinal);
                }
                DocVectors::Chunks {
                    first,
                    count: self.column.entries.len() - first,
                }
            }
            (None, Some(pooled)) => DocVectors::Pooled(self.push_f32_vector(pooled, 0)),
            (None, None) => DocVectors::Absent,
        };
        self.column.docs.push(doc);
        self.column.identities.push(id.map(|id| DocIdentity {
            id: id.into(),
            seq_no,
        }));
    }

    fn push_f32_vector(&mut self, values: &[f32], ordinal: u32) -> usize {
        let start = self.column.data.len();
        self.column.data.extend_from_slice(values);
        let norm = norm_f64(&self.column.data[start..]);
        self.column.entries.push(VectorEntry {
            start,
            len: values.len(),
            ordinal,
            norm,
        });
        self.column.entries.len() - 1
    }

    fn push_chunks(&mut self, chunks: &[Value]) -> DocVectors {
        let first = self.column.entries.len();
        for (position, chunk) in chunks.iter().enumerate() {
            // The ordinal is the passage's position in the ORIGINAL array, so
            // a skipped passage never renumbers the ones after it.
            let Ok(ordinal) = u32::try_from(position) else {
                continue;
            };
            match chunk {
                Value::Array(elements) => {
                    self.push_vector(elements, ordinal);
                }
                Value::String(text) => {
                    if let Some(values) = xerj_common::packed_f32::unpack_f32_vector(text) {
                        self.push_f32_vector(&values, ordinal);
                    }
                }
                _ => {}
            }
        }
        DocVectors::Chunks {
            first,
            count: self.column.entries.len() - first,
        }
    }

    fn push_pooled(&mut self, source: &Value) -> DocVectors {
        match field_value_cow(source, &self.field).as_deref() {
            Some(Value::Array(elements)) => DocVectors::Pooled(self.push_vector(elements, 0)),
            // #1940 packed form. Same f32 bits `push_vector` would have
            // produced from the number array.
            Some(Value::String(text)) => match xerj_common::packed_f32::unpack_f32_vector(text) {
                Some(values) => DocVectors::Pooled(self.push_f32_vector(&values, 0)),
                None => DocVectors::Absent,
            },
            _ => DocVectors::Absent,
        }
    }

    fn push_vector(&mut self, elements: &[Value], ordinal: u32) -> usize {
        let start = self.column.data.len();
        self.column
            .data
            .extend(elements.iter().filter_map(|v| v.as_f64().map(|f| f as f32)));
        let len = self.column.data.len() - start;
        let norm = norm_f64(&self.column.data[start..]);
        self.column.entries.push(VectorEntry {
            start,
            len,
            ordinal,
            norm,
        });
        self.column.entries.len() - 1
    }
}

/// The source object of a segment's stored document, without cloning it.
///
/// Reassembled segment documents are `{"_id", "_seq_no", "_source": {...}}`;
/// legacy pre-M7 segments keep the fields at the top level, beside `_id`.
pub(crate) fn stored_source_view(stored: &Value) -> &Value {
    stored.get("_source").unwrap_or(stored)
}

/// [`get_field_value`] without the clone when the field is a literal key at
/// the source root — which is where a vector field and its generated
/// companions live. Anything else (a dotted path, an array of objects, the
/// multi-field fallback) is answered by `get_field_value` itself, so the two
/// resolve identically by construction.
fn field_value_cow<'a>(source: &'a Value, field: &str) -> Option<Cow<'a, Value>> {
    if let Value::Object(map) = source {
        if let Some(value) = map.get(field) {
            return Some(Cow::Borrowed(value));
        }
    }
    get_field_value(source, field).map(Cow::Owned)
}

/// Strictly sequential `f64` dot product. Shared with
/// `compute_vector_similarity`; do not reorder or widen this reduction — a
/// different summation order changes the low bits of every score.
#[inline]
pub(crate) fn dot_f64(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (*x as f64) * (*y as f64))
        .sum()
}

/// Strictly sequential `f64` dot product against a query vector widened to
/// `f64` once up front (`query.iter().map(|&x| x as f64)`).
///
/// Bit-identical to [`dot_f64`] — the exact same `f64` products are computed
/// (via SIMD widening + vector multiply where available, with zero FMA
/// contraction) and summed in exact index order `0..n` — while eliminating
/// redundant `f32 -> f64` conversions of the query vector and scalar load/cvt
/// overhead on every candidate in an exact scan.
#[inline]
pub(crate) fn dot_f64_with_query(query_f64: &[f64], doc: &[f32]) -> f64 {
    let n = query_f64.len().min(doc.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (`asimd`) is mandatory on all aarch64 targets and slices
        // have length >= `n`.
        return unsafe { dot_f64_with_query_neon(query_f64.as_ptr(), doc.as_ptr(), n) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is mandatory on x86_64 (within x86-64-v2 baseline) and
        // slices have length >= `n`.
        return unsafe { dot_f64_with_query_sse2(query_f64.as_ptr(), doc.as_ptr(), n) };
    }
    #[allow(unreachable_code)]
    {
        let mut acc = -0.0f64;
        for i in 0..n {
            acc += query_f64[i] * (doc[i] as f64);
        }
        acc
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dot_f64_with_query_neon(pq: *const f64, pd: *const f32, n: usize) -> f64 {
    use std::arch::aarch64::*;
    let mut acc = -0.0f64;
    let mut i = 0usize;
    while i + 4 <= n {
        let d4 = vld1q_f32(pd.add(i));
        let d_lo = vcvt_f64_f32(vget_low_f32(d4));
        let d_hi = vcvt_high_f64_f32(d4);
        let p_lo = vmulq_f64(vld1q_f64(pq.add(i)), d_lo);
        let p_hi = vmulq_f64(vld1q_f64(pq.add(i + 2)), d_hi);
        // Strictly sequential accumulation in exact index order (no reassociation, no FMA).
        acc += vgetq_lane_f64::<0>(p_lo);
        acc += vgetq_lane_f64::<1>(p_lo);
        acc += vgetq_lane_f64::<0>(p_hi);
        acc += vgetq_lane_f64::<1>(p_hi);
        i += 4;
    }
    while i < n {
        acc += *pq.add(i) * (*pd.add(i) as f64);
        i += 1;
    }
    acc
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn dot_f64_with_query_sse2(pq: *const f64, pd: *const f32, n: usize) -> f64 {
    use std::arch::x86_64::*;
    let mut acc = -0.0f64;
    let mut i = 0usize;
    while i + 4 <= n {
        let d4 = _mm_loadu_ps(pd.add(i));
        let d_lo = _mm_cvtps_pd(d4);
        let d_hi = _mm_cvtps_pd(_mm_movehl_ps(d4, d4));
        let p_lo = _mm_mul_pd(_mm_loadu_pd(pq.add(i)), d_lo);
        let p_hi = _mm_mul_pd(_mm_loadu_pd(pq.add(i + 2)), d_hi);
        let mut buf = [0.0f64; 4];
        _mm_storeu_pd(buf.as_mut_ptr(), p_lo);
        _mm_storeu_pd(buf.as_mut_ptr().add(2), p_hi);
        acc += buf[0];
        acc += buf[1];
        acc += buf[2];
        acc += buf[3];
        i += 4;
    }
    while i < n {
        acc += *pq.add(i) * (*pd.add(i) as f64);
        i += 1;
    }
    acc
}

/// Strictly sequential `f64` dot products of ONE widened query against FOUR
/// document vectors simultaneously.
///
/// Each document's accumulator is summed in exact index order `0..n` with zero
/// FMA contraction, so every lane is **bit-identical** to [`dot_f64`] while
/// saturating multi-lane `f64` SIMD pipelines (2×2-wide NEON on `aarch64`,
/// 4-wide AVX2 or 2×2-wide SSE2 on `x86_64`) for a ~2.5–4× throughput gain on
/// exact kNN scans.
#[inline]
pub(crate) fn dot4_f64_with_query(
    query_f64: &[f64],
    d0: &[f32],
    d1: &[f32],
    d2: &[f32],
    d3: &[f32],
) -> [f64; 4] {
    let n = query_f64
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (`asimd`) is mandatory on aarch64 and all slices have len >= `n`.
        return unsafe {
            dot4_f64_with_query_neon(
                query_f64.as_ptr(),
                d0.as_ptr(),
                d1.as_ptr(),
                d2.as_ptr(),
                d3.as_ptr(),
                n,
            )
        };
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime check confirmed AVX2 and all slices have len >= `n`.
            return unsafe {
                dot4_f64_with_query_avx2(
                    query_f64.as_ptr(),
                    d0.as_ptr(),
                    d1.as_ptr(),
                    d2.as_ptr(),
                    d3.as_ptr(),
                    n,
                )
            };
        }
        // SAFETY: SSE2 is mandatory on x86_64 and all slices have len >= `n`.
        return unsafe {
            dot4_f64_with_query_sse2(
                query_f64.as_ptr(),
                d0.as_ptr(),
                d1.as_ptr(),
                d2.as_ptr(),
                d3.as_ptr(),
                n,
            )
        };
    }
    #[allow(unreachable_code)]
    {
        let mut r = [-0.0f64; 4];
        for i in 0..n {
            let q = query_f64[i];
            r[0] += q * (d0[i] as f64);
            r[1] += q * (d1[i] as f64);
            r[2] += q * (d2[i] as f64);
            r[3] += q * (d3[i] as f64);
        }
        r
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dot4_f64_with_query_neon(
    pq: *const f64,
    pd0: *const f32,
    pd1: *const f32,
    pd2: *const f32,
    pd3: *const f32,
    n: usize,
) -> [f64; 4] {
    use std::arch::aarch64::*;
    let mut acc01 = vdupq_n_f64(-0.0);
    let mut acc23 = vdupq_n_f64(-0.0);
    let mut i = 0usize;
    while i + 4 <= n {
        let q01 = vld1q_f64(pq.add(i));
        let q23 = vld1q_f64(pq.add(i + 2));

        let d0 = vld1q_f32(pd0.add(i));
        let d1 = vld1q_f32(pd1.add(i));
        let d2 = vld1q_f32(pd2.add(i));
        let d3 = vld1q_f32(pd3.add(i));

        let p0_lo = vmulq_f64(q01, vcvt_f64_f32(vget_low_f32(d0)));
        let p0_hi = vmulq_f64(q23, vcvt_high_f64_f32(d0));
        let p1_lo = vmulq_f64(q01, vcvt_f64_f32(vget_low_f32(d1)));
        let p1_hi = vmulq_f64(q23, vcvt_high_f64_f32(d1));
        let p2_lo = vmulq_f64(q01, vcvt_f64_f32(vget_low_f32(d2)));
        let p2_hi = vmulq_f64(q23, vcvt_high_f64_f32(d2));
        let p3_lo = vmulq_f64(q01, vcvt_f64_f32(vget_low_f32(d3)));
        let p3_hi = vmulq_f64(q23, vcvt_high_f64_f32(d3));

        // 2×2 transpose keeps lane 0 = doc0/doc2 and lane 1 = doc1/doc3 in
        // strictly sequential index order i, i+1, i+2, i+3 (no FMA).
        acc01 = vaddq_f64(acc01, vzip1q_f64(p0_lo, p1_lo));
        acc23 = vaddq_f64(acc23, vzip1q_f64(p2_lo, p3_lo));
        acc01 = vaddq_f64(acc01, vzip2q_f64(p0_lo, p1_lo));
        acc23 = vaddq_f64(acc23, vzip2q_f64(p2_lo, p3_lo));
        acc01 = vaddq_f64(acc01, vzip1q_f64(p0_hi, p1_hi));
        acc23 = vaddq_f64(acc23, vzip1q_f64(p2_hi, p3_hi));
        acc01 = vaddq_f64(acc01, vzip2q_f64(p0_hi, p1_hi));
        acc23 = vaddq_f64(acc23, vzip2q_f64(p2_hi, p3_hi));

        i += 4;
    }
    let mut r = [
        vgetq_lane_f64::<0>(acc01),
        vgetq_lane_f64::<1>(acc01),
        vgetq_lane_f64::<0>(acc23),
        vgetq_lane_f64::<1>(acc23),
    ];
    while i < n {
        let q = *pq.add(i);
        r[0] += q * (*pd0.add(i) as f64);
        r[1] += q * (*pd1.add(i) as f64);
        r[2] += q * (*pd2.add(i) as f64);
        r[3] += q * (*pd3.add(i) as f64);
        i += 1;
    }
    r
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn dot4_f64_with_query_avx2(
    pq: *const f64,
    pd0: *const f32,
    pd1: *const f32,
    pd2: *const f32,
    pd3: *const f32,
    n: usize,
) -> [f64; 4] {
    use std::arch::x86_64::*;
    let mut acc = _mm256_set1_pd(-0.0);
    let mut i = 0usize;
    while i + 4 <= n {
        let r0 = _mm_loadu_ps(pd0.add(i));
        let r1 = _mm_loadu_ps(pd1.add(i));
        let r2 = _mm_loadu_ps(pd2.add(i));
        let r3 = _mm_loadu_ps(pd3.add(i));

        // 4×4 transpose: col_k = [d0[i+k], d1[i+k], d2[i+k], d3[i+k]].
        let t0 = _mm_unpacklo_ps(r0, r1);
        let t1 = _mm_unpacklo_ps(r2, r3);
        let t2 = _mm_unpackhi_ps(r0, r1);
        let t3 = _mm_unpackhi_ps(r2, r3);
        let c0 = _mm_movelh_ps(t0, t1);
        let c1 = _mm_movehl_ps(t1, t0);
        let c2 = _mm_movelh_ps(t2, t3);
        let c3 = _mm_movehl_ps(t3, t2);

        acc = _mm256_add_pd(
            acc,
            _mm256_mul_pd(_mm256_set1_pd(*pq.add(i)), _mm256_cvtps_pd(c0)),
        );
        acc = _mm256_add_pd(
            acc,
            _mm256_mul_pd(_mm256_set1_pd(*pq.add(i + 1)), _mm256_cvtps_pd(c1)),
        );
        acc = _mm256_add_pd(
            acc,
            _mm256_mul_pd(_mm256_set1_pd(*pq.add(i + 2)), _mm256_cvtps_pd(c2)),
        );
        acc = _mm256_add_pd(
            acc,
            _mm256_mul_pd(_mm256_set1_pd(*pq.add(i + 3)), _mm256_cvtps_pd(c3)),
        );
        i += 4;
    }
    let mut r = [0.0f64; 4];
    _mm256_storeu_pd(r.as_mut_ptr(), acc);
    while i < n {
        let q = *pq.add(i);
        r[0] += q * (*pd0.add(i) as f64);
        r[1] += q * (*pd1.add(i) as f64);
        r[2] += q * (*pd2.add(i) as f64);
        r[3] += q * (*pd3.add(i) as f64);
        i += 1;
    }
    r
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn dot4_f64_with_query_sse2(
    pq: *const f64,
    pd0: *const f32,
    pd1: *const f32,
    pd2: *const f32,
    pd3: *const f32,
    n: usize,
) -> [f64; 4] {
    use std::arch::x86_64::*;
    let mut acc01 = _mm_set1_pd(-0.0);
    let mut acc23 = _mm_set1_pd(-0.0);
    let mut i = 0usize;
    while i + 4 <= n {
        let r0 = _mm_loadu_ps(pd0.add(i));
        let r1 = _mm_loadu_ps(pd1.add(i));
        let r2 = _mm_loadu_ps(pd2.add(i));
        let r3 = _mm_loadu_ps(pd3.add(i));

        let t0 = _mm_unpacklo_ps(r0, r1);
        let t1 = _mm_unpacklo_ps(r2, r3);
        let t2 = _mm_unpackhi_ps(r0, r1);
        let t3 = _mm_unpackhi_ps(r2, r3);
        let cols = [
            _mm_movelh_ps(t0, t1),
            _mm_movehl_ps(t1, t0),
            _mm_movelh_ps(t2, t3),
            _mm_movehl_ps(t3, t2),
        ];
        for (k, c) in cols.into_iter().enumerate() {
            let qv = _mm_set1_pd(*pq.add(i + k));
            acc01 = _mm_add_pd(acc01, _mm_mul_pd(qv, _mm_cvtps_pd(c)));
            acc23 = _mm_add_pd(acc23, _mm_mul_pd(qv, _mm_cvtps_pd(_mm_movehl_ps(c, c))));
        }
        i += 4;
    }
    let mut r = [0.0f64; 4];
    _mm_storeu_pd(r.as_mut_ptr(), acc01);
    _mm_storeu_pd(r.as_mut_ptr().add(2), acc23);
    while i < n {
        let q = *pq.add(i);
        r[0] += q * (*pd0.add(i) as f64);
        r[1] += q * (*pd1.add(i) as f64);
        r[2] += q * (*pd2.add(i) as f64);
        r[3] += q * (*pd3.add(i) as f64);
        i += 1;
    }
    r
}

fn detect_uniform_pooled_dim(column: &SegmentVectorColumn) -> Option<usize> {
    let n = column.docs.len();
    if n == 0 || column.entries.len() != n || column.identities.len() != n {
        return None;
    }
    let dim = column.entries[0].len;
    if column.data.len() != n.checked_mul(dim)? {
        return None;
    }
    for p in 0..n {
        if column.docs[p] != DocVectors::Pooled(p) {
            return None;
        }
        let e = &column.entries[p];
        if e.start != p * dim || e.len != dim || e.ordinal != 0 {
            return None;
        }
        if column.identities[p].is_none() {
            return None;
        }
    }
    Some(dim)
}

/// Strictly sequential `f64` Euclidean norm. Same warning as [`dot_f64`].
#[inline]
pub(crate) fn norm_f64(v: &[f32]) -> f64 {
    v.iter()
        .map(|x| (*x as f64) * (*x as f64))
        .sum::<f64>()
        .sqrt()
}

/// Top-level `_source` column projection safe to apply while hydrating kNN
/// winners before `apply_source_filter_measured` runs.
#[derive(Clone, Copy)]
pub(crate) enum KnnSourceProjection<'a> {
    /// Keep every top-level field (fallback when aggs, highlight, fields,
    /// scripts, sort, collapse, rescore, explain, savings, or defer_source
    /// could observe arbitrary `_source` fields).
    All,
    /// Keep no `_source` fields (`_source: false`), plus optional `extra_kept`.
    Empty { extra_kept: Option<&'a str> },
    /// Keep only top-level fields matching `includes` (plus optional `extra_kept`).
    Includes {
        includes: &'a [String],
        extra_kept: Option<&'a str>,
    },
    /// Keep every top-level field except literal / `prefix*` exclusions.
    Excludes {
        excludes: &'a [String],
        extra_kept: Option<&'a str>,
    },
    /// Keep every top-level field except generated embedding companions.
    OmitSet {
        omit: &'a HashSet<String>,
        extra_kept: Option<&'a str>,
    },
}

impl<'a> KnnSourceProjection<'a> {
    pub(crate) fn for_request(
        request: &'a SearchRequest,
        generated_companion_fields: &'a HashSet<String>,
    ) -> Self {
        if !matches!(request.savings, SavingsMode::Off) {
            return Self::All;
        }
        Self::for_request_ignoring_savings(request, generated_companion_fields)
    }

    /// Like [`Self::for_request`], ignoring `request.savings` so callers that
    /// measure the raw `_source` wire byte length directly from stored compact
    /// JSON slices can still project out unrequested fields (such as 128–1536-d
    /// vector arrays) without full JSON float parsing.
    pub(crate) fn for_request_ignoring_savings(
        request: &'a SearchRequest,
        generated_companion_fields: &'a HashSet<String>,
    ) -> Self {
        if request.aggs.is_some()
            || !request.fields.is_empty()
            || request.highlight.is_some()
            || request.script_fields.is_some()
            || !request.sort.is_empty()
            || request.collapse.is_some()
            || !request.rescore.is_empty()
            || request.explain
            || request.leaf_ts_field.is_some()
            || request.defer_source
        {
            return Self::All;
        }
        match &request.source {
            SourceFilter::Enabled(false) => Self::Empty { extra_kept: None },
            SourceFilter::Enabled(true) => Self::All,
            SourceFilter::Includes(includes) if !includes.is_empty() => Self::Includes {
                includes,
                extra_kept: None,
            },
            SourceFilter::Fields { includes, .. } if !includes.is_empty() => Self::Includes {
                includes,
                extra_kept: None,
            },
            SourceFilter::Fields { includes, excludes }
                if includes.is_empty() && !excludes.is_empty() =>
            {
                Self::Excludes {
                    excludes,
                    extra_kept: None,
                }
            }
            SourceFilter::Default
                if !generated_companion_fields.is_empty()
                    && !generated_companion_fields
                        .iter()
                        .any(|f| f.contains('.') || f.contains('*')) =>
            {
                Self::OmitSet {
                    omit: generated_companion_fields,
                    extra_kept: None,
                }
            }
            _ => Self::All,
        }
    }

    #[inline]
    pub(crate) fn with_extra_kept(self, field: &'a str) -> Self {
        match self {
            Self::All => Self::All,
            Self::Empty { .. } => Self::Empty {
                extra_kept: Some(field),
            },
            Self::Includes { includes, .. } => Self::Includes {
                includes,
                extra_kept: Some(field),
            },
            Self::Excludes { excludes, .. } => Self::Excludes {
                excludes,
                extra_kept: Some(field),
            },
            Self::OmitSet { omit, .. } => Self::OmitSet {
                omit,
                extra_kept: Some(field),
            },
        }
    }

    #[inline]
    pub(crate) fn is_all(self) -> bool {
        matches!(self, Self::All)
    }

    #[inline]
    pub(crate) fn is_empty_only(self) -> bool {
        matches!(self, Self::Empty { extra_kept: None })
    }

    #[inline]
    pub(crate) fn keeps(self, column: &str) -> bool {
        match self {
            Self::All => true,
            Self::Empty { extra_kept } => extra_kept == Some(column),
            Self::Includes {
                includes,
                extra_kept,
            } => extra_kept == Some(column) || projection_keeps_column(includes, column),
            Self::Excludes {
                excludes,
                extra_kept,
            } => {
                if extra_kept == Some(column) {
                    return true;
                }
                !excludes.iter().any(|exc| {
                    if exc.contains('.') {
                        return false;
                    }
                    if let Some(prefix) = exc.strip_suffix('*') {
                        !prefix.contains('*') && column.starts_with(prefix)
                    } else {
                        !exc.contains('*') && column == exc
                    }
                })
            }
            Self::OmitSet { omit, extra_kept } => {
                extra_kept == Some(column) || !omit.contains(column)
            }
        }
    }
}

#[inline]
fn projection_keeps_column(keep: &[String], column: &str) -> bool {
    keep.iter().any(|field| {
        if let Some(prefix) = field.strip_suffix('*') {
            if prefix.contains('*') {
                return true;
            }
            return column.starts_with(prefix)
                || (prefix.starts_with(column) && prefix[column.len()..].starts_with('.'));
        }
        if field.contains('*') {
            return true;
        }
        column == field
            || (field.starts_with(column) && field[column.len()..].starts_with('.'))
            || (column.starts_with(field.as_str()) && column[field.len()..].starts_with('.'))
    })
}

/// Find the exact compact wire byte length of `"_source":{...}` inside a
/// stored document JSON slice (from `stored_slices_cache`) without parsing
/// float arrays or allocating a `serde_json::Value`.
///
/// Returns `None` if the slice is not a compact stored wrapper, has internal
/// passage metadata (`PASSAGE_METADATA_PREFIX`), or carries a packed f32
/// vector string (`PACKED_F32_PREFIX`), so callers can fall back to full
/// `serde_json::from_slice` measurement.
pub(crate) fn raw_compact_source_wire_len(slice: &[u8]) -> Option<u64> {
    if slice.first() != Some(&b'{') || slice.last() != Some(&b'}') {
        return None;
    }
    let mut pos = 1usize;
    let n = slice.len();
    loop {
        if pos >= n || slice[pos] != b'"' {
            return None;
        }
        let key_start = pos + 1;
        let key_end = scan_raw_json_string_end(slice, pos)?;
        let key = &slice[key_start..key_end - 1];
        pos = key_end;
        if slice.get(pos) != Some(&b':') {
            return None;
        }
        pos += 1;
        let val_start = pos;
        let val_end = skip_raw_json_value(slice, val_start)?;
        if key == b"_source" {
            let src = &slice[val_start..val_end];
            if src.first() != Some(&b'{') {
                return None;
            }
            // Bail out if `_source` contains internal passage metadata or
            // packed f32 strings, whose wire size differs after stripping or
            // expanding.
            if contains_subslice(
                src,
                xerj_query::executor::PASSAGE_METADATA_PREFIX.as_bytes(),
            ) || contains_subslice(src, xerj_common::packed_f32::PACKED_F32_PREFIX.as_bytes())
            {
                return None;
            }
            // Verify compact JSON around the opening brace / first field so
            // pretty-printed legacy docs fall back safely.
            if src.len() >= 2 && matches!(src[1], b' ' | b'\t' | b'\r' | b'\n') {
                return None;
            }
            return Some(src.len() as u64);
        }
        pos = val_end;
        match slice.get(pos) {
            Some(&b',') => pos += 1,
            Some(&b'}') => return None,
            _ => return None,
        }
    }
}

#[inline]
fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let first = needle[0];
    let mut offset = 0usize;
    while let Some(rel) = memchr::memchr(first, &haystack[offset..]) {
        let start = offset + rel;
        if start + needle.len() > haystack.len() {
            return false;
        }
        if &haystack[start..start + needle.len()] == needle {
            return true;
        }
        offset = start + 1;
    }
    false
}

#[inline]
fn scan_raw_json_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut pos = start + 1;
    loop {
        let rel = memchr::memchr2(b'"', b'\\', &bytes[pos..])?;
        pos += rel;
        if bytes[pos] == b'"' {
            return Some(pos + 1);
        }
        pos += 2;
        if pos > bytes.len() {
            return None;
        }
    }
}

#[inline]
fn skip_raw_json_delimited(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 1usize;
    let mut pos = start + 1;
    loop {
        let rel = memchr::memchr3(b'"', open, close, &bytes[pos..])?;
        pos += rel;
        let b = bytes[pos];
        if b == b'"' {
            pos = scan_raw_json_string_end(bytes, pos)?;
        } else if b == open {
            depth += 1;
            pos += 1;
        } else {
            depth -= 1;
            pos += 1;
            if depth == 0 {
                return Some(pos);
            }
        }
    }
}

#[inline]
fn skip_raw_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    match *bytes.get(start)? {
        b'"' => scan_raw_json_string_end(bytes, start),
        b'[' => skip_raw_json_delimited(bytes, start, b'[', b']'),
        b'{' => skip_raw_json_delimited(bytes, start, b'{', b'}'),
        b't' => (bytes.get(start..start + 4) == Some(b"true")).then_some(start + 4),
        b'f' => (bytes.get(start..start + 5) == Some(b"false")).then_some(start + 5),
        b'n' => (bytes.get(start..start + 4) == Some(b"null")).then_some(start + 4),
        b'-' | b'0'..=b'9' => {
            let mut pos = start + 1;
            while pos < bytes.len()
                && !matches!(
                    bytes[pos],
                    b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n'
                )
            {
                pos += 1;
            }
            Some(pos)
        }
        _ => None,
    }
}

/// Resolve a kNN `filter` directly against one segment's `.dv` columns,
/// returning the ascending list of matching doc positions in `0..doc_count`,
/// or `None` if any clause cannot be answered authoritatively from `.dv`
/// (in which case the caller falls back to the stored-document scan).
///
/// Supports `Term` (keyword without normalizer, numeric, boolean), `Terms`
/// (keyword without normalizer, numeric), `Range` (numeric/date), and `Bool`
/// conjunctions (`must` + `filter`, empty `should`/`must_not`), plus
/// `Constant` / `Boosted` wrappers.
pub(crate) fn dv_knn_filter_positions(
    cols: &BTreeMap<String, Column>,
    filter: &QueryNode,
    schema: &Schema,
    doc_count: usize,
) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    if dv_knn_filter_positions_into(cols, filter, schema, doc_count, &mut out) {
        Some(out)
    } else {
        None
    }
}

/// Reusable-buffer variant of [`dv_knn_filter_positions`]: populates `out`
/// with ascending matching doc positions in `0..doc_count` and returns `true`,
/// or leaves `out` cleared and returns `false` if any clause cannot be
/// answered authoritatively from `.dv`.
pub(crate) fn dv_knn_filter_positions_into(
    cols: &BTreeMap<String, Column>,
    filter: &QueryNode,
    schema: &Schema,
    doc_count: usize,
    out: &mut Vec<u32>,
) -> bool {
    out.clear();
    match filter {
        QueryNode::Constant { query, .. } | QueryNode::Boosted { query, .. } => {
            dv_knn_filter_positions_into(cols, query, schema, doc_count, out)
        }
        QueryNode::Term { field, value, .. } => dv_term_positions_sorted_into(
            cols,
            field,
            std::slice::from_ref(value),
            schema,
            doc_count,
            out,
        ),
        QueryNode::Terms { field, values, .. } => {
            dv_term_positions_sorted_into(cols, field, values, schema, doc_count, out)
        }
        QueryNode::Range {
            field,
            gte,
            gt,
            lte,
            lt,
            ..
        } => {
            let Some(pos) = dv_range_positions_sorted(
                cols,
                field,
                gte.as_ref(),
                gt.as_ref(),
                lte.as_ref(),
                lt.as_ref(),
                schema,
                doc_count,
            ) else {
                return false;
            };
            *out = pos;
            true
        }
        QueryNode::Bool {
            must,
            should,
            must_not,
            filter,
            ..
        } if should.is_empty()
            && must_not.is_empty()
            && (!must.is_empty() || !filter.is_empty()) =>
        {
            let mut sets: Vec<Vec<u32>> = Vec::with_capacity(must.len() + filter.len());
            for clause in must.iter().chain(filter.iter()) {
                let Some(positions) = dv_knn_filter_positions(cols, clause, schema, doc_count)
                else {
                    return false;
                };
                if positions.is_empty() {
                    return true;
                }
                sets.push(positions);
            }
            sets.sort_by_key(Vec::len);
            let mut iter = sets.into_iter();
            let mut acc = iter.next().unwrap_or_default();
            for next in iter {
                acc = intersect_sorted_u32(&acc, &next);
                if acc.is_empty() {
                    break;
                }
            }
            *out = acc;
            true
        }
        _ => false,
    }
}

fn dv_term_positions_sorted_into(
    cols: &BTreeMap<String, Column>,
    field: &str,
    values: &[Value],
    schema: &Schema,
    doc_count: usize,
    out: &mut Vec<u32>,
) -> bool {
    if field.starts_with('_') {
        return false;
    }
    let Some(fc) = schema.field(field) else {
        return false;
    };
    if values.is_empty() {
        return true;
    }
    match fc.field_type {
        FieldType::Keyword if fc.options.normalizer.is_none() => {
            let Some(Column::Keyword(kw_col)) = cols.get(field) else {
                return false;
            };
            if kw_col.doc_count as usize != doc_count {
                return false;
            }
            if values.len() == 1 {
                let Value::String(s) = &values[0] else {
                    return false;
                };
                if s.contains('/') {
                    return false;
                }
                let Some(target) = kw_col.ord_for_term(s) else {
                    return true;
                };
                let est = kw_col
                    .per_ord_count
                    .get(target as usize)
                    .copied()
                    .unwrap_or(0) as usize;
                out.reserve(est);
                if kw_col.null_bitmap.is_empty() {
                    for (pos, &ord) in kw_col.ords.iter().enumerate() {
                        if ord == target {
                            out.push(pos as u32);
                        }
                    }
                } else {
                    for (pos, &ord) in kw_col.ords.iter().enumerate() {
                        if ord == target && !kw_col.null_bitmap.contains(pos as u32) {
                            out.push(pos as u32);
                        }
                    }
                }
                return true;
            }
            let mut ords: Vec<u32> = Vec::with_capacity(values.len());
            for v in values {
                let Value::String(s) = v else {
                    return false;
                };
                // CIDR subnets expand in source scan, never a single literal ord (#786).
                if s.contains('/') {
                    return false;
                }
                if let Some(ord) = kw_col.ord_for_term(s) {
                    ords.push(ord);
                }
            }
            if ords.is_empty() {
                return true;
            }
            ords.sort_unstable();
            ords.dedup();
            let est: usize = ords
                .iter()
                .map(|&o| kw_col.per_ord_count.get(o as usize).copied().unwrap_or(0) as usize)
                .sum();
            out.reserve(est);
            let no_nulls = kw_col.null_bitmap.is_empty();
            if ords.len() == 1 {
                let target = ords[0];
                if no_nulls {
                    for (pos, &ord) in kw_col.ords.iter().enumerate() {
                        if ord == target {
                            out.push(pos as u32);
                        }
                    }
                } else {
                    for (pos, &ord) in kw_col.ords.iter().enumerate() {
                        if ord == target && !kw_col.null_bitmap.contains(pos as u32) {
                            out.push(pos as u32);
                        }
                    }
                }
            } else if ords.len() <= 8 {
                if no_nulls {
                    for (pos, &ord) in kw_col.ords.iter().enumerate() {
                        if ords.contains(&ord) {
                            out.push(pos as u32);
                        }
                    }
                } else {
                    for (pos, &ord) in kw_col.ords.iter().enumerate() {
                        if ords.contains(&ord) && !kw_col.null_bitmap.contains(pos as u32) {
                            out.push(pos as u32);
                        }
                    }
                }
            } else if no_nulls {
                for (pos, &ord) in kw_col.ords.iter().enumerate() {
                    if ords.binary_search(&ord).is_ok() {
                        out.push(pos as u32);
                    }
                }
            } else {
                for (pos, &ord) in kw_col.ords.iter().enumerate() {
                    if ords.binary_search(&ord).is_ok() && !kw_col.null_bitmap.contains(pos as u32)
                    {
                        out.push(pos as u32);
                    }
                }
            }
            true
        }
        FieldType::Long | FieldType::Double => {
            let Some(Column::Numeric(num_col)) = cols.get(field) else {
                return false;
            };
            if num_col.doc_count as usize != doc_count {
                return false;
            }
            for v in values {
                let Some(f) = v.as_f64() else {
                    return false;
                };
                out.extend(num_col.range_doc_ids(f, f, true, true));
            }
            out.sort_unstable();
            out.dedup();
            true
        }
        FieldType::Boolean => {
            let Some(Column::Numeric(num_col)) = cols.get(field) else {
                return false;
            };
            if num_col.doc_count as usize != doc_count {
                return false;
            }
            for v in values {
                let Value::Bool(b) = v else {
                    return false;
                };
                let f = if *b { 1.0f64 } else { 0.0f64 };
                out.extend(num_col.range_doc_ids(f, f, true, true));
            }
            out.sort_unstable();
            out.dedup();
            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn dv_range_positions_sorted(
    cols: &BTreeMap<String, Column>,
    field: &str,
    gte: Option<&Value>,
    gt: Option<&Value>,
    lte: Option<&Value>,
    lt: Option<&Value>,
    schema: &Schema,
    doc_count: usize,
) -> Option<Vec<u32>> {
    if field.starts_with('_') {
        return None;
    }
    let fc = schema.field(field)?;
    if !matches!(
        fc.field_type,
        FieldType::Long | FieldType::Double | FieldType::Date
    ) {
        return None;
    }
    let Column::Numeric(num_col) = cols.get(field)? else {
        return None;
    };
    if num_col.doc_count as usize != doc_count {
        return None;
    }
    let parse = |v: Option<&Value>| -> Option<Option<f64>> {
        match v {
            None => Some(None),
            Some(Value::Number(n)) => Some(n.as_f64()),
            Some(Value::String(s)) => {
                if let Ok(f) = s.parse::<f64>() {
                    return Some(Some(f));
                }
                crate::aggs::parse_date_ms(&Value::String(s.clone())).map(|ms| Some(ms as f64))
            }
            _ => None,
        }
    };
    let gte = parse(gte)?;
    let gt = parse(gt)?;
    let lte = parse(lte)?;
    let lt = parse(lt)?;
    let (lo, lo_incl) = match (gte, gt) {
        (Some(v), _) => (v, true),
        (None, Some(v)) => (v, false),
        (None, None) => (f64::NEG_INFINITY, true),
    };
    let (hi, hi_incl) = match (lte, lt) {
        (Some(v), _) => (v, true),
        (None, Some(v)) => (v, false),
        (None, None) => (f64::INFINITY, true),
    };
    let mut out = num_col.range_doc_ids(lo, hi, lo_incl, hi_incl);
    out.sort_unstable();
    Some(out)
}

fn intersect_sorted_u32(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn views(column: &SegmentVectorColumn, position: usize) -> Vec<(u32, Vec<f32>)> {
        match column.doc(position) {
            DocVectorsView::Absent => Vec::new(),
            DocVectorsView::Pooled(v) => vec![(v.ordinal, v.values.to_vec())],
            DocVectorsView::Chunks(iter) => iter.map(|v| (v.ordinal, v.values.to_vec())).collect(),
        }
    }

    #[test]
    fn best_passage_prefers_the_chunk_companion_over_the_pooled_vector() {
        let mut b = ColumnBuilder::new("body_vector", ColumnMode::BestPassage);
        b.push_stored_doc(&json!({"_id": "a", "_source": {
            "body_vector": [9.0, 9.0],
            "body_vector_chunks": [[1.0, 0.0], [0.0, 1.0]],
        }}));
        let column = b.finish();
        assert_eq!(
            views(&column, 0),
            vec![(0, vec![1.0, 0.0]), (1, vec![0.0, 1.0])]
        );
    }

    #[test]
    fn skipped_passages_keep_the_ordinals_of_the_ones_after_them() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_source(&json!({"v_chunks": [[1.0, 0.0], "not a vector", [0.0, 1.0]]}));
        let column = b.finish();
        assert_eq!(
            views(&column, 0),
            vec![(0, vec![1.0, 0.0]), (2, vec![0.0, 1.0])]
        );
    }

    #[test]
    fn an_empty_passage_array_skips_the_document_instead_of_falling_back() {
        // The scan this replaces `continue`d here; falling back to the pooled
        // vector would surface a document it never returned.
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_source(&json!({"v": [1.0, 0.0], "v_chunks": ["x", 3]}));
        b.push_source(&json!({"v": [1.0, 0.0], "v_chunks": []}));
        let column = b.finish();
        assert!(views(&column, 0).is_empty());
        assert!(views(&column, 1).is_empty());
    }

    #[test]
    fn a_non_array_chunk_companion_falls_back_to_the_pooled_vector() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_source(&json!({"v": [0.5, 0.25], "v_chunks": "nope"}));
        let column = b.finish();
        assert_eq!(views(&column, 0), vec![(0, vec![0.5, 0.25])]);
    }

    #[test]
    fn pooled_only_ignores_the_chunk_companion() {
        let mut b = ColumnBuilder::new("v", ColumnMode::PooledOnly);
        b.push_source(&json!({"v": [0.5, 0.25], "v_chunks": [[1.0, 0.0]]}));
        let column = b.finish();
        assert_eq!(views(&column, 0), vec![(0, vec![0.5, 0.25])]);
    }

    #[test]
    fn non_numeric_elements_are_dropped_like_the_scan_dropped_them() {
        // `filter_map(as_f64)` shortens the vector; the length check against
        // the query then rejects it at query time, as it always did.
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_source(&json!({"v": [1.0, "x", 2.0]}));
        let column = b.finish();
        assert_eq!(views(&column, 0), vec![(0, vec![1.0, 2.0])]);
    }

    #[test]
    fn missing_and_non_array_vectors_are_absent_and_positions_stay_aligned() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_source(&json!({"other": 1}));
        b.push_source(&json!({"v": "text"}));
        b.push_source(&json!({"v": [3.0]}));
        let column = b.finish();
        assert_eq!(column.len(), 3);
        assert!(views(&column, 0).is_empty());
        assert!(views(&column, 1).is_empty());
        assert_eq!(views(&column, 2), vec![(0, vec![3.0])]);
        assert!(views(&column, 99).is_empty(), "past the end is absent");
    }

    #[test]
    fn legacy_documents_without_source_are_read_at_the_top_level() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_stored_doc(&json!({"_id": "legacy", "v": [1.0, 2.0]}));
        let column = b.finish();
        assert_eq!(views(&column, 0), vec![(0, vec![1.0, 2.0])]);
    }

    #[test]
    fn stored_documents_carry_their_identity_and_sources_do_not() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_stored_doc(&json!({"_id": "a", "_seq_no": 7, "_source": {"v": [1.0]}}));
        b.push_stored_doc(&json!({"_id": "legacy", "v": [2.0]}));
        b.push_stored_doc(&json!({"_id": 3, "_source": {"v": [3.0]}}));
        b.push_source(&json!({"v": [4.0]}));
        let column = b.finish();
        assert_eq!(column.identity(0), Some(("a", Some(7))));
        assert_eq!(column.identity(1), Some(("legacy", None)));
        assert_eq!(column.identity(2), None, "a non-string _id is no candidate");
        assert_eq!(column.identity(3), None, "a bare source has no identity");
        assert_eq!(column.identity(99), None);
        let mut scratch = ColumnBuilder::new("v", ColumnMode::BestPassage);
        scratch.push_stored_doc(&json!({"_id": "a", "_source": {"v": [1.0]}}));
        scratch.clear();
        scratch.push_source(&json!({"v": [1.0]}));
        assert_eq!(
            scratch.column().identity(0),
            None,
            "clear forgets identities"
        );
    }

    #[test]
    fn dotted_vector_fields_resolve_through_get_field_value() {
        let mut b = ColumnBuilder::new("emb.v", ColumnMode::BestPassage);
        b.push_source(&json!({"emb": {"v": [1.0, 2.0]}}));
        let column = b.finish();
        assert_eq!(views(&column, 0), vec![(0, vec![1.0, 2.0])]);
    }

    #[test]
    fn stored_norm_is_the_value_the_scan_would_recompute() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_source(&json!({"v": [0.1, -0.7, 0.33, 1e-3]}));
        let column = b.finish();
        let DocVectorsView::Pooled(v) = column.doc(0) else {
            panic!("expected a pooled vector");
        };
        assert_eq!(v.norm.to_bits(), norm_f64(v.values).to_bits());
    }

    #[test]
    fn clear_reuses_the_builder_as_scratch() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_source(&json!({"v": [1.0]}));
        b.clear();
        b.push_source(&json!({"v": [2.0]}));
        assert_eq!(b.column().len(), 1);
        assert_eq!(views(b.column(), 0), vec![(0, vec![2.0])]);
    }

    #[test]
    fn dot_f64_with_query_is_bit_identical_to_dot_f64() {
        for dim in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 63, 64, 128, 384] {
            let mut q: Vec<f32> = (0..dim)
                .map(|i| ((i as f32 * 0.173).sin()) * 1.7 - 0.3)
                .collect();
            let mut d: Vec<f32> = (0..dim)
                .map(|i| ((i as f32 * 0.311).cos()) * 1.3 + 0.2)
                .collect();
            if dim >= 4 {
                q[0] = -0.0;
                d[1] = 0.0;
                q[2] = 1e15;
                d[3] = -1e-15;
            }
            let q64: Vec<f64> = q.iter().map(|&x| x as f64).collect();
            assert_eq!(
                dot_f64(&q, &d).to_bits(),
                dot_f64_with_query(&q64, &d).to_bits(),
                "dim={dim} must be bit-identical"
            );
        }
    }

    #[test]
    fn uniform_pooled_dim_detected_for_clean_stored_columns() {
        let mut b = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b.push_stored_doc(&json!({"_id": "0", "_source": {"v": [1.0, 2.0, 3.0]}}));
        b.push_stored_doc(&json!({"_id": "1", "_source": {"v": [4.0, 5.0, 6.0]}}));
        let col = b.finish();
        assert_eq!(col.uniform_pooled_dim(), Some(3));
        let (vals, norm) = col.pooled_vector_at(1, 3);
        assert_eq!(vals, &[4.0, 5.0, 6.0]);
        assert_eq!(norm.to_bits(), norm_f64(vals).to_bits());

        // Missing vector disables uniform fast path.
        let mut b2 = ColumnBuilder::new("v", ColumnMode::BestPassage);
        b2.push_stored_doc(&json!({"_id": "0", "_source": {"v": [1.0, 2.0]}}));
        b2.push_stored_doc(&json!({"_id": "1", "_source": {"other": 1}}));
        assert_eq!(b2.finish().uniform_pooled_dim(), None);
    }

    #[test]
    fn dot4_f64_with_query_is_bit_identical_to_dot_f64() {
        for dim in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 63, 64, 128, 384] {
            let q: Vec<f32> = (0..dim)
                .map(|i| ((i as f32 * 0.173).sin()) * 1.7 - 0.3)
                .collect();
            let q64: Vec<f64> = q.iter().map(|&x| x as f64).collect();
            let docs: [Vec<f32>; 4] = std::array::from_fn(|k| {
                (0..dim)
                    .map(|i| ((i as f32 * (0.19 + 0.07 * k as f32)).cos()) * 1.3 + 0.2)
                    .collect()
            });
            let got = dot4_f64_with_query(&q64, &docs[0], &docs[1], &docs[2], &docs[3]);
            for k in 0..4 {
                assert_eq!(
                    dot_f64(&q, &docs[k]).to_bits(),
                    got[k].to_bits(),
                    "dim={dim} lane={k} must be bit-identical"
                );
            }
        }
    }

    #[test]
    fn raw_compact_source_wire_len_matches_serde_and_bails_on_special_markers() {
        let src = json!({"category": "cat_3", "vec": [0.1, -0.2, 0.3], "title": "hello"});
        let doc = json!({"_id": "42", "_seq_no": 42, "_source": src});
        let raw = serde_json::to_vec(&doc).unwrap();
        let expected = serde_json::to_vec(&src).unwrap().len() as u64;
        assert_eq!(raw_compact_source_wire_len(&raw), Some(expected));

        // Bails on packed f32 string
        let packed = xerj_common::packed_f32::pack_f32_vector(&[1.0, 2.0]).unwrap();
        let doc_packed = json!({"_id": "1", "_source": {"v": packed}});
        assert_eq!(
            raw_compact_source_wire_len(&serde_json::to_vec(&doc_packed).unwrap()),
            None
        );
    }

    #[test]
    fn dv_knn_filter_positions_supports_term_terms_range_and_bool() {
        use xerj_common::types::FieldConfig;
        use xerj_storage::doc_values::{KeywordColumn, NumericColumn};

        let mut schema = Schema::empty();
        schema
            .add_field(FieldConfig::new("category", FieldType::Keyword))
            .unwrap();
        schema
            .add_field(FieldConfig::new("price", FieldType::Long))
            .unwrap();

        let kw = KeywordColumn::from_iter(vec![
            Some("books".to_string()),
            Some("tech".to_string()),
            None,
            Some("tech".to_string()),
            Some("music".to_string()),
        ])
        .unwrap();
        let num = NumericColumn::from_iter(
            [
                Some(10.0f64),
                Some(50.0),
                Some(30.0),
                Some(100.0),
                Some(20.0),
            ]
            .into_iter()
            .map(|v| v.map(|f| f.to_bits() as i64)),
        );
        let mut cols = BTreeMap::new();
        cols.insert("category".to_string(), Column::Keyword(kw));
        cols.insert("price".to_string(), Column::Numeric(num));

        // Single keyword term
        let term_q = QueryNode::Term {
            field: "category".into(),
            value: json!("tech"),
            boost: None,
        };
        assert_eq!(
            dv_knn_filter_positions(&cols, &term_q, &schema, 5),
            Some(vec![1, 3])
        );

        // Multi-term keyword `terms`
        let terms_q = QueryNode::Terms {
            field: "category".into(),
            values: vec![json!("books"), json!("music"), json!("missing")],
            boost: None,
        };
        assert_eq!(
            dv_knn_filter_positions(&cols, &terms_q, &schema, 5),
            Some(vec![0, 4])
        );

        // Numeric range
        let range_q = QueryNode::Range {
            field: "price".into(),
            gte: Some(json!(20)),
            gt: None,
            lte: Some(json!(60)),
            lt: None,
            boost: None,
            lenient: false,
        };
        assert_eq!(
            dv_knn_filter_positions(&cols, &range_q, &schema, 5),
            Some(vec![1, 2, 4])
        );

        // Bool filter conjunction: category == "tech" AND 20 <= price <= 60
        let bool_q = QueryNode::Bool {
            must: vec![],
            should: vec![],
            must_not: vec![],
            filter: vec![term_q, range_q],
            minimum_should_match: None,
        };
        assert_eq!(
            dv_knn_filter_positions(&cols, &bool_q, &schema, 5),
            Some(vec![1])
        );

        // CIDR string bails safely to None
        let cidr_q = QueryNode::Term {
            field: "category".into(),
            value: json!("10.0.0.0/8"),
            boost: None,
        };
        assert_eq!(dv_knn_filter_positions(&cols, &cidr_q, &schema, 5), None);
    }

    #[test]
    fn knn_source_projection_skips_unrequested_vectors() {
        let mut req = SearchRequest::default();
        req.source = SourceFilter::Includes(vec!["category".into()]);
        let empty = HashSet::new();
        let proj = KnnSourceProjection::for_request(&req, &empty);
        assert!(!proj.is_all());
        assert!(proj.keeps("category"));
        assert!(!proj.keeps("vec"));

        // With aggs, falls back to All
        req.aggs = Some(json!({"c": {"terms": {"field": "category"}}}));
        assert!(KnnSourceProjection::for_request(&req, &empty).is_all());
    }
}
