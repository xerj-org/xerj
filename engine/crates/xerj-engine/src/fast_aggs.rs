//! Doc-values (columnar) fast path for `size:0 + match_all + aggs` searches.
//!
//! Root-cause context (2026-07, agg-hang cluster): every agg family that the
//! old M2-G2 fast path didn't serve fell back to `run_aggs_with_all` over a
//! fully materialised JSON corpus — an O(N) stored-section decompress + parse
//! of EVERY live document per request, plus O(N × buckets) per-bucket clone
//! passes inside `run_terms`/`run_composite`, and an O(N²) merge loop in
//! `variable_width_histogram`.  At 1M+ docs that exceeds any network timeout,
//! so the benchmark marked ~27 agg families "collapsed".  The M2-G2 fast path
//! itself had been stubbed to `None` since the M5.1 sharded-memtable refactor
//! (see ARCHITECTURE_V5 §2.4/§6), so *nothing* was served columnar.
//!
//! This module revives the fast path as a real executor over the per-segment
//! `.dv` doc-values sidecars (`Index::dv_columns_for`, cached) plus the live
//! sharded memtable (materialised as a small doc slice — memtables are
//! bounded by the flush threshold).  Coverage: the metric leaves
//! (avg/sum/min/max/stats/value_count), terms (± metric / top_hits sub-aggs),
//! range, date_range, filter, filters, adjacency_matrix, composite,
//! sampler/random_sampler, variable_width_histogram, date_histogram
//! (± metric sub-aggs and the full pipeline-agg family).
//!
//! Correctness contract: the output must be byte-identical to the brute
//! `run_aggs_with_all` path for every shape this module accepts (modulo
//! float-summation rounding order).  Anything not *provably* identical bails
//! with `None` and the caller falls back to the brute path.  Shared shaping
//! helpers (`typed_term_key`, `run_top_hits_with_total`,
//! `apply_bucket_pipeline_ops`, `resolve_sibling_pipelines`,
//! `run_pipeline_agg`, `run_sampler`) are reused from `aggs.rs` so bucket
//! rendering cannot drift.
//!
//! Hard gates (any failure → `None` → brute fallback):
//! * `XERJ_DISABLE_FAST_AGGS=1` env kill switch.
//! * Index must have ≥ `FAST_AGG_MIN_DOCS` docs — small indices are fast on
//!   the brute path anyway, and this keeps the (tiny-corpus) ES-YAML
//!   conformance suite pinned to the reference implementation.
//! * Deletes: either none present, or (since #1260) every non-empty snapshot
//!   segment's ghost-position bitmap is empty — per-segment admission via
//!   `ghost_positions_for`, with the memtable views liveness-gated, the
//!   delete-blind memtable columnar summaries switched off, and the
//!   version-map epoch re-checked before the result is returned.  A MERGED
//!   index (ghosts compacted away) re-qualifies instead of staying disabled
//!   forever on the monotonic `ghost_events` counter.  Since #1267 a segment
//!   with resident ghosts is admitted for ONE provably row-exact plan — a
//!   top-level filter plus a single plain `terms` agg — where every number
//!   comes from the fused row pass (ghosted rows skipped) and the
//!   live-filtered memtable walks, never from a delete-blind O(1) stat.
//!   Since #3444 every other plan reads a dirty segment through a live-row
//!   copy of the columns it references (`live_row_view`), priced against
//!   `limits.max_query_memory_mb`; it bails only if those copies exceed it.
//! * Every non-empty segment must have a decodable `.dv` sidecar.
//!
//! Known accepted divergences vs brute (documented, benign for the fast-path
//! trigger conditions): array-valued fields (the `.dv` builder skips arrays)
//! and `_doc_count` rollup weights are not modelled for *segment-resident*
//! docs — memtable docs go through the exact brute extractors.

use super::*;
use crate::aggs::{
    apply_bucket_pipeline_ops, auto_date_offset_ms, auto_date_pick_interval, calendar_bucket_key,
    detect_fractional_digits, doc_count_weight, doc_matches_filter, extract_date_ms_values,
    extract_field_values, extract_numeric, extract_numeric_values, fixed_interval_is_calendar_only,
    format_histogram_key, format_number_pattern, format_range_val, get_nested_field,
    interval_to_ms, is_calendar_interval, java_double_str, matrix_stats_from_rows,
    next_calendar_bucket, parse_date_ms, parse_offset_ms, render_date_format, render_iso_date,
    resolve_sibling_pipelines, run_pipeline_agg, run_sampler, run_top_hits_with_total,
    typed_term_key,
};
use crate::memtable::MemBoolPred;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use xerj_storage::doc_values::{Column, KeywordColumn, NumericColumn, PresenceColumn};

/// Compile the top-level agg filter JSON (the restricted shape
/// `query_node_to_agg_filter` emits: `term`/`range`/`bool{must,filter}`) into a
/// pure conjunction of memtable columnar predicates, for the O(matching)
/// filtered-memtable fold (`ShardedFtsMemtable::filtered_docs_arc`).
///
/// Only Term (keyword string) and numeric Range leaves — and a `bool` with just
/// `must`/`filter` clauses of those — are expressible as a `[MemBoolPred]`
/// conjunction.  `terms` (a disjunction), `match_all`, and anything richer yield
/// `None`, so the caller keeps the exact full-memtable walk.  This is the
/// columnar-predicate sibling of `compile_top_pred`; the fast-agg memtable fold
/// always re-applies `doc_matches_filter` on top, so this only needs to be a
/// no-false-negative candidate generator.
fn mem_preds_from_agg_filter(filter: &Value) -> Option<Vec<MemBoolPred>> {
    fn push_leaf(filter: &Value, out: &mut Vec<MemBoolPred>) -> Option<()> {
        let obj = filter.as_object()?;
        if obj.len() != 1 {
            return None;
        }
        let (qtype, body) = obj.iter().next()?;
        match qtype.as_str() {
            "term" => {
                let fm = body.as_object()?;
                if fm.len() != 1 {
                    return None;
                }
                let (field, expected) = fm.iter().next()?;
                let value = match expected {
                    Value::String(s) => {
                        if s.contains('/') {
                            return None; // CIDR — mirror mem_bool_preds
                        }
                        s.clone()
                    }
                    _ => return None,
                };
                out.push(MemBoolPred::Term {
                    field: field.clone(),
                    value,
                    // String needles only (numbers bail above).
                    num: None,
                });
                Some(())
            }
            "range" => {
                let fm = body.as_object()?;
                if fm.len() != 1 {
                    return None;
                }
                let (field, bounds) = fm.iter().next()?;
                let b = bounds.as_object()?;
                let get = |k: &str| -> Option<Option<f64>> {
                    match b.get(k) {
                        None => Some(None),
                        Some(Value::Number(n)) => Some(n.as_f64()),
                        _ => None, // date-string / non-numeric bound → bail
                    }
                };
                // Reject any present-but-non-numeric bound.
                for k in ["gte", "gt", "lte", "lt"] {
                    if b.contains_key(k) && get(k)?.is_none() {
                        return None;
                    }
                }
                out.push(MemBoolPred::Range {
                    field: field.clone(),
                    gte: get("gte")?,
                    gt: get("gt")?,
                    lte: get("lte")?,
                    lt: get("lt")?,
                });
                Some(())
            }
            "bool" => {
                let bo = body.as_object()?;
                if bo.keys().any(|k| k != "must" && k != "filter") {
                    return None;
                }
                for key in ["must", "filter"] {
                    if let Some(clauses) = bo.get(key) {
                        for c in clauses.as_array()? {
                            push_leaf(c, out)?;
                        }
                    }
                }
                Some(())
            }
            _ => None, // terms / match_all / … → not a pure Term/Range conjunction
        }
    }
    let mut out = Vec::new();
    push_leaf(filter, &mut out)?;
    if out.is_empty() {
        return None;
    }
    Some(out)
}

/// Minimum index size (live docs) before the columnar path activates.
/// Below this the brute JSON path answers in single-digit milliseconds and
/// remains the reference implementation for conformance corpora.
/// Threshold below which the brute agg interpreter runs; at or above this
/// count the columnar `.dv` fast path serves supported agg plans.
/// 1 000 keeps tiny test/memtable indices on the brute path (including
/// `agg_memory_budget.rs`'s 900-doc guard) while unlocking sub-millisecond
/// columnar aggs on small-to-medium corpora (e.g. 1k–10k docs).
const FAST_AGG_MIN_DOCS: u64 = 1_000;

fn fast_aggs_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| {
        std::env::var("XERJ_DISABLE_FAST_AGGS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

/// One on-disk segment's columns + identity.
#[derive(Clone)]
struct SegEntry<'a> {
    id: Cow<'a, str>,
    cols: super::Resident<super::DocValueMap>,
    docs: u32,
    /// [#1267] This segment's ghost-position bitmap, carried only when it
    /// is NON-empty and the admission gate let the segment through anyway
    /// (the row-exact plan — see `try_fast_aggs`).  Bit set ⇔ the row at
    /// that position is deleted or superseded; every row-fold in the
    /// row-exact plan must skip set bits.  `None` = provably ghost-free,
    /// the shape every executor was originally built under.
    ghosts: Option<std::sync::Arc<Vec<u64>>>,
    /// Live-row view: `cols` and `docs` cover only this segment's live rows,
    /// and `row_map[row]` is the physical (stored-section) row behind view
    /// row `row`. Set when a dirty segment was admitted for a plan that is
    /// not row-exact (see [`live_row_view`]). Per-segment caches keyed by
    /// `id` describe the physical row space, so a view never reads or
    /// writes them.
    row_map: Option<std::sync::Arc<Vec<u32>>>,
}

/// Bit `row` of a ghost-position bitmap (bit pos set ⇔ row is deleted or
/// superseded).  Out-of-range rows are live: the bitmap is sized for the
/// segment's row space, and a short one simply has no ghosts past its end.
#[inline]
fn ghost_bit(ghosts: &[u64], row: u32) -> bool {
    ghosts
        .get((row >> 6) as usize)
        .is_some_and(|w| (w >> (row & 63)) & 1 != 0)
}

/// Look up a doc-value column for `field`, falling back to the `.keyword`
/// multi-field's parent name when the exact field has no column of its own.
/// A text field's auto-created `.keyword` multi-field shares the *same*
/// physical column, stored under the parent's name — this mirrors the
/// identical `.keyword` fallback the brute-force path applies when walking
/// `_source` directly (`extract_array_path_values` in `aggs.rs`). Without it,
/// every
/// fast-path reference to `<field>.keyword` silently sees no column at all,
/// even though the data is right there under `<field>`.
///
/// EVERY column lookup on the fast path goes through here — both agg
/// *targets* (`SegEntry::col`) and query/filter *predicates*
/// (`resolve_pred`). Keeping one implementation is the point: the two used
/// to resolve names differently, and the predicate side failed CLOSED
/// (missing column ⇒ "this segment matches nothing"), so a filtered panel
/// on `<field>.keyword` returned a small plausible number instead of an
/// error while the unfiltered one next to it was correct.
fn dv_col<'a>(cols: &'a super::DocValueMap, field: &str) -> Option<&'a Column> {
    cols.get(field)
        .or_else(|| field.strip_suffix(".keyword").and_then(|p| cols.get(p)))
}

impl SegEntry<'_> {
    /// This segment's doc-value column for `field` — see [`dv_col`].
    #[inline]
    fn col(&self, field: &str) -> Option<&Column> {
        dv_col(&self.cols, field)
    }
}

/// True when `field` is a dotted name this segment cannot resolve to a
/// column of its own — not even through [`dv_col`]'s `.keyword` fallback —
/// while some ANCESTOR of it (the name minus one or more trailing
/// `.<segment>`s) does have a column.  That is where the columnar path and
/// the brute reference part company.
///
/// There is more than one brute resolver, and the one a request is actually
/// measured against depends on which part of the request the name appears
/// in.  They do not agree with each other, so this reports the UNION of the
/// names any of them resolves and callers BAIL, letting whichever resolver
/// the request reaches answer it:
///
/// * a top-level query filter (and every other `_source` predicate) is
///   evaluated by `doc_matches_query` → `index.rs::get_field_value`, whose
///   multi-field fallback RECURSES on the parent
///   (`get_field_value(source, &field[..idx])`).  It therefore strips an
///   UNBOUNDED number of trailing segments, provided the name it finally
///   lands on holds a leaf value: `extension.raw.raw`,
///   `extension.keyword.raw` and `extension.raw.raw.raw` all resolve to
///   `extension`'s string.  Measured, not read off the source — see
///   `tests/fast_aggs_multifield_suffix.rs`, whose brute leg returns 3 200
///   for a `term` query on every one of those names.
/// * an aggregation target and a `filters`/`filter` sub-predicate are
///   resolved by `aggs::get_nested_field`, which strips exactly ONE trailing
///   segment, so it resolves `extension.raw` but not `extension.raw.raw`;
/// * `extract_array_path_values` (aggs.rs, just before `get_nested_field`)
///   strips `.keyword` only.
///
/// [`dv_col`] deliberately strips only `.keyword`, so all of these names
/// find no column and the fast path treats the segment as holding no such
/// data: agg targets contribute empty buckets / null metrics and predicates
/// resolve to `SegPred::Never`, i.e. a filtered panel silently reports a
/// small plausible number rather than an error.
///
/// Resolution is deliberately NOT widened to match any one of them (see the
/// module contract: the fast path answers only shapes it can prove
/// byte-identical, and there is no single brute behaviour to be identical
/// TO).  Bailing is correct against all three, because after a bail the
/// request is answered by the very resolver it would have been measured
/// against.
///
/// Ancestors are probed with a plain `cols.get` rather than [`dv_col`]: the
/// loop already visits every prefix, so a `.keyword`-stripping probe would
/// only re-test a prefix the next iteration reaches anyway.
///
/// Ancestors are probed against the doc-value columns, and those exist only
/// for TOP-LEVEL scalar fields: `build_doc_value_columns` (index.rs) iterates
/// only the top-level keys of `_source`, so a scalar leaf nested under an
/// object has no column of its own either.
///
/// The scope, stated honestly because an earlier draft got it wrong: this
/// predicate closes only the MULTI-FIELD-SUFFIX divergence, where the parent
/// that owns a column is a real top-level field (`extension.raw.raw` ->
/// `extension`). It CANNOT see the nested-OBJECT divergence (`geo.city`, which
/// brute resolves by recursing into the object) or the suppressed-array one
/// (`tags`, whose column is dropped for being multi-valued): neither has an
/// ancestor column at any depth, so this returns `false` for both, and a
/// genuinely absent sub-path (`geo.missing`) is indistinguishable from a
/// present one here. Those two are closed instead by the schema-keyed root
/// check in [`field_needs_brute_fallback`] (#128), which is why the predicate
/// path routes its column misses through that function rather than this one.
#[inline]
fn has_ancestor_col(cols: &super::DocValueMap, field: &str) -> bool {
    let mut rest = field;
    while let Some((ancestor, _)) = rest.rsplit_once('.') {
        if cols.get(ancestor).is_some() {
            return true;
        }
        rest = ancestor;
    }
    false
}

#[cfg(test)]
fn dotted_suffix_diverges_from_brute(cols: &super::DocValueMap, field: &str) -> bool {
    if dv_col(cols, field).is_some() {
        return false;
    }
    has_ancestor_col(cols, field)
}

/// True when `field` is a name fast_aggs cannot resolve to a column —
/// neither the exact name nor its `.keyword`-stripped form (see
/// `SegEntry::col`) — in EVERY flushed segment, yet brute's
/// `get_field_value` still resolves it, so answering it columnarly would
/// drop data brute reports. Coverage is judged per segment (#143): the
/// executors `continue` past a column-less segment, so a single segment
/// missing the column already loses that segment's docs even when every
/// other segment carries it. A free function (not a `FastCtx` method) so
/// it's testable without constructing a full `FastCtx`, which needs a real
/// `&Index`.
///
/// Three ways brute out-resolves the columnar path, all bailed here:
///
/// * a multi-field suffix (of any depth) other than `.keyword` that a brute
///   resolver strips and the columnar path does not — see
///   [`dotted_suffix_diverges_from_brute`].  That check is per-segment and
///   runs FIRST, because a name that resolves exactly in one segment but only
///   via an ancestor in another still diverges on the second segment's rows;
/// * a scalar leaf nested under an object (`geo.city`, `machine.os.keyword`):
///   its root (`geo` / `machine`) is a mapped field, but no segment ever
///   carries a column for an object field itself, so brute recurses into the
///   `_source` object while the columnar path has nothing;
/// * a TOP-LEVEL field whose column was SUPPRESSED because it is multi-valued
///   (`tags` / `tags.raw`): `build_doc_value_columns` ships NO column for an
///   array-poisoned field, so brute reads the `_source` array while the
///   columnar path sees no column — indistinguishable at the column level
///   from a genuine absence, hence the schema check below.  Suppression is
///   decided per segment, so the same field can be covered in one segment
///   and suppressed in the next (scalar docs flushed first, array docs
///   later); partial coverage must bail exactly like total absence, which
///   is why the coverage check demands ALL segments, not ANY.
///
/// `mapped_fields` — see `FastCtx::mapped_fields` — is the schema signal that
/// separates those last two (present-but-uncolumned) from a genuine absence:
/// a field whose name AND top-level root are both unmapped was never indexed,
/// and IS a valid empty/null result worth returning on the fast path.
fn field_needs_brute_fallback(
    field: &str,
    segs: &[SegEntry<'_>],
    mapped_fields: &MappedFields,
) -> bool {
    // Single pass over `segs`: when `s.col(field)` is present,
    // `dotted_suffix_diverges_from_brute` is false; when absent, check for any
    // dotted ancestor column and record partial coverage (#143).
    let mut all_present = !segs.is_empty();
    for s in segs {
        if s.col(field).is_some() {
            continue;
        }
        all_present = false;
        if has_ancestor_col(&s.cols, field) {
            return true;
        }
    }
    if all_present {
        return false;
    }
    // The column is missing from at least one segment. Bail iff brute would
    // still resolve the name — i.e. the exact name (a suppressed top-level
    // array such as `tags`, or a flat dotted field name) or, for a dotted
    // path, its top-level root (`geo` for `geo.city`, `tags` for `tags.raw`)
    // is a field the schema maps: at the column level a per-segment
    // suppression is indistinguishable from the field being absent from that
    // segment's docs, and only the suppressed case has data for brute to
    // find. A name whose root is unmapped is genuinely absent everywhere and
    // stays on the fast path as a real empty result.
    //
    // That "unmapped root means absent" step holds only while every field in
    // `_source` is mapped, i.e. under `dynamic` or `strict` mapping. Under
    // `dynamic: false` (#3514) an unmapped object leaf is still in `_source`
    // with no column, so a miss proves nothing and the request bails, like
    // the function_score columnar guard (#3506).
    if !mapped_fields.unmapped_means_absent {
        return true;
    }
    let root = field.split_once('.').map_or(field, |(r, _)| r);
    mapped_fields.contains(field) || mapped_fields.contains(root)
}

/// The schema facts [`field_needs_brute_fallback`] keys off: every field name
/// the schema maps, and whether an unmapped name is proof the field is absent
/// from `_source` (true under `dynamic` / `strict` mapping only).
pub(super) struct MappedFields {
    pub(super) names: std::collections::HashSet<String>,
    pub(super) unmapped_means_absent: bool,
}

impl MappedFields {
    fn contains(&self, field: &str) -> bool {
        self.names.contains(field)
    }
}

/// Nothing mapped, under a mode where unmapped means absent.
impl Default for MappedFields {
    fn default() -> Self {
        Self {
            names: std::collections::HashSet::new(),
            unmapped_means_absent: true,
        }
    }
}

/// Memtable docs for the fast path.
///
/// `Owned` is the original brute-parity representation: every buffered doc
/// deep-cloned with `_id` / `_index` / `_seq_no` injected.  It is only
/// needed when the agg tree can actually OBSERVE those meta fields
/// (`top_hits`, or an agg targeting `_id`/`_index`/`_seq_no`).  For every
/// other shape we use `Shared`: Arc clones of the buffered sources — no
/// deep clone, no injection.  Under a bulk writer the memtable holds 10⁴-10⁵
/// docs, and the per-request Owned build (~100-300 ms of `clone_subtree` +
/// version-map lookups) dominated terms/cardinality latency.
enum MemDocs {
    Owned(Vec<Value>),
    Shared {
        ids: Vec<String>,
        srcs: Vec<std::sync::Arc<Value>>,
    },
}

impl MemDocs {
    fn len(&self) -> usize {
        match self {
            MemDocs::Owned(v) => v.len(),
            MemDocs::Shared { srcs, .. } => srcs.len(),
        }
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn iter(&self) -> Box<dyn Iterator<Item = &Value> + '_> {
        match self {
            MemDocs::Owned(v) => Box::new(v.iter()),
            MemDocs::Shared { srcs, .. } => Box::new(srcs.iter().map(|a| a.as_ref())),
        }
    }
    /// Materialise doc `i` brute-corpus-style (meta fields injected).
    fn owned(&self, i: usize, idx: &Index) -> Option<Value> {
        match self {
            MemDocs::Owned(v) => v.get(i).cloned(),
            MemDocs::Shared { ids, srcs } => {
                let mut v: Value = srcs.get(i)?.as_ref().clone();
                let id = ids.get(i)?;
                if let Some(o) = v.as_object_mut() {
                    o.entry("_id".to_string())
                        .or_insert_with(|| Value::String(id.clone()));
                    o.entry("_index".to_string())
                        .or_insert_with(|| Value::String(idx.name.to_string()));
                    if let Some(seq) = idx.lookup_seq_no(id) {
                        o.entry("_seq_no".to_string()).or_insert_with(|| json!(seq));
                    }
                }
                Some(v)
            }
        }
    }
}

pub(super) struct FastCtx<'a> {
    idx: &'a Index,
    segs: Vec<SegEntry<'a>>,
    /// Memtable docs (see `MemDocs`), built LAZILY on first executor
    /// access: the columnar terms/cardinality memtable arms don't touch
    /// per-doc sources at all, so the per-request materialisation
    /// (doc_id String clones + Arc bumps over the whole buffered set —
    /// several ms at a drain-lagged memtable, EVERY agg request) is only
    /// paid by executors that genuinely walk docs.
    mem_docs: std::sync::OnceLock<MemDocs>,
    /// Whether the agg tree can observe meta fields (`top_hits`, `_id`,
    /// `_index`, `_seq_no`) — decides Owned vs Shared at build time.
    needs_owned_mem: bool,
    /// Schema fields mapped `boolean`.  Their `.dv` columns are numeric
    /// 0/1 (indistinguishable from real integers at the column level), but
    /// the brute path renders them as "false"/"true" term keys — so the
    /// terms executor needs the mapping to reproduce that.
    bool_fields: &'a std::collections::HashSet<String>,
    /// Every field name the schema maps.  Dynamic mapping only ever maps
    /// TOP-LEVEL keys, so a nested leaf (`geo.city`) is reached through its
    /// root (`geo`), which IS in this set.  A field with no doc-value column
    /// at any depth in any segment, whose name OR top-level root is in this
    /// set, is one brute's `get_field_value` still resolves — an object's
    /// nested leaf (`geo.city`, root `geo` mapped object), or a top-level
    /// field whose column was SUPPRESSED because it is multi-valued (`tags`
    /// / `tags.raw`, mapped keyword, array-poisoned in
    /// `build_doc_value_columns`) — so the columnar path must bail rather
    /// than answer it empty.  A name whose root is absent from this set is
    /// genuinely absent and stays on the fast path.  See
    /// `field_needs_brute_fallback`.
    mapped_fields: &'a MappedFields,
    /// Top-level query filter (from `{size:0, query:Q, aggs:…}`), compiled to
    /// a columnar predicate.  `None` == match_all (the whole corpus). When
    /// present, EVERY executor restricts its columnar reduction to matching
    /// segment rows (via the `fused_seg_pass` row gate + `exec_metric_top`'s
    /// filtered loop) and every memtable-doc walk is gated by
    /// `doc_matches_filter(doc, top_filter_query)`.  Only the agg types in
    /// `exec_agg`'s filtered whitelist (metrics, terms, percentiles,
    /// date_histogram, …) support filtering; other agg types bail (None) so
    /// the caller falls back to the exact brute path.
    top_filter: Option<Pred>,
    /// The original ES-JSON query for the top-level filter, used for the
    /// memtable per-doc match (the trusted sibling of `compile_pred`, exactly
    /// as `exec_filter` pairs them).  `None` == match_all.
    top_filter_query: Option<&'a Value>,
    /// The top-level filter compiled to memtable columnar predicates (a pure
    /// Term/Range conjunction), when it is one.  Drives the O(matching)
    /// filtered-memtable fold (`filtered_mem`); `None` when the filter isn't a
    /// pure conjunction (e.g. `terms`) or there is no filter — the executors
    /// then walk the full `mem()` gated by `doc_matches_filter`, exactly as
    /// before.
    top_filter_mem_preds: Option<Vec<MemBoolPred>>,
    /// Lazily-materialised columnar-filtered memtable docs (see `filtered_mem`).
    /// The outer `Option` is the OnceLock cell; the inner `Option` is the
    /// memtable's own "columnar path applicable?" answer (`None` == a bailout,
    /// fall back to full `mem()`).
    mem_filtered: std::sync::OnceLock<Option<Vec<(String, std::sync::Arc<Value>)>>>,
    /// [#1260] `Some(segment-ids-of-the-snapshot)` iff the request was
    /// admitted under the delete-aware gate (every snapshot segment's ghost
    /// bitmap empty — live == physical).  The memtable views (`mem`,
    /// `filtered_mem`) then drop buffered docs whose live copy already sits
    /// in one of those segments (`mem_doc_live`), and the delete-blind
    /// memtable columnar summaries are switched off in favour of the exact
    /// per-doc walks.  `None` == the classic no-deletes path, byte-for-byte
    /// as before.
    mem_live_gate: Option<std::collections::HashSet<String>>,
}

impl<'a> FastCtx<'a> {
    /// Lazy memtable-docs view (see the field doc).  Kept identical to the
    /// eager build this replaces: Owned (deep clone + meta injection) when
    /// the agg tree can observe meta fields, Arc-shared otherwise.
    fn mem(&self) -> &MemDocs {
        self.mem_docs.get_or_init(|| {
            if self.idx.memtable.doc_count() == 0 {
                return MemDocs::Owned(Vec::new());
            }
            if self.needs_owned_mem {
                let gate = self.mem_live_gate.as_ref();
                MemDocs::Owned(
                    self.idx
                        .memtable
                        .all_docs_with_sources()
                        .into_iter()
                        .filter(|(id, _)| gate.is_none_or(|s| self.mem_doc_live(id, s)))
                        .map(|(id, mut v)| {
                            if let Some(o) = v.as_object_mut() {
                                o.entry("_id".to_string())
                                    .or_insert_with(|| Value::String(id.clone()));
                                o.entry("_index".to_string())
                                    .or_insert_with(|| Value::String(self.idx.name.to_string()));
                                if let Some(seq) = self.idx.lookup_seq_no(&id) {
                                    o.entry("_seq_no".to_string()).or_insert_with(|| json!(seq));
                                }
                            }
                            v
                        })
                        .collect(),
                )
            } else {
                let mut pairs = self.idx.memtable.all_docs_with_sources_arc();
                if let Some(snap_ids) = &self.mem_live_gate {
                    pairs.retain(|(id, _)| self.mem_doc_live(id, snap_ids));
                }
                let mut ids = Vec::with_capacity(pairs.len());
                let mut srcs = Vec::with_capacity(pairs.len());
                for (id, src) in pairs {
                    ids.push(id);
                    srcs.push(src);
                }
                MemDocs::Shared { ids, srcs }
            }
        })
    }

    /// [#1260] Liveness of a buffered memtable doc under the admission gate —
    /// the fast path's counterpart of `fold_match_sources`'s memtable check,
    /// adjusted for the OPPOSITE capture order (snapshot first, memtable
    /// lazily after).  A doc is live when nothing in the version map
    /// supersedes it: not deleted, and either still in-memory or repointed
    /// into a segment OUTSIDE this snapshot (that copy is invisible to this
    /// request, so the buffered one remains its only sight).
    fn mem_doc_live(&self, id: &str, snap_ids: &std::collections::HashSet<String>) -> bool {
        match self.idx.store.version_map.get(id) {
            None => true,
            Some(ver) => {
                !ver.deleted
                    && (ver.segment_id.as_ref() == xerj_storage::version_map::IN_MEMORY_SEGMENT_ID
                        || !snap_ids.contains(ver.segment_id.as_ref()))
            }
        }
    }

    /// Columnar-filtered memtable docs for the top-level filter, or `None` when
    /// the columnar fold doesn't apply — the caller then walks the full `mem()`
    /// gated by `doc_matches_filter`, exactly as before.
    ///
    /// Applies ONLY when the top-level filter compiled to a pure Term/Range
    /// conjunction AND the agg tree can't observe meta fields (`needs_owned_mem`
    /// == false — the columnar sources carry no `_id`/`_index`/`_seq_no`, and
    /// under that condition `plan.top_hits` is always `None`, so the positional
    /// `DocRef::Mem`/`mem().len()` paths never run) AND every predicate field is
    /// a scalar doc-valued column in every shard (the memtable returns `None`
    /// otherwise).  The returned set is a no-false-negative superset of the
    /// `doc_matches_filter` set — callers re-apply the JSON matcher for
    /// byte-identical results.
    fn filtered_mem(&self) -> Option<&[(String, std::sync::Arc<Value>)]> {
        if self.needs_owned_mem {
            return None;
        }
        let preds = self.top_filter_mem_preds.as_ref()?;
        self.mem_filtered
            .get_or_init(|| {
                let mut docs = self.idx.memtable.filtered_docs_arc(preds)?;
                // [#1260] Same liveness fold as `mem` — the columnar
                // candidate set may still hold stale pre-drain copies.
                if let Some(snap_ids) = &self.mem_live_gate {
                    docs.retain(|(id, _)| self.mem_doc_live(id, snap_ids));
                }
                Some(docs)
            })
            .as_deref()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Numeric,
    Keyword,
    /// `doc_values: false` field. The column records which rows have a
    /// value, not the value. Term and metric executors must not read it
    /// as a dictionary or a number.
    Presence,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetricKind {
    Avg,
    Sum,
    Min,
    Max,
    Stats,
    ValueCount,
}

#[derive(Clone, Copy, Default)]
struct MetricAcc {
    count: u64,
    sum: f64,
    min: f64,
    max: f64,
}

impl MetricAcc {
    #[inline]
    fn add(&mut self, v: f64) {
        if self.count == 0 {
            self.min = v;
            self.max = v;
        } else {
            if v < self.min {
                self.min = v;
            }
            if v > self.max {
                self.max = v;
            }
        }
        self.count += 1;
        self.sum += v;
    }
    /// value_count-style: value exists but only the count matters.
    #[inline]
    fn add_presence(&mut self) {
        self.count += 1;
    }
}

#[derive(Clone)]
struct MetricSpec {
    name: String,
    kind: MetricKind,
    field: String,
    meta: Option<Value>,
}

struct TopHitsSpec {
    name: String,
    params: Value,
    sort_field: String,
    desc: bool,
    k: usize,
    meta: Option<Value>,
}

/// Where a doc lives, for late-materialisation (top_hits winners).
#[derive(Clone, Copy)]
enum DocRef {
    Mem(usize),
    Seg(usize, u32),
}

/// Compiled sub-aggregation plan for a bucketing parent.
struct SubPlan {
    metrics: Vec<MetricSpec>,
    top_hits: Option<TopHitsSpec>,
    /// (name, agg_type, params, meta) for pipeline-family sub-aggs.  These
    /// are emitted as `run_pipeline_agg` placeholders per bucket (exactly
    /// like the brute path) and then resolved per-bucket + via
    /// `apply_bucket_pipeline_ops` on the parent's bucket array.
    pipelines: Vec<(String, String, Value, Option<Value>)>,
}

const PIPELINE_TYPES: &[&str] = &[
    "avg_bucket",
    "max_bucket",
    "min_bucket",
    "sum_bucket",
    "derivative",
    "moving_avg",
    "cumulative_sum",
    "bucket_selector",
    "bucket_sort",
    "bucket_script",
    "percentiles_bucket",
    "stats_bucket",
    "serial_diff",
    "moving_fn",
    "extended_stats_bucket",
];

fn metric_kind_of(t: &str) -> Option<MetricKind> {
    Some(match t {
        "avg" => MetricKind::Avg,
        "sum" => MetricKind::Sum,
        "min" => MetricKind::Min,
        "max" => MetricKind::Max,
        "stats" => MetricKind::Stats,
        "value_count" => MetricKind::ValueCount,
        _ => return None,
    })
}

/// Split an agg body into (agg_type, params, sub_aggs, meta) the same way
/// `execute_agg_with_all_cached` does.
fn split_agg_body(body: &Value) -> Option<(&str, &Value, Option<&Value>, Option<&Value>)> {
    let obj = body.as_object()?;
    let sub = obj.get("aggs").or_else(|| obj.get("aggregations"));
    let meta = obj.get("meta");
    let type_key = obj
        .keys()
        .find(|k| k.as_str() != "aggs" && k.as_str() != "aggregations" && k.as_str() != "meta")?;
    let params = obj.get(type_key)?;
    Some((type_key.as_str(), params, sub, meta))
}

/// Whitelist check: params object may only contain the listed keys.
fn params_only(params: &Value, allowed: &[&str]) -> bool {
    match params.as_object() {
        Some(o) => o.keys().all(|k| allowed.contains(&k.as_str())),
        None => false,
    }
}

/// [#1267] The one plan shape admitted with DIRTY ghost bitmaps: the aggs
/// tree is EXACTLY one plain `terms` aggregation — a single named entry
/// whose body is `{"terms": {...}}` and nothing else.  No sub-aggs (no
/// `aggs` key), no metrics, no `meta`, no siblings: anything beyond the
/// single terms body makes the shape's cost depend on an executor that may
/// read a delete-blind whole-segment stat, so it keeps today's bail.  The
/// caller additionally requires a top-level filter (checked before calling)
/// so `exec_terms` routes through the fused row pass.
fn single_plain_terms_agg(aggs_obj: &serde_json::Map<String, Value>) -> bool {
    if aggs_obj.len() != 1 {
        return false;
    }
    let Some(body) = aggs_obj.values().next().and_then(|v| v.as_object()) else {
        return false;
    };
    body.len() == 1 && body.contains_key("terms")
}

/// Every object key and string value in the aggs tree and the top-level
/// filter: a superset of the field names the plan can look up. `None` when
/// the tree carries a script, whose field references are not JSON strings of
/// their own — the live view then copies every column.
fn referenced_strings(
    aggs_def: &Value,
    filter: Option<&Value>,
) -> Option<std::collections::HashSet<String>> {
    fn walk(v: &Value, out: &mut std::collections::HashSet<String>) -> bool {
        match v {
            Value::String(s) => {
                out.insert(s.clone());
                true
            }
            Value::Array(a) => a.iter().all(|x| walk(x, out)),
            Value::Object(o) => o.iter().all(|(k, x)| {
                if k == "script" || k == "scripted_metric" {
                    return false;
                }
                out.insert(k.clone());
                walk(x, out)
            }),
            _ => true,
        }
    }
    let mut out = std::collections::HashSet::new();
    if !walk(aggs_def, &mut out) {
        return None;
    }
    if let Some(f) = filter {
        if !walk(f, &mut out) {
            return None;
        }
    }
    Some(out)
}

/// Whether column `col` can be reached from a referenced name: the name
/// itself, the parent of a `.keyword` name (`dv_col`'s fallback), or a dotted
/// ancestor / descendant (`dotted_suffix_diverges_from_brute` probes
/// ancestors; descendants are kept for symmetry).
fn column_is_referenced(col: &str, names: &std::collections::HashSet<String>) -> bool {
    if names.contains(col) {
        return true;
    }
    let dotted_under = |long: &str, short: &str| {
        long.len() > short.len() && long.starts_with(short) && long.as_bytes()[short.len()] == b'.'
    };
    names.iter().any(|n| {
        n.strip_suffix(".keyword") == Some(col) || dotted_under(n, col) || dotted_under(col, n)
    })
}

/// [#3444] A dirty segment (resident deleted/superseded rows) served for a
/// plan that is not row-exact. Every executor's O(1) per-segment stat
/// (`per_ord_count`, `live_count`, `range_count`, the sorted run) counts
/// physical rows, which is why such a segment used to bail the whole request
/// to the brute corpus. The brute corpus clones every live `_source` (priced
/// at 2 KB a doc against `limits.max_query_memory_mb`), so a large index
/// with overwrite history answered `terms` / `date_histogram` /
/// `cardinality` with 429 until a merge compacted the ghosts away.
///
/// Instead, copy the referenced columns keeping only live rows, so the
/// executors see a segment that is ghost-free by construction (the invariant
/// they were written under) and need no change. This is the collector-side
/// "skip dead docs" of tantivy (`src/collector/mod.rs:192-210`, MIT: a
/// segment collector is fed only `alive_bitset` docs), done once per column
/// instead of once per executor. Returns the entry and the bytes its copied
/// columns hold. Uncached; queries go through `Index::cached_live_row_view`
/// (#3467), which keeps the copy per (segment, ghost generation, columns).
#[cfg(test)]
fn live_row_view<'a>(
    id: &'a str,
    cols: &super::Resident<super::DocValueMap>,
    doc_count: u64,
    ghosts: &[u64],
    fields: &Option<std::collections::HashSet<String>>,
) -> Option<(SegEntry<'a>, u64)> {
    let (view, row_map, bytes) = live_row_columns(cols, doc_count, ghosts, fields)?;
    Some((
        live_view_entry(
            id,
            crate::segment_cache_budget::CacheResident::uncached(view),
            std::sync::Arc::new(row_map),
        ),
        bytes,
    ))
}

/// The columns a live-row view of `cols` copies for a plan referencing
/// `fields` (`None`: every column), in `cols` order (sorted).
fn live_view_column_names<'c>(
    cols: &'c super::DocValueMap,
    fields: &Option<std::collections::HashSet<String>>,
) -> Vec<&'c str> {
    cols.keys()
        .filter(|name| match fields {
            Some(names) => column_is_referenced(name, names),
            None => true,
        })
        .map(String::as_str)
        .collect()
}

/// The live-row copy behind [`live_row_view`]: the kept columns, the row map,
/// and the bytes both hold.
fn live_row_columns(
    cols: &super::DocValueMap,
    doc_count: u64,
    ghosts: &[u64],
    fields: &Option<std::collections::HashSet<String>>,
) -> Option<(super::DocValueMap, Vec<u32>, u64)> {
    let n = u32::try_from(doc_count).ok()?;
    let row_map: Vec<u32> = (0..n).filter(|&r| !ghost_bit(ghosts, r)).collect();
    let mut view = super::DocValueMap::new();
    let mut bytes: u64 = (row_map.capacity() as u64).saturating_mul(4);
    for name in live_view_column_names(cols, fields) {
        let kept = cols.get(name)?.retain_rows(&row_map).ok()?;
        bytes = bytes.saturating_add(kept.estimated_retained_bytes());
        view.insert(name.to_string(), kept);
    }
    Some((view, row_map, bytes))
}

fn live_view_entry<'a>(
    id: &'a str,
    cols: super::Resident<super::DocValueMap>,
    row_map: std::sync::Arc<Vec<u32>>,
) -> SegEntry<'a> {
    SegEntry {
        id: Cow::Borrowed(id),
        cols,
        docs: row_map.len() as u32,
        ghosts: None,
        row_map: Some(row_map),
    }
}

/// [#3467] A cached live-row view: the ghost bitmap it was built from, its
/// row map, and the copied columns (charged to the hydration budget).
pub(super) type LiveViewEntry = (
    std::sync::Arc<Vec<u64>>,
    std::sync::Arc<Vec<u32>>,
    super::Resident<super::DocValueMap>,
);

/// Entry cap for `dv_live_view_cache`. Bytes are bounded by the hydration
/// budget; this bounds the key count, since column sets are query-shaped.
const LIVE_VIEW_CACHE_MAX: usize = 256;

impl Index {
    /// [#3467] [`live_row_view`], cached per (segment, ghost generation,
    /// column set). The key is the segment id plus the copied column names;
    /// the generation is the segment's ghost bitmap, stored with the entry: a
    /// hit is served only while the current bitmap is identical, so a delete
    /// or overwrite of any row in the segment rebuilds the view, while writes
    /// that leave the segment alone keep it. tantivy keys its per-segment
    /// warm state the same way, by (segment id, delete opstamp)
    /// (`src/core/searcher.rs:32-51`, MIT); there is no per-segment delete
    /// opstamp here (`ghost_events` is index-wide), so the bitmap itself is
    /// the generation. Segments are immutable and a merge retires the id
    /// (`remove_segment_hydration_entries` evicts by prefix), so the columns
    /// behind a key never change.
    ///
    /// Returns the bytes this call built (0 on a hit): those are what the
    /// query allocated. A build the hydration budget cannot keep is used
    /// once and dropped, as before #3467.
    fn cached_live_row_view<'a>(
        &self,
        id: &'a str,
        cols: &super::Resident<super::DocValueMap>,
        doc_count: u64,
        ghosts: &std::sync::Arc<Vec<u64>>,
        fields: &Option<std::collections::HashSet<String>>,
    ) -> Option<(SegEntry<'a>, u64)> {
        let key = {
            let names = live_view_column_names(cols, fields);
            let mut key = String::with_capacity(id.len() + 1 + names.len() * 16);
            key.push_str(id);
            key.push('\u{1}');
            for (i, name) in names.iter().enumerate() {
                if i > 0 {
                    key.push('\u{2}');
                }
                key.push_str(name);
            }
            key
        };
        if let Some(hit) = self.dv_live_view_cache.get(&key) {
            let (built_from, row_map, view) = hit.value();
            if std::sync::Arc::ptr_eq(built_from, ghosts) || **built_from == **ghosts {
                return Some((
                    live_view_entry(
                        id,
                        std::sync::Arc::clone(view),
                        std::sync::Arc::clone(row_map),
                    ),
                    0,
                ));
            }
        }
        let (view, row_map, bytes) = live_row_columns(cols, doc_count, ghosts, fields)?;
        let row_map = std::sync::Arc::new(row_map);
        use crate::segment_cache_budget::{CacheResident, SegmentCacheCategory};
        // Same publication rule as `publish_current_permitted`: under the
        // lifecycle read lock, and only while the segment is current, so a
        // merge that already evicted this id cannot be re-populated.
        let _publication = self.segment_cache_lifecycle.read();
        let current = self
            .store
            .snapshot()
            .segments
            .iter()
            .any(|meta| meta.id == id);
        let charge = current
            .then(|| {
                self.segment_hydration_budget
                    .try_charge(SegmentCacheCategory::DocValues, bytes)
            })
            .flatten();
        let resident = match charge {
            Some(charge) => {
                let resident =
                    CacheResident::admitted(view, charge, SegmentCacheCategory::DocValues, bytes);
                if self.dv_live_view_cache.len() >= LIVE_VIEW_CACHE_MAX {
                    self.dv_live_view_cache.clear();
                }
                // Replaces an entry of an older generation, whose charge is
                // refunded when its last reader drops it.
                self.dv_live_view_cache.insert(
                    key,
                    (
                        std::sync::Arc::clone(ghosts),
                        std::sync::Arc::clone(&row_map),
                        std::sync::Arc::clone(&resident),
                    ),
                );
                resident
            }
            None => CacheResident::uncached(view),
        };
        Some((live_view_entry(id, resident, row_map), bytes))
    }

    /// Entry point — see module docs.  Returns `Some(agg_result)` (shaped
    /// exactly like `run_aggs_with_all`'s return) or `None` to fall back.
    pub(super) fn try_fast_aggs(
        &self,
        aggs_def: &Value,
        filter: Option<&Value>,
        snap: &xerj_storage::index_store::IndexSnapshot,
        segments_dir: &std::path::Path,
        bool_fields: &std::collections::HashSet<String>,
        mapped_fields: &MappedFields,
    ) -> Option<(Value, Option<u64>)> {
        if fast_aggs_disabled() {
            return None;
        }
        let aggs_obj = aggs_def.as_object()?;
        if aggs_obj.is_empty() {
            return None;
        }

        // Top-level query filter (`{size:0, query:Q, aggs:…}`).  `None` ==
        // match_all — the pre-existing whole-corpus fast path.  When a filter
        // is present we MUST be able to columnarize it (term/terms/range/
        // match_all, or a pure-conjunction bool of those); anything else bails
        // to the exact brute path.
        let top_filter: Option<Pred> = match filter {
            None => None,
            Some(q) => Some(compile_top_pred(q)?),
        };
        let top_filter_query: Option<&Value> = filter;
        // Columnar-predicate form of the filter for the O(matching) memtable
        // fold.  `None` for match_all or a non-conjunction filter (`terms`, …)
        // — those keep the full-memtable walk.
        let top_filter_mem_preds: Option<Vec<MemBoolPred>> =
            filter.and_then(mem_preds_from_agg_filter);

        // Size + delete gates.
        let seg_physical: u64 = snap.segments.iter().map(|m| m.doc_count).sum();
        let mem_physical = self.memtable.doc_count() as u64;
        let total_physical = seg_physical + mem_physical;
        if total_physical < FAST_AGG_MIN_DOCS {
            return None;
        }
        // Exact ghost signal — see the matching gate in `search_inner` and
        // `VersionMap::ghost_events` (the old live-vs-physical arithmetic
        // false-positived on physical-count drift and disabled this fast
        // path under append-only write load).
        let admission_epoch = self.store.version_map.ghost_events();
        let deletes_present = snap.segments.iter().any(|m| m.has_tombstones) || admission_epoch > 0;
        // [#1260] Deletes no longer disable the fast path outright.  Every
        // O(1) stat the executors use (per_ord_count, live_count,
        // range_count, the sorted run) is DELETE-BLIND — it counts physical
        // rows — which is why one superseded row anywhere used to bail the
        // whole request.  But `ghost_events` is MONOTONIC: after a merge
        // compacts the ghosts away the index is clean again, while the gate
        // stayed tripped forever (measured live: the 402,814-doc
        // autoindex-catalog, rewritten by every finalize-catalog, served a
        // filtered terms agg from the brute path until it hit 429 "query
        // allocation would exceed limits.max_query_memory_mb" — its
        // overwrite history had the gate tripped for its whole life).
        //
        // Admission instead, per non-empty segment: fetch the exact
        // ghost-position bitmap (`ghost_positions_for` — bit pos set ⇔ the
        // stored doc at that row is deleted or superseded; the merge
        // survivor filter guarantees at most one live copy per id, so the
        // id-level predicate is exact and its row space IS the `.dv`
        // column row space).  A segment with an EMPTY bitmap is provably
        // ghost-free — live == physical — which is exactly the invariant
        // every executor was built under, so the row-level arithmetic runs
        // unchanged.  Steady state after merges is clean bitmaps, so the
        // fast path comes BACK.  `None` (stored section unreadable) keeps
        // today's bail.
        //
        // [#1267] A segment with a NON-EMPTY bitmap no longer bails every
        // request: that was the 803,735 ms verify window.  A resumed crawl
        // shard carries tombstones from the resume's overwrites, so EVERY
        // one of its ~800 finalize-verify windows fell to the brute agg
        // corpus, which materialises the whole index per window — measured
        // live on the 53,153-doc `cves-28` shard (issue #1267).  Dirty
        // bitmaps are now admitted for exactly one plan shape that is
        // provably row-exact under ghosts: a top-level filter present (so
        // `exec_terms` takes the fused row pass, never the whole-segment
        // `per_ord_count` shortcut) plus a single plain `terms` agg — no
        // sub-aggs, no metrics, no siblings.  Every number that shape
        // produces comes from per-row accounting (`fused_seg_pass` skips
        // ghosted rows; the filtered total row-scans dirty segments) and
        // the live-filtered memtable walks.  Any other plan still bails on
        // the first dirty bitmap, as before — the O(1) stats it would read
        // (`per_ord_count`, `live_count`, `range_count`) count physical
        // rows and would double-count ghosts.
        let row_exact = top_filter.is_some() && single_plain_terms_agg(aggs_obj);
        let mut dirty_ghosts: std::collections::HashMap<String, std::sync::Arc<Vec<u64>>> =
            std::collections::HashMap::new();
        // [#3444] Dirty segments of a plan that is NOT row-exact: served from
        // a live-row copy of their columns (see `live_row_view`).
        let mut live_view_ghosts: std::collections::HashMap<String, std::sync::Arc<Vec<u64>>> =
            std::collections::HashMap::new();
        let mem_live_gate: Option<std::collections::HashSet<String>> = if deletes_present {
            for meta in &snap.segments {
                if meta.doc_count == 0 {
                    continue;
                }
                let ghosts = self.ghost_positions_for(&meta.id, meta.doc_count)?;
                if ghosts.iter().any(|w| *w != 0) {
                    if row_exact {
                        dirty_ghosts.insert(meta.id.clone(), ghosts);
                    } else {
                        live_view_ghosts.insert(meta.id.clone(), ghosts);
                    }
                }
            }
            // The memtable leg of the same gate: a buffered doc whose live
            // copy already sits in a snapshot segment is a stale pre-drain
            // duplicate (the liveness check `fold_match_sources` applies).
            // The SNAP-MEMBERSHIP form — not the fold's plain
            // `!= IN_MEMORY_SEGMENT_ID` — is required because this path
            // reads the snapshot FIRST and the memtable lazily AFTER (the
            // fold reads mem first): a fold-style check would also drop
            // docs drained into a segment this snapshot does not contain,
            // undercounting exactly the docs the request must still see.
            Some(snap.segments.iter().map(|m| m.id.clone()).collect())
        } else {
            None
        };

        // Column sources.  A non-empty segment without a decodable `.dv`
        // sidecar makes the columnar view lossy → bail.
        //
        // Fast single-pass warm path: probe `dv_cache` once per segment and
        // push directly into `segs` without allocating a side vec or waking
        // the rayon thread pool (~200-400 us of sync overhead on warm queries).
        // Only when a cold cache miss is encountered do we check whether >= 2
        // remaining segments are cold and fan those out to rayon.
        let mut segs: Vec<SegEntry<'_>> = Vec::with_capacity(snap.segments.len());
        let has_live_views = !live_view_ghosts.is_empty();
        let has_dirty_ghosts = !dirty_ghosts.is_empty();
        let view_fields = if has_live_views {
            Some(referenced_strings(aggs_def, filter))
        } else {
            None
        };
        let mut view_bytes: u64 = 0;
        let mut warmed_cold = false;
        for (seg_idx, meta) in snap.segments.iter().enumerate() {
            if meta.doc_count == 0 {
                continue;
            }
            let cols = if let Some(entry) = self.dv_cache.get(&meta.id) {
                std::sync::Arc::clone(entry.value())
            } else {
                if !warmed_cold {
                    warmed_cold = true;
                    let rem = &snap.segments[seg_idx..];
                    let cold_count = rem
                        .iter()
                        .filter(|m| m.doc_count > 0 && !self.dv_cache.contains_key(&m.id))
                        .take(2)
                        .count();
                    if cold_count >= 2 {
                        use rayon::prelude::*;
                        rem.par_iter().for_each(|m| {
                            if m.doc_count > 0 && !self.dv_cache.contains_key(&m.id) {
                                let _ = self.dv_columns_for(segments_dir, &m.id);
                            }
                        });
                    }
                }
                self.dv_columns_for(segments_dir, &meta.id)?
            };
            if has_live_views {
                if let (Some(ghosts), Some(fields)) =
                    (live_view_ghosts.get(&meta.id), view_fields.as_ref())
                {
                    let (entry, bytes) =
                        self.cached_live_row_view(&meta.id, &cols, meta.doc_count, ghosts, fields)?;
                    view_bytes = view_bytes.saturating_add(bytes);
                    // The per-query budget the brute corpus is priced against,
                    // applied to what this path really holds: the copied columns
                    // this query built. A view served from `dv_live_view_cache`
                    // (#3467) counts 0 here; the hydration budget holds it.
                    if let Some(g) = crate::governor::global() {
                        // Uncounted probe: over budget this falls back to the
                        // brute path, it does not return the 429.
                        if g.query_memory_enabled() && !g.query_alloc_fits(view_bytes) {
                            return None;
                        }
                    }
                    if entry.docs > 0 {
                        segs.push(entry);
                    }
                    continue;
                }
            }
            segs.push(SegEntry {
                id: Cow::Borrowed(&meta.id),
                cols,
                docs: meta.doc_count as u32,
                ghosts: if has_dirty_ghosts {
                    dirty_ghosts.get(&meta.id).cloned()
                } else {
                    None
                },
                row_map: None,
            });
        }

        // Memtable docs, materialised brute-style (see `search_inner`'s
        // full-corpus assembly): `_id` + `_index` + `_seq_no` injected.
        // Owned (deep-clone + meta-field injection) only when the agg tree
        // can observe meta fields; Arc-shared otherwise.  Conservative
        // substring probe — false positives merely fall back to the exact
        // legacy build.
        // Structural walk instead of `aggs_def.to_string()` + substring
        // search — the serialize-the-whole-tree probe ran on every fast-agg
        // request.  Semantics are preserved exactly: `top_hits` matches as a
        // substring of any key/string (a `top_hits` agg key, or a nested
        // one), while the meta fields match the serialized `"_id"` / `"_index"`
        // / `"_seq_no"` tokens, i.e. an exact object key or string value.
        let needs_owned_mem = agg_tree_mentions_meta(aggs_def);

        let ctx = FastCtx {
            idx: self,
            segs,
            mem_docs: std::sync::OnceLock::new(),
            needs_owned_mem,
            bool_fields,
            mapped_fields,
            top_filter,
            top_filter_query,
            top_filter_mem_preds,
            mem_filtered: std::sync::OnceLock::new(),
            mem_live_gate,
        };

        // Filtered `hits.total`: the number of live docs matching the query.
        // For match_all the caller derives it from segment + memtable counts
        // (and later overwrites with the delete-aware live count), so we only
        // compute a total when a filter narrowed the corpus.  Clean segments
        // have live == physical (gated above), so the O(1) stats are exact;
        // [#1267] a dirty-but-admitted segment instead counts live matching
        // rows directly — `seg_pred_count`'s whole-segment arms
        // (`per_ord_count`, `range_count`, `live_count`) are delete-blind
        // and would count ghosted rows.  Each memtable doc is one hit
        // (weights affect agg `doc_count`, not `hits.total`).
        let filtered_total: Option<u64> = match &ctx.top_filter {
            None => None,
            Some(pred) => {
                let mut total: u64 = 0;
                for seg in &ctx.segs {
                    let sp = resolve_pred(&seg.cols, pred, &ctx.segs, ctx.mapped_fields)?;
                    total += match seg.ghosts.as_deref() {
                        None => seg_pred_count(&sp, seg.docs),
                        Some(g) => (0..seg.docs)
                            .filter(|&row| !ghost_bit(g, row) && seg_pred_matches(&sp, row))
                            .count() as u64,
                    };
                }
                if let Some(q) = ctx.top_filter_query {
                    if self.memtable.doc_count() > 0 {
                        // O(matching) columnar fold when the filter columnarises;
                        // else the full-memtable walk.  Both re-check
                        // `doc_matches_filter` so the count is exact either way.
                        if let Some(fdocs) = ctx.filtered_mem() {
                            for (_id, src) in fdocs {
                                if doc_matches_filter(src, q) {
                                    total += 1;
                                }
                            }
                        } else {
                            for doc in ctx.mem().iter() {
                                if doc_matches_filter(doc, q) {
                                    total += 1;
                                }
                            }
                        }
                    }
                }
                Some(total)
            }
        };

        // What the top level of an aggs tree publishes as its document count:
        // the filtered total when a top-level query narrowed the corpus, else
        // the whole live corpus. Physical rows either way — the same number
        // `docs.len()` gives `aggs::run_aggs_with_all` on the brute path
        // (live == physical: by the no-deletes gate, or by the [#1260]
        // admission bitmaps — with the memtable leg taken from the
        // live-filtered `mem()` view, whose length drops the stale pre-drain
        // copies `total_physical` still counts).
        let top_doc_count = filtered_total.unwrap_or_else(|| {
            if ctx.mem_live_gate.is_some() {
                ctx.segs.iter().map(|s| s.docs as u64).sum::<u64>() + ctx.mem().len() as u64
            } else {
                total_physical
            }
        });
        let result = ctx.eval_aggs_object(aggs_obj, top_doc_count)?;
        // Capture-scope re-check (#1217's discipline, applied to the
        // admission): an overwrite or delete that landed while the executors
        // ran invalidates the per-segment bitmaps and the memtable liveness
        // fold above.  `ghost_events` only bumps on overwrite/delete — never
        // on a pure flush repoint — so an unchanged epoch proves the
        // admission still holds for everything this request read.  On bump,
        // bail: the caller reruns the whole aggregation on the brute path.
        // (A pure drain straddling the request is NOT caught by the epoch —
        // the same pre-existing window as the lazily built `mem()` view,
        // unchanged by the gate.)
        if self.store.version_map.ghost_events() != admission_epoch {
            return None;
        }
        // Served columnarly — record it. The two executors are INTENDED to
        // return the same bytes, so a caller cannot tell them apart from the
        // response and a test needs this signal (see
        // `aggs::fast_path_aggs_served`, which documents why that intent is
        // not yet fact).
        crate::aggs::note_fast_path_agg();
        Some((Value::Object(result), filtered_total))
    }
}

impl<'a> FastCtx<'a> {
    // ── field/kind helpers ───────────────────────────────────────────────

    /// The column kind of `field` across all segments.  `Ok(None)` = the
    /// field appears in no segment.  Mixed numeric/keyword → `Err` (bail).
    ///
    /// `Err` is also returned for any name [`field_needs_brute_fallback`]
    /// flags — a multi-field suffix a brute resolver strips, a nested-object
    /// leaf, or a mapped field whose column is missing from one or more
    /// segments (per-segment array suppression, #143).  Every caller already
    /// treats `Err` as "bail to brute", and every executor that reads a
    /// column for an agg TARGET gates on this first, so one check here
    /// closes the whole target surface — including the sites that `continue`
    /// past a column-less segment (`exec_terms`, `exec_date_histogram`, the
    /// sub-metric fold) rather than bailing, which is how an aggregation
    /// target silently under-returned.  That matters for the field names
    /// `exec_agg`'s own `params["field"]` gate never sees: sub-metric fields
    /// (`plan_subs`), `top_hits` sort fields, `matrix_stats` `fields` and
    /// composite `sources` all reach columns only through here.
    fn seg_field_kind(&self, field: &str) -> std::result::Result<Option<ColKind>, ()> {
        let mut all_present = !self.segs.is_empty();
        let mut kind: Option<ColKind> = None;
        for s in &self.segs {
            let k = match s.col(field) {
                Some(Column::Numeric(_)) => ColKind::Numeric,
                Some(Column::Keyword(_)) => ColKind::Keyword,
                Some(Column::Presence(_)) => ColKind::Presence,
                None => {
                    all_present = false;
                    if has_ancestor_col(&s.cols, field) {
                        return Err(());
                    }
                    continue;
                }
            };
            match kind {
                None => kind = Some(k),
                Some(prev) if prev == k => {}
                Some(_) => return Err(()),
            }
        }
        if !all_present {
            if !self.mapped_fields.unmapped_means_absent {
                return Err(());
            }
            let root = field.split_once('.').map_or(field, |(r, _)| r);
            if self.mapped_fields.contains(field) || self.mapped_fields.contains(root) {
                return Err(());
            }
        }
        Ok(kind)
    }

    /// Global corpus-order rank offset of segment `si` (mem docs first, then
    /// segments in snapshot order) — mirrors the brute corpus assembly.
    fn seg_rank_offset(&self, si: usize) -> u64 {
        let mut off = self.mem().len() as u64;
        for s in &self.segs[..si] {
            off += s.docs as u64;
        }
        off
    }

    /// Materialise one segment-resident doc brute-corpus-style.
    fn fetch_seg_doc(&self, si: usize, row: u32) -> Option<Value> {
        let seg = &self.segs[si];
        let stored = self.idx.stored_values_for(&seg.id)?;
        let row = match seg.row_map.as_deref() {
            Some(map) => *map.get(row as usize)?,
            None => row,
        };
        let d = stored.get(row as usize)?;
        let id = d
            .get("_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut src = d.get("_source").cloned().unwrap_or_else(|| d.clone());
        if let Some(o) = src.as_object_mut() {
            if !id.is_empty() {
                o.entry("_id".to_string())
                    .or_insert(Value::String(id.clone()));
            }
            o.entry("_index".to_string())
                .or_insert_with(|| Value::String(self.idx.name.to_string()));
            if !id.is_empty() {
                if let Some(seq) = self.idx.lookup_seq_no(&id) {
                    o.entry("_seq_no".to_string()).or_insert_with(|| json!(seq));
                }
            }
        }
        Some(src)
    }

    fn fetch_doc(&self, r: DocRef) -> Option<Value> {
        match r {
            DocRef::Mem(i) => self.mem().owned(i, self.idx),
            DocRef::Seg(si, row) => self.fetch_seg_doc(si, row),
        }
    }

    // ── sub-agg planning ─────────────────────────────────────────────────

    /// Compile a parent's sub-agg tree.  `allow_top_hits` gates the (more
    /// expensive) winner-materialisation machinery to parents that support
    /// it.  Any unsupported shape → `None` (bail).
    fn plan_subs(&self, sub_aggs: Option<&Value>, allow_top_hits: bool) -> Option<SubPlan> {
        let mut plan = SubPlan {
            metrics: Vec::new(),
            top_hits: None,
            pipelines: Vec::new(),
        };
        let Some(sub) = sub_aggs else {
            return Some(plan);
        };
        let sub_obj = sub.as_object()?;
        for (name, body) in sub_obj {
            let (t, params, nested_sub, meta) = split_agg_body(body)?;
            if nested_sub.is_some() {
                return None; // no grandchildren on the fast path
            }
            if let Some(kind) = metric_kind_of(t) {
                if !params_only(params, &["field", "format"]) {
                    return None;
                }
                let field = params.get("field").and_then(Value::as_str)?.to_string();
                // Metric fold semantics require a numeric column (value_count
                // also accepts keyword).  Mixed kinds bail inside.
                match self.seg_field_kind(&field) {
                    Err(()) => return None,
                    Ok(Some(ColKind::Keyword)) if kind != MetricKind::ValueCount => return None,
                    _ => {}
                }
                // Memtable docs must hold plain numbers for the field (or
                // miss it) so brute string/date coercion can't diverge.
                if kind != MetricKind::ValueCount && !self.mem_field_numeric_safe(&field) {
                    return None;
                }
                plan.metrics.push(MetricSpec {
                    name: name.clone(),
                    kind,
                    field,
                    meta: meta.cloned(),
                });
            } else if t == "top_hits" {
                if !allow_top_hits || plan.top_hits.is_some() {
                    return None;
                }
                let spec = self.plan_top_hits(name, params, meta)?;
                plan.top_hits = Some(spec);
            } else if PIPELINE_TYPES.contains(&t) {
                plan.pipelines
                    .push((name.clone(), t.to_string(), params.clone(), meta.cloned()));
            } else {
                return None;
            }
        }
        Some(plan)
    }

    fn mem_field_numeric_safe(&self, field: &str) -> bool {
        if self.idx.memtable.doc_count() == 0 {
            return true;
        }
        // Under a columnarisable top filter, only the MATCHING docs are folded
        // (segments + the columnar memtable candidate set, `doc_matches_filter`-
        // rechecked), so the metric fold never touches a non-matching doc — the
        // numeric-safety check need only cover the candidate set.  That set is a
        // superset of the true matches, so this stays conservative (it may bail
        // to brute on a non-matching candidate, never the reverse) while
        // avoiding the full-memtable hydration.  When the columnar path doesn't
        // apply it walks the full `mem()` exactly as before.
        let is_num =
            |d: &Value| matches!(get_nested_field(d, field), Value::Number(_) | Value::Null);
        if let Some(fdocs) = self.filtered_mem() {
            fdocs.iter().all(|(_id, src)| is_num(src))
        } else {
            self.mem().iter().all(is_num)
        }
    }

    fn plan_top_hits(
        &self,
        name: &str,
        params: &Value,
        meta: Option<&Value>,
    ) -> Option<TopHitsSpec> {
        if !params_only(params, &["size", "from", "sort", "_source"]) {
            return None;
        }
        let size = params.get("size").and_then(Value::as_u64).unwrap_or(3) as usize;
        let from = params.get("from").and_then(Value::as_u64).unwrap_or(0) as usize;
        let k = from + size;
        if k == 0 || k > 100 {
            return None;
        }
        // Exactly one sort entry over a plain numeric field.
        let sort_arr: Vec<Value> = match params.get("sort") {
            Some(Value::Array(a)) => a.clone(),
            Some(Value::Object(o)) => vec![Value::Object(o.clone())],
            _ => return None, // default _score sort → bail
        };
        if sort_arr.len() != 1 {
            return None;
        }
        let obj = sort_arr[0].as_object()?;
        if obj.len() != 1 {
            return None;
        }
        let (field, opts) = obj.iter().next()?;
        if field.starts_with('_') {
            return None;
        }
        let desc = match opts {
            Value::String(s) => s == "desc",
            Value::Object(o) => {
                if !o.keys().all(|k| k == "order") {
                    return None; // mode / nested / missing → bail
                }
                o.get("order")
                    .and_then(Value::as_str)
                    .map(|v| v == "desc")
                    .unwrap_or(false)
            }
            _ => return None,
        };
        // Sort field must be numeric everywhere.
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Numeric)) => {}
            _ => return None,
        }
        if !self.mem_field_numeric_safe(field) {
            return None;
        }
        Some(TopHitsSpec {
            name: name.to_string(),
            params: params.clone(),
            sort_field: field.clone(),
            desc,
            k,
            meta: meta.cloned(),
        })
    }

    // ── metric emission (mirrors run_avg / run_sum / … exactly) ─────────

    fn emit_metric(kind: MetricKind, acc: &MetricAcc) -> Value {
        match kind {
            MetricKind::Avg => {
                if acc.count == 0 {
                    json!({ "value": Value::Null, "__xy_count__": 0, "__xy_sum__": 0.0 })
                } else {
                    let avg = acc.sum / acc.count as f64;
                    json!({ "value": avg, "__xy_count__": acc.count, "__xy_sum__": acc.sum })
                }
            }
            MetricKind::Sum => json!({ "value": acc.sum, "__xy_agg__": "sum" }),
            MetricKind::Min => {
                if acc.count == 0 {
                    json!({ "value": Value::Null, "__xy_agg__": "min" })
                } else {
                    json!({ "value": acc.min, "__xy_agg__": "min" })
                }
            }
            MetricKind::Max => {
                if acc.count == 0 {
                    json!({ "value": Value::Null, "__xy_agg__": "max" })
                } else {
                    json!({ "value": acc.max, "__xy_agg__": "max" })
                }
            }
            MetricKind::Stats => {
                if acc.count == 0 {
                    json!({ "count": 0, "min": Value::Null, "max": Value::Null, "avg": Value::Null, "sum": 0.0 })
                } else {
                    json!({
                        "count": acc.count,
                        "min": acc.min,
                        "max": acc.max,
                        "avg": acc.sum / acc.count as f64,
                        "sum": acc.sum,
                    })
                }
            }
            MetricKind::ValueCount => json!({ "value": acc.count, "__xy_agg__": "value_count" }),
        }
    }

    /// Fold one memtable doc's field value into a metric accumulator using
    /// the brute extractors (so memtable semantics are exactly brute).
    fn fold_mem_metric(doc: &Value, spec: &MetricSpec, acc: &mut MetricAcc) {
        match spec.kind {
            MetricKind::ValueCount => {
                let vals = extract_field_values(doc, &spec.field);
                for _ in vals {
                    acc.add_presence();
                }
            }
            _ => {
                if let Some(v) = extract_numeric(doc, &spec.field) {
                    acc.add(v);
                }
            }
        }
    }

    /// Attach computed sub-agg results (metrics + pipeline placeholders) to
    /// a bucket object, then resolve per-bucket sibling pipelines exactly
    /// like the brute per-bucket `run_aggs_with_all` call does.
    fn finish_bucket(
        &self,
        bucket: &mut Map<String, Value>,
        plan: &SubPlan,
        accs: &[MetricAcc],
        top_hits_result: Option<Value>,
    ) {
        for (mi, spec) in plan.metrics.iter().enumerate() {
            let mut v = Self::emit_metric(spec.kind, &accs[mi]);
            if let Some(o) = v.as_object_mut() {
                o.insert(
                    "__type__".into(),
                    Value::String(metric_type_name(spec.kind).to_string()),
                );
                if let Some(m) = &spec.meta {
                    o.insert("meta".into(), m.clone());
                }
            }
            bucket.insert(spec.name.clone(), v);
        }
        if let (Some(spec), Some(mut th)) = (plan.top_hits.as_ref(), top_hits_result) {
            if let Some(o) = th.as_object_mut() {
                o.insert("__type__".into(), Value::String("top_hits".to_string()));
                if let Some(m) = &spec.meta {
                    o.insert("meta".into(), m.clone());
                }
            }
            bucket.insert(spec.name.clone(), th);
        }
        for (name, t, params, meta) in &plan.pipelines {
            let mut v = run_pipeline_agg(t, params);
            if let Some(o) = v.as_object_mut() {
                o.insert("__type__".into(), Value::String(t.clone()));
                if let Some(m) = meta {
                    o.insert("meta".into(), m.clone());
                }
            }
            bucket.insert(name.clone(), v);
        }
        if !plan.pipelines.is_empty() {
            resolve_sibling_pipelines(bucket);
        }
    }

    // ── dispatch ─────────────────────────────────────────────────────────

    /// Evaluate a whole `aggs` object over this context, mirroring the
    /// top-level dispatch in `try_fast_aggs`: each named entry is executed
    /// (or run as a sibling pipeline), tagged with `__type__`/`meta`, and
    /// then sibling-pipeline references are resolved.  Shared so the `global`
    /// bucket can re-evaluate its sub-aggs over the whole corpus (via a child
    /// context with no top filter) with byte-identical shaping.
    ///
    /// `bucket_doc_count` is the `doc_count` the enclosing level publishes —
    /// the whole-corpus/filtered total at the top level, the `global` bucket's
    /// own count under `global`. It is staged for a bare `_count` buckets_path
    /// exactly as `aggs::run_aggs_in_bucket` stages it on the brute path;
    /// without it a bare `_count` resolved to `null` here while brute returned
    /// the count (measured: a 12,000-doc index, `{"buckets_path": "_count"}`
    /// at the top level, `null` on this path vs `12000.0` with
    /// `XERJ_DISABLE_FAST_AGGS=1`).
    ///
    /// Per-bucket executors do NOT go through this — they call
    /// `resolve_sibling_pipelines` on the finished bucket map, which already
    /// carries the real `doc_count` key.
    fn eval_aggs_object(
        &self,
        aggs_obj: &Map<String, Value>,
        bucket_doc_count: u64,
    ) -> Option<Map<String, Value>> {
        let mut result = Map::new();
        for (agg_name, agg_body) in aggs_obj {
            let (agg_type, params, sub, meta) = split_agg_body(agg_body)?;
            let mut agg_result = if PIPELINE_TYPES.contains(&agg_type) {
                // Sibling pipeline — placeholder now, resolved below.
                run_pipeline_agg(agg_type, params)
            } else {
                self.exec_agg(agg_type, params, sub)?
            };
            if let Some(obj) = agg_result.as_object_mut() {
                obj.insert("__type__".into(), Value::String(agg_type.to_string()));
                if let Some(m) = meta {
                    obj.insert("meta".into(), m.clone());
                }
            }
            result.insert(agg_name.clone(), agg_result);
        }
        let staged_doc_count = !result.contains_key("doc_count")
            && result.values().any(|v| {
                v.get("__pipeline__")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            });
        if staged_doc_count {
            result.insert("doc_count".to_string(), json!(bucket_doc_count));
        }
        resolve_sibling_pipelines(&mut result);
        if staged_doc_count {
            result.remove("doc_count");
        }
        Some(result)
    }

    /// `global` bucket — ignores the top-level query and aggregates the WHOLE
    /// corpus.  A child context with no top filter (sharing the same decoded
    /// columns via Arc + the same memtable source) evaluates the sub-aggs, so
    /// e.g. `value_count`/`avg`/`terms` run straight off doc-values instead of
    /// hydrating `_source` on the brute path.  Byte-identical to the brute
    /// `run_aggs_with_all` global bucket: `{doc_count, <subs>}`.
    fn exec_global(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        // `global` takes no params.
        if !params.as_object().is_some_and(|o| o.is_empty()) {
            return None;
        }
        let child = FastCtx {
            idx: self.idx,
            segs: self.segs.clone(),
            mem_docs: std::sync::OnceLock::new(),
            needs_owned_mem: self.needs_owned_mem,
            bool_fields: self.bool_fields,
            mapped_fields: self.mapped_fields,
            top_filter: None,
            top_filter_query: None,
            top_filter_mem_preds: None,
            mem_filtered: std::sync::OnceLock::new(),
            // [#1260] carry the admission gate: the child walks the same
            // (possibly ghost-admitted) segment set, so its `mem()` view
            // must apply the same liveness fold.
            mem_live_gate: self.mem_live_gate.clone(),
        };
        let mut bucket = Map::new();
        // Whole-corpus doc_count (live == physical: no deletes, or the
        // [#1260] admission gate + the live-filtered `mem()` view; segment
        // rows are weight-1, memtable docs honour `_doc_count`, matching
        // every other fast-path executor).
        let mut doc_count: u64 = 0;
        for seg in &child.segs {
            doc_count += seg.docs as u64;
        }
        for doc in child.mem().iter() {
            doc_count += doc_count_weight(doc);
        }
        bucket.insert("doc_count".to_string(), json!(doc_count));
        if let Some(sub_aggs) = sub.and_then(Value::as_object) {
            let subs = child.eval_aggs_object(sub_aggs, doc_count)?;
            for (k, v) in subs {
                bucket.insert(k, v);
            }
        }
        Some(Value::Object(bucket))
    }

    fn field_is_structurally_unsupported(&self, field: &str) -> bool {
        field_needs_brute_fallback(field, &self.segs, self.mapped_fields)
    }

    fn exec_agg(&self, agg_type: &str, params: &Value, sub: Option<&Value>) -> Option<Value> {
        // A field referencing a genuinely nested JSON path has no column of
        // its own in any segment — see `field_is_structurally_unsupported`.
        // Every exec_* below keys off `params["field"]`, and without this
        // check each one independently (and inconsistently) treated "no
        // column found" the same as "field genuinely absent" — a valid ES
        // outcome for a sparse/dynamic field — silently returning empty
        // buckets / null metrics instead of bailing to the brute-force
        // path, which resolves nested paths correctly by walking
        // `_source`. Found live: `geo.dest` terms, `machine.ram` avg, and
        // the doubly-nested `machine.os.keyword` terms all went
        // empty/null through the fast path while a byte-identical
        // brute-force query returned real data.
        // Executors that call `seg_field_kind(field)` already run the exact
        // same structural fallback check in a single segment scan; only run
        // the separate pre-check for executors that do not call `seg_field_kind`.
        if !matches!(
            agg_type,
            "avg"
                | "sum"
                | "min"
                | "max"
                | "stats"
                | "value_count"
                | "extended_stats"
                | "percentiles"
                | "percentile_ranks"
                | "median_absolute_deviation"
                | "auto_date_histogram"
                | "terms"
                | "rare_terms"
                | "cardinality"
                | "range"
                | "date_range"
                | "variable_width_histogram"
                | "date_histogram"
                | "histogram"
        ) {
            if let Some(field) = params.get("field").and_then(Value::as_str) {
                if self.field_is_structurally_unsupported(field) {
                    return None;
                }
            }
        }
        // Under a top-level query filter only the executors that thread the
        // filter through their columnar reduction are correct; every other
        // agg type falls back to the exact brute path (return None).  The
        // supported set covers the filtered-metric benchmark (avg/sum/…), the
        // common filtered `terms` dashboard, and `global` (which ignores the
        // filter entirely — it reduces over the whole corpus).
        // `extended_stats` and the percentile family joined this list once
        // their value gathering became filter-aware (`gather_numeric_sorted`
        // gates on the `sorted` index's doc_id; `exec_extended_stats` gates
        // its fold on the row).  Before that they were excluded for
        // CORRECTNESS, not speed — folding every row under a filter would
        // report whole-index statistics for a filtered query.  The exclusion
        // meant a filtered `percentiles` fell to the O(N) `_source` scan:
        // measured 11.9 s on 1.12 M docs, 70 s on 5.6 M.
        // `date_histogram` joined once its segment fold walked the matching
        // rows instead of the whole-segment ord histogram (#3476): the brute
        // fallback took 0.8-1.6 s on 200 k docs and answered 429 at 300 k.
        if self.top_filter.is_some()
            && !matches!(
                agg_type,
                "avg"
                    | "sum"
                    | "min"
                    | "max"
                    | "stats"
                    | "value_count"
                    | "terms"
                    | "cardinality"
                    | "global"
                    | "extended_stats"
                    | "percentiles"
                    | "percentile_ranks"
                    | "median_absolute_deviation"
                    | "date_histogram"
            )
        {
            return None;
        }
        match agg_type {
            "avg" | "sum" | "min" | "max" | "stats" | "value_count" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_metric_top(metric_kind_of(agg_type)?, params)
            }
            "extended_stats" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_extended_stats(params)
            }
            "percentiles" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_percentiles(params)
            }
            "percentile_ranks" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_percentile_ranks(params)
            }
            "missing" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_missing(params)
            }
            "median_absolute_deviation" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_median_absolute_deviation(params)
            }
            "matrix_stats" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_matrix_stats(params)
            }
            "auto_date_histogram" => self.exec_auto_date_histogram(params, sub),
            "terms" => self.exec_terms(params, sub),
            "rare_terms" => self.exec_rare_terms(params, sub),
            "significant_terms" => self.exec_significant_terms(params, sub),
            "cardinality" => self.exec_cardinality(params, sub),
            "range" => self.exec_range(params, sub),
            "date_range" => self.exec_date_range(params, sub),
            "filter" => self.exec_filter(params, sub),
            "filters" => self.exec_filters(params, sub),
            "adjacency_matrix" => self.exec_adjacency_matrix(params, sub),
            "composite" => self.exec_composite(params, sub),
            "global" => self.exec_global(params, sub),
            "sampler" | "random_sampler" => self.exec_sampler(params, sub),
            "variable_width_histogram" => self.exec_vwh(params, sub),
            "date_histogram" => self.exec_date_histogram(params, sub),
            "histogram" => self.exec_histogram(params, sub),
            "scripted_metric" => {
                if sub.is_some() {
                    return None;
                }
                self.exec_scripted_metric(params)
            }
            _ => None,
        }
    }

    // ── scripted_metric (reducible sum shape) ────────────────────────────
    //
    // The interpreter path (`aggs::run_scripted_metric`) runs only inside the
    // brute `run_aggs_with_all`, which first decompresses + JSON-parses EVERY
    // live doc, then tree-walks the map script per doc (≈730 ms on a 100 k
    // corpus).  When the four scripts form the canonical "sum one numeric doc
    // field" shape (`aggs::scripted_metric_sum_field`), the whole aggregation
    // is exactly `Σ doc.FIELD.value` over the matched docs — served here off the
    // numeric `.dv` column with no materialisation.
    //
    // Correctness contract (byte-identical to the interpreter):
    // * Painless long arithmetic renders an INTEGER as long as every summed
    //   value is integral (`num_binop`'s `both_int` rule); the moment a
    //   fractional value — or a missing field (`doc.F.value` → Null, which
    //   flips the accumulator to a float) — participates, the result becomes a
    //   float.  We therefore serve ONLY the wholly-integral, no-missing case
    //   and render `{"value": <i64>}`; anything else bails (`None`) to the exact
    //   interpreter.  Integer sums below 2^53 are order-independent in f64, so
    //   the columnar summation order is irrelevant to the emitted value.
    // * A top-level query filter never reaches here (scripted_metric is absent
    //   from `exec_agg`'s filtered whitelist, so `top_filter.is_some()` already
    //   returned `None`).
    fn exec_scripted_metric(&self, params: &Value) -> Option<Value> {
        let field = crate::aggs::scripted_metric_sum_field(params)?;
        if self.seg_field_kind(&field).ok()? != Some(ColKind::Numeric) {
            return None;
        }

        // ~9.007e15 == 2^53: the largest magnitude whose integer neighbours are
        // all exactly representable in f64 (mirrors `num_binop`'s int-shape cap).
        const INT_SAFE_ABS: f64 = 9.007e15;
        let mut sum = 0f64;

        // Segments: every doc in the segment must contribute a live, integral
        // value (no missing → no interpreter Null → stays integer).
        for s in &self.segs {
            if s.docs == 0 {
                continue;
            }
            match s.col(&field) {
                Some(Column::Numeric(n)) => {
                    if !n.null_bitmap.is_empty() || n.live_count != s.docs as u64 {
                        return None; // some doc lacks the field
                    }
                    for bits in &n.data {
                        let v = f64::from_bits(*bits as u64);
                        if v.fract() != 0.0 {
                            return None; // fractional → float result
                        }
                        sum += v;
                    }
                }
                _ => return None, // field absent in this segment
            }
        }

        // Memtable docs (usually empty on the drained-corpus fast path): each
        // must carry the field as an integral number, else bail.
        for doc in self.mem().iter() {
            match doc.get(&field) {
                Some(Value::Number(num)) => {
                    let v = num.as_f64()?;
                    if v.fract() != 0.0 {
                        return None;
                    }
                    sum += v;
                }
                _ => return None,
            }
        }

        if !sum.is_finite() || sum.abs() >= INT_SAFE_ABS {
            return None; // interpreter would flip to float shape here
        }
        Some(json!({ "value": sum as i64 }))
    }

    // ── top-level metric ─────────────────────────────────────────────────

    fn exec_metric_top(&self, kind: MetricKind, params: &Value) -> Option<Value> {
        if !params_only(params, &["field", "format"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        let seg_kind = self.seg_field_kind(field).ok()?;
        if kind != MetricKind::ValueCount {
            if seg_kind == Some(ColKind::Keyword) {
                return None;
            }
            if !self.mem_field_numeric_safe(field) {
                return None;
            }
        }

        // ── Filtered path ────────────────────────────────────────────────
        // A top-level query filter invalidates the O(1) precomputed column
        // stats (they cover the whole segment).  Reduce the metric over ONLY
        // the matching rows using the exact fused-pass fold (null handling,
        // value_count presence semantics identical to the unfiltered path),
        // then fold matching memtable docs with the brute extractors.
        if self.top_filter.is_some() {
            let spec = MetricSpec {
                name: String::new(),
                kind,
                field: field.to_string(),
                meta: None,
            };
            let plan = SubPlan {
                metrics: vec![spec.clone()],
                top_hits: None,
                pipelines: Vec::new(),
            };
            let mut accs: Vec<Vec<MetricAcc>> = vec![vec![MetricAcc::default()]];
            let mut tops: Vec<Vec<(f64, u64, DocRef)>> = vec![Vec::new()];
            let mut ms = false;
            for si in 0..self.segs.len() {
                let mut slot = |_row: u32| -> Option<usize> { Some(0) };
                self.fused_seg_pass(si, &mut slot, 1, &plan, &mut accs, &mut tops, &mut ms)?;
            }
            let mut acc = std::mem::take(&mut accs[0][0]);
            if let Some(q) = self.top_filter_query {
                if self.idx.memtable.doc_count() > 0 {
                    // O(matching) columnar fold when the filter columnarises; else
                    // the full-memtable walk.  Both gate on `doc_matches_filter`, so
                    // the folded set is byte-identical.
                    if let Some(fdocs) = self.filtered_mem() {
                        for (_id, src) in fdocs {
                            if doc_matches_filter(src, q) {
                                Self::fold_mem_metric(src, &spec, &mut acc);
                            }
                        }
                    } else {
                        for d in self.mem().iter() {
                            if doc_matches_filter(d, q) {
                                Self::fold_mem_metric(d, &spec, &mut acc);
                            }
                        }
                    }
                }
            }
            return Some(Self::emit_metric(kind, &acc));
        }

        let mut acc = MetricAcc::default();
        for s in &self.segs {
            match s.col(field) {
                Some(Column::Numeric(n)) => {
                    if n.live_count > 0 {
                        if kind == MetricKind::ValueCount {
                            acc.count += n.live_count;
                        } else {
                            // O(1) per segment via precomputed column stats.
                            if acc.count == 0 {
                                acc.min = n.live_min;
                                acc.max = n.live_max;
                            } else {
                                if n.live_min < acc.min {
                                    acc.min = n.live_min;
                                }
                                if n.live_max > acc.max {
                                    acc.max = n.live_max;
                                }
                            }
                            acc.count += n.live_count;
                            acc.sum += n.live_sum;
                        }
                    }
                }
                Some(Column::Keyword(k)) => {
                    // Only reachable for value_count.
                    acc.count += (k.doc_count as u64).saturating_sub(k.null_bitmap.len());
                }
                // Text presence is not a value_count of tokens. Bail so the
                // brute extractor answers.
                Some(Column::Presence(_)) => return None,
                None => {}
            }
        }
        if self.idx.memtable.doc_count() > 0 {
            let spec = MetricSpec {
                name: String::new(),
                kind,
                field: field.to_string(),
                meta: None,
            };
            for d in self.mem().iter() {
                Self::fold_mem_metric(d, &spec, &mut acc);
            }
        }
        Some(Self::emit_metric(kind, &acc))
    }

    // ── extended_stats / percentiles / percentile_ranks (columnar) ───────
    //
    // These three leaves were the last O(N) brute-force uncached reads: the
    // pre-fix path fell into `run_aggs_with_all`, which decompresses +
    // JSON-parses EVERY live doc before `run_extended_stats` /
    // `run_percentiles` / `run_percentile_ranks` even see a value (~650 ms on
    // a 100 k corpus).  Served columnar they are a single linear fold over the
    // per-segment numeric `.dv` column (extended_stats) or a read of the
    // already-sorted column index (percentiles / percentile_ranks), dropping
    // to low-ms.  Each is byte-identical to its brute counterpart for the
    // shapes it accepts (modulo float-summation order — the same documented
    // divergence the other metric leaves carry), and bails (`None` → brute)
    // on any option that would change value gathering or rendering
    // (`missing`, `format`, `hdr`, `tdigest`).  A top-level query filter is
    // now threaded through the gathering itself (per-row `seg_pred_matches`
    // on the `sorted` index / the fold, plus `doc_matches_filter` on the
    // memtable), so these leaves no longer bail when a filter is present.

    /// Gather every live numeric value of `field` (segments + memtable) into a
    /// single ascending-sorted `Vec<f64>`, mirroring the brute
    /// `nums.sort_by(partial_cmp)` collection so percentile interpolation is
    /// byte-identical.  Returns `None` when the field isn't a scalar numeric
    /// everywhere (keyword column, or a memtable doc holds a non-number) — the
    /// caller then bails to the exact brute path.
    ///
    /// Each segment's `.dv` numeric column already carries a `sorted`
    /// value-index (`Vec<(bits, doc_id)>`, ascending by f64), so the common
    /// single-segment / no-memtable case is a pure O(N) copy with no sort.
    fn gather_numeric_sorted(&self, field: &str) -> Option<Vec<f64>> {
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Keyword)) | Err(()) => return None,
            _ => {}
        }
        if !self.mem_field_numeric_safe(field) {
            return None;
        }
        let mut capacity = self.mem().len();
        for s in &self.segs {
            if let Some(Column::Numeric(n)) = s.col(field) {
                capacity += n.live_count as usize;
            }
        }
        let mut vals: Vec<f64> = Vec::with_capacity(capacity);
        for s in &self.segs {
            // Under a top-level query filter, gather ONLY matching rows.  The
            // `sorted` index carries each value's `doc_id`, so the filter is a
            // per-row gate that preserves ascending order — no re-sort needed
            // and no separate pass.  Without this the percentile family had to
            // bail whenever a filter was present (the whitelist in `exec_agg`),
            // which is what dropped every filtered `percentiles` /
            // `percentile_ranks` / `median_absolute_deviation` onto the O(N)
            // `_source` scan.
            let seg_pred = match &self.top_filter {
                Some(p) => Some(resolve_pred(&s.cols, p, &self.segs, self.mapped_fields)?),
                None => None,
            };
            match s.col(field) {
                Some(Column::Numeric(n)) => match &seg_pred {
                    None => {
                        for (bits, _) in &n.sorted {
                            vals.push(f64::from_bits(*bits as u64));
                        }
                    }
                    Some(sp) => {
                        for (bits, doc_id) in &n.sorted {
                            if seg_pred_matches(sp, *doc_id) {
                                vals.push(f64::from_bits(*bits as u64));
                            }
                        }
                    }
                },
                Some(Column::Keyword(_)) | Some(Column::Presence(_)) => return None,
                None => {}
            }
        }
        // The collected values are already globally sorted iff they came from a
        // single pre-sorted column source and the memtable added none.
        let mut pre_sorted = self.segs.len() <= 1;
        // Memtable docs are gated by the same `doc_matches_filter` the brute
        // path uses, so the gathered multiset is identical either way.
        if self.idx.memtable.doc_count() > 0 {
            let mem_filter = self.top_filter_query;
            for doc in self.mem().iter() {
                if let Some(q) = mem_filter {
                    if !doc_matches_filter(doc, q) {
                        continue;
                    }
                }
                if let Some(v) = extract_numeric(doc, field) {
                    vals.push(v);
                    pre_sorted = false;
                }
            }
        }
        if !pre_sorted {
            vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        }
        Some(vals)
    }

    /// `extended_stats` — single columnar pass computing count / sum /
    /// sum_of_squares / min / max, then the same exact-arithmetic moments +
    /// `std_deviation_bounds` (honouring `sigma`, default 2) as
    /// `run_extended_stats`.  Whitelisted params only; `missing` / `format`
    /// bail to brute.
    fn exec_extended_stats(&self, params: &Value) -> Option<Value> {
        if !params_only(params, &["field", "sigma"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Keyword)) | Err(()) => return None,
            _ => {}
        }
        if !self.mem_field_numeric_safe(field) {
            return None;
        }

        let mut count: u64 = 0;
        let mut sum: f64 = 0.0;
        let mut sum_sq: f64 = 0.0;
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        #[inline]
        fn fold_val(
            v: f64,
            count: &mut u64,
            sum: &mut f64,
            sum_sq: &mut f64,
            min: &mut f64,
            max: &mut f64,
        ) {
            *count += 1;
            *sum += v;
            *sum_sq += v * v;
            if v < *min {
                *min = v;
            }
            if v > *max {
                *max = v;
            }
        }
        for s in &self.segs {
            // Filter-aware fold: with a top-level query filter present, only
            // matching rows contribute.  Previously this loop was
            // filter-blind, which is why `extended_stats` had to be excluded
            // from the filtered whitelist in `exec_agg` — folding every row
            // under a filter would have reported whole-index moments for a
            // filtered query (silently wrong, not merely slow).
            let seg_pred = match &self.top_filter {
                Some(p) => Some(resolve_pred(&s.cols, p, &self.segs, self.mapped_fields)?),
                None => None,
            };
            match s.col(field) {
                Some(Column::Numeric(n)) => {
                    let no_nulls = n.null_bitmap.is_empty();
                    match &seg_pred {
                        None if no_nulls => {
                            if n.live_count > 0 {
                                count += n.live_count;
                                sum += n.live_sum;
                                if n.live_min < min {
                                    min = n.live_min;
                                }
                                if n.live_max > max {
                                    max = n.live_max;
                                }
                                let mut seg_sq = 0.0_f64;
                                for &bits in &n.data {
                                    let v = f64::from_bits(bits as u64);
                                    seg_sq += v * v;
                                }
                                sum_sq += seg_sq;
                            }
                        }
                        _ => {
                            for row in 0..n.doc_count {
                                if !no_nulls && n.null_bitmap.contains(row) {
                                    continue;
                                }
                                if let Some(sp) = &seg_pred {
                                    if !seg_pred_matches(sp, row) {
                                        continue;
                                    }
                                }
                                fold_val(
                                    f64::from_bits(n.data[row as usize] as u64),
                                    &mut count,
                                    &mut sum,
                                    &mut sum_sq,
                                    &mut min,
                                    &mut max,
                                );
                            }
                        }
                    }
                }
                Some(Column::Keyword(_)) | Some(Column::Presence(_)) => return None,
                None => {}
            }
        }
        if self.idx.memtable.doc_count() > 0 {
            let mem_filter = self.top_filter_query;
            for doc in self.mem().iter() {
                if let Some(q) = mem_filter {
                    if !doc_matches_filter(doc, q) {
                        continue;
                    }
                }
                if let Some(v) = extract_numeric(doc, field) {
                    fold_val(v, &mut count, &mut sum, &mut sum_sq, &mut min, &mut max);
                }
            }
        }

        let sigma = params.get("sigma").and_then(Value::as_f64).unwrap_or(2.0);
        if count == 0 {
            // Mirror run_extended_stats' empty shape exactly: `sum` is a real
            // zero, every higher-order moment is null.
            return Some(json!({
                "__xy_sigma__": sigma, "count": 0, "min": Value::Null, "max": Value::Null,
                "avg": Value::Null, "sum": 0.0, "sum_of_squares": Value::Null,
                "variance": Value::Null, "variance_population": Value::Null,
                "variance_sampling": Value::Null,
                "std_deviation": Value::Null,
                "std_deviation_population": Value::Null,
                "std_deviation_sampling": Value::Null,
                "std_deviation_bounds": {
                    "upper": Value::Null, "lower": Value::Null,
                    "upper_population": Value::Null, "lower_population": Value::Null,
                    "upper_sampling": Value::Null, "lower_sampling": Value::Null,
                }
            }));
        }

        let avg = sum / count as f64;
        let variance_pop = (sum_sq / count as f64) - avg * avg;
        let variance_pop = variance_pop.max(0.0);
        let variance_samp = if count > 1 {
            variance_pop * count as f64 / (count - 1) as f64
        } else {
            0.0
        };
        let std_deviation = variance_pop.max(0.0).sqrt();
        let std_deviation_samp = variance_samp.max(0.0).sqrt();
        Some(json!({
            "__xy_sigma__": sigma,
            "count": count,
            "min": min,
            "max": max,
            "avg": avg,
            "sum": sum,
            "sum_of_squares": sum_sq,
            "variance": variance_pop,
            "variance_population": variance_pop,
            "variance_sampling": variance_samp,
            "std_deviation": std_deviation,
            "std_deviation_population": std_deviation,
            "std_deviation_sampling": std_deviation_samp,
            "std_deviation_bounds": {
                "upper": avg + sigma * std_deviation,
                "lower": avg - sigma * std_deviation,
                "upper_population": avg + sigma * std_deviation,
                "lower_population": avg - sigma * std_deviation,
                "upper_sampling": avg + sigma * std_deviation_samp,
                "lower_sampling": avg - sigma * std_deviation_samp,
            }
        }))
    }

    /// `percentiles` — the ES-default (non-hdr) algorithm is exact linear
    /// interpolation over the sorted values (`run_percentiles`), so the
    /// columnar path reads the pre-sorted column index and applies the
    /// identical `rank = (pct/100)*(N-1)` interpolation.  Honours `percents`
    /// (default `[1,5,25,50,75,95,99]`) and `keyed` (default true); `hdr` /
    /// `missing` / `format` / `tdigest` bail to brute.
    fn exec_percentiles(&self, params: &Value) -> Option<Value> {
        if !params_only(params, &["field", "percents", "keyed"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        let percents: Vec<f64> = params
            .get("percents")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_else(|| vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0]);
        let keyed = params.get("keyed").and_then(Value::as_bool).unwrap_or(true);

        let nums = self.gather_numeric_sorted(field)?;
        let compute = |pct: f64| -> Option<f64> {
            if nums.is_empty() {
                return None;
            }
            let rank = (pct / 100.0) * (nums.len() as f64 - 1.0);
            let lo = rank.floor() as usize;
            let hi = (lo + 1).min(nums.len() - 1);
            let frac = rank - rank.floor();
            Some(nums[lo] * (1.0 - frac) + nums[hi] * frac)
        };

        if keyed {
            let values: Map<String, Value> = percents
                .iter()
                .map(|&pct| {
                    // ES keys with `String.valueOf(double)` — "25.0", "99.99".
                    let key = java_double_str(pct);
                    let val = match compute(pct) {
                        Some(v) => serde_json::Number::from_f64(v)
                            .map(Value::Number)
                            .unwrap_or(Value::Null),
                        None => Value::Null,
                    };
                    (key, val)
                })
                .collect();
            Some(json!({ "values": values }))
        } else {
            let arr: Vec<Value> = percents
                .iter()
                .map(|&pct| {
                    let val = match compute(pct) {
                        Some(v) => serde_json::Number::from_f64(v)
                            .map(Value::Number)
                            .unwrap_or(Value::Null),
                        None => Value::Null,
                    };
                    let key_num = serde_json::Number::from_f64(pct)
                        .map(Value::Number)
                        .unwrap_or(Value::Null);
                    json!({ "key": key_num, "value": val })
                })
                .collect();
            Some(json!({ "values": arr }))
        }
    }

    /// `percentile_ranks` — for each target value, the fraction of the corpus
    /// at or below it, ×100.  Byte-identical to `run_percentile_ranks`: the
    /// sorted column index turns each brute `filter(v <= t).count()` into a
    /// `partition_point` (same exact count).  `hdr` / `missing` / `format`
    /// bail to brute.
    fn exec_percentile_ranks(&self, params: &Value) -> Option<Value> {
        if !params_only(params, &["field", "values", "keyed"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        let targets = match params.get("values").and_then(Value::as_array) {
            Some(v) => v,
            None => return Some(json!({ "values": {} })),
        };
        let keyed = params.get("keyed").and_then(Value::as_bool).unwrap_or(true);

        let nums = self.gather_numeric_sorted(field)?;
        let total = nums.len() as f64;
        // `nums` is ascending, so the count of values <= t is a partition_point.
        let rank_of = |t: f64| -> f64 {
            if total == 0.0 {
                0.0
            } else {
                let below = nums.partition_point(|&v| v <= t) as f64;
                (below / total) * 100.0
            }
        };
        // ES sorts the requested values ascending before rendering, keys the
        // keyed map with `String.valueOf(double)` ("200.0"), and renders the
        // keyed=false key as a double (200.0) — byte-identical to brute
        // `run_percentile_ranks`.
        let mut sorted: Vec<f64> = targets.iter().filter_map(Value::as_f64).collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        if keyed {
            let mut result = Map::new();
            for &t in &sorted {
                result.insert(java_double_str(t), json!(rank_of(t)));
            }
            Some(json!({ "values": result }))
        } else {
            let arr: Vec<Value> = sorted
                .iter()
                .map(|&t| json!({ "key": t, "value": rank_of(t) }))
                .collect();
            Some(json!({ "values": arr }))
        }
    }

    // ── missing / median_absolute_deviation / matrix_stats / auto_date_histogram ──
    //
    // Four more O(N) brute leaves (`run_aggs_with_all` materialised every live
    // doc — ~1 s / 100 k) rerouted through the doc-values columns.  Each bails
    // (`None` → brute) on any option that would change value gathering or
    // rendering, and (via the `exec_agg` whitelist) under a top-level query
    // filter, so what it serves is byte-identical to its brute counterpart for
    // the shapes it accepts (modulo the documented float-summation-order and
    // array-skip divergences the other fast-agg leaves already carry).

    /// `missing` — count of docs where `field` has no value.  The brute
    /// `run_missing` walks `get_nested_field(doc, field).is_null()`; served
    /// columnar that is `total − present` = each segment column's null count
    /// (whole segment when the field's column is absent) plus the exact
    /// `is_null` walk over the small memtable.  Only `{field}` (and the
    /// `missing`-placeholder short-circuit → `doc_count: 0`, matching brute) is
    /// accepted; `run_missing` ignores sub-aggs, so the `exec_agg` arm bails on
    /// any sub.
    fn exec_missing(&self, params: &Value) -> Option<Value> {
        if !params_only(params, &["field", "missing"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        // `missing` placeholder present → every doc has a synthetic value →
        // count collapses to 0 (identical to brute `has_missing_default`).
        if params.get("missing").is_some() {
            return Some(json!({ "doc_count": 0 }));
        }
        let mut missing: u64 = 0;
        for seg in &self.segs {
            match seg.col(field) {
                Some(Column::Numeric(n)) => missing += n.null_bitmap.len(),
                Some(Column::Keyword(k)) => missing += k.null_bitmap.len(),
                // Complement of `exists`: the bitmap is `value_present`.
                Some(Column::Presence(p)) => {
                    if p.doc_count != seg.docs {
                        return None;
                    }
                    missing += (seg.docs as u64).saturating_sub(p.count());
                }
                // Field absent from this segment's columns → every row missing.
                None => missing += seg.docs as u64,
            }
        }
        if self.idx.memtable.doc_count() > 0 {
            for doc in self.mem().iter() {
                if get_nested_field(doc, field).is_null() {
                    missing += 1;
                }
            }
        }
        Some(json!({ "doc_count": missing }))
    }

    /// `median_absolute_deviation` — `median(|x_i − median(x)|)`.  XERJ's brute
    /// path is EXACT (sort + positional median), not ES's TDigest, so the
    /// columnar value equals brute byte-for-byte and differs from ES only by
    /// the TDigest approximation error (same accepted divergence as
    /// `percentiles`).  The sorted column (`gather_numeric_sorted`) gives the
    /// first median for free; the abs-deviations need one O(N) map + an
    /// `select_nth_unstable` (same positional order-statistics the brute full
    /// sort would land on).  `compression` (a TDigest knob) is tolerated and
    /// ignored since we are exact; `missing` / `format` change value gathering
    /// so they bail to brute (not in the whitelist).
    fn exec_median_absolute_deviation(&self, params: &Value) -> Option<Value> {
        if !params_only(params, &["field", "compression"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        let nums = self.gather_numeric_sorted(field)?;
        if nums.is_empty() {
            return Some(json!({ "value": Value::Null }));
        }
        let n = nums.len();
        let median = if n % 2 == 0 {
            (nums[n / 2 - 1] + nums[n / 2]) / 2.0
        } else {
            nums[n / 2]
        };
        let mut dev: Vec<f64> = nums.iter().map(|x| (x - median).abs()).collect();
        let cmp = |a: &f64, b: &f64| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal);
        let m = dev.len();
        let mad = if m.is_multiple_of(2) {
            // `select_nth_unstable_by(m/2)` places the (m/2)-th order statistic
            // at `m/2` and leaves everything before it ≤ it, so the low middle
            // is the max of that left partition — exactly the two positions a
            // full sort would read.
            let hi = {
                let (_, p, _) = dev.select_nth_unstable_by(m / 2, cmp);
                *p
            };
            let lo = dev[..m / 2]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            (lo + hi) / 2.0
        } else {
            let (_, p, _) = dev.select_nth_unstable_by(m / 2, cmp);
            *p
        };
        Some(json!({ "value": mad }))
    }

    /// `matrix_stats` — single columnar pass gathering, per doc where EVERY
    /// requested field is present, a value vector straight from the numeric
    /// `.dv` columns, then the identical count/mean/variance/skewness/kurtosis
    /// plus pairwise covariance/correlation reduction as brute
    /// (`matrix_stats_from_rows`, shared).  Only the plain `{fields}` form is
    /// served; `mode` (multi-value collapse), `missing` (per-field default) and
    /// the `__xy_f32_fields__` sentinel (float-precision round-trip, injected by
    /// the REST layer only when a `type: float` field is involved) all change
    /// value gathering, so their presence bails to the exact brute reducer.
    fn exec_matrix_stats(&self, params: &Value) -> Option<Value> {
        if !params_only(params, &["fields"]) {
            return None;
        }
        let fields: Vec<String> = params
            .get("fields")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if fields.is_empty() {
            return Some(json!({ "doc_count": 0, "fields": [] }));
        }
        // Every field must be a scalar numeric doc-value column everywhere
        // (keyword / mixed / non-numeric memtable value → bail to brute).
        for f in &fields {
            match self.seg_field_kind(f) {
                Ok(Some(ColKind::Numeric)) | Ok(None) => {}
                _ => return None,
            }
            if !self.mem_field_numeric_safe(f) {
                return None;
            }
        }
        let k = fields.len();
        let mut rows: Vec<Vec<f64>> = Vec::new();
        // Memtable docs first (brute-parity scalar extraction); a doc is
        // included only when every field resolves to a number.
        for doc in self.mem().iter() {
            let mut row = Vec::with_capacity(k);
            let mut valid = true;
            for f in &fields {
                match extract_numeric(doc, f) {
                    Some(v) => row.push(v),
                    None => {
                        valid = false;
                        break;
                    }
                }
            }
            if valid {
                rows.push(row);
            }
        }
        // Segment rows — join the fields' columns by row id.  If any field's
        // column is absent for the whole segment, no row there can be valid.
        for seg in &self.segs {
            let mut cols: Vec<&NumericColumn> = Vec::with_capacity(k);
            let mut all_present = true;
            for f in &fields {
                match seg.col(f) {
                    Some(Column::Numeric(n)) => cols.push(n),
                    _ => {
                        all_present = false;
                        break;
                    }
                }
            }
            if !all_present {
                continue;
            }
            for row_id in 0..seg.docs {
                let mut row = Vec::with_capacity(k);
                let mut valid = true;
                for n in &cols {
                    // `NumericColumn` stores f64 BITS — decode before use.
                    match n.get(row_id) {
                        Some(bits) => row.push(f64::from_bits(bits as u64)),
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    rows.push(row);
                }
            }
        }
        // Reduction is permutation-invariant up to float ULPs, so the
        // memtable-first row order (vs brute corpus order) only moves the
        // result within the documented summation-order tolerance.
        Some(matrix_stats_from_rows(fields, rows))
    }

    /// `auto_date_histogram` — compute the date column's min/max columnar, pick
    /// the same rounding interval as brute (`auto_date_pick_interval` — the ES
    /// sec/min/hour/day/month/year ladder), then bucket via the EXISTING
    /// columnar `exec_date_histogram` with that fixed interval and annotate the
    /// chosen `interval`.  Byte-identical to brute `run_auto_date_histogram`
    /// (which delegates to `run_date_histogram` the same way) for every case it
    /// serves.  Only `{field, buckets}` is accepted.  Multi-unit intervals
    /// (`3h`/`12h`/`5m`/…/`7d`/`30d`/`90d`) carry the ES min-doc-anchored grid
    /// `offset` (`auto_date_offset_ms`), which the columnar
    /// `exec_date_histogram` applies on its fixed-interval grid.
    fn exec_auto_date_histogram(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if !params_only(params, &["field", "buckets"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        match self.seg_field_kind(field) {
            // Keyword = ISO-string date column; Numeric = epoch-ms column.
            Ok(Some(ColKind::Keyword)) | Ok(Some(ColKind::Numeric)) | Ok(None) => {}
            _ => return None,
        }
        let target_buckets = params.get("buckets").and_then(Value::as_u64).unwrap_or(10) as usize;

        // Columnar min/max of the parsed date, mirroring the brute
        // `parse_date_ms(get_nested_field(...))` collection.
        let mut min_ts = i64::MAX;
        let mut max_ts = i64::MIN;
        let mut any = false;
        for seg in &self.segs {
            match seg.col(field) {
                Some(Column::Numeric(n)) => {
                    if n.live_count > 0 {
                        // f64::from_bits epoch-ms; exact as i64 (< 2^53).
                        let lo = n.live_min as i64;
                        let hi = n.live_max as i64;
                        if lo < min_ts {
                            min_ts = lo;
                        }
                        if hi > max_ts {
                            max_ts = hi;
                        }
                        any = true;
                    }
                }
                Some(Column::Presence(_)) => return None,
                Some(Column::Keyword(k)) => {
                    let ord_ms = self.date_ord_index(seg, field)?;
                    for (ord, &ms) in ord_ms.iter().enumerate() {
                        if ms == i64::MIN || k.per_ord_count.get(ord).copied().unwrap_or(0) == 0 {
                            continue;
                        }
                        if ms < min_ts {
                            min_ts = ms;
                        }
                        if ms > max_ts {
                            max_ts = ms;
                        }
                        any = true;
                    }
                }
                None => {}
            }
        }
        for doc in self.mem().iter() {
            if let Some(ms) = parse_date_ms(get_nested_field(doc, field)) {
                if ms < min_ts {
                    min_ts = ms;
                }
                if ms > max_ts {
                    max_ts = ms;
                }
                any = true;
            }
        }
        if !any {
            // No parseable dates — brute returns this exact empty shape.
            return Some(json!({ "buckets": [], "interval": "1d" }));
        }

        let (interval_label, interval_ms) = auto_date_pick_interval(min_ts, max_ts, target_buckets);
        // Multi-unit intervals (3h/12h/5m/…/7d/30d/90d) carry the ES
        // min-doc-anchored grid offset (see `auto_date_offset_ms`); pass it to
        // the columnar date_histogram exactly like the brute path does.
        let offset_ms = auto_date_offset_ms(interval_label, interval_ms, min_ts);
        // The `1y` rung is a calendar year, not a 365-day fixed grid
        // (same mapping as brute `run_auto_date_histogram`, #3344).
        let mut synth = if interval_label == "1y" {
            json!({ "field": field, "calendar_interval": interval_label })
        } else {
            json!({ "field": field, "fixed_interval": interval_label })
        };
        if offset_ms != 0 {
            synth
                .as_object_mut()
                .unwrap()
                .insert("offset".to_string(), json!(format!("+{}ms", offset_ms)));
        }
        let mut result = self.exec_date_histogram(&synth, sub)?;
        if let Some(obj) = result.as_object_mut() {
            obj.insert("interval".to_string(), json!(interval_label));
        }
        Some(result)
    }

    // ── shared fused row pass ────────────────────────────────────────────
    //
    // For a parent that assigns each segment row to at most one bucket slot
    // (terms ord → slot, date_histogram ord → slot, …), fold every metric
    // sub-agg and the optional top_hits accumulator in a single pass.

    #[allow(clippy::too_many_arguments)]
    fn fused_seg_pass(
        &self,
        si: usize,
        slot_of_row: &mut dyn FnMut(u32) -> Option<usize>,
        n_slots: usize,
        plan: &SubPlan,
        accs: &mut [Vec<MetricAcc>],
        tops: &mut [Vec<(f64, u64, DocRef)>],
        missing_sort_seen: &mut bool,
    ) -> Option<()> {
        let seg = &self.segs[si];
        // Top-level query filter: resolve its columnar predicate for this
        // segment ONCE (bail the whole fast path if it can't be resolved —
        // e.g. field-kind mismatch — so the caller uses the brute path).
        // Rows that don't match are skipped before any bucket assignment, so
        // every fused-pass consumer (terms, filtered metric) reduces over
        // exactly the matching doc set.
        let top_sp: Option<SegPred> = match &self.top_filter {
            Some(pred) => Some(resolve_pred(
                &seg.cols,
                pred,
                &self.segs,
                self.mapped_fields,
            )?),
            None => None,
        };
        // A terms window that names no ordinal in this segment resolves to
        // `Never` before any row is visited. Zero-hit finalize probes stop
        // here instead of walking the segment.
        if matches!(top_sp, Some(SegPred::Never)) {
            return Some(());
        }
        // Resolve metric columns once.
        let mut num_cols: Vec<Option<&NumericColumn>> = Vec::with_capacity(plan.metrics.len());
        let mut kw_cols: Vec<Option<&KeywordColumn>> = Vec::with_capacity(plan.metrics.len());
        for m in &plan.metrics {
            match seg.col(&m.field) {
                Some(Column::Numeric(n)) => {
                    num_cols.push(Some(n));
                    kw_cols.push(None);
                }
                Some(Column::Keyword(k)) => {
                    if m.kind != MetricKind::ValueCount {
                        return None;
                    }
                    num_cols.push(None);
                    kw_cols.push(Some(k));
                }
                Some(Column::Presence(_)) => return None,
                None => {
                    num_cols.push(None);
                    kw_cols.push(None);
                }
            }
        }
        let th_col: Option<&NumericColumn> = match &plan.top_hits {
            Some(spec) => match seg.col(&spec.sort_field) {
                Some(Column::Numeric(n)) => Some(n),
                Some(_) => return None,
                None => None,
            },
            None => None,
        };
        let rank_off = if plan.top_hits.is_some() {
            self.seg_rank_offset(si)
        } else {
            0
        };
        debug_assert!(accs.len() == plan.metrics.len());
        let _ = n_slots;

        // Hoist the RoaringBitmap null probes: dense columns (no nulls —
        // the steady state for telemetry-style corpora) skip the per-row
        // `contains()` entirely, which otherwise dominates this loop.
        let dense_num: Vec<bool> = num_cols
            .iter()
            .map(|c| c.is_some_and(|n| n.null_bitmap.is_empty()))
            .collect();
        let dense_kw: Vec<bool> = kw_cols
            .iter()
            .map(|c| c.is_some_and(|k| k.null_bitmap.is_empty()))
            .collect();
        let th_dense = th_col.is_some_and(|n| n.null_bitmap.is_empty());

        // [#1267] Ghosted rows (deleted/superseded but still resident) are
        // skipped before ANY accounting — present only on dirty-but-admitted
        // segments (the row-exact plan), where counting them would
        // double-count docs the brute path no longer sees.  Hoisted beside
        // the null probes: clean segments pay one `Option` check.
        let seg_ghosts = seg.ghosts.as_deref();

        for row in 0..seg.docs {
            if let Some(g) = seg_ghosts {
                if ghost_bit(g, row) {
                    continue;
                }
            }
            if let Some(sp) = &top_sp {
                if !seg_pred_matches(sp, row) {
                    continue;
                }
            }
            let Some(slot) = slot_of_row(row) else {
                continue;
            };
            for (mi, m) in plan.metrics.iter().enumerate() {
                match m.kind {
                    MetricKind::ValueCount => {
                        let present = if let Some(n) = num_cols[mi] {
                            dense_num[mi] || !n.null_bitmap.contains(row)
                        } else if let Some(k) = kw_cols[mi] {
                            dense_kw[mi] || !k.null_bitmap.contains(row)
                        } else {
                            false
                        };
                        if present {
                            accs[mi][slot].add_presence();
                        }
                    }
                    _ => {
                        if let Some(n) = num_cols[mi] {
                            if dense_num[mi] || !n.null_bitmap.contains(row) {
                                let v = f64::from_bits(n.data[row as usize] as u64);
                                accs[mi][slot].add(v);
                            }
                        }
                    }
                }
            }
            if let Some(spec) = &plan.top_hits {
                let v = match th_col {
                    Some(n) if th_dense || !n.null_bitmap.contains(row) => {
                        f64::from_bits(n.data[row as usize] as u64)
                    }
                    _ => {
                        *missing_sort_seen = true;
                        continue;
                    }
                };
                push_top(
                    &mut tops[slot],
                    spec.k,
                    spec.desc,
                    v,
                    rank_off + row as u64,
                    DocRef::Seg(si, row),
                );
            }
        }
        Some(())
    }

    /// Materialise + render a bucket's top_hits from its winner set.
    fn render_top_hits(
        &self,
        spec: &TopHitsSpec,
        winners: &[(f64, u64, DocRef)],
        bucket_total: u64,
    ) -> Option<Value> {
        let mut sorted: Vec<(f64, u64, DocRef)> = winners.to_vec();
        sort_top(&mut sorted, spec.desc);
        let docs: Vec<Value> = sorted
            .iter()
            .map(|(_, _, r)| self.fetch_doc(*r))
            .collect::<Option<Vec<_>>>()?;
        Some(run_top_hits_with_total(
            &spec.params,
            &docs,
            Some(bucket_total),
        ))
    }

    // ── terms ────────────────────────────────────────────────────────────

    /// `cardinality` — exact distinct count from the keyword term
    /// dictionaries, matching the brute path bit-for-bit (xerj's
    /// cardinality is exact, not HLL — see aggs.rs `run_cardinality`).
    ///
    /// Pre-fix `cardinality` was NOT on the fast path, so every uncached
    /// `size:0 + match_all + cardinality` request fell into the
    /// `need_full_corpus` branch of `search_inner`: decompress + JSON-parse
    /// EVERY stored doc in the index (~22 s at 3.5 M docs).  Steady-state
    /// dashboards never noticed because the query cache absorbed it, but a
    /// background bulk writer bumps `dataset_version` on every batch — 100 %
    /// cache misses — and cardinality became the single biggest CPU bomb in
    /// the read-under-write collapse.
    ///
    /// Keyword-shaped columns only (plus schema-boolean 0/1 numerics):
    /// numeric distinct values can't be re-rendered into the brute path's
    /// string keys without risking formatting drift → bail to brute.
    fn exec_cardinality(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if sub.is_some() {
            return None;
        }
        // `precision_threshold` is accepted-and-ignored by the brute path
        // (exact count regardless), so accepting it here is bit-identical.
        if !params_only(params, &["field", "missing", "precision_threshold"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        // Exact-name schema lookup, deliberately (#120): `<bool>.keyword`
        // resolves its column through `dv_col`'s parent fallback but is NOT
        // in `bool_fields`, so `is_bool` is false and the `Numeric` arm below
        // does not match — the request bails to brute. That is a missed
        // optimisation, not a wrong answer: the keys can only be rendered
        // "false"/"true" on the arm this gate refuses to take. Normalising
        // the name here would ADD the wrong-rendering risk, not remove it.
        let is_bool = self.bool_fields.contains(field);
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Keyword)) | Ok(None) => {}
            Ok(Some(ColKind::Numeric)) if is_bool => {}
            _ => return None,
        }
        // Same `missing` placeholder semantics as `run_cardinality`.
        let missing_placeholder: Option<String> = params.get("missing").and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        });

        let mut distinct: FxHashSet<Cow<'_, str>> = FxHashSet::default();
        const BOOL_TERMS: [&str; 2] = ["false", "true"];
        // Under a top-level query filter the distinct set must cover ONLY the
        // matching docs — the whole-segment `per_ord_count` shortcut (which
        // sees every doc) is valid only for the unfiltered path. The empty
        // plan drives `fused_seg_pass` purely for its columnar filter gate;
        // `slot_of_row` records which term-ords appear among matching rows.
        // This is what stops a `{size:0, query:range, cardinality}` from
        // bailing the whole request to the O(N) brute `_source` hydrate
        // (~1.2 s on a 600 k-doc unflushed memtable) — the mixed-read tail.
        let filtered = self.top_filter.is_some();
        let empty_plan = if filtered {
            Some(self.plan_subs(None, false)?)
        } else {
            None
        };
        for si in 0..self.segs.len() {
            let seg = &self.segs[si];
            if !filtered {
                // ── Unfiltered: whole-segment term-dictionary scan (fast) ──
                match seg.col(field) {
                    Some(Column::Keyword(k)) => {
                        if distinct.is_empty() && !k.terms.is_empty() {
                            distinct.reserve(k.terms.len());
                        }
                        for (ord, &cnt) in k.per_ord_count.iter().enumerate() {
                            if cnt > 0 {
                                let term = k.terms[ord].as_str();
                                if !distinct.contains(term) {
                                    distinct.insert(Cow::Borrowed(term));
                                }
                            }
                        }
                        if let Some(ph) = &missing_placeholder {
                            if !k.null_bitmap.is_empty() && !distinct.contains(ph.as_str()) {
                                distinct.insert(Cow::Borrowed(ph.as_str()));
                            }
                        }
                    }
                    Some(Column::Numeric(n)) if is_bool => {
                        // Same 0/1 purity check as exec_terms: stray numbers
                        // would render as "0"/"2.5" on the brute path → bail.
                        let zeros = n.range_count(0.0, 0.0, true, true);
                        let ones = n.range_count(1.0, 1.0, true, true);
                        if zeros + ones != n.live_count {
                            return None;
                        }
                        if zeros > 0 {
                            distinct.insert(Cow::Borrowed(BOOL_TERMS[0]));
                        }
                        if ones > 0 {
                            distinct.insert(Cow::Borrowed(BOOL_TERMS[1]));
                        }
                        if let Some(ph) = &missing_placeholder {
                            if !n.null_bitmap.is_empty() && !distinct.contains(ph.as_str()) {
                                distinct.insert(Cow::Borrowed(ph.as_str()));
                            }
                        }
                    }
                    Some(_) => return None,
                    None => {
                        // Field absent from the whole segment: every doc counts
                        // as missing (brute: empty vals → placeholder).
                        if let Some(ph) = &missing_placeholder {
                            if seg.docs > 0 && !distinct.contains(ph.as_str()) {
                                distinct.insert(Cow::Borrowed(ph.as_str()));
                            }
                        }
                    }
                }
                continue;
            }
            // ── Filtered: per-row pass, distinct over matching rows only ──
            let plan = empty_plan.as_ref().unwrap();
            let mut mss = false;
            match seg.col(field) {
                Some(Column::Keyword(k)) => {
                    let mut seen = vec![false; k.terms.len()];
                    let mut saw_missing = false;
                    {
                        let dense = k.null_bitmap.is_empty();
                        let mut slot_of_row = |row: u32| -> Option<usize> {
                            let ord = if dense {
                                *k.ords.get(row as usize)? as usize
                            } else {
                                match k.ord_for(row) {
                                    Some(o) => o as usize,
                                    None => {
                                        saw_missing = true;
                                        return None;
                                    }
                                }
                            };
                            seen[ord] = true;
                            Some(ord)
                        };
                        self.fused_seg_pass(
                            si,
                            &mut slot_of_row,
                            k.terms.len(),
                            plan,
                            &mut [],
                            &mut [],
                            &mut mss,
                        )?;
                    }
                    for (ord, &s) in seen.iter().enumerate() {
                        if s {
                            let term = k.terms[ord].as_str();
                            if !distinct.contains(term) {
                                distinct.insert(Cow::Borrowed(term));
                            }
                        }
                    }
                    if saw_missing {
                        if let Some(ph) = &missing_placeholder {
                            if !distinct.contains(ph.as_str()) {
                                distinct.insert(Cow::Borrowed(ph.as_str()));
                            }
                        }
                    }
                }
                Some(Column::Numeric(n)) if is_bool => {
                    let zeros = n.range_count(0.0, 0.0, true, true);
                    let ones = n.range_count(1.0, 1.0, true, true);
                    if zeros + ones != n.live_count {
                        return None;
                    }
                    let mut seen_bool = [false, false];
                    let mut saw_missing = false;
                    {
                        let dense = n.null_bitmap.is_empty();
                        let mut slot_of_row = |row: u32| -> Option<usize> {
                            let bits = if dense {
                                *n.data.get(row as usize)?
                            } else {
                                match n.get(row) {
                                    Some(b) => b,
                                    None => {
                                        saw_missing = true;
                                        return None;
                                    }
                                }
                            };
                            let idx = usize::from(f64::from_bits(bits as u64) != 0.0);
                            seen_bool[idx] = true;
                            Some(idx)
                        };
                        self.fused_seg_pass(
                            si,
                            &mut slot_of_row,
                            2,
                            plan,
                            &mut [],
                            &mut [],
                            &mut mss,
                        )?;
                    }
                    if seen_bool[0] {
                        distinct.insert(Cow::Borrowed(BOOL_TERMS[0]));
                    }
                    if seen_bool[1] {
                        distinct.insert(Cow::Borrowed(BOOL_TERMS[1]));
                    }
                    if saw_missing {
                        if let Some(ph) = &missing_placeholder {
                            if !distinct.contains(ph.as_str()) {
                                distinct.insert(Cow::Borrowed(ph.as_str()));
                            }
                        }
                    }
                }
                Some(_) => return None,
                None => {
                    // Field absent from this segment → every matching row is
                    // "missing"; only need whether ≥1 row matches the filter.
                    if let Some(ph) = &missing_placeholder {
                        let mut any = false;
                        {
                            let mut slot_of_row = |_row: u32| -> Option<usize> {
                                any = true;
                                None
                            };
                            self.fused_seg_pass(
                                si,
                                &mut slot_of_row,
                                0,
                                plan,
                                &mut [],
                                &mut [],
                                &mut mss,
                            )?;
                        }
                        if any && !distinct.contains(ph.as_str()) {
                            distinct.insert(Cow::Borrowed(ph.as_str()));
                        }
                    }
                }
            }
        }
        // ── Memtable docs ─────────────────────────────────────────────────
        // Guard on `doc_count() > 0`: `terms_counts_columnar` fans out via
        // rayon over all memtable shards even when empty.
        if self.idx.memtable.doc_count() > 0 {
            if filtered {
                // Distinct over MATCHING memtable docs only. O(matching) columnar
                // candidates when the filter columnarises (re-checked against the
                // JSON matcher for byte-identical results); else the full walk
                // gated by `doc_matches_filter`.
                let cols = match (self.filtered_mem(), self.top_filter_query) {
                    (Some(fdocs), Some(q)) => Some((fdocs, q)),
                    _ => None,
                };
                if let Some((fdocs, q)) = cols {
                    for (_id, doc) in fdocs {
                        if !doc_matches_filter(doc, q) {
                            continue;
                        }
                        let vals = extract_field_values(doc, field);
                        if vals.is_empty() {
                            if let Some(ph) = &missing_placeholder {
                                if !distinct.contains(ph.as_str()) {
                                    distinct.insert(Cow::Borrowed(ph.as_str()));
                                }
                            }
                        } else {
                            for v in vals {
                                if !distinct.contains(v.as_str()) {
                                    distinct.insert(Cow::Owned(v));
                                }
                            }
                        }
                    }
                } else {
                    for doc in self.mem().iter() {
                        if let Some(q) = self.top_filter_query {
                            if !doc_matches_filter(doc, q) {
                                continue;
                            }
                        }
                        let vals = extract_field_values(doc, field);
                        if vals.is_empty() {
                            if let Some(ph) = &missing_placeholder {
                                if !distinct.contains(ph.as_str()) {
                                    distinct.insert(Cow::Borrowed(ph.as_str()));
                                }
                            }
                        } else {
                            for v in vals {
                                if !distinct.contains(v.as_str()) {
                                    distinct.insert(Cow::Owned(v));
                                }
                            }
                        }
                    }
                }
            } else {
                // Unfiltered memtable.  Columnar fast arm first (same equivalence
                // gates as exec_terms — see `terms_counts_columnar`); the per-doc
                // extraction walk below was the cardinality read-under-write tail
                // at a drain-lagged memtable.
                let mem_columnar: Option<(std::collections::HashMap<String, u64>, u64)> =
                    if self.mem_live_gate.is_none() && !field.contains('.') {
                        // [#1260] the memtable columnar summary is delete-blind;
                        // under the admission gate the exact per-doc walk below
                        // (over the live-only `mem()` view) serves instead.
                        self.idx.memtable.terms_counts_columnar(field)
                    } else {
                        None
                    };
                match mem_columnar {
                    Some((counts, missing)) => {
                        for (term, cnt) in counts {
                            if cnt > 0 && !distinct.contains(term.as_str()) {
                                distinct.insert(Cow::Owned(term));
                            }
                        }
                        if missing > 0 {
                            if let Some(ph) = &missing_placeholder {
                                if !distinct.contains(ph.as_str()) {
                                    distinct.insert(Cow::Borrowed(ph.as_str()));
                                }
                            }
                        }
                    }
                    None => {
                        // Exact brute extractor so string rendering is identical.
                        for d in self.mem().iter() {
                            let vals = crate::aggs::extract_field_values(d, field);
                            if vals.is_empty() {
                                if let Some(ph) = &missing_placeholder {
                                    if !distinct.contains(ph.as_str()) {
                                        distinct.insert(Cow::Borrowed(ph.as_str()));
                                    }
                                }
                                continue;
                            }
                            for v in vals {
                                if !distinct.contains(v.as_str()) {
                                    distinct.insert(Cow::Owned(v));
                                }
                            }
                        }
                    }
                }
            }
        }

        // Identical output shape to `run_cardinality` including the
        // internal `__xy_*` fields the cross-index merge consumes.
        let values: Vec<Value> = distinct
            .iter()
            .map(|s| Value::String(s.as_ref().to_owned()))
            .collect();
        Some(json!({
            "value": distinct.len(),
            "__xy_agg__": "cardinality",
            "__xy_values__": values,
        }))
    }

    fn exec_terms(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if !params_only(
            params,
            &["field", "size", "order", "shard_size", "min_doc_count"],
        ) {
            return None;
        }
        // Brute default & only supported min_doc_count is 1 (0 needs the
        // background corpus, >1 is honored below since it's a plain filter).
        let min_doc_count = params
            .get("min_doc_count")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        if params.get("min_doc_count").is_some() && min_doc_count == 0 {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        // Boolean-mapped fields land in numeric 0/1 columns; the schema is
        // what licenses rendering them back as "false"/"true" term keys
        // (`typed_term_key` then emits key 0/1 + key_as_string, exactly
        // like the brute path does for `Value::Bool`).
        //
        // The lookup is by EXACT name on purpose (#120): a bool field asked
        // for as `<field>.keyword` resolves its numeric column via `dv_col`
        // but is absent from `bool_fields`, so `is_bool` is false, the
        // `Numeric` arm below does not match, and the request bails to
        // brute. Slower, never wrong — the "keys render as strings" failure
        // needs the arm this gate refuses.
        let is_bool = self.bool_fields.contains(field);
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Keyword)) | Ok(None) => {}
            Ok(Some(ColKind::Numeric)) if is_bool => {}
            _ => return None, // numeric terms keys → typed-key subtleties, bail
        }
        // Orders: only _count/_key entries supported (sub-agg ordering needs
        // the per-bucket sub results *before* truncation — brute-only).
        let orders = parse_orders(params);
        if orders.iter().any(|&(k, _)| k != "_count" && k != "_key") {
            return None;
        }
        let size_opt: Option<usize> = params
            .get("size")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let cap: Option<usize> = match size_opt {
            Some(0) => None,
            Some(n) => Some(n),
            None => Some(10),
        };
        // `search.max_buckets` caps the buckets this agg RETURNS, not the
        // distinct keys it counts (#3362 regression from #3383). ES collects
        // every key and applies the limit in its final reduce, one count per
        // bucket that survives the top-`size` cut. So the term map counts every
        // key in the field (it is bounded by the segment dictionaries this
        // pass already holds), and only a result that keeps more than
        // `bucket_cap` buckets is refused: that case bails to brute
        // `run_terms`, which owns the too_many_buckets answer, so the two paths
        // agree by construction (the #104 / #120 bail shape).
        let bucket_cap = crate::aggs::max_buckets();

        let plan = self.plan_subs(sub, true)?;
        // A top-level query filter forces the per-row pass (the `!has_row_work`
        // segment shortcut reads whole-segment `per_ord_count`, which ignores
        // the filter).  `fused_seg_pass` then gates rows by the filter, and
        // the memtable arm below matches each doc against it.
        let has_row_work =
            !plan.metrics.is_empty() || plan.top_hits.is_some() || self.top_filter.is_some();

        // Per-segment term column view: keyword ords, or a boolean numeric
        // column exposed as the two-term dictionary ["false", "true"].
        enum TCol<'x> {
            Kw(&'x KeywordColumn),
            Bool(&'x NumericColumn),
        }
        const BOOL_TERMS: [&str; 2] = ["false", "true"];

        // ── Fast path: plain unfiltered terms agg (no sub-metrics, no top_hits) ─
        // Split into its own stack frame (`#[inline(never)]`) so debug builds
        // do not stack both branches' locals on the same call frame.
        if !has_row_work {
            return self.exec_terms_plain(
                field,
                is_bool,
                params,
                sub,
                &orders,
                cap,
                min_doc_count,
                bucket_cap,
                &plan,
            );
        }

        // Global per-term state (row-work path: sub-metrics, top_hits, or top filter).
        struct TermState {
            count: u64,
            accs: Vec<MetricAcc>,
            top: Vec<(f64, u64, DocRef)>,
        }
        let mut terms_map: FxHashMap<Cow<'_, str>, TermState> = FxHashMap::default();
        let new_state = |plan: &SubPlan| TermState {
            count: 0,
            accs: vec![MetricAcc::default(); plan.metrics.len()],
            top: Vec::new(),
        };
        let mut missing_sort_seen = false;

        for si in 0..self.segs.len() {
            let seg = &self.segs[si];
            let Some(col) = seg.col(field) else {
                continue;
            };
            let tcol = match col {
                Column::Keyword(k) => TCol::Kw(k),
                Column::Numeric(n) if is_bool => {
                    // Sanity: the column must be pure 0/1 (a mapping change
                    // could have let stray numbers in — brute would render
                    // those as "0"/"1"/"2.5", not booleans → bail).
                    let zeros = n.range_count(0.0, 0.0, true, true);
                    let ones = n.range_count(1.0, 1.0, true, true);
                    if zeros + ones != n.live_count {
                        return None;
                    }
                    TCol::Bool(n)
                }
                _ => return None,
            };
            // Row pass: per-ord local accumulators, then merged by term.
            let n_ords = match &tcol {
                TCol::Kw(k) => k.terms.len(),
                TCol::Bool(_) => 2,
            };
            let term_of_ord = |ord: usize| -> &str {
                match &tcol {
                    TCol::Kw(k) => k.terms[ord].as_str(),
                    TCol::Bool(_) => BOOL_TERMS[ord],
                }
            };
            let mut accs: Vec<Vec<MetricAcc>> = plan
                .metrics
                .iter()
                .map(|_| vec![MetricAcc::default(); n_ords])
                .collect();
            let mut tops: Vec<Vec<(f64, u64, DocRef)>> = if plan.top_hits.is_some() {
                vec![Vec::new(); n_ords]
            } else {
                Vec::new()
            };
            let mut counts: Vec<u64> = vec![0; n_ords];
            {
                // Dense term column (no nulls) → skip the per-row roaring
                // `contains()` inside `ord_for`/`get` and read the raw
                // ordinal/value arrays directly.
                let tcol_dense = match &tcol {
                    TCol::Kw(k) => k.null_bitmap.is_empty(),
                    TCol::Bool(n) => n.null_bitmap.is_empty(),
                };
                let mut slot_of_row = |row: u32| -> Option<usize> {
                    let ord = match &tcol {
                        TCol::Kw(k) => {
                            if tcol_dense {
                                *k.ords.get(row as usize)? as usize
                            } else {
                                k.ord_for(row)? as usize
                            }
                        }
                        TCol::Bool(n) => {
                            let bits = if tcol_dense {
                                *n.data.get(row as usize)?
                            } else {
                                n.get(row)?
                            };
                            usize::from(f64::from_bits(bits as u64) != 0.0)
                        }
                    };
                    counts[ord] += 1;
                    Some(ord)
                };
                self.fused_seg_pass(
                    si,
                    &mut slot_of_row,
                    n_ords,
                    &plan,
                    &mut accs,
                    &mut tops,
                    &mut missing_sort_seen,
                )?;
            }
            for ord in 0..n_ords {
                if counts[ord] == 0 {
                    continue;
                }
                let term = term_of_ord(ord);
                let st = if let Some(existing) = terms_map.get_mut(term) {
                    existing
                } else {
                    terms_map
                        .entry(Cow::Borrowed(term))
                        .or_insert_with(|| new_state(&plan))
                };
                st.count += counts[ord];
                for (mi, acc) in st.accs.iter_mut().enumerate() {
                    merge_acc(acc, &accs[mi][ord]);
                }
                if let Some(spec) = &plan.top_hits {
                    for e in tops[ord].drain(..) {
                        push_top(&mut st.top, spec.k, spec.desc, e.0, e.1, e.2);
                    }
                }
            }
        }

        // Memtable docs (only when non-empty).
        if self.idx.memtable.doc_count() > 0 {
            let columnar = match (self.filtered_mem(), self.top_filter_query) {
                (Some(fdocs), Some(q)) if plan.top_hits.is_none() => Some((fdocs, q)),
                _ => None,
            };
            if let Some((fdocs, q)) = columnar {
                for (_id, doc) in fdocs {
                    if !doc_matches_filter(doc, q) {
                        continue;
                    }
                    let weight = doc_count_weight(doc);
                    let vals = extract_field_values(doc, field);
                    for term in vals {
                        let st = if let Some(existing) = terms_map.get_mut(term.as_str()) {
                            existing
                        } else {
                            terms_map
                                .entry(Cow::Owned(term))
                                .or_insert_with(|| new_state(&plan))
                        };
                        st.count += weight;
                        for (mi, spec) in plan.metrics.iter().enumerate() {
                            Self::fold_mem_metric(doc, spec, &mut st.accs[mi]);
                        }
                    }
                }
            } else {
                for (di, doc) in self.mem().iter().enumerate() {
                    // Top-level query filter: skip non-matching memtable docs
                    // (segment rows are already gated inside `fused_seg_pass`).
                    if let Some(q) = self.top_filter_query {
                        if !doc_matches_filter(doc, q) {
                            continue;
                        }
                    }
                    let weight = doc_count_weight(doc);
                    let vals = extract_field_values(doc, field);
                    for term in vals {
                        let st = if let Some(existing) = terms_map.get_mut(term.as_str()) {
                            existing
                        } else {
                            terms_map
                                .entry(Cow::Owned(term))
                                .or_insert_with(|| new_state(&plan))
                        };
                        st.count += weight;
                        for (mi, spec) in plan.metrics.iter().enumerate() {
                            Self::fold_mem_metric(doc, spec, &mut st.accs[mi]);
                        }
                        if let Some(spec) = &plan.top_hits {
                            match extract_numeric(doc, &spec.sort_field) {
                                Some(v) => push_top(
                                    &mut st.top,
                                    spec.k,
                                    spec.desc,
                                    v,
                                    di as u64,
                                    DocRef::Mem(di),
                                ),
                                None => missing_sort_seen = true,
                            }
                        }
                    }
                }
            }
        }

        if plan.top_hits.is_some() && missing_sort_seen {
            // A bucket doc without the sort value would need brute
            // missing-last + _id tie-breaking — bail for exactness.
            return None;
        }

        // Order + truncate, mirroring run_terms' default and _count/_key
        // orders (cmp_terms_by_orders with no sub-agg references).
        //
        // The min_doc_count filter is NOT applied before the sort: ES drops
        // min_doc_count failures at final reduce, AFTER the shard-size cut.
        // `apply_terms_size_pipeline` reproduces the exact ES single-shard
        // staging (shard cut → silent min drop → size cut) and returns the
        // REAL sum_other_doc_count — byte-identical to the brute run_terms.
        let mut candidates: Vec<(Cow<'_, str>, TermState)> = terms_map.into_iter().collect();
        candidates.sort_unstable_by(|a, b| {
            cmp_by_orders(a.0.as_ref(), a.1.count, b.0.as_ref(), b.1.count, &orders)
        });
        let shard_size_param: Option<usize> = params
            .get("shard_size")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let (candidates, sum_other_doc_count) = crate::aggs::apply_terms_size_pipeline(
            candidates,
            |r| r.1.count,
            cap,
            shard_size_param,
            min_doc_count,
        );
        // More buckets kept than `search.max_buckets` allows: brute answers
        // with the too_many_buckets error (see the `bucket_cap` note above).
        if candidates.len() > bucket_cap {
            return None;
        }

        let mut buckets: Vec<Value> = Vec::with_capacity(candidates.len());
        for (key, st) in candidates {
            // #864: a keyword column's keys are strings (`is_bool` marks the
            // boolean-column case, which still renders true/false → 1/0).
            let (typed_key, key_as_string) = typed_term_key(key.as_ref(), !is_bool);
            let mut bucket = Map::new();
            bucket.insert("key".to_string(), typed_key);
            bucket.insert(
                "__xy_terms_key__".to_string(),
                Value::String(key.into_owned()),
            );
            if let Some(kas) = key_as_string {
                bucket.insert("key_as_string".to_string(), Value::String(kas));
            }
            bucket.insert("doc_count".to_string(), json!(st.count));
            let th = match &plan.top_hits {
                Some(spec) => Some(self.render_top_hits(spec, &st.top, st.count)?),
                None => None,
            };
            self.finish_bucket(&mut bucket, &plan, &st.accs, th);
            buckets.push(Value::Object(bucket));
        }
        let buckets = apply_bucket_pipeline_ops(buckets, sub);

        Some(json!({
            "doc_count_error_upper_bound": 0,
            "sum_other_doc_count": sum_other_doc_count,
            "buckets": buckets
        }))
    }

    /// Lightweight fast path for plain unfiltered `terms` aggs (no sub-metrics,
    /// no `top_hits`, no top filter).  Uses `FxHashMap<Cow<'_, str>, u64>`
    /// (8-byte values vs 56-byte `TermState`) borrowing `&str` directly from
    /// segment term dictionaries — zero String allocations during multi-segment
    /// merging and sorting; only the final top-`size` buckets allocate strings.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn exec_terms_plain(
        &self,
        field: &str,
        is_bool: bool,
        params: &Value,
        sub: Option<&Value>,
        orders: &[(&str, bool)],
        cap: Option<usize>,
        min_doc_count: u64,
        bucket_cap: usize,
        plan: &SubPlan,
    ) -> Option<Value> {
        const BOOL_TERMS: [&str; 2] = ["false", "true"];
        let mut candidates: Vec<(Cow<'_, str>, u64)> =
            if self.segs.len() == 1 && self.idx.memtable.doc_count() == 0 {
                // Single-segment drained corpus: every term in the dictionary is
                // already unique, so skip the HashMap merge entirely.
                match self.segs[0].col(field) {
                    Some(Column::Keyword(k)) => k
                        .per_ord_count
                        .iter()
                        .enumerate()
                        .filter(|&(_, &cnt)| cnt > 0)
                        .map(|(ord, &cnt)| (Cow::Borrowed(k.terms[ord].as_str()), cnt as u64))
                        .collect(),
                    Some(Column::Numeric(n)) if is_bool => {
                        let zeros = n.range_count(0.0, 0.0, true, true);
                        let ones = n.range_count(1.0, 1.0, true, true);
                        if zeros + ones != n.live_count {
                            return None;
                        }
                        let mut out = Vec::with_capacity(2);
                        if zeros > 0 {
                            out.push((Cow::Borrowed(BOOL_TERMS[0]), zeros));
                        }
                        if ones > 0 {
                            out.push((Cow::Borrowed(BOOL_TERMS[1]), ones));
                        }
                        out
                    }
                    None => Vec::new(),
                    _ => return None,
                }
            } else {
                let mut counts_map: FxHashMap<Cow<'_, str>, u64> = FxHashMap::default();
                for seg in &self.segs {
                    let Some(col) = seg.col(field) else {
                        continue;
                    };
                    match col {
                        Column::Keyword(k) => {
                            if counts_map.is_empty() && !k.terms.is_empty() {
                                counts_map.reserve(k.terms.len());
                            }
                            for (ord, &cnt) in k.per_ord_count.iter().enumerate() {
                                if cnt > 0 {
                                    let term = k.terms[ord].as_str();
                                    if let Some(c) = counts_map.get_mut(term) {
                                        *c += cnt as u64;
                                    } else {
                                        counts_map.insert(Cow::Borrowed(term), cnt as u64);
                                    }
                                }
                            }
                        }
                        Column::Numeric(n) if is_bool => {
                            let zeros = n.range_count(0.0, 0.0, true, true);
                            let ones = n.range_count(1.0, 1.0, true, true);
                            if zeros + ones != n.live_count {
                                return None;
                            }
                            for (ord, &cnt) in [zeros, ones].iter().enumerate() {
                                if cnt > 0 {
                                    let term = BOOL_TERMS[ord];
                                    if let Some(c) = counts_map.get_mut(term) {
                                        *c += cnt;
                                    } else {
                                        counts_map.insert(Cow::Borrowed(term), cnt);
                                    }
                                }
                            }
                        }
                        _ => return None,
                    }
                }
                // Only touch the memtable when it actually holds buffered docs;
                // `terms_counts_columnar` fans out via rayon across all shards even
                // when empty.
                if self.idx.memtable.doc_count() > 0 {
                    let mem_columnar: Option<(std::collections::HashMap<String, u64>, u64)> =
                        if self.mem_live_gate.is_none() && !field.contains('.') {
                            self.idx.memtable.terms_counts_columnar(field)
                        } else {
                            None
                        };
                    match mem_columnar {
                        Some((counts, _missing)) => {
                            for (term, cnt) in counts {
                                if cnt > 0 {
                                    if let Some(c) = counts_map.get_mut(term.as_str()) {
                                        *c += cnt;
                                    } else {
                                        counts_map.insert(Cow::Owned(term), cnt);
                                    }
                                }
                            }
                        }
                        None => {
                            for doc in self.mem().iter() {
                                let weight = doc_count_weight(doc);
                                let vals = extract_field_values(doc, field);
                                for term in vals {
                                    if let Some(c) = counts_map.get_mut(term.as_str()) {
                                        *c += weight;
                                    } else {
                                        counts_map.insert(Cow::Owned(term), weight);
                                    }
                                }
                            }
                        }
                    }
                }
                counts_map.into_iter().collect()
            };
        candidates
            .sort_unstable_by(|a, b| cmp_by_orders(a.0.as_ref(), a.1, b.0.as_ref(), b.1, orders));
        let shard_size_param: Option<usize> = params
            .get("shard_size")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let (candidates, sum_other_doc_count) = crate::aggs::apply_terms_size_pipeline(
            candidates,
            |r| r.1,
            cap,
            shard_size_param,
            min_doc_count,
        );
        if candidates.len() > bucket_cap {
            return None;
        }

        let mut buckets: Vec<Value> = Vec::with_capacity(candidates.len());
        for (key, count) in candidates {
            let key_str = key.as_ref();
            let (typed_key, key_as_string) = typed_term_key(key_str, !is_bool);
            let mut bucket = Map::new();
            bucket.insert("key".to_string(), typed_key);
            bucket.insert(
                "__xy_terms_key__".to_string(),
                Value::String(key.into_owned()),
            );
            if let Some(kas) = key_as_string {
                bucket.insert("key_as_string".to_string(), Value::String(kas));
            }
            bucket.insert("doc_count".to_string(), json!(count));
            if !plan.pipelines.is_empty() {
                self.finish_bucket(&mut bucket, plan, &[], None);
            }
            buckets.push(Value::Object(bucket));
        }
        let buckets = apply_bucket_pipeline_ops(buckets, sub);

        Some(json!({
            "doc_count_error_upper_bound": 0,
            "sum_other_doc_count": sum_other_doc_count,
            "buckets": buckets
        }))
    }

    // ── rare_terms ───────────────────────────────────────────────────────

    /// Columnar `rare_terms`: `terms` restricted to the low-frequency tail
    /// (buckets whose GLOBAL `doc_count <= max_doc_count`, default 1).
    ///
    /// Brute (`run_rare_terms`) JSON-walks every doc to build `term → doc`
    /// indices, then keeps the rare tail — O(N) (≈1 s / 100 k docs). This arm
    /// reuses the exact per-term counting of `exec_terms`' whole-segment
    /// shortcut (segments' `per_ord_count` + the memtable columnar folder), then
    /// applies the same rare filter and the same `count asc, key asc` ordering
    /// and typed-key bucket rendering the brute path uses — so the result is
    /// byte-identical, just O(distinct terms) instead of O(N).
    ///
    /// Deliberately narrow — bails (`None` → exact brute) on anything the
    /// counting/rendering can't reproduce exactly: sub-aggs (need per-bucket
    /// docs), `include`/`exclude`/`missing`/`precision` (params_only), a
    /// non-keyword field (numeric/bool/date term-key subtleties render
    /// differently), a dotted field, or a memtable shape the columnar folder
    /// can't count (arrays / `_doc_count` weights). A top-level query filter is
    /// already gated out by `exec_agg` (rare_terms is not in its allowlist).
    fn exec_rare_terms(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if sub.is_some() {
            return None;
        }
        if !params_only(params, &["field", "max_doc_count"]) {
            return None;
        }
        // `exec_agg` only reaches this arm when there is no top-level query
        // filter (rare_terms is not in the filtered-executor allowlist), so the
        // corpus is the whole index — matching `run_rare_terms(docs=all_docs)`.
        debug_assert!(self.top_filter.is_none());
        let field = params.get("field").and_then(Value::as_str)?;
        if field.contains('.') {
            return None;
        }
        let max_doc_count = params
            .get("max_doc_count")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        // Keyword-only: a numeric/bool/date-numeric term column would render its
        // keys differently from the brute string path.
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Keyword)) | Ok(None) => {}
            _ => return None,
        }

        // [#1260] delete-blind summary — under the admission gate this
        // executor has no exact memtable arm, so it bails whole (same as its
        // array-valued-field bailout below).
        if self.mem_live_gate.is_some() {
            return None;
        }
        // Whole-corpus per-term counts (identical to `exec_terms`' `!has_row_work`
        // shortcut): segments' `per_ord_count` + the memtable columnar folder.
        let mut counts: FxHashMap<Cow<'_, str>, u64> = FxHashMap::default();
        for seg in &self.segs {
            match seg.col(field) {
                Some(Column::Keyword(k)) => {
                    if counts.is_empty() && !k.terms.is_empty() {
                        counts.reserve(k.terms.len());
                    }
                    for (ord, &cnt) in k.per_ord_count.iter().enumerate() {
                        // Skip empty-string values — `run_rare_terms` drops them
                        // (`extract_field_values` → `if v.is_empty() continue`).
                        let term = k.terms[ord].as_str();
                        if cnt > 0 && !term.is_empty() {
                            if let Some(c) = counts.get_mut(term) {
                                *c += cnt as u64;
                            } else {
                                counts.insert(Cow::Borrowed(term), cnt as u64);
                            }
                        }
                    }
                }
                None => {}        // field absent in this segment → no terms
                _ => return None, // non-keyword column for a keyword field → bail
            }
        }
        if self.idx.memtable.doc_count() > 0 {
            match self.idx.memtable.terms_counts_columnar(field) {
                Some((mem_counts, _missing)) => {
                    for (term, cnt) in mem_counts {
                        if cnt > 0 && !term.is_empty() {
                            if let Some(c) = counts.get_mut(term.as_str()) {
                                *c += cnt;
                            } else {
                                counts.insert(Cow::Owned(term), cnt);
                            }
                        }
                    }
                }
                // Array-valued field / `_doc_count` weights the columnar folder
                // can't reproduce → exact brute.
                None => return None,
            }
        }

        // Rare filter + brute ordering (`count asc, key asc`, no truncation —
        // rare_terms has no `size`), mirroring `run_rare_terms`.
        let mut entries: Vec<(Cow<'_, str>, u64)> = counts
            .into_iter()
            .filter(|(_, c)| *c <= max_doc_count)
            .collect();
        entries.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.as_ref().cmp(b.0.as_ref())));

        let buckets: Vec<Value> = entries
            .into_iter()
            .map(|(key, count)| {
                // #864: exec_rare_terms is keyword-only (guarded above), so the
                // keys are always strings.
                let (typed_key, key_as_string) = typed_term_key(key.as_ref(), true);
                let mut b = Map::new();
                b.insert("key".to_string(), typed_key);
                if let Some(kas) = key_as_string {
                    b.insert("key_as_string".to_string(), Value::String(kas));
                }
                b.insert("doc_count".to_string(), json!(count));
                Value::Object(b)
            })
            .collect();

        Some(json!({ "buckets": buckets }))
    }

    // ── significant_terms (degenerate no-query case only) ─────────────────

    /// Columnar `significant_terms` for the ONE case that is provably an empty
    /// result: no top-level query and no `background_filter`, so the foreground
    /// set equals the background set (the whole index). Every term then has
    /// `fg_freq == bg_freq`, so the JLH significance score is exactly `0.0` for
    /// all terms, and with the default `min_doc_count >= 2` (no threshold
    /// bypass) every term is dropped — brute (`run_significant_terms`) returns
    /// `{doc_count: N, bg_count: N, buckets: []}`. This arm returns the same in
    /// O(1)+segment-count instead of the O(N) double JSON walk (≈1 s / 100 k).
    ///
    /// Everything else bails to exact brute (`None`): a `background_filter`
    /// (foreground != background), `min_doc_count <= 1` (threshold bypass keeps
    /// score-0 terms in a HashMap-order-dependent, non-reproducible order),
    /// sub-aggs, or any param outside `field`/`size`/`min_doc_count`. A
    /// top-level query filter is already gated out by `exec_agg`
    /// (significant_terms is not in its allowlist), which is exactly what makes
    /// foreground == background here.
    fn exec_significant_terms(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if sub.is_some() {
            return None;
        }
        if !params_only(params, &["field", "size", "min_doc_count"]) {
            return None; // background_filter / include / exclude / … → brute
        }
        debug_assert!(self.top_filter.is_none());
        // Field must exist as a real agg field (keyword or numeric). `None`
        // (fully unmapped) still yields empty buckets in brute, but keep the arm
        // to the mapped case so `doc_count`/`bg_count` are unambiguous.
        params.get("field").and_then(Value::as_str)?;
        // Default ES `min_doc_count` is 3; only `<= 1` bypasses the score-0
        // filter (and produces non-reproducible ordering) → brute.
        let min_doc_count = params
            .get("min_doc_count")
            .and_then(Value::as_u64)
            .unwrap_or(3);
        if min_doc_count <= 1 {
            return None;
        }
        // Whole-corpus live doc count = brute's `result_docs.len()` ==
        // `all_docs.len()` (live == physical by the no-deletes gate or the
        // [#1260] admission bitmaps; `run_significant_terms` counts docs,
        // unweighted). Foreground == background ⇒ every term scores 0.0 ⇒
        // empty buckets.  Under the gate the memtable leg must come from the
        // live-filtered `mem()` view — the raw `doc_count()` still counts
        // stale pre-drain copies.
        let total: u64 = self.segs.iter().map(|s| s.docs as u64).sum::<u64>()
            + if self.mem_live_gate.is_some() {
                self.mem().len() as u64
            } else {
                self.idx.memtable.doc_count() as u64
            };
        Some(json!({
            "doc_count": total,
            "bg_count": total,
            "buckets": [],
        }))
    }

    // ── range (numeric) ──────────────────────────────────────────────────

    fn exec_range(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if !params_only(params, &["field", "ranges", "keyed"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        let ranges = params.get("ranges").and_then(Value::as_array)?;
        if ranges.is_empty() {
            return None;
        }
        // Numeric-only (string bounds switch brute into date mode).
        for r in ranges {
            let o = r.as_object()?;
            if !o.keys().all(|k| k == "from" || k == "to" || k == "key") {
                return None;
            }
            for b in ["from", "to"] {
                if let Some(v) = o.get(b) {
                    if !v.is_number() {
                        return None;
                    }
                }
            }
        }
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Numeric)) | Ok(None) => {}
            _ => return None,
        }
        if !self.mem_field_numeric_safe(field) {
            return None;
        }
        let plan = self.plan_subs(sub, false)?;

        let mut buckets: Vec<Value> = Vec::with_capacity(ranges.len());
        for range_def in ranges {
            let from: Option<f64> = range_def.get("from").and_then(Value::as_f64);
            let to: Option<f64> = range_def.get("to").and_then(Value::as_f64);
            let lo = from.unwrap_or(f64::NEG_INFINITY);
            let hi = to.unwrap_or(f64::INFINITY);
            // match: n >= from && n < to  (to == +inf → inclusive is moot)
            let hi_incl = to.is_none();

            let mut count: u64 = 0;
            let mut accs: Vec<MetricAcc> = vec![MetricAcc::default(); plan.metrics.len()];
            for si in 0..self.segs.len() {
                let seg = &self.segs[si];
                let Some(Column::Numeric(n)) = seg.col(field) else {
                    continue;
                };
                if plan.metrics.is_empty() {
                    count += n.range_count(lo, hi, true, hi_incl);
                } else {
                    let rows = n.range_doc_ids(lo, hi, true, hi_incl);
                    count += rows.len() as u64;
                    let mut wrapped: Vec<Vec<MetricAcc>> =
                        accs.iter().map(|_| vec![MetricAcc::default()]).collect();
                    let mut tops: Vec<Vec<(f64, u64, DocRef)>> = vec![Vec::new()];
                    // Dense membership bitmap — the fused row pass probes
                    // every row of the segment, so a HashSet here costs a
                    // SipHash per row per range (~50 ms/M rows); a Vec<bool>
                    // probe is ~1 ns.
                    let mut in_range: Vec<bool> = vec![false; seg.docs as usize];
                    for r in rows {
                        if let Some(slot) = in_range.get_mut(r as usize) {
                            *slot = true;
                        }
                    }
                    let mut slot = |row: u32| -> Option<usize> {
                        if in_range.get(row as usize).copied().unwrap_or(false) {
                            Some(0)
                        } else {
                            None
                        }
                    };
                    let mut ms = false;
                    self.fused_seg_pass(si, &mut slot, 1, &plan, &mut wrapped, &mut tops, &mut ms)?;
                    for (mi, w) in wrapped.iter().enumerate() {
                        merge_acc(&mut accs[mi], &w[0]);
                    }
                }
            }
            for doc in self.mem().iter() {
                let Some(v) = extract_numeric(doc, field) else {
                    continue;
                };
                let matches = match (from, to) {
                    (Some(f), Some(t)) => v >= f && v < t,
                    (Some(f), None) => v >= f,
                    (None, Some(t)) => v < t,
                    (None, None) => true,
                };
                if !matches {
                    continue;
                }
                count += 1;
                for (mi, spec) in plan.metrics.iter().enumerate() {
                    Self::fold_mem_metric(doc, spec, &mut accs[mi]);
                }
            }

            let key = range_def
                .get("key")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| match (from, to) {
                    (Some(f), Some(t)) => {
                        format!("{}-{}", format_range_val(f), format_range_val(t))
                    }
                    (Some(f), None) => format!("{}-*", format_range_val(f)),
                    (None, Some(t)) => format!("*-{}", format_range_val(t)),
                    (None, None) => "*-*".to_string(),
                });
            let mut bucket = Map::new();
            bucket.insert("key".to_string(), json!(key));
            bucket.insert("doc_count".to_string(), json!(count));
            if let Some(f) = from {
                bucket.insert("from".to_string(), json!(f));
            }
            if let Some(t) = to {
                bucket.insert("to".to_string(), json!(t));
            }
            self.finish_bucket(&mut bucket, &plan, &accs, None);
            buckets.push(Value::Object(bucket));
        }
        let buckets = apply_bucket_pipeline_ops(buckets, sub);

        let keyed = params
            .get("keyed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if keyed {
            let mut keyed_map = Map::new();
            for mut b in buckets {
                let k = b
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(obj) = b.as_object_mut() {
                    obj.remove("key");
                }
                keyed_map.insert(k, b);
            }
            return Some(json!({ "buckets": Value::Object(keyed_map) }));
        }
        Some(json!({ "buckets": buckets }))
    }

    // ── date_range ───────────────────────────────────────────────────────

    fn exec_date_range(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if sub.is_some() {
            return None;
        }
        if !params_only(params, &["field", "ranges", "keyed"]) {
            return None;
        }
        let field = params
            .get("field")
            .and_then(Value::as_str)
            .unwrap_or("@timestamp");
        let ranges = params.get("ranges").and_then(Value::as_array)?;
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Keyword)) | Ok(None) => {}
            _ => return None, // numeric-date columns: brute parse semantics differ; bail
        }

        // Fractional-precision detection — mirror run_date_range.
        let nanos_digits: usize = ranges
            .iter()
            .flat_map(|r| {
                let f = r
                    .get("from")
                    .and_then(Value::as_str)
                    .map(detect_fractional_digits)
                    .unwrap_or(0);
                let t = r
                    .get("to")
                    .and_then(Value::as_str)
                    .map(detect_fractional_digits)
                    .unwrap_or(0);
                [f, t]
            })
            .max()
            .unwrap_or(3);
        let nanos_digits = if nanos_digits >= 9 { 9 } else { 3 };
        let render = |ms: i64| -> String { render_iso_date(ms, nanos_digits, None) };

        // Parallel pre-warm of the per-segment date-ordinal cache only when
        // >= 2 cacheable keyword segments are cold misses.
        {
            let mut cold: Vec<usize> = Vec::new();
            for (si, seg) in self.segs.iter().enumerate() {
                if seg.row_map.is_none()
                    && matches!(seg.col(field), Some(Column::Keyword(_)))
                    && !self
                        .idx
                        .fast_date_sorted_cache
                        .contains_key(&(seg.id.to_string(), field.to_string()))
                {
                    cold.push(si);
                }
            }
            if cold.len() >= 2 {
                use rayon::prelude::*;
                cold.par_iter().for_each(|&si| {
                    let _ = self.date_sorted_prefix(&self.segs[si], field);
                });
            }
        }
        // Per-segment sorted (ms, prefix-count) arrays (cached on the Index):
        // each range is answered with two binary searches instead of a walk
        // over every distinct term ordinal (~O(distinct timestamps) per
        // range pre-fix, which dominated on ms-resolution @timestamp data).
        let mut sorted_per_seg: Vec<Option<std::sync::Arc<(Vec<i64>, Vec<u64>)>>> = Vec::new();
        for s in &self.segs {
            match s.col(field) {
                Some(Column::Keyword(_)) => {
                    sorted_per_seg.push(Some(self.date_sorted_prefix(s, field)?));
                }
                _ => sorted_per_seg.push(None),
            }
        }

        let keyed = params
            .get("keyed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut keyed_map = Map::new();
        let mut buckets: Vec<Value> = Vec::new();
        for range_def in ranges {
            let o = range_def.as_object()?;
            if !o.keys().all(|k| k == "from" || k == "to" || k == "key") {
                return None;
            }
            let from_ms = range_def.get("from").and_then(parse_date_ms);
            let to_ms = range_def.get("to").and_then(parse_date_ms);
            // Unparseable explicit bound → brute would fall to format-aware
            // parsing; bail to stay exact.
            if range_def.get("from").is_some() && from_ms.is_none() {
                return None;
            }
            if range_def.get("to").is_some() && to_ms.is_none() {
                return None;
            }
            let from_str_in = range_def.get("from").and_then(Value::as_str);
            let to_str_in = range_def.get("to").and_then(Value::as_str);

            let mut count: u64 = 0;
            for (si, s) in self.segs.iter().enumerate() {
                let Some(Column::Keyword(_)) = s.col(field) else {
                    continue;
                };
                let sp = sorted_per_seg[si].as_ref()?;
                let (ms_v, prefix) = (&sp.0, &sp.1);
                // Semantics identical to the old per-ord walk: from is
                // inclusive (ms >= from), to is exclusive (ms < to);
                // unparseable terms are excluded at build time.
                let lo = match from_ms {
                    Some(f) => ms_v.partition_point(|&m| m < f),
                    None => 0,
                };
                let hi = match to_ms {
                    Some(t) => ms_v.partition_point(|&m| m < t),
                    None => ms_v.len(),
                };
                if hi > lo {
                    count += prefix[hi] - prefix[lo];
                }
            }
            for doc in self.mem().iter() {
                let v = doc.get(field);
                let Some(ms) = v.and_then(parse_date_ms) else {
                    continue;
                };
                let pass_from = from_ms.map(|f| ms >= f).unwrap_or(true);
                let pass_to = to_ms.map(|t| ms < t).unwrap_or(true);
                if pass_from && pass_to {
                    count += doc_count_weight(doc);
                }
            }

            let from_key = match (from_ms, from_str_in) {
                (Some(ms), _) => render(ms),
                (None, Some(s)) => s.to_string(),
                _ => "*".to_string(),
            };
            let to_key = match (to_ms, to_str_in) {
                (Some(ms), _) => render(ms),
                (None, Some(s)) => s.to_string(),
                _ => "*".to_string(),
            };
            let default_key = format!("{}-{}", from_key, to_key);
            let key = range_def
                .get("key")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or(default_key);

            let mut bucket = Map::new();
            if !keyed {
                bucket.insert("key".to_string(), json!(key));
            }
            if let Some(ms) = from_ms {
                bucket.insert("from".to_string(), json!(ms));
                bucket.insert("from_as_string".to_string(), json!(render(ms)));
            }
            if let Some(ms) = to_ms {
                bucket.insert("to".to_string(), json!(ms));
                bucket.insert("to_as_string".to_string(), json!(render(ms)));
            }
            bucket.insert("doc_count".to_string(), json!(count));
            if keyed {
                keyed_map.insert(key, Value::Object(bucket));
            } else {
                buckets.push(Value::Object(bucket));
            }
        }
        if keyed {
            Some(json!({ "buckets": Value::Object(keyed_map) }))
        } else {
            Some(json!({ "buckets": buckets }))
        }
    }

    /// Cached ord → epoch-ms mapping for a keyword date column.
    /// `i64::MIN` marks unparseable terms.
    fn date_ord_index(&self, seg: &SegEntry<'_>, field: &str) -> Option<std::sync::Arc<Vec<i64>>> {
        let key = (seg.id.to_string(), field.to_string());
        let cacheable = seg.row_map.is_none();
        if cacheable {
            if let Some(v) = self.idx.fast_date_cache.get(&key) {
                return Some(std::sync::Arc::clone(v.value()));
            }
        }
        let Some(Column::Keyword(k)) = seg.col(field) else {
            return None;
        };
        let mut ord_ms: Vec<i64> = Vec::with_capacity(k.terms.len());
        for t in &k.terms {
            ord_ms.push(parse_date_ms(&Value::String(t.clone())).unwrap_or(i64::MIN));
        }
        let arc = std::sync::Arc::new(ord_ms);
        if cacheable {
            self.idx
                .fast_date_cache
                .insert(key, std::sync::Arc::clone(&arc));
        }
        Some(arc)
    }

    /// Cached sorted parsed dates + prefix doc counts for a keyword date
    /// column: `ms[i]` ascending, `prefix[i+1] - prefix[lo]` = number of
    /// docs whose parsed date falls in `ms[lo..=i]`.  Unparseable terms
    /// (i64::MIN) and zero-count ordinals are excluded — matching the
    /// brute/date_range walk exactly.
    fn date_sorted_prefix(
        &self,
        seg: &SegEntry<'_>,
        field: &str,
    ) -> Option<std::sync::Arc<(Vec<i64>, Vec<u64>)>> {
        let key = (seg.id.to_string(), field.to_string());
        let cacheable = seg.row_map.is_none();
        if cacheable {
            if let Some(v) = self.idx.fast_date_sorted_cache.get(&key) {
                return Some(std::sync::Arc::clone(v.value()));
            }
        }
        let Some(Column::Keyword(k)) = seg.col(field) else {
            return None;
        };
        let ord_ms = self.date_ord_index(seg, field)?;
        let mut pairs: Vec<(i64, u64)> = Vec::with_capacity(ord_ms.len());
        for (ord, &ms) in ord_ms.iter().enumerate() {
            let cnt = k.per_ord_count.get(ord).copied().unwrap_or(0) as u64;
            if ms == i64::MIN || cnt == 0 {
                continue;
            }
            pairs.push((ms, cnt));
        }
        pairs.sort_unstable_by_key(|p| p.0);
        let mut ms_v: Vec<i64> = Vec::with_capacity(pairs.len());
        let mut prefix: Vec<u64> = Vec::with_capacity(pairs.len() + 1);
        prefix.push(0);
        let mut acc = 0u64;
        for (ms, c) in pairs {
            ms_v.push(ms);
            acc += c;
            prefix.push(acc);
        }
        let arc = std::sync::Arc::new((ms_v, prefix));
        if cacheable {
            self.idx
                .fast_date_sorted_cache
                .insert(key, std::sync::Arc::clone(&arc));
        }
        Some(arc)
    }

    // ── filter / filters / adjacency_matrix ─────────────────────────────

    fn exec_filter(&self, filter_query: &Value, sub: Option<&Value>) -> Option<Value> {
        let plan = self.plan_subs(sub, false)?;
        let pred = compile_pred(filter_query)?;
        self.check_pred_kinds(&pred)?;

        let mut count: u64 = 0;
        let mut accs: Vec<MetricAcc> = vec![MetricAcc::default(); plan.metrics.len()];
        for si in 0..self.segs.len() {
            let seg = &self.segs[si];
            let sp = resolve_pred(&seg.cols, &pred, &self.segs, self.mapped_fields)?;
            if plan.metrics.is_empty() {
                count += seg_pred_count(&sp, seg.docs);
            } else {
                let mut wrapped: Vec<Vec<MetricAcc>> =
                    accs.iter().map(|_| vec![MetricAcc::default()]).collect();
                let mut tops: Vec<Vec<(f64, u64, DocRef)>> = vec![Vec::new()];
                let mut slot = |row: u32| -> Option<usize> {
                    if seg_pred_matches(&sp, row) {
                        count += 1;
                        Some(0)
                    } else {
                        None
                    }
                };
                let mut ms = false;
                self.fused_seg_pass(si, &mut slot, 1, &plan, &mut wrapped, &mut tops, &mut ms)?;
                for (mi, w) in wrapped.iter().enumerate() {
                    merge_acc(&mut accs[mi], &w[0]);
                }
            }
        }
        for doc in self.mem().iter() {
            if doc_matches_filter(doc, filter_query) {
                count += doc_count_weight(doc);
                for (mi, spec) in plan.metrics.iter().enumerate() {
                    Self::fold_mem_metric(doc, spec, &mut accs[mi]);
                }
            }
        }
        let mut bucket = Map::new();
        bucket.insert("doc_count".to_string(), json!(count));
        self.finish_bucket(&mut bucket, &plan, &accs, None);
        Some(Value::Object(bucket))
    }

    fn exec_filters(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if !params_only(params, &["filters", "keyed"]) {
            return None;
        }
        let plan = self.plan_subs(sub, false)?;
        let filters_val = params.get("filters")?;
        let keyed_override = params.get("keyed").and_then(Value::as_bool);

        // Normalise to (Option<name>, query) preserving order.
        let entries: Vec<(Option<String>, &Value)> = match filters_val {
            Value::Object(map) => map.iter().map(|(k, v)| (Some(k.clone()), v)).collect(),
            Value::Array(arr) => arr.iter().map(|v| (None, v)).collect(),
            _ => return None,
        };
        let named = matches!(filters_val, Value::Object(_));
        let keyed = if named {
            keyed_override.unwrap_or(true)
        } else {
            false
        };

        let mut rendered: Vec<(Option<String>, Value)> = Vec::with_capacity(entries.len());
        for (name, q) in &entries {
            let one = self.filter_bucket_body(q, &plan)?;
            rendered.push((name.clone(), one));
        }

        if named && keyed {
            let mut buckets = Map::new();
            for (name, b) in rendered {
                buckets.insert(name.unwrap_or_default(), b);
            }
            Some(json!({ "buckets": buckets }))
        } else if named {
            let mut buckets: Vec<Value> = Vec::new();
            for (name, mut b) in rendered {
                if let Some(o) = b.as_object_mut() {
                    o.insert("key".to_string(), Value::String(name.unwrap_or_default()));
                }
                buckets.push(b);
            }
            Some(json!({ "buckets": buckets }))
        } else {
            let buckets: Vec<Value> = rendered.into_iter().map(|(_, b)| b).collect();
            Some(json!({ "buckets": buckets }))
        }
    }

    /// A single filters-agg bucket body: `{doc_count, <subs>}`.
    fn filter_bucket_body(&self, filter_query: &Value, plan: &SubPlan) -> Option<Value> {
        let pred = compile_pred(filter_query)?;
        self.check_pred_kinds(&pred)?;
        let mut count: u64 = 0;
        let mut accs: Vec<MetricAcc> = vec![MetricAcc::default(); plan.metrics.len()];
        for si in 0..self.segs.len() {
            let seg = &self.segs[si];
            let sp = resolve_pred(&seg.cols, &pred, &self.segs, self.mapped_fields)?;
            if plan.metrics.is_empty() {
                count += seg_pred_count(&sp, seg.docs);
            } else {
                let mut wrapped: Vec<Vec<MetricAcc>> =
                    accs.iter().map(|_| vec![MetricAcc::default()]).collect();
                let mut tops: Vec<Vec<(f64, u64, DocRef)>> = vec![Vec::new()];
                let mut slot = |row: u32| -> Option<usize> {
                    if seg_pred_matches(&sp, row) {
                        count += 1;
                        Some(0)
                    } else {
                        None
                    }
                };
                let mut ms = false;
                self.fused_seg_pass(si, &mut slot, 1, plan, &mut wrapped, &mut tops, &mut ms)?;
                for (mi, w) in wrapped.iter().enumerate() {
                    merge_acc(&mut accs[mi], &w[0]);
                }
            }
        }
        for doc in self.mem().iter() {
            if doc_matches_filter(doc, filter_query) {
                count += doc_count_weight(doc);
                for (mi, spec) in plan.metrics.iter().enumerate() {
                    Self::fold_mem_metric(doc, spec, &mut accs[mi]);
                }
            }
        }
        let mut bucket = Map::new();
        bucket.insert("doc_count".to_string(), json!(count));
        self.finish_bucket(&mut bucket, plan, &accs, None);
        Some(Value::Object(bucket))
    }

    fn exec_adjacency_matrix(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if sub.is_some() {
            return None;
        }
        if !params_only(params, &["filters"]) {
            return None;
        }
        let filters_map = params.get("filters").and_then(Value::as_object)?;
        let names: Vec<&String> = filters_map.keys().collect();
        let preds: Vec<Pred> = filters_map
            .values()
            .map(compile_pred)
            .collect::<Option<Vec<_>>>()?;
        for p in &preds {
            self.check_pred_kinds(p)?;
        }
        let n = preds.len();
        if n == 0 {
            return Some(json!({ "buckets": [] }));
        }
        if n > 32 {
            return None;
        }
        let mut singles: Vec<u64> = vec![0; n];
        let mut pairs: Vec<u64> = vec![0; n * n];
        for seg in &self.segs {
            let sps: Vec<SegPred<'_>> = preds
                .iter()
                .map(|p| resolve_pred(&seg.cols, p, &self.segs, self.mapped_fields))
                .collect::<Option<Vec<_>>>()?;
            for row in 0..seg.docs {
                let mut mask: u32 = 0;
                for (i, sp) in sps.iter().enumerate() {
                    if seg_pred_matches(sp, row) {
                        mask |= 1 << i;
                    }
                }
                if mask == 0 {
                    continue;
                }
                let mut m = mask;
                while m != 0 {
                    let i = m.trailing_zeros() as usize;
                    m &= m - 1;
                    singles[i] += 1;
                    let mut m2 = mask & !((1u32 << (i + 1)) - 1);
                    while m2 != 0 {
                        let j = m2.trailing_zeros() as usize;
                        m2 &= m2 - 1;
                        pairs[i * n + j] += 1;
                    }
                }
            }
        }
        for doc in self.mem().iter() {
            let matches: Vec<bool> = filters_map
                .values()
                .map(|q| doc_matches_filter(doc, q))
                .collect();
            for i in 0..n {
                if matches[i] {
                    singles[i] += 1;
                    for j in (i + 1)..n {
                        if matches[j] {
                            pairs[i * n + j] += 1;
                        }
                    }
                }
            }
        }
        let mut buckets: Vec<Value> = Vec::new();
        for i in 0..n {
            if singles[i] > 0 {
                buckets.push(json!({ "key": names[i], "doc_count": singles[i] }));
            }
        }
        for i in 0..n {
            for j in (i + 1)..n {
                if pairs[i * n + j] > 0 {
                    buckets.push(json!({
                        "key": format!("{}&{}", names[i], names[j]),
                        "doc_count": pairs[i * n + j]
                    }));
                }
            }
        }
        buckets.sort_by(|a, b| {
            let ka = a.get("key").and_then(Value::as_str).unwrap_or("");
            let kb = b.get("key").and_then(Value::as_str).unwrap_or("");
            ka.cmp(kb)
        });
        Some(json!({ "buckets": buckets }))
    }

    fn check_pred_kinds(&self, pred: &Pred) -> Option<()> {
        match pred {
            Pred::MatchAll | Pred::MatchNone => Some(()),
            Pred::TermKw { field, .. } | Pred::TermsKw { field, .. } => {
                match self.seg_field_kind(field) {
                    Ok(Some(ColKind::Keyword)) | Ok(None) => Some(()),
                    _ => None,
                }
            }
            Pred::RangeNum { field, .. } => match self.seg_field_kind(field) {
                Ok(Some(ColKind::Numeric)) | Ok(None) => Some(()),
                _ => None,
            },
            // Lexicographic range — keyword-backed columns only (this is the
            // shape a `date` field takes; see `Pred::RangeKw`).
            Pred::RangeKw { field, .. } => match self.seg_field_kind(field) {
                Ok(Some(ColKind::Keyword)) | Ok(None) => Some(()),
                _ => None,
            },
            // Keyword, numeric, and presence columns can answer "row is non-null".
            Pred::Exists { field } => match self.seg_field_kind(field) {
                Ok(Some(ColKind::Keyword))
                | Ok(Some(ColKind::Numeric))
                | Ok(Some(ColKind::Presence))
                | Ok(None) => Some(()),
                _ => None,
            },
            Pred::And(subs) => {
                for s in subs {
                    self.check_pred_kinds(s)?;
                }
                Some(())
            }
        }
    }

    // ── composite ────────────────────────────────────────────────────────

    fn exec_composite(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if sub.is_some() {
            return None;
        }
        // `__xy_field_types__` is the HTTP layer's mapping-type sentinel
        // (item 7 key typing) — metadata, not a user param.
        if !params_only(params, &["sources", "size", "__xy_field_types__"]) {
            return None;
        }
        let sources = params.get("sources").and_then(Value::as_array)?;
        let size = params.get("size").and_then(Value::as_u64).unwrap_or(10) as usize;
        let field_types = params.get("__xy_field_types__").and_then(Value::as_object);

        // All sources must be plain `terms` over keyword columns.
        let mut src_names: Vec<String> = Vec::new();
        let mut src_fields: Vec<String> = Vec::new();
        for src in sources {
            let src_obj = src.as_object()?;
            if src_obj.len() != 1 {
                return None;
            }
            let (name, spec) = src_obj.iter().next()?;
            let spec_obj = spec.as_object()?;
            if spec_obj.len() != 1 {
                return None;
            }
            let (t, tp) = spec_obj.iter().next()?;
            if t != "terms" || !params_only(tp, &["field"]) {
                return None;
            }
            let field = tp.get("field").and_then(Value::as_str)?;
            match self.seg_field_kind(field) {
                Ok(Some(ColKind::Keyword)) | Ok(None) => {}
                _ => return None,
            }
            src_names.push(name.clone());
            src_fields.push(field.to_string());
        }
        if src_names.is_empty() {
            return Some(json!({ "buckets": [] }));
        }
        // Mapping-driven key kinds, identical to run_composite's — keeps
        // this arm byte-identical to brute for sorting AND key typing.
        let kinds: Vec<crate::aggs::CompositeKeyKind> = src_fields
            .iter()
            .map(|f| {
                crate::aggs::composite_kind_of(
                    field_types.and_then(|m| m.get(f)).and_then(Value::as_str),
                )
            })
            .collect();

        let mut counts: HashMap<Vec<String>, u64> = HashMap::new();
        for seg in &self.segs {
            let cols: Vec<&KeywordColumn> = match src_fields
                .iter()
                .map(|f| match seg.col(f) {
                    Some(Column::Keyword(k)) => Some(k),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
            {
                Some(c) => c,
                None => continue, // some source field absent → no docs from this segment
            };
            // Dense lane: when the ord cross-product is small, count into a
            // flat array indexed by the combined ordinal — no per-row Vec
            // allocation, no hashing.  Row loop is then just c column loads
            // and one add per doc.
            const DENSE_CAP: usize = 1 << 16;
            let dims: Vec<usize> = cols.iter().map(|k| k.terms.len().max(1)).collect();
            let mut dense_total: usize = 1;
            let mut dense_ok = true;
            for &d in &dims {
                match dense_total.checked_mul(d) {
                    Some(t) if t <= DENSE_CAP => dense_total = t,
                    _ => {
                        dense_ok = false;
                        break;
                    }
                }
            }
            if dense_ok {
                let mut dense: Vec<u64> = vec![0; dense_total];
                let no_nulls = cols.iter().all(|k| k.null_bitmap.is_empty())
                    && cols.iter().all(|k| k.ords.len() >= seg.docs as usize);
                if no_nulls {
                    if cols.len() == 2 {
                        // Hot shape (two keyword sources): tight two-slice walk.
                        let a = &cols[0].ords;
                        let b = &cols[1].ords;
                        let n1 = dims[1];
                        for row in 0..seg.docs as usize {
                            dense[a[row] as usize * n1 + b[row] as usize] += 1;
                        }
                    } else {
                        for row in 0..seg.docs as usize {
                            let mut idx = 0usize;
                            for (ci, k) in cols.iter().enumerate() {
                                idx = idx * dims[ci] + k.ords[row] as usize;
                            }
                            dense[idx] += 1;
                        }
                    }
                } else {
                    'dense_rows: for row in 0..seg.docs {
                        let mut idx = 0usize;
                        for (ci, k) in cols.iter().enumerate() {
                            match k.ord_for(row) {
                                Some(o) => idx = idx * dims[ci] + o as usize,
                                None => continue 'dense_rows,
                            }
                        }
                        dense[idx] += 1;
                    }
                }
                for (idx, &c) in dense.iter().enumerate() {
                    if c == 0 {
                        continue;
                    }
                    let mut rem = idx;
                    let mut key: Vec<String> = vec![String::new(); cols.len()];
                    for i in (0..cols.len()).rev() {
                        let o = rem % dims[i];
                        rem /= dims[i];
                        key[i] = cols[i].terms[o].clone();
                    }
                    *counts.entry(key).or_insert(0) += c;
                }
                continue;
            }
            let mut local: HashMap<Vec<u32>, u64> = HashMap::new();
            'rows: for row in 0..seg.docs {
                let mut key: Vec<u32> = Vec::with_capacity(cols.len());
                for k in &cols {
                    match k.ord_for(row) {
                        Some(o) => key.push(o),
                        None => continue 'rows,
                    }
                }
                *local.entry(key).or_insert(0) += 1;
            }
            for (ords, c) in local {
                let key: Vec<String> = ords
                    .iter()
                    .zip(cols.iter())
                    .map(|(o, k)| k.terms[*o as usize].clone())
                    .collect();
                *counts.entry(key).or_insert(0) += c;
            }
        }
        for doc in self.mem().iter() {
            let weight = doc_count_weight(doc);
            // Cross-product across multi-valued fields — brute semantics.
            let mut keys: Vec<Vec<String>> = vec![vec![]];
            let mut dead = false;
            for f in &src_fields {
                let vals = extract_field_values(doc, f);
                if vals.is_empty() {
                    dead = true;
                    break;
                }
                let mut next: Vec<Vec<String>> = Vec::new();
                for k in &keys {
                    for v in &vals {
                        let mut nk = k.clone();
                        nk.push(v.clone());
                        next.push(nk);
                    }
                }
                keys = next;
            }
            if dead {
                continue;
            }
            for k in keys {
                *counts.entry(k).or_insert(0) += weight;
            }
        }

        let mut sorted_keys: Vec<Vec<String>> = counts.keys().cloned().collect();
        sorted_keys.sort_by(|a, b| composite_cmp(a, b, &kinds));
        sorted_keys.truncate(size);

        let result_buckets: Vec<Value> = sorted_keys
            .iter()
            .map(|key| {
                let mut key_obj = Map::new();
                for (i, name) in src_names.iter().enumerate() {
                    let val = key.get(i).cloned().unwrap_or_default();
                    let kind = kinds
                        .get(i)
                        .copied()
                        .unwrap_or(crate::aggs::CompositeKeyKind::Heuristic);
                    key_obj.insert(
                        name.clone(),
                        crate::aggs::composite_typed_key_value(kind, &val),
                    );
                }
                json!({ "key": Value::Object(key_obj), "doc_count": counts[key] })
            })
            .collect();

        let after_key = result_buckets
            .last()
            .and_then(|b| b.get("key").cloned())
            .unwrap_or(Value::Null);
        // ES serializes `after_key` BEFORE `buckets`; with preserve_order
        // enabled the insertion order here is the response byte order.
        let mut obj = serde_json::Map::new();
        if !after_key.is_null() {
            obj.insert("after_key".into(), after_key);
        }
        obj.insert("buckets".into(), Value::Array(result_buckets));
        Some(Value::Object(obj))
    }

    // ── sampler / random_sampler ─────────────────────────────────────────

    fn exec_sampler(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if !params_only(
            params,
            &["shard_size", "probability", "seed", "max_docs_per_value"],
        ) {
            return None;
        }
        if let Some(s) = sub {
            if sub_tree_needs_background(s) {
                return None;
            }
        }
        let shard_size = params
            .get("shard_size")
            .and_then(Value::as_u64)
            .unwrap_or(200) as usize;
        if shard_size > 10_000 {
            return None; // keep the materialisation bounded
        }
        // Sample = first `shard_size` docs in brute corpus order
        // (memtable docs, then segments in snapshot order).  With
        // match_all every doc scores equal, so the brute sampler's
        // stable score sort preserves exactly this prefix.
        let mut sample: Vec<Value> = Vec::with_capacity(shard_size);
        for d in self.mem().iter() {
            if sample.len() >= shard_size {
                break;
            }
            sample.push(d.clone());
        }
        let mut si = 0usize;
        while sample.len() < shard_size && si < self.segs.len() {
            let take = (shard_size - sample.len()).min(self.segs[si].docs as usize);
            for row in 0..take {
                sample.push(self.fetch_seg_doc(si, row as u32)?);
            }
            si += 1;
        }
        // Brute enriches the first `materialisation_limit` (256) corpus docs
        // with `_score: 1.0` (the match_all hit window).  Mirror it so
        // score-sensitive sub-aggs (top_hits default sort) behave the same.
        for d in sample.iter_mut().take(256) {
            if let Some(o) = d.as_object_mut() {
                o.insert("_score".to_string(), json!(1.0));
            }
        }
        Some(run_sampler(params, sub, &sample, &sample))
    }

    // ── variable_width_histogram ─────────────────────────────────────────

    fn exec_vwh(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if sub.is_some() {
            return None;
        }
        if !params_only(params, &["field", "buckets"]) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        let num_buckets = params.get("buckets").and_then(Value::as_u64).unwrap_or(10) as usize;
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Numeric)) | Ok(None) => {}
            _ => return None,
        }
        if !self.mem_field_numeric_safe(field) {
            return None;
        }

        // Distinct (value → weight) across all sources, ascending by value.
        // Each segment's `n.sorted` is already value-ascending, so collapse
        // each into a distinct-run list and k-way merge — no HashMap (a 1M-row
        // corpus paid ~300 ms of SipHash there), no global re-sort.
        let mut runs: Vec<Vec<(f64, u64)>> = Vec::with_capacity(self.segs.len() + 1);
        for seg in &self.segs {
            let Some(Column::Numeric(n)) = seg.col(field) else {
                continue;
            };
            let mut run: Vec<(f64, u64)> = Vec::new();
            let mut i = 0usize;
            while i < n.sorted.len() {
                let bits = n.sorted[i].0;
                let mut j = i + 1;
                while j < n.sorted.len() && n.sorted[j].0 == bits {
                    j += 1;
                }
                run.push((f64::from_bits(bits as u64), (j - i) as u64));
                i = j;
            }
            if !run.is_empty() {
                runs.push(run);
            }
        }
        if !self.mem().is_empty() {
            let mut mem_vals: Vec<f64> = self
                .mem()
                .iter()
                .filter_map(|doc| extract_numeric(doc, field))
                .collect();
            mem_vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut run: Vec<(f64, u64)> = Vec::new();
            for v in mem_vals {
                match run.last_mut() {
                    Some((lv, w)) if *lv == v => *w += 1,
                    _ => run.push((v, 1)),
                }
            }
            if !run.is_empty() {
                runs.push(run);
            }
        }
        let vals = merge_weighted_runs(runs);
        if vals.is_empty() {
            return Some(json!({ "buckets": [] }));
        }

        // Bound the exact agglomerative clustering working set.  The
        // heap-merge in `vwh_cluster` does (distinct − buckets) merges — on a
        // ~500 k-distinct float column that's hundreds of ms.  ES's own VWH
        // is approximate (it never keeps more than shard_size ≈ buckets×50
        // clusters while collecting), so pre-coarsening the sorted distinct
        // list into equal-weight groups before the exact pass matches ES's
        // accuracy class while keeping the whole agg in the ~10 ms range.
        // Below the cap the behaviour is byte-identical to before.
        const VWH_COARSE_CAP: usize = 5_000;
        let vals = if vals.len() > VWH_COARSE_CAP.max(num_buckets * 50) {
            coarsen_weighted(&vals, VWH_COARSE_CAP.max(num_buckets * 50))
        } else {
            vals
        };

        let buckets = vwh_cluster(&vals, num_buckets);
        let result_buckets: Vec<Value> = buckets
            .iter()
            .map(|b| {
                json!({
                    "min": b.min, "key": b.sum / b.count as f64, "max": b.max,
                    "doc_count": b.count
                })
            })
            .collect();
        Some(json!({ "buckets": result_buckets }))
    }

    // ── date_histogram ───────────────────────────────────────────────────

    fn exec_date_histogram(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if !params_only(
            params,
            &[
                "field",
                "calendar_interval",
                "fixed_interval",
                "interval",
                "format",
                "keyed",
                "min_doc_count",
                "offset",
            ],
        ) {
            return None;
        }
        let field = params.get("field").and_then(Value::as_str)?;
        match self.seg_field_kind(field) {
            // Keyword = date-as-ISO-string column (parsed via `date_ord_index`).
            // Numeric = epoch-millis column (`date`/`long` doc-values) — the
            // common case, bucketed directly below with no chrono parse. Before
            // this, a Numeric date field fell through to the O(N) brute path
            // (`run_aggs_with_all`), ~1 s / 200k docs.
            Ok(Some(ColKind::Keyword)) | Ok(Some(ColKind::Numeric)) | Ok(None) => {}
            _ => return None,
        }
        let from_fixed = params
            .get("fixed_interval")
            .and_then(Value::as_str)
            .is_some();
        let interval_str = params
            .get("fixed_interval")
            .or_else(|| params.get("calendar_interval"))
            .or_else(|| params.get("interval"))
            .and_then(Value::as_str)
            .unwrap_or("1d");
        // A fixed interval using a calendar-only unit is rejected by the
        // brute path (#3344); bail here so the request falls through to
        // it and surfaces the error instead of silently bucketing.
        if from_fixed && fixed_interval_is_calendar_only(interval_str) {
            return None;
        }
        let interval_ms = interval_to_ms(interval_str)?;
        let use_calendar = !from_fixed && is_calendar_interval(interval_str);
        // Fixed-interval grid `offset` (e.g. "+3600000ms" from the
        // auto_date_histogram anchoring, or a user "+30m"): shift the grid by
        // `offset_ms`, exactly the brute `to_local`/`to_utc` pair.  Calendar
        // intervals with an offset keep going through the brute path.
        let offset_ms = params
            .get("offset")
            .and_then(Value::as_str)
            .and_then(parse_offset_ms)
            .unwrap_or(0);
        if offset_ms != 0 && use_calendar {
            return None;
        }
        let bucket_of = |ms: i64| -> i64 {
            if use_calendar {
                calendar_bucket_key(ms, interval_str)
            } else {
                (ms - offset_ms).div_euclid(interval_ms) * interval_ms + offset_ms
            }
        };
        let next_bucket = |key: i64| -> i64 {
            let next = if use_calendar {
                next_calendar_bucket(key, interval_str)
            } else {
                key + interval_ms
            };
            if next <= key {
                key + interval_ms
            } else {
                next
            }
        };

        // Parallel pre-warm of the per-segment date-ordinal cache only when
        // >= 2 cacheable keyword segments are cold misses.
        {
            let mut cold: Vec<usize> = Vec::new();
            for (si, seg) in self.segs.iter().enumerate() {
                if seg.row_map.is_none()
                    && matches!(seg.col(field), Some(Column::Keyword(_)))
                    && !self
                        .idx
                        .fast_date_cache
                        .contains_key(&(seg.id.to_string(), field.to_string()))
                {
                    cold.push(si);
                }
            }
            if cold.len() >= 2 {
                use rayon::prelude::*;
                cold.par_iter().for_each(|&si| {
                    let _ = self.date_ord_index(&self.segs[si], field);
                });
            }
        }
        let plan = self.plan_subs(sub, false)?;
        let has_row_work = !plan.metrics.is_empty();

        // Global bucket table.
        let mut bucket_ids: FxHashMap<i64, usize> = FxHashMap::default();
        let mut bucket_keys: Vec<i64> = Vec::new();
        let mut counts: Vec<u64> = Vec::new();
        let mut accs: Vec<Vec<MetricAcc>> = plan.metrics.iter().map(|_| Vec::new()).collect();
        let ensure_bucket = |key: i64,
                             bucket_ids: &mut FxHashMap<i64, usize>,
                             bucket_keys: &mut Vec<i64>,
                             counts: &mut Vec<u64>,
                             accs: &mut Vec<Vec<MetricAcc>>|
         -> usize {
            *bucket_ids.entry(key).or_insert_with(|| {
                bucket_keys.push(key);
                counts.push(0);
                for a in accs.iter_mut() {
                    a.push(MetricAcc::default());
                }
                bucket_keys.len() - 1
            })
        };

        let mut missing_sort_seen = false;
        // [#3476] Under a top-level query filter the whole-segment shortcuts
        // below are wrong twice over: `per_ord_count` counts every row, and
        // the ord → slot table creates a bucket for every timestamp in the
        // segment, which would widen the `min_doc_count: 0` gap-fill span past
        // the matching docs. The filtered arm walks the rows instead: ghost
        // gate, columnar predicate, then bucket. A bucket exists only once a
        // matching row lands in it, exactly as `aggs::run_date_histogram`
        // builds its key set from the filtered docs. Segments serve either
        // arm, never both.
        let filtered = self.top_filter.is_some();
        let unfiltered_segs = if filtered { 0 } else { self.segs.len() };
        if let Some(pred) = &self.top_filter {
            for si in 0..self.segs.len() {
                let seg = &self.segs[si];
                let (kw, num) = match seg.col(field) {
                    Some(Column::Keyword(k)) => (Some(k), None),
                    Some(Column::Numeric(n)) => (None, Some(n)),
                    _ => continue,
                };
                let ord_ms = match kw {
                    Some(_) => Some(self.date_ord_index(seg, field)?),
                    None => None,
                };
                let sp = resolve_pred(&seg.cols, pred, &self.segs, self.mapped_fields)?;
                if matches!(sp, SegPred::Never) {
                    continue;
                }
                let seg_ghosts = seg.ghosts.as_deref();
                let mut row_slot: Vec<i32> = if has_row_work {
                    vec![-1; seg.docs as usize]
                } else {
                    Vec::new()
                };
                // Same [start, end) run memo as the keyword arm: rows of a
                // time-ordered index fall into the current bucket, so the
                // calendar math + HashMap probe run ~once per bucket.
                let mut run: Option<(i64, i64, usize)> = None;
                for row in 0..seg.docs {
                    if let Some(g) = seg_ghosts {
                        if ghost_bit(g, row) {
                            continue;
                        }
                    }
                    if !seg_pred_matches(&sp, row) {
                        continue;
                    }
                    let ms = if let (Some(k), Some(ord_ms)) = (kw, ord_ms.as_deref()) {
                        let Some(ord) = k.ord_for(row) else {
                            continue;
                        };
                        match ord_ms.get(ord as usize) {
                            Some(&ms) if ms != i64::MIN => ms,
                            _ => continue,
                        }
                    } else if let Some(n) = num {
                        match n.get(row) {
                            // f64 BITS, as in the unfiltered numeric arm.
                            Some(bits) => f64::from_bits(bits as u64) as i64,
                            None => continue,
                        }
                    } else {
                        continue;
                    };
                    let slot = match run {
                        Some((start, end, slot)) if ms >= start && ms < end => slot,
                        _ => {
                            let key = bucket_of(ms);
                            let slot = ensure_bucket(
                                key,
                                &mut bucket_ids,
                                &mut bucket_keys,
                                &mut counts,
                                &mut accs,
                            );
                            run = Some((key, next_bucket(key), slot));
                            slot
                        }
                    };
                    counts[slot] += 1;
                    if has_row_work {
                        row_slot[row as usize] = slot as i32;
                    }
                }
                if !has_row_work {
                    continue;
                }
                let n_slots = bucket_keys.len();
                let mut tops: Vec<Vec<(f64, u64, DocRef)>> = vec![Vec::new(); n_slots.max(1)];
                let mut slot_of_row = |row: u32| -> Option<usize> {
                    let s = *row_slot.get(row as usize)?;
                    if s < 0 {
                        None
                    } else {
                        Some(s as usize)
                    }
                };
                self.fused_seg_pass(
                    si,
                    &mut slot_of_row,
                    n_slots,
                    &plan,
                    &mut accs,
                    &mut tops,
                    &mut missing_sort_seen,
                )?;
            }
        }
        for si in 0..unfiltered_segs {
            let seg = &self.segs[si];
            let Some(Column::Keyword(k)) = seg.col(field) else {
                continue;
            };
            let ord_ms = self.date_ord_index(seg, field)?;
            // ord → bucket slot table.  Term ordinals are lexicographic and
            // ISO-8601 timestamps sort chronologically, so `ord_ms` is
            // (near-)ascending: memoise the current bucket's [start, end)
            // window and only pay `bucket_of` (chrono calendar math) + the
            // HashMap probe when the run breaks.  This turns ~1 per distinct
            // timestamp (≈1 per doc at ms resolution) into ~1 per bucket.
            // `bucket_of(ms) == key` for every ms in `[key, next_bucket(key))`
            // is the same invariant the min_doc_count:0 gap-fill below
            // already relies on.
            let mut ord_slot: Vec<i32> = Vec::with_capacity(k.terms.len());
            let mut run: Option<(i64, i64, i32)> = None; // (start, end, slot)
            for (ord, &ms) in ord_ms.iter().enumerate() {
                if ms == i64::MIN || k.per_ord_count.get(ord).copied().unwrap_or(0) == 0 {
                    ord_slot.push(-1);
                    continue;
                }
                let slot = match run {
                    Some((start, end, slot)) if ms >= start && ms < end => slot,
                    _ => {
                        let key = bucket_of(ms);
                        let slot = ensure_bucket(
                            key,
                            &mut bucket_ids,
                            &mut bucket_keys,
                            &mut counts,
                            &mut accs,
                        ) as i32;
                        run = Some((key, next_bucket(key), slot));
                        slot
                    }
                };
                ord_slot.push(slot);
            }
            // Bucket doc counts always come from the per-ord histogram —
            // exactly the count of rows with that (non-null) ordinal — so
            // the row pass below no longer pays a per-row counter bump.
            for (ord, &cnt) in k.per_ord_count.iter().enumerate() {
                if cnt > 0 && ord_slot[ord] >= 0 {
                    counts[ord_slot[ord] as usize] += cnt as u64;
                }
            }
            if !has_row_work {
                continue;
            }
            let n_slots = bucket_keys.len();
            let mut tops: Vec<Vec<(f64, u64, DocRef)>> = vec![Vec::new(); n_slots.max(1)];
            {
                let kw_dense = k.null_bitmap.is_empty();
                let mut slot_of_row = |row: u32| -> Option<usize> {
                    let ord = if kw_dense {
                        *k.ords.get(row as usize)? as usize
                    } else {
                        k.ord_for(row)? as usize
                    };
                    let s = ord_slot[ord];
                    if s < 0 {
                        return None;
                    }
                    Some(s as usize)
                };
                self.fused_seg_pass(
                    si,
                    &mut slot_of_row,
                    n_slots,
                    &plan,
                    &mut accs,
                    &mut tops,
                    &mut missing_sort_seen,
                )?;
            }
        }
        // Numeric (epoch-millis) date column: bucket the doc-values integers
        // directly — no chrono parse.  Segments are keyword XOR numeric for a
        // field, so exactly one of these two loops does work.  Counts are
        // bumped here; sub-metrics fold via `fused_seg_pass`, mirroring the
        // keyword arm above.
        for si in 0..unfiltered_segs {
            let seg = &self.segs[si];
            let Some(Column::Numeric(n)) = seg.col(field) else {
                continue;
            };
            let mut row_slot: Vec<i32> = if has_row_work {
                Vec::with_capacity(seg.docs as usize)
            } else {
                Vec::new()
            };
            let mut run: Option<(i64, i64, usize)> = None;
            if n.null_bitmap.is_empty() {
                for &bits in n.data.iter().take(seg.docs as usize) {
                    let ms = f64::from_bits(bits as u64) as i64;
                    let slot = match run {
                        Some((start, end, slot)) if ms >= start && ms < end => slot,
                        _ => {
                            let key = bucket_of(ms);
                            let slot = ensure_bucket(
                                key,
                                &mut bucket_ids,
                                &mut bucket_keys,
                                &mut counts,
                                &mut accs,
                            );
                            run = Some((key, next_bucket(key), slot));
                            slot
                        }
                    };
                    counts[slot] += 1;
                    if has_row_work {
                        row_slot.push(slot as i32);
                    }
                }
            } else {
                for row in 0..seg.docs {
                    match n.get(row) {
                        // `NumericColumn::data` stores f64 BITS (see its doc comment
                        // + `exec_vwh`), not the raw integer — decode to the epoch-ms
                        // value before bucketing.
                        Some(bits) => {
                            let ms = f64::from_bits(bits as u64) as i64;
                            let slot = match run {
                                Some((start, end, slot)) if ms >= start && ms < end => slot,
                                _ => {
                                    let key = bucket_of(ms);
                                    let slot = ensure_bucket(
                                        key,
                                        &mut bucket_ids,
                                        &mut bucket_keys,
                                        &mut counts,
                                        &mut accs,
                                    );
                                    run = Some((key, next_bucket(key), slot));
                                    slot
                                }
                            };
                            counts[slot] += 1;
                            if has_row_work {
                                row_slot.push(slot as i32);
                            }
                        }
                        None => {
                            if has_row_work {
                                row_slot.push(-1);
                            }
                        }
                    }
                }
            }
            if !has_row_work {
                continue;
            }
            let n_slots = bucket_keys.len();
            let mut tops: Vec<Vec<(f64, u64, DocRef)>> = Vec::new();
            {
                let mut slot_of_row = |row: u32| -> Option<usize> {
                    let s = *row_slot.get(row as usize)?;
                    if s < 0 {
                        None
                    } else {
                        Some(s as usize)
                    }
                };
                self.fused_seg_pass(
                    si,
                    &mut slot_of_row,
                    n_slots,
                    &plan,
                    &mut accs,
                    &mut tops,
                    &mut missing_sort_seen,
                )?;
            }
        }

        // Memtable docs — brute multi-value date extraction with per-doc
        // bucket dedup. Under a filter only the matching docs fold: the
        // O(matching) columnar candidates when the filter columnarises, else
        // the full walk, both re-checked against the JSON matcher.
        if self.idx.memtable.doc_count() > 0 {
            let mem_docs: Box<dyn Iterator<Item = &Value> + '_> =
                match (self.filtered_mem(), self.top_filter_query) {
                    (Some(fdocs), Some(_)) => Box::new(fdocs.iter().map(|(_, d)| d.as_ref())),
                    _ => self.mem().iter(),
                };
            for doc in mem_docs {
                if let Some(q) = self.top_filter_query {
                    if !doc_matches_filter(doc, q) {
                        continue;
                    }
                }
                let raws = extract_date_ms_values(doc, field);
                let weight = doc_count_weight(doc);
                let mut seen: Vec<i64> = Vec::with_capacity(raws.len());
                for ms in raws {
                    let key = bucket_of(ms);
                    if seen.contains(&key) {
                        continue;
                    }
                    seen.push(key);
                    let slot = ensure_bucket(
                        key,
                        &mut bucket_ids,
                        &mut bucket_keys,
                        &mut counts,
                        &mut accs,
                    );
                    counts[slot] += weight;
                    for (mi, spec) in plan.metrics.iter().enumerate() {
                        Self::fold_mem_metric(doc, spec, &mut accs[mi][slot]);
                    }
                }
            }
        }

        let min_doc_count = params
            .get("min_doc_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let keyed = params
            .get("keyed")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // Bucket-key set: gap-fill when min_doc_count == 0 (brute default).
        //
        // `search.max_buckets` read ONCE here, above the probe loop — the same
        // `aggs::max_buckets_i64()` accessor `aggs::run_date_histogram` reads,
        // so `config.limits.max_buckets` and a per-call `AggLimits` override
        // bind this path too. It used to be a hardcoded 65 536, which meant an
        // operator's lowered cap applied only when a query happened to miss
        // the columnar path.
        let bucket_cap = crate::aggs::max_buckets_i64();
        let mut final_keys: Vec<i64> = if min_doc_count > 0 {
            bucket_keys.clone()
        } else if let (Some(&min_key), Some(&max_key)) =
            (bucket_keys.iter().min(), bucket_keys.iter().max())
        {
            let mut span: i64 = 0;
            let mut probe = min_key;
            while probe <= max_key {
                span += 1;
                if span > bucket_cap {
                    return Some(json!({
                        "error": format!(
                            "Trying to create too many buckets. Must be less than or equal to: [{}] but this number of buckets was exceeded. This limit can be set by changing the [search.max_buckets] cluster level setting.",
                            bucket_cap
                        ),
                        "__error_status__": 400u32,
                    }));
                }
                probe = next_bucket(probe);
            }
            let mut keys = Vec::with_capacity(span as usize);
            let mut k = min_key;
            while k <= max_key {
                keys.push(k);
                k = next_bucket(k);
            }
            keys
        } else {
            bucket_keys.clone()
        };
        final_keys.sort_unstable();
        if min_doc_count > 0 {
            final_keys.retain(|k| {
                bucket_ids
                    .get(k)
                    .map(|&s| counts[s] >= min_doc_count)
                    .unwrap_or(false)
            });
        }

        let fmt_param = params.get("format").and_then(Value::as_str);
        let render_key = |key: i64| -> String {
            let dt_val = chrono::DateTime::from_timestamp_millis(key).unwrap_or_default();
            render_date_format(fmt_param, key, dt_val)
        };

        let empty_accs: Vec<MetricAcc> = vec![MetricAcc::default(); plan.metrics.len()];
        let mut result_buckets: Vec<Value> = Vec::with_capacity(final_keys.len());
        for &key in &final_keys {
            let slot = bucket_ids.get(&key).copied();
            let count = slot.map(|s| counts[s]).unwrap_or(0);
            let mut bucket = Map::new();
            bucket.insert("key".to_string(), json!(key));
            bucket.insert("key_as_string".to_string(), json!(render_key(key)));
            bucket.insert("doc_count".to_string(), json!(count));
            let bucket_accs: Vec<MetricAcc> = match slot {
                Some(s) => plan
                    .metrics
                    .iter()
                    .enumerate()
                    .map(|(mi, _)| accs[mi][s])
                    .collect(),
                None => empty_accs.clone(),
            };
            self.finish_bucket(&mut bucket, &plan, &bucket_accs, None);
            result_buckets.push(Value::Object(bucket));
        }
        let result_buckets = apply_bucket_pipeline_ops(result_buckets, sub);

        if keyed {
            let mut map = Map::new();
            for b in result_buckets {
                let k = b
                    .get("key_as_string")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| b.get("key").and_then(Value::as_i64).map(|i| i.to_string()))
                    .unwrap_or_default();
                map.insert(k, b);
            }
            Some(json!({ "buckets": Value::Object(map) }))
        } else {
            Some(json!({ "buckets": result_buckets }))
        }
    }

    // Fixed-interval `histogram` over a NUMERIC doc-values column. Mirrors the
    // date_histogram numeric arm for the columnar mechanics (per-segment
    // row→slot fold + `fused_seg_pass` for sub-metrics + brute memtable fold)
    // and `aggs::run_histogram` for the exact bucketing/rendering semantics.
    // Before this, `histogram` had no exec_agg arm → every request hit the O(N)
    // `run_aggs_with_all` brute path (~950 ms / 200k docs).
    fn exec_histogram(&self, params: &Value, sub: Option<&Value>) -> Option<Value> {
        if !params_only(
            params,
            &[
                "field",
                "interval",
                "offset",
                "min_doc_count",
                "keyed",
                "format",
                "extended_bounds",
                "hard_bounds",
            ],
        ) {
            return None;
        }
        // `missing`, multi-value range-typed inputs, and every non-listed
        // param are handled only by the brute path — bail (return None) so
        // those requests stay exact.
        let field = params.get("field").and_then(Value::as_str)?;
        // Require a real numeric doc-values column. A Keyword (string) column,
        // a range-typed field (stored differently), or a field that lives only
        // in the memtable (`Ok(None)`) all fall back to the exact brute path —
        // a Numeric segment column proves the mapping is plain-numeric, so the
        // memtable fold below (`extract_numeric_values`) is exact too.
        match self.seg_field_kind(field) {
            Ok(Some(ColKind::Numeric)) => {}
            _ => return None,
        }
        let interval = params
            .get("interval")
            .and_then(Value::as_f64)
            .filter(|i| *i > 0.0)?;
        let offset = params.get("offset").and_then(Value::as_f64).unwrap_or(0.0);
        let min_doc_count = params
            .get("min_doc_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let keyed = params
            .get("keyed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let extended_bounds = params.get("extended_bounds").and_then(Value::as_object);
        let hard_bounds = params.get("hard_bounds").and_then(Value::as_object);
        let extended_min = extended_bounds.and_then(|b| b.get("min").and_then(Value::as_f64));
        let extended_max = extended_bounds.and_then(|b| b.get("max").and_then(Value::as_f64));
        let hard_min = hard_bounds.and_then(|b| b.get("min").and_then(Value::as_f64));
        let hard_max = hard_bounds.and_then(|b| b.get("max").and_then(Value::as_f64));

        let key_of = |v: f64| -> i64 { ((v - offset) / interval).floor() as i64 };

        let plan = self.plan_subs(sub, false)?;
        let has_row_work = !plan.metrics.is_empty();

        let mut bucket_ids: FxHashMap<i64, usize> = FxHashMap::default();
        let mut bucket_keys: Vec<i64> = Vec::new();
        let mut counts: Vec<u64> = Vec::new();
        let mut accs: Vec<Vec<MetricAcc>> = plan.metrics.iter().map(|_| Vec::new()).collect();
        let ensure_bucket = |key: i64,
                             bucket_ids: &mut FxHashMap<i64, usize>,
                             bucket_keys: &mut Vec<i64>,
                             counts: &mut Vec<u64>,
                             accs: &mut Vec<Vec<MetricAcc>>|
         -> usize {
            *bucket_ids.entry(key).or_insert_with(|| {
                bucket_keys.push(key);
                counts.push(0);
                for a in accs.iter_mut() {
                    a.push(MetricAcc::default());
                }
                bucket_keys.len() - 1
            })
        };

        let mut missing_sort_seen = false;
        // Numeric column: bucket the doc-values integers/doubles directly.
        for si in 0..self.segs.len() {
            let seg = &self.segs[si];
            let Some(Column::Numeric(n)) = seg.col(field) else {
                continue;
            };
            let mut row_slot: Vec<i32> = if has_row_work {
                Vec::with_capacity(seg.docs as usize)
            } else {
                Vec::new()
            };
            let mut last: Option<(i64, usize)> = None;
            if n.null_bitmap.is_empty() {
                for &bits in n.data.iter().take(seg.docs as usize) {
                    let v = f64::from_bits(bits as u64);
                    let key = key_of(v);
                    let slot = match last {
                        Some((lk, ls)) if lk == key => ls,
                        _ => {
                            let s = ensure_bucket(
                                key,
                                &mut bucket_ids,
                                &mut bucket_keys,
                                &mut counts,
                                &mut accs,
                            );
                            last = Some((key, s));
                            s
                        }
                    };
                    counts[slot] += 1;
                    if has_row_work {
                        row_slot.push(slot as i32);
                    }
                }
            } else {
                for row in 0..seg.docs {
                    match n.get(row) {
                        // `NumericColumn::data` stores f64 BITS (see its doc
                        // comment) — decode to the real value before bucketing.
                        // Unlike date_histogram (epoch-ms integers) histogram keeps
                        // the fractional value, so DO NOT truncate to i64 here.
                        Some(bits) => {
                            let v = f64::from_bits(bits as u64);
                            let key = key_of(v);
                            let slot = match last {
                                Some((lk, ls)) if lk == key => ls,
                                _ => {
                                    let s = ensure_bucket(
                                        key,
                                        &mut bucket_ids,
                                        &mut bucket_keys,
                                        &mut counts,
                                        &mut accs,
                                    );
                                    last = Some((key, s));
                                    s
                                }
                            };
                            counts[slot] += 1;
                            if has_row_work {
                                row_slot.push(slot as i32);
                            }
                        }
                        None => {
                            if has_row_work {
                                row_slot.push(-1);
                            }
                        }
                    }
                }
            }
            if !has_row_work {
                continue;
            }
            let n_slots = bucket_keys.len();
            let mut tops: Vec<Vec<(f64, u64, DocRef)>> = Vec::new();
            {
                let mut slot_of_row = |row: u32| -> Option<usize> {
                    let s = *row_slot.get(row as usize)?;
                    if s < 0 {
                        None
                    } else {
                        Some(s as usize)
                    }
                };
                self.fused_seg_pass(
                    si,
                    &mut slot_of_row,
                    n_slots,
                    &plan,
                    &mut accs,
                    &mut tops,
                    &mut missing_sort_seen,
                )?;
            }
        }

        // Memtable docs — brute multi-value numeric extraction with per-doc
        // bucket dedup, matching `run_histogram`. No `missing` fold (bailed).
        if self.idx.memtable.doc_count() > 0 {
            for doc in self.mem().iter() {
                let nums = extract_numeric_values(doc, field);
                if nums.is_empty() {
                    continue;
                }
                let weight = doc_count_weight(doc);
                let mut seen: Vec<i64> = Vec::with_capacity(nums.len());
                for v in nums {
                    let key = key_of(v);
                    if seen.contains(&key) {
                        continue;
                    }
                    seen.push(key);
                    let slot = ensure_bucket(
                        key,
                        &mut bucket_ids,
                        &mut bucket_keys,
                        &mut counts,
                        &mut accs,
                    );
                    counts[slot] += weight;
                    for (mi, spec) in plan.metrics.iter().enumerate() {
                        Self::fold_mem_metric(doc, spec, &mut accs[mi][slot]);
                    }
                }
            }
        }

        // ── Bucket-key set (mirrors run_histogram exactly) ────────────────
        // Including the cap: same `aggs::max_buckets_i64()` accessor, read
        // once above the fill, so the two paths reject the same spans.
        let bucket_cap = crate::aggs::max_buckets_i64();
        let mut final_keys: Vec<i64> = if bucket_ids.is_empty() && extended_min.is_none() {
            Vec::new()
        } else if min_doc_count > 0 && extended_min.is_none() {
            bucket_ids.keys().copied().collect()
        } else {
            let data_min = bucket_ids.keys().min().copied();
            let data_max = bucket_ids.keys().max().copied();
            // #1819: the wider of the bounds and the data, as in
            // `run_histogram` — `extended_bounds` never drops data buckets.
            let min_key = match (extended_min.map(key_of), data_min) {
                (Some(e), Some(d)) => e.min(d),
                (e, d) => e.or(d).unwrap_or(0),
            };
            let max_key = match (extended_max.map(key_of), data_max) {
                (Some(e), Some(d)) => e.max(d),
                (e, d) => e.or(d).unwrap_or(0),
            };
            let span = max_key.saturating_sub(min_key);
            if span > bucket_cap {
                return Some(json!({
                    "error": format!(
                        "Trying to create too many buckets. Must be less than or equal to: [{}] but this number of buckets was exceeded. This limit can be set by changing the [search.max_buckets] cluster level setting.",
                        bucket_cap
                    ),
                    "__error_status__": 400u32,
                }));
            }
            let mut keys = Vec::with_capacity((span as usize).min(bucket_cap as usize) + 1);
            let mut k = min_key;
            while k <= max_key {
                keys.push(k);
                k += 1;
            }
            keys
        };
        final_keys.sort_unstable();

        if let (Some(h_min), Some(h_max)) = (hard_min, hard_max) {
            let hard_min_key = key_of(h_min);
            let hard_max_key = key_of(h_max);
            final_keys.retain(|&k| k >= hard_min_key && k <= hard_max_key);
        }
        if min_doc_count > 0 {
            final_keys.retain(|k| {
                bucket_ids
                    .get(k)
                    .map(|&s| counts[s] >= min_doc_count)
                    .unwrap_or(false)
            });
        }

        let format_pattern = params.get("format").and_then(Value::as_str);
        let empty_accs: Vec<MetricAcc> = vec![MetricAcc::default(); plan.metrics.len()];
        let mut result_buckets: Vec<Value> = Vec::with_capacity(final_keys.len());
        for &key in &final_keys {
            let slot = bucket_ids.get(&key).copied();
            let count = slot.map(|s| counts[s]).unwrap_or(0);
            let actual_key = key as f64 * interval + offset;
            let key_json = if actual_key.fract() == 0.0 {
                json!(actual_key as i64)
            } else {
                json!(actual_key)
            };
            let mut bucket = Map::new();
            bucket.insert("key".to_string(), key_json);
            bucket.insert("doc_count".to_string(), json!(count));
            if let Some(p) = format_pattern {
                bucket.insert(
                    "key_as_string".to_string(),
                    Value::String(format_number_pattern(actual_key, p)),
                );
            }
            let bucket_accs: Vec<MetricAcc> = match slot {
                Some(s) => plan
                    .metrics
                    .iter()
                    .enumerate()
                    .map(|(mi, _)| accs[mi][s])
                    .collect(),
                None => empty_accs.clone(),
            };
            self.finish_bucket(&mut bucket, &plan, &bucket_accs, None);
            result_buckets.push(Value::Object(bucket));
        }

        // Sibling pipeline ops (derivative, cumulative_sum, …) operate on the
        // ordered bucket list before keying, same as date_histogram.
        let result_buckets = apply_bucket_pipeline_ops(result_buckets, sub);
        if keyed {
            // Map key: `key_as_string` when a format is set, else the plain
            // numeric key rendered by `format_histogram_key` — identical to the
            // brute path (aggs::run_histogram).
            let mut map = Map::new();
            for b in result_buckets {
                let label = b
                    .get("key_as_string")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        b.get("key")
                            .and_then(Value::as_f64)
                            .map(format_histogram_key)
                    })
                    .unwrap_or_default();
                map.insert(label, b);
            }
            Some(json!({ "buckets": Value::Object(map) }))
        } else {
            Some(json!({ "buckets": result_buckets }))
        }
    }
}

fn metric_type_name(kind: MetricKind) -> &'static str {
    match kind {
        MetricKind::Avg => "avg",
        MetricKind::Sum => "sum",
        MetricKind::Min => "min",
        MetricKind::Max => "max",
        MetricKind::Stats => "stats",
        MetricKind::ValueCount => "value_count",
    }
}

fn merge_acc(into: &mut MetricAcc, other: &MetricAcc) {
    if other.count == 0 {
        return;
    }
    if into.count == 0 {
        *into = *other;
        return;
    }
    into.count += other.count;
    into.sum += other.sum;
    if other.min < into.min {
        into.min = other.min;
    }
    if other.max > into.max {
        into.max = other.max;
    }
}

/// Keep the top-`k` (by sort value + corpus-rank tiebreak) entries.
fn push_top(buf: &mut Vec<(f64, u64, DocRef)>, k: usize, desc: bool, v: f64, rank: u64, r: DocRef) {
    buf.push((v, rank, r));
    if buf.len() > k.saturating_mul(2).max(16) {
        sort_top(buf, desc);
        buf.truncate(k);
    }
}

fn sort_top(buf: &mut [(f64, u64, DocRef)], desc: bool) {
    buf.sort_by(|a, b| {
        let c = if desc {
            b.0.partial_cmp(&a.0)
        } else {
            a.0.partial_cmp(&b.0)
        }
        .unwrap_or(std::cmp::Ordering::Equal);
        c.then_with(|| a.1.cmp(&b.1))
    });
}

/// Parse a terms `order` param into (path, asc) entries — mirror of the
/// closure in `run_terms`.
fn parse_orders(params: &Value) -> Vec<(&str, bool)> {
    let order = match params.get("order") {
        Some(v) => v,
        None => return Vec::new(),
    };
    let mut out: Vec<(&str, bool)> = Vec::new();
    match order {
        Value::Object(o) => {
            for (k, v) in o {
                let asc = v.as_str().map(|s| s == "asc").unwrap_or(false);
                out.push((k.as_str(), asc));
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(o) = item.as_object() {
                    for (k, v) in o {
                        let asc = v.as_str().map(|s| s == "asc").unwrap_or(false);
                        out.push((k.as_str(), asc));
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// `cmp_terms_by_orders` for (key, count) with no sub-agg entries.
#[inline]
fn cmp_by_orders(
    a_key: &str,
    a_count: u64,
    b_key: &str,
    b_count: u64,
    orders: &[(&str, bool)],
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if orders.is_empty() {
        return b_count.cmp(&a_count).then_with(|| a_key.cmp(b_key));
    }
    for &(path, asc) in orders {
        let ord = match path {
            "_count" => a_count.cmp(&b_count),
            "_key" => a_key.cmp(b_key),
            _ => Ordering::Equal,
        };
        let ord = if asc { ord } else { ord.reverse() };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a_key.cmp(b_key)
}

/// Composite key comparison for terms-only sources (mirror of the brute
/// sort: numeric when both sides parse as f64, else lexicographic; asc).
/// Per-source composite key comparison — delegates each part to the
/// mapping-driven `composite_part_cmp` so this fast arm sorts exactly
/// like the brute `run_composite` (keyword sources lexicographic,
/// numeric mappings numeric, unmapped → legacy parse heuristic).
fn composite_cmp(
    a: &[String],
    b: &[String],
    kinds: &[crate::aggs::CompositeKeyKind],
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for i in 0..a.len().min(b.len()) {
        let kind = kinds
            .get(i)
            .copied()
            .unwrap_or(crate::aggs::CompositeKeyKind::Heuristic);
        let cmp = crate::aggs::composite_part_cmp(kind, false, &a[i], &b[i]);
        if cmp != Ordering::Equal {
            return cmp;
        }
    }
    a.len().cmp(&b.len())
}

/// True when a sub-agg tree references background-corpus semantics the
/// sampler fast path can't provide (it hands the sample as `all_docs`).
fn sub_tree_needs_background(sub: &Value) -> bool {
    match sub {
        Value::Object(o) => o.iter().any(|(k, v)| {
            matches!(
                k.as_str(),
                "significant_terms" | "significant_text" | "global"
            ) || (k == "min_doc_count" && v.as_u64() == Some(0))
                || sub_tree_needs_background(v)
        }),
        Value::Array(a) => a.iter().any(sub_tree_needs_background),
        _ => false,
    }
}

// ── predicate compilation (filter / filters / adjacency_matrix) ─────────────

enum Pred {
    MatchAll,
    MatchNone,
    TermKw {
        field: String,
        value: String,
    },
    TermsKw {
        field: String,
        values: Vec<String>,
    },
    RangeNum {
        field: String,
        lo: f64,
        lo_incl: bool,
        hi: f64,
        hi_incl: bool,
    },
    /// Lexicographic range over a keyword-backed column.  This is what serves
    /// **date** ranges: the `.dv` builder keys columns off the stored JSON
    /// type, and a date's `_source` value is a *string*, so date fields live in
    /// `Column::Keyword`, not `Column::Numeric`.  Before this variant existed,
    /// `{"range":{"<date>":{…}}}` compiled to `RangeNum`, hit the
    /// `Column::Keyword => return None` arm in `resolve_pred`, and bailed the
    /// entire aggregation to the brute `_source` path — measured at ~9.9 s for
    /// a one-day window over 1.12 M docs versus ~0.16 s for the same agg with
    /// no date filter (i.e. *narrowing* the query made it ~60× slower).
    ///
    /// Correctness rests on ordinal order == value order.  `KeywordColumn`
    /// assigns ordinals in lexicographic order, so this is exact whenever
    /// lexicographic order agrees with the field's semantic order:
    ///   * keyword fields — ES range semantics *are* lexicographic;
    ///   * date fields — true for the canonical fixed-width RFC3339
    ///     `%Y-%m-%dT%H:%M:%S%.3fZ` form the query parser emits and the
    ///     ingest path normalises to.
    ///
    /// `resolve_pred` enforces that invariant per segment and bails to brute
    /// on any dictionary that is not uniformly canonical, so a mixed-width
    /// column (e.g. hand-indexed `"2026-06-01"` alongside full timestamps)
    /// keeps the exact legacy behaviour rather than silently mis-ranging.
    RangeKw {
        field: String,
        lo: Option<String>,
        lo_incl: bool,
        hi: Option<String>,
        hi_incl: bool,
    },
    /// `exists: {field}` — the row's column entry is non-null.  Brute
    /// parity, both legs:
    /// * segments — `doc_matches_query_typed`'s Exists arm resolves the
    ///   `_source` field and applies `value_present` (Null → false, arrays →
    ///   any-present, everything else — including objects and `""` — →
    ///   true).  The column builder pushes nothing for null values, so a
    ///   non-null column row ⇔ a present `_source` value for every scalar
    ///   shape; object/array/multi-valued shapes never get a column and are
    ///   caught by `miss_is_genuinely_empty`/`field_needs_brute_fallback`.
    /// * memtable — `doc_matches_filter`'s exists arm; its one divergence
    ///   from `value_present` (a directly-object-valued field:
    ///   `flatten(Object)=[]` vs `value_present(Object)=true`) is closed in
    ///   `aggs.rs` alongside this variant.
    ///
    /// Meta fields (`_id`, `_index`, …) are answered from bookkeeping on the
    /// brute query path (always true) but have no column and no consistent
    /// memtable answer (owned views inject `_id`, shared views don't) →
    /// bail at compile.
    Exists {
        field: String,
    },
    /// Conjunction of leaf predicates — a `bool` with only `must`/`filter`
    /// clauses (produced by `compile_top_pred` for the top-level query filter;
    /// `compile_pred` never yields this, so the filter/filters/adjacency
    /// executors are unaffected).
    And(Vec<Pred>),
}

/// Compile a TOP-LEVEL query filter (`{size:0, query:Q, aggs:…}`) into a
/// columnar predicate.  Leaves delegate to the trusted `compile_pred` (kept
/// perfectly in sync with `doc_matches_filter`); a `bool` with only
/// `must`/`filter` clauses becomes a pure conjunction.  Anything else
/// (must_not, should, minimum_should_match, FTS leaves, …) → `None`, so the
/// caller falls back to the exact brute path.
fn compile_top_pred(filter: &Value) -> Option<Pred> {
    let obj = filter.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let (qtype, body) = obj.iter().next()?;
    if qtype == "bool" {
        let bo = body.as_object()?;
        if bo.keys().any(|k| k != "must" && k != "filter") {
            return None; // must_not / should / minimum_should_match → bail
        }
        let mut subs: Vec<Pred> = Vec::new();
        for key in ["must", "filter"] {
            if let Some(clauses) = bo.get(key) {
                let arr = clauses.as_array()?;
                for c in arr {
                    subs.push(compile_top_pred(c)?);
                }
            }
        }
        return match subs.len() {
            0 => Some(Pred::MatchAll),
            1 => Some(subs.into_iter().next().unwrap()),
            _ => Some(Pred::And(subs)),
        };
    }
    compile_pred(filter)
}

/// Structural equivalent of the old
/// `aggs_def.to_string().contains("top_hits" | "\"_id\"" | ...)` probe.
/// Returns true when the agg tree references a meta field, meaning the
/// memtable docs must be materialised OWNED (with `_id`/`_index`/`_seq_no`
/// injected) rather than Arc-shared.  Conservative: a false positive only
/// costs an extra clone, never correctness — so this deliberately mirrors
/// the substring semantics (`top_hits` anywhere; the meta fields as exact
/// key/string tokens, i.e. the serialized quoted form).
fn agg_tree_mentions_meta(v: &Value) -> bool {
    fn is_meta(s: &str) -> bool {
        s.contains("top_hits") || s == "_id" || s == "_index" || s == "_seq_no"
    }
    match v {
        Value::Object(m) => m
            .iter()
            .any(|(k, val)| is_meta(k) || agg_tree_mentions_meta(val)),
        Value::Array(a) => a.iter().any(agg_tree_mentions_meta),
        Value::String(s) => is_meta(s),
        _ => false,
    }
}

/// Compile the (single-clause) filter queries `doc_matches_filter` supports
/// into a columnar predicate.  Anything not exactly mirrored → `None`.
fn compile_pred(filter: &Value) -> Option<Pred> {
    let obj = filter.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let (qtype, body) = obj.iter().next()?;
    match qtype.as_str() {
        "match_all" => Some(Pred::MatchAll),
        "match_none" => Some(Pred::MatchNone),
        "term" => {
            let fm = body.as_object()?;
            if fm.len() != 1 {
                return None;
            }
            let (field, expected) = fm.iter().next()?;
            let value = match expected {
                Value::String(s) => s.clone(),
                Value::Object(o) => match o.get("value") {
                    Some(Value::String(s)) => s.clone(),
                    _ => return None,
                },
                _ => return None, // numeric/bool string-form subtleties → bail
            };
            Some(Pred::TermKw {
                field: field.clone(),
                value,
            })
        }
        "terms" => {
            let fm = body.as_object()?;
            if fm.len() != 1 {
                return None;
            }
            let (field, expected) = fm.iter().next()?;
            let arr = expected.as_array()?;
            let mut values = Vec::with_capacity(arr.len());
            for v in arr {
                match v {
                    Value::String(s) => values.push(s.clone()),
                    _ => return None,
                }
            }
            Some(Pred::TermsKw {
                field: field.clone(),
                values,
            })
        }
        "range" => {
            let fm = body.as_object()?;
            if fm.len() != 1 {
                return None;
            }
            let (field, bounds) = fm.iter().next()?;
            let bo = bounds.as_object()?;
            if !bo
                .keys()
                .all(|k| matches!(k.as_str(), "gte" | "gt" | "lte" | "lt"))
            {
                return None;
            }
            // String bounds → lexicographic (keyword/date) range.  All present
            // bounds must agree on kind; a mixed `{gte: 1, lt: "2026-01-01"}`
            // has no single columnar form, so it stays on the brute path.
            let str_bounds = ["gte", "gt", "lte", "lt"]
                .iter()
                .filter_map(|k| bo.get(*k))
                .all(|v| v.is_string());
            let any_bound = ["gte", "gt", "lte", "lt"]
                .iter()
                .any(|k| bo.contains_key(*k));
            if any_bound && str_bounds {
                let get_str = |k: &str| -> Option<Option<String>> {
                    match bo.get(k) {
                        None => Some(None),
                        Some(Value::String(s)) => Some(Some(s.clone())),
                        Some(_) => None,
                    }
                };
                let gte = get_str("gte")?;
                let gt = get_str("gt")?;
                let lte = get_str("lte")?;
                let lt = get_str("lt")?;
                let (lo, lo_incl) = match (gte, gt) {
                    (Some(v), _) => (Some(v), true),
                    (None, Some(v)) => (Some(v), false),
                    (None, None) => (None, true),
                };
                let (hi, hi_incl) = match (lte, lt) {
                    (Some(v), _) => (Some(v), true),
                    (None, Some(v)) => (Some(v), false),
                    (None, None) => (None, true),
                };
                return Some(Pred::RangeKw {
                    field: field.clone(),
                    lo,
                    lo_incl,
                    hi,
                    hi_incl,
                });
            }
            let get_num = |k: &str| -> Option<Option<f64>> {
                match bo.get(k) {
                    None => Some(None),
                    Some(Value::Number(n)) => Some(n.as_f64()),
                    Some(_) => None,
                }
            };
            let gte = get_num("gte")?;
            let gt = get_num("gt")?;
            let lte = get_num("lte")?;
            let lt = get_num("lt")?;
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
            Some(Pred::RangeNum {
                field: field.clone(),
                lo,
                lo_incl,
                hi,
                hi_incl,
            })
        }
        "exists" => {
            if !params_only(body, &["field"]) {
                return None;
            }
            let field = body.get("field").and_then(Value::as_str)?;
            if field.is_empty() || field.starts_with('_') {
                // Meta fields: brute's Exists arm answers them from
                // bookkeeping (`_id`/`_index`/`_seq_no` always true,
                // `_routing` from source), not from a column — there is no
                // columnar equivalent to stay in sync with.
                return None;
            }
            Some(Pred::Exists {
                field: field.to_owned(),
            })
        }
        _ => None,
    }
}

/// What a missing column means for a predicate on `field`.
///
/// `Some(SegPred::Never)` is an ASSERTION that the segment genuinely holds
/// no matching row.  That assertion only holds when EVERY brute resolver
/// would also find nothing under this name.  It is false for a multi-field
/// suffix one of them resolves by stripping (the widest,
/// `index.rs::get_field_value` behind a top-level query filter, strips
/// trailing segments recursively, so `<field>.raw.raw` counts too); for a
/// scalar leaf nested under an object (`geo.city`, resolved by recursing
/// into the `_source` object); and for a top-level field whose column was
/// suppressed because it is multi-valued (`tags`, read straight from the
/// `_source` array).  All three are exactly what
/// [`field_needs_brute_fallback`] detects, so this defers to it: returning
/// `Never` for any of them is how a `filters`/`filter`/top-level-query
/// predicate reported a small plausible count instead of the real one.
/// `None` bails the whole request to the exact brute path.
fn miss_is_genuinely_empty<'a>(
    field: &str,
    segs: &[SegEntry<'_>],
    mapped_fields: &MappedFields,
) -> Option<SegPred<'a>> {
    if field_needs_brute_fallback(field, segs, mapped_fields) {
        None
    } else {
        Some(SegPred::Never)
    }
}

enum SegPred<'a> {
    Never,
    Always,
    /// Last bool = column has no nulls (hoisted roaring probe).
    KwEq(&'a KeywordColumn, u32, bool),
    KwIn(&'a KeywordColumn, Vec<u32>, bool),
    /// Half-open ordinal window `[lo_ord, hi_ord)` over a keyword column's
    /// lexicographically-sorted dictionary.  Last bool = column has no nulls.
    KwRange(&'a KeywordColumn, u32, u32, bool),
    Num(&'a NumericColumn, f64, bool, f64, bool, bool),
    /// `exists` — the row carries a non-null keyword / numeric value.
    KwExists(&'a KeywordColumn),
    NumExists(&'a NumericColumn),
    /// `exists` on a `doc_values: false` field. The bitmap is the set of
    /// rows `value_present` accepted at flush.
    PresExists(&'a PresenceColumn),
    /// Conjunction — every sub-predicate must match the row.
    And(Vec<SegPred<'a>>),
}

/// Columnarise `pred` against one segment's doc-values.
///
/// `None` means "this shape is not reproducible columnarly" and bails the
/// whole request to the exact brute path. A resolved `SegPred::Never`, by
/// contrast, is an assertion that the segment genuinely holds no matching
/// row — so every column lookup here MUST use [`dv_col`]'s `.keyword`
/// fallback. Resolving the name differently from the agg targets is what
/// turned a `<field>.keyword` filter into a silent segment-wide `Never`.
///
/// A miss on a name the brute reference WOULD resolve is therefore not a
/// `Never` at all — see [`miss_is_genuinely_empty`], which needs the whole
/// segment set and the schema's mapped-field names to tell a genuine absence
/// from a nested/suppressed field the columns simply cannot represent.
fn resolve_pred<'a>(
    cols: &'a super::DocValueMap,
    pred: &Pred,
    segs: &[SegEntry<'_>],
    mapped_fields: &MappedFields,
) -> Option<SegPred<'a>> {
    Some(match pred {
        Pred::MatchAll => SegPred::Always,
        Pred::MatchNone => SegPred::Never,
        Pred::TermKw { field, value } => match dv_col(cols, field) {
            Some(Column::Keyword(k)) => match k.ord_for_term(value) {
                Some(ord) => SegPred::KwEq(k, ord, k.null_bitmap.is_empty()),
                None => SegPred::Never,
            },
            Some(Column::Numeric(_)) | Some(Column::Presence(_)) => return None,
            None => miss_is_genuinely_empty(field, segs, mapped_fields)?,
        },
        Pred::TermsKw { field, values } => match dv_col(cols, field) {
            Some(Column::Keyword(k)) => {
                let ords: Vec<u32> = values.iter().filter_map(|v| k.ord_for_term(v)).collect();
                if ords.is_empty() {
                    SegPred::Never
                } else {
                    SegPred::KwIn(k, ords, k.null_bitmap.is_empty())
                }
            }
            Some(Column::Numeric(_)) | Some(Column::Presence(_)) => return None,
            None => miss_is_genuinely_empty(field, segs, mapped_fields)?,
        },
        Pred::RangeKw {
            field,
            lo,
            lo_incl,
            hi,
            hi_incl,
        } => match dv_col(cols, field) {
            Some(Column::Keyword(k)) => {
                let terms = &k.terms;
                if terms.is_empty() {
                    return Some(SegPred::Never);
                }
                // Order-safety gate (see `Pred::RangeKw`).  Ordinals are
                // lexicographic; we may only use them as a value range when
                // byte order is guaranteed to agree with the field's semantic
                // order.  Equal-width strings give that unconditionally — it
                // is exactly the shape of canonical RFC3339
                // `%Y-%m-%dT%H:%M:%S%.3fZ` timestamps, and of fixed-width
                // keyword codes.  Anything ragged (mixed `"2026-06-01"` and
                // `"2026-06-01T00:00:00.000Z"`, or free-text keywords) bails
                // to the exact brute path rather than risk a wrong window.
                let width = terms[0].len();
                if !terms.iter().all(|t| t.len() == width) {
                    return None;
                }
                if lo.as_ref().is_some_and(|s| s.len() != width)
                    || hi.as_ref().is_some_and(|s| s.len() != width)
                {
                    return None;
                }
                // Half-open ordinal window over the sorted dictionary.
                let lo_ord = match lo {
                    None => 0u32,
                    Some(b) => terms.partition_point(|t| {
                        if *lo_incl {
                            t.as_str() < b.as_str()
                        } else {
                            t.as_str() <= b.as_str()
                        }
                    }) as u32,
                };
                let hi_ord = match hi {
                    None => terms.len() as u32,
                    Some(b) => terms.partition_point(|t| {
                        if *hi_incl {
                            t.as_str() <= b.as_str()
                        } else {
                            t.as_str() < b.as_str()
                        }
                    }) as u32,
                };
                if lo_ord >= hi_ord {
                    SegPred::Never
                } else {
                    SegPred::KwRange(k, lo_ord, hi_ord, k.null_bitmap.is_empty())
                }
            }
            Some(Column::Numeric(_)) | Some(Column::Presence(_)) => return None,
            None => miss_is_genuinely_empty(field, segs, mapped_fields)?,
        },
        Pred::RangeNum {
            field,
            lo,
            lo_incl,
            hi,
            hi_incl,
        } => match dv_col(cols, field) {
            Some(Column::Numeric(n)) => {
                SegPred::Num(n, *lo, *lo_incl, *hi, *hi_incl, n.null_bitmap.is_empty())
            }
            Some(Column::Keyword(_)) | Some(Column::Presence(_)) => return None,
            None => miss_is_genuinely_empty(field, segs, mapped_fields)?,
        },
        Pred::Exists { field } => match dv_col(cols, field) {
            Some(Column::Keyword(k)) => SegPred::KwExists(k),
            Some(Column::Numeric(n)) => SegPred::NumExists(n),
            Some(Column::Presence(p)) => SegPred::PresExists(p),
            None => miss_is_genuinely_empty(field, segs, mapped_fields)?,
        },
        Pred::And(subs) => {
            let mut resolved: Vec<SegPred<'a>> = Vec::with_capacity(subs.len());
            for s in subs {
                let sp = resolve_pred(cols, s, segs, mapped_fields)?;
                if matches!(sp, SegPred::Never) {
                    return Some(SegPred::Never); // short-circuit: whole AND is empty
                }
                resolved.push(sp);
            }
            SegPred::And(resolved)
        }
    })
}

#[inline]
fn seg_pred_matches(sp: &SegPred<'_>, row: u32) -> bool {
    match sp {
        SegPred::Never => false,
        SegPred::Always => true,
        SegPred::KwEq(k, ord, no_nulls) => {
            if *no_nulls {
                k.ords.get(row as usize) == Some(ord)
            } else {
                k.ord_for(row) == Some(*ord)
            }
        }
        SegPred::KwIn(k, ords, no_nulls) => {
            let o = if *no_nulls {
                k.ords.get(row as usize).copied()
            } else {
                k.ord_for(row)
            };
            match o {
                Some(o) => ords.contains(&o),
                None => false,
            }
        }
        SegPred::KwRange(k, lo_ord, hi_ord, no_nulls) => {
            let o = if *no_nulls {
                k.ords.get(row as usize).copied()
            } else {
                k.ord_for(row)
            };
            match o {
                Some(o) => o >= *lo_ord && o < *hi_ord,
                None => false,
            }
        }
        SegPred::Num(n, lo, lo_incl, hi, hi_incl, no_nulls) => {
            if !*no_nulls && n.null_bitmap.contains(row) {
                return false;
            }
            let v = f64::from_bits(n.data[row as usize] as u64);
            let lo_ok = if *lo_incl { v >= *lo } else { v > *lo };
            let hi_ok = if *hi_incl { v <= *hi } else { v < *hi };
            lo_ok && hi_ok
        }
        SegPred::KwExists(k) => k.ord_for(row).is_some(),
        SegPred::NumExists(n) => !n.null_bitmap.contains(row),
        SegPred::PresExists(p) => p.contains(row),
        SegPred::And(subs) => subs.iter().all(|s| seg_pred_matches(s, row)),
    }
}

fn seg_pred_count(sp: &SegPred<'_>, docs: u32) -> u64 {
    match sp {
        SegPred::Never => 0,
        SegPred::Always => docs as u64,
        SegPred::KwEq(k, ord, _) => k.per_ord_count.get(*ord as usize).copied().unwrap_or(0) as u64,
        SegPred::KwIn(k, ords, _) => ords
            .iter()
            .map(|o| k.per_ord_count.get(*o as usize).copied().unwrap_or(0) as u64)
            .sum(),
        // O(window) over the per-ordinal histogram — no row scan needed.
        SegPred::KwRange(k, lo_ord, hi_ord, _) => k
            .per_ord_count
            .get(*lo_ord as usize..*hi_ord as usize)
            .map(|s| s.iter().map(|c| *c as u64).sum())
            .unwrap_or(0),
        SegPred::Num(n, lo, lo_incl, hi, hi_incl, _) => n.range_count(*lo, *hi, *lo_incl, *hi_incl),
        // Non-null rows: with multi-valued fields column-suppressed, each row
        // carries at most one ord, so the per-ordinal histogram sums to the
        // non-null row count (same form as `KwIn` above).  `live_count` is
        // the numeric column's own precomputed non-null count.
        SegPred::KwExists(k) => k.per_ord_count.iter().map(|c| *c as u64).sum(),
        SegPred::NumExists(n) => n.live_count,
        // Exact for any density. Delete-blind, like the other O(1) arms;
        // dirty segments row-scan via `seg_pred_matches` instead.
        SegPred::PresExists(p) => p.count(),
        // Conjunction has no O(1) form — count matching rows directly.  Only
        // reached from the top-level filter count (compile_pred, used by the
        // filter/filters executors, never yields `And`).
        SegPred::And(_) => (0..docs).filter(|&row| seg_pred_matches(sp, row)).count() as u64,
    }
}

// ── variable_width_histogram weighted clustering ─────────────────────────────

pub(super) struct VwhBucket {
    pub min: f64,
    pub max: f64,
    pub sum: f64,
    pub count: u64,
}

/// Weighted replay of the brute adaptive-merge clustering
/// (`run_variable_width_histogram`): the brute algorithm starts from one
/// bucket per value *instance* and repeatedly merges the adjacent pair with
/// the strictly-smallest centroid gap (earliest pair wins ties).  All
/// zero-gap pairs (duplicate values) merge before any positive gap, and
/// they merge left-to-right, so the instance-level process is exactly
/// reproducible from the sorted distinct (value, weight) sequence.
/// K-way merge of value-ascending `(value, weight)` runs into one distinct
/// ascending list, summing weights of equal values across runs.
fn merge_weighted_runs(mut runs: Vec<Vec<(f64, u64)>>) -> Vec<(f64, u64)> {
    match runs.len() {
        0 => return Vec::new(),
        1 => return runs.pop().unwrap(),
        _ => {}
    }
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    // Heap entries keyed on the value's total_cmp bit pattern (all runs come
    // from finite doc values, so the sign-flip trick keeps ordering exact).
    fn key(v: f64) -> u64 {
        let b = v.to_bits();
        if b >> 63 == 1 {
            !b
        } else {
            b | (1 << 63)
        }
    }
    let total: usize = runs.iter().map(Vec::len).sum();
    let mut out: Vec<(f64, u64)> = Vec::with_capacity(total);
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    let mut pos: Vec<usize> = vec![0; runs.len()];
    for (ri, run) in runs.iter().enumerate() {
        if let Some(&(v, _)) = run.first() {
            heap.push(Reverse((key(v), ri)));
        }
    }
    while let Some(Reverse((_, ri))) = heap.pop() {
        let (v, w) = runs[ri][pos[ri]];
        match out.last_mut() {
            Some((lv, lw)) if *lv == v => *lw += w,
            _ => out.push((v, w)),
        }
        pos[ri] += 1;
        if let Some(&(nv, _)) = runs[ri].get(pos[ri]) {
            heap.push(Reverse((key(nv), ri)));
        }
    }
    out
}

/// Coarsen an ascending distinct `(value, weight)` list into at most `cap`
/// equal-weight groups, each represented by its weighted mean.  Order and
/// total weight are preserved; only used above the exact-clustering budget
/// where the reference (brute) implementation cannot run anyway.
fn coarsen_weighted(vals: &[(f64, u64)], cap: usize) -> Vec<(f64, u64)> {
    let total_w: u64 = vals.iter().map(|&(_, w)| w).sum();
    let per_group: u64 = total_w.div_ceil(cap as u64).max(1);
    let mut out: Vec<(f64, u64)> = Vec::with_capacity(cap + 1);
    let mut g_sum = 0.0_f64;
    let mut g_w = 0_u64;
    for &(v, w) in vals {
        g_sum += v * w as f64;
        g_w += w;
        if g_w >= per_group {
            out.push((g_sum / g_w as f64, g_w));
            g_sum = 0.0;
            g_w = 0;
        }
    }
    if g_w > 0 {
        out.push((g_sum / g_w as f64, g_w));
    }
    out
}

fn vwh_cluster(vals: &[(f64, u64)], num_buckets: usize) -> Vec<VwhBucket> {
    let n_total: u64 = vals.iter().map(|(_, w)| w).sum();
    let effective: u64 = (num_buckets as u64).min(n_total).max(1);
    let mut merges_needed: u64 = n_total - effective;
    let zero_merges: u64 = n_total - vals.len() as u64;

    if merges_needed <= zero_merges {
        // Phase A only: duplicates collapse left-to-right until the target
        // bucket count is reached.
        let mut out: Vec<VwhBucket> = Vec::new();
        for &(v, w) in vals {
            if merges_needed >= w - 1 {
                merges_needed -= w - 1;
                out.push(VwhBucket {
                    min: v,
                    max: v,
                    sum: v * w as f64,
                    count: w,
                });
            } else {
                // Partially collapsed run: one merged bucket of
                // (merges_needed + 1) instances, then singletons.
                let m = merges_needed;
                merges_needed = 0;
                out.push(VwhBucket {
                    min: v,
                    max: v,
                    sum: v * (m + 1) as f64,
                    count: m + 1,
                });
                for _ in 0..(w - 1 - m) {
                    out.push(VwhBucket {
                        min: v,
                        max: v,
                        sum: v,
                        count: 1,
                    });
                }
            }
        }
        return out;
    }

    // Phase B: all duplicates collapsed; merge weighted adjacent buckets by
    // centroid distance (smallest gap, earliest pair) until `effective`
    // buckets remain.  Heap + doubly-linked list = O(d log d).
    let mut remaining = merges_needed - zero_merges;
    let d = vals.len();
    let mut sum: Vec<f64> = vals.iter().map(|&(v, w)| v * w as f64).collect();
    let mut cnt: Vec<u64> = vals.iter().map(|&(_, w)| w).collect();
    let mut mn: Vec<f64> = vals.iter().map(|&(v, _)| v).collect();
    let mut mx: Vec<f64> = vals.iter().map(|&(v, _)| v).collect();
    let mut next: Vec<usize> = (0..d).map(|i| i + 1).collect(); // d = sentinel end
    let mut prev: Vec<usize> = (0..d).map(|i| i.wrapping_sub(1)).collect();
    let mut gen: Vec<u64> = vec![0; d];
    let mut alive: Vec<bool> = vec![true; d];

    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct Entry(
        u64,   /*gap bits (total_cmp key)*/
        usize, /*left idx*/
        u64,   /*gen sum*/
    );
    let gap_key = |g: f64| -> u64 {
        // total_cmp-compatible ordering for non-negative floats.
        g.to_bits()
    };
    let mut heap: BinaryHeap<Reverse<Entry>> = BinaryHeap::new();
    let centroid = |i: usize, sum: &[f64], cnt: &[u64]| sum[i] / cnt[i] as f64;
    for i in 0..d.saturating_sub(1) {
        let g = (centroid(i + 1, &sum, &cnt) - centroid(i, &sum, &cnt)).abs();
        heap.push(Reverse(Entry(gap_key(g), i, 0)));
    }
    while remaining > 0 {
        let Some(Reverse(Entry(_, left, gsum))) = heap.pop() else {
            break;
        };
        if !alive[left] {
            continue;
        }
        let right = next[left];
        if right >= d || !alive[right] {
            continue;
        }
        if gen[left] + gen[right] != gsum {
            continue; // stale entry
        }
        // Merge right into left.
        sum[left] += sum[right];
        cnt[left] += cnt[right];
        if mn[right] < mn[left] {
            mn[left] = mn[right];
        }
        if mx[right] > mx[left] {
            mx[left] = mx[right];
        }
        alive[right] = false;
        let rr = next[right];
        next[left] = rr;
        if rr < d {
            prev[rr] = left;
        }
        gen[left] += 1;
        remaining -= 1;
        // Refresh neighbour gaps.
        let pl = prev[left];
        if pl != usize::MAX && pl < d && alive[pl] {
            let g = (centroid(left, &sum, &cnt) - centroid(pl, &sum, &cnt)).abs();
            heap.push(Reverse(Entry(gap_key(g), pl, gen[pl] + gen[left])));
        }
        if rr < d && alive[rr] {
            let g = (centroid(rr, &sum, &cnt) - centroid(left, &sum, &cnt)).abs();
            heap.push(Reverse(Entry(gap_key(g), left, gen[left] + gen[rr])));
        }
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    // Find the first alive bucket.
    while i < d && !alive[i] {
        i += 1;
    }
    while i < d {
        out.push(VwhBucket {
            min: mn[i],
            max: mx[i],
            sum: sum[i],
            count: cnt[i],
        });
        i = next[i];
        while i < d && !alive[i] {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod range_kw_tests {
    use super::*;
    use xerj_storage::doc_values::KeywordColumn;

    #[test]
    fn value_count_emission_keeps_reduction_marker() {
        let empty = MetricAcc::default();
        assert_eq!(
            FastCtx::emit_metric(MetricKind::ValueCount, &empty),
            json!({"value": 0, "__xy_agg__": "value_count"})
        );
        let mut acc = MetricAcc::default();
        acc.add(1.0);
        acc.add(2.0);
        assert_eq!(
            FastCtx::emit_metric(MetricKind::ValueCount, &acc),
            json!({"value": 2, "__xy_agg__": "value_count"})
        );
    }

    #[tokio::test]
    async fn extended_stats_emission_keeps_custom_sigma_for_reduction() {
        use xerj_storage::doc_values::NumericColumn;
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_str().unwrap().to_string();
        let engine = crate::Engine::new(config).unwrap();
        engine
            .create_index("sigma-test", xerj_common::types::Schema::empty())
            .unwrap();
        let idx = engine.get_index("sigma-test").unwrap();
        let bool_fields = std::collections::HashSet::new();
        let mapped = mapped_fields(&["n"]);
        let mut cols = std::collections::BTreeMap::new();
        cols.insert(
            "n".to_string(),
            Column::Numeric(NumericColumn::from_iter(
                [1.0_f64, 2.0].into_iter().map(|v| Some(v.to_bits() as i64)),
            )),
        );
        let mut seg = seg_with_cols(cols);
        seg.docs = 2;
        let mut ctx = FastCtx {
            idx: &idx,
            segs: vec![seg],
            mem_docs: std::sync::OnceLock::new(),
            needs_owned_mem: false,
            bool_fields: &bool_fields,
            mapped_fields: &mapped,
            top_filter: None,
            top_filter_query: None,
            top_filter_mem_preds: None,
            mem_filtered: std::sync::OnceLock::new(),
            mem_live_gate: None,
        };
        let params = json!({"field":"n", "sigma":3.0});
        let populated = ctx.exec_extended_stats(&params).unwrap();
        assert_eq!(populated["count"], 2);
        assert_eq!(populated["__xy_sigma__"], 3.0);
        assert_eq!(populated["std_deviation_bounds"]["upper"], 3.0);
        let mut empty_cols = std::collections::BTreeMap::new();
        empty_cols.insert(
            "n".to_string(),
            Column::Numeric(NumericColumn::from_iter(std::iter::empty::<Option<i64>>())),
        );
        let mut empty_seg = seg_with_cols(empty_cols);
        empty_seg.docs = 0;
        ctx.segs = vec![empty_seg];
        let empty = ctx.exec_extended_stats(&params).unwrap();
        assert_eq!(empty["count"], 0);
        assert_eq!(empty["__xy_sigma__"], 3.0);
        assert_eq!(empty["variance"], Value::Null);
    }

    /// Columnar `exec_date_histogram` must bucket a fixed `1w` on the
    /// epoch-anchored grid (Thursday start), not the Monday-start
    /// calendar week, and `calendar_interval: 1w` must keep the Monday
    /// start. Regression test for #3344.
    #[tokio::test]
    async fn date_histogram_fixed_interval_week_is_epoch_anchored() {
        use xerj_storage::doc_values::NumericColumn;
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_str().unwrap().to_string();
        let engine = crate::Engine::new(config).unwrap();
        engine
            .create_index("dh-test", xerj_common::types::Schema::empty())
            .unwrap();
        let idx = engine.get_index("dh-test").unwrap();
        let bool_fields = std::collections::HashSet::new();
        let mapped = mapped_fields(&["ts"]);
        // One doc: Monday 2026-11-16T12:00:00Z (1794830400000).
        let mut cols = std::collections::BTreeMap::new();
        cols.insert(
            "ts".to_string(),
            Column::Numeric(NumericColumn::from_iter(
                [1794830400000f64]
                    .into_iter()
                    .map(|v| Some(v.to_bits() as i64)),
            )),
        );
        let seg = seg_with_cols(cols);
        let ctx = FastCtx {
            idx: &idx,
            segs: vec![seg],
            mem_docs: std::sync::OnceLock::new(),
            needs_owned_mem: false,
            bool_fields: &bool_fields,
            mapped_fields: &mapped,
            top_filter: None,
            top_filter_query: None,
            top_filter_mem_preds: None,
            mem_filtered: std::sync::OnceLock::new(),
            mem_live_gate: None,
        };
        let fixed = ctx
            .exec_date_histogram(&json!({"field": "ts", "fixed_interval": "1w"}), None)
            .expect("fixed 1w must be served by the fast path");
        let buckets = fixed["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1, "one bucket expected, got {fixed}");
        assert_eq!(
            buckets[0]["key"], 1794441600000i64,
            "fixed 1w bucket must start Thu 2026-11-12, got {fixed}"
        );
        let calendar = ctx
            .exec_date_histogram(&json!({"field": "ts", "calendar_interval": "1w"}), None)
            .expect("calendar 1w must be served by the fast path");
        let buckets = calendar["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1, "one bucket expected, got {calendar}");
        assert_eq!(
            buckets[0]["key"], 1794787200000i64,
            "calendar 1w bucket must start Mon 2026-11-16, got {calendar}"
        );
        // A fixed interval using a calendar-only unit bails to the brute
        // path, which rejects it.
        assert!(
            ctx.exec_date_histogram(&json!({"field": "ts", "fixed_interval": "1M"}), None)
                .is_none(),
            "fixed 1M must bail to the brute path for rejection"
        );
    }

    /// Canonical RFC3339 timestamps, 24 chars — the shape the query parser
    /// emits and the ingest path normalises to.
    fn ts(day: u32, hour: u32) -> String {
        format!("2026-06-{day:02}T{hour:02}:00:00.000Z")
    }

    /// One doc per (day, hour) over 3 days × 24 hours.
    fn cols() -> std::collections::BTreeMap<String, Column> {
        let mut vals: Vec<Option<String>> = Vec::new();
        for day in 1..=3u32 {
            for hour in 0..24u32 {
                vals.push(Some(ts(day, hour)));
            }
        }
        let k = KeywordColumn::from_iter(vals).expect("build column");
        let mut m = std::collections::BTreeMap::new();
        m.insert("ts".to_string(), Column::Keyword(k));
        m
    }

    // Regression: a text field's auto-created `.keyword` multi-field shares
    // the *same* on-disk column, stored under the parent's (unsuffixed)
    // name — confirmed on a real flushed segment, where only `extension.*`
    // files exist on disk, never `extension.keyword.*`. Before `SegEntry::col`
    // existed, every fast-path aggregation (terms, cardinality, ...) did a
    // raw `cols.get("extension.keyword")`, found nothing, and silently
    // treated the segment as having zero rows for that field — every
    // `<field>.keyword` aggregation over a flushed segment returned empty
    // buckets despite the data being right there under `<field>`. Found
    // live: the Kibana/OSD sample "Logs" dashboard's `extension.keyword`,
    // `geo.dest`-adjacent, and `response.keyword` terms panels all went
    // empty once their segment was flushed (memtable-only queries were
    // fine, since the brute-force path already had this `.keyword`
    // fallback for `_source`-walking).
    #[test]
    fn col_falls_back_to_keyword_multi_field_parent() {
        let k = KeywordColumn::from_iter(vec![Some("css".to_string()), Some("gz".to_string())])
            .expect("build column");
        let mut m = std::collections::BTreeMap::new();
        m.insert("extension".to_string(), Column::Keyword(k));
        let seg = SegEntry {
            id: Cow::Borrowed("seg1"),
            cols: crate::segment_cache_budget::CacheResident::uncached(m),
            docs: 2,
            ghosts: None,
            row_map: None,
        };
        assert!(
            seg.col("extension").is_some(),
            "direct field lookup must still work"
        );
        assert!(
            seg.col("extension.keyword").is_some(),
            "must fall back to the parent column when the exact `.keyword` name has none"
        );
        // Resolution stays narrow on purpose (#120). Widening `dv_col` would
        // make the fast path CLAIM shapes it cannot prove byte-identical —
        // key typing, bool rendering and composite key kinds all key off the
        // requested name — and there is no single brute behaviour to widen
        // TO: `index.rs::get_field_value` (top-level query filters) strips
        // trailing segments RECURSIVELY, `aggs::get_nested_field` (agg
        // targets, `filters` leaves) strips exactly one, and
        // `extract_array_path_values` (just before it) strips `.keyword`
        // only. So the
        // contract is: resolve exactly, and BAIL to brute for anything else,
        // which is right against all three because after a bail the request
        // is answered by whichever of them it would have been measured
        // against. `dotted_suffix_diverges_from_brute` is the other half —
        // see `multi_field_suffixes_diverge_from_brute_at_any_depth` below.
        assert!(
            seg.col("extension.nonsense").is_none(),
            "must not fall back for suffixes other than `.keyword`"
        );
    }

    /// #120: a multi-field suffix resolves on a brute path but not on the
    /// columnar one, and NOT only at one level of suffixing.
    /// `index.rs::get_field_value` — the resolver a top-level query filter
    /// is measured against — recurses on the parent, so it strips trailing
    /// segments until something leaf-valued answers: `extension.raw.raw`,
    /// `extension.keyword.raw` and `extension.raw.raw.raw` all read
    /// `extension`'s string. Every one of those must be reported so callers
    /// bail, instead of being read as "this segment holds no such data".
    #[test]
    fn multi_field_suffixes_diverge_from_brute_at_any_depth() {
        let k = KeywordColumn::from_iter(vec![Some("css".to_string()), Some("gz".to_string())])
            .expect("build column");
        let mut m = std::collections::BTreeMap::new();
        m.insert("extension".to_string(), Column::Keyword(k));
        for field in [
            "extension.raw",
            "extension.sort",
            "extension.en",
            // Doubly and triply suffixed: `get_field_value`'s fallback is
            // `get_field_value(source, &field[..idx])`, i.e. recursive, so a
            // bail keyed on the IMMEDIATE parent alone still failed closed
            // here — the blocker this test exists for.
            "extension.raw.raw",
            "extension.keyword.raw",
            "extension.raw.keyword",
            "extension.keyword.keyword",
            "extension.raw.raw.raw",
        ] {
            assert!(
                dotted_suffix_diverges_from_brute(&m, field),
                "brute resolves `{field}` to the `extension` column; the fast \
                 path cannot, so it must bail rather than report an empty segment"
            );
        }
        assert!(
            !dotted_suffix_diverges_from_brute(&m, "extension"),
            "the exact name resolves — nothing to bail for"
        );
        assert!(
            !dotted_suffix_diverges_from_brute(&m, "extension.keyword"),
            "`.keyword` already resolves through `dv_col`'s parent fallback"
        );
        assert!(
            !dotted_suffix_diverges_from_brute(&m, "group"),
            "an undotted absent field is a genuine absence"
        );
        // The control that stops the fix degenerating into "every dotted
        // field goes brute". These names are GENUINELY ABSENT — no `nosuchfield`
        // or `a` value exists — so brute's `get_field_value` recursion finds
        // nothing too and the fast path's empty answer is correct. This is the
        // one case where "no ancestor column" and "brute finds nothing" line
        // up; a PRESENT nested-object value (`geo.city`) also has no ancestor
        // column but brute DOES resolve it, which is the separate divergence
        // called out on `dotted_suffix_diverges_from_brute` and not covered
        // here.
        for field in ["nosuchfield.raw", "nosuchfield.raw.raw", "a.b.c.d"] {
            assert!(
                !dotted_suffix_diverges_from_brute(&m, field),
                "`{field}` is genuinely absent — brute finds nothing too, so \
                 an empty answer is correct and bailing would be wasted work"
            );
        }
    }

    /// The predicate half: a miss that a brute path WOULD resolve is not a
    /// `SegPred::Never` (an assertion that the segment matches nothing) but a
    /// bail. `filters`/`filter`/top-level-query predicates all route through
    /// `resolve_pred`, so this one gate covers every predicate site.
    #[test]
    fn suffixed_predicate_bails_instead_of_matching_nothing() {
        let k = KeywordColumn::from_iter(vec![Some("css".to_string()), Some("gz".to_string())])
            .expect("build column");
        let mut cols = std::collections::BTreeMap::new();
        cols.insert("extension".to_string(), Column::Keyword(k));
        // `resolve_pred` now routes a column miss through
        // `field_needs_brute_fallback`, which scans the whole segment set for
        // the ancestor column, so the fixture must be a real segment.
        let segs = vec![seg_with_cols(cols)];
        let mapped = mapped_fields(&["extension"]);
        for field in [
            "extension.raw",
            "extension.raw.raw",
            "extension.keyword.raw",
            "extension.raw.keyword",
            "extension.raw.raw.raw",
        ] {
            let pred = Pred::TermKw {
                field: field.into(),
                value: "css".into(),
            };
            assert!(
                resolve_pred(&segs[0].cols, &pred, &segs, &mapped).is_none(),
                "`{field}` must bail the request to brute, not resolve to Never"
            );
        }
        // Still `Never` (not a bail) where brute genuinely finds nothing.
        let absent = Pred::TermKw {
            field: "nosuchfield.raw".into(),
            value: "css".into(),
        };
        assert!(
            matches!(
                resolve_pred(&segs[0].cols, &absent, &segs, &mapped),
                Some(SegPred::Never)
            ),
            "a genuinely absent dotted field must stay on the fast path as Never"
        );
    }

    /// Agg TARGETS bail through `field_needs_brute_fallback` / the
    /// `seg_field_kind` gate rather than skipping the segment. This asserts
    /// the first of those; the integration suite
    /// (`tests/fast_aggs_multifield_suffix.rs`) covers the executors.
    #[test]
    fn suffixed_agg_target_needs_brute_fallback() {
        let build = || {
            let mut cols = std::collections::BTreeMap::new();
            cols.insert(
                "extension".to_string(),
                Column::Keyword(KeywordColumn::from_iter(vec![Some("css".to_string())]).unwrap()),
            );
            seg_with_cols(cols)
        };
        for field in [
            "extension.raw",
            "extension.raw.raw",
            "extension.keyword.raw",
            "extension.raw.raw.raw",
        ] {
            assert!(
                field_needs_brute_fallback(field, &[build()], &mapped_fields(&[])),
                "a `terms`/metric target on `{field}` must bail to brute — the \
                 executors `continue` past a column-less segment, so it would \
                 otherwise be built from the memtable alone"
            );
        }
        assert!(
            !field_needs_brute_fallback("nosuchfield.raw", &[build()], &mapped_fields(&[])),
            "a dotted field with no ancestor column anywhere is a genuine \
             absence and must stay on the fast path"
        );
    }

    fn seg_with_cols(cols: std::collections::BTreeMap<String, Column>) -> SegEntry<'static> {
        SegEntry {
            id: Cow::Borrowed("seg1"),
            cols: crate::segment_cache_budget::CacheResident::uncached(cols),
            docs: 1,
            ghosts: None,
            row_map: None,
        }
    }

    fn mapped_fields(names: &[&str]) -> MappedFields {
        MappedFields {
            names: names.iter().map(|s| s.to_string()).collect(),
            unmapped_means_absent: true,
        }
    }

    /// #3514: under `dynamic: false` an unmapped root is not proof of
    /// absence, so a name no segment carries a column for bails to brute,
    /// while a fully covered name stays on the fast path.
    #[test]
    fn unmapped_root_bails_when_unmapped_does_not_mean_absent() {
        let mut cols = std::collections::BTreeMap::new();
        cols.insert(
            "n".to_string(),
            Column::Numeric(NumericColumn::from_iter(vec![Some(1)])),
        );
        let seg = seg_with_cols(cols);
        let open = MappedFields {
            unmapped_means_absent: false,
            ..MappedFields::default()
        };
        assert!(field_needs_brute_fallback(
            "obj.r",
            std::slice::from_ref(&seg),
            &open
        ));
        assert!(field_needs_brute_fallback(
            "r",
            std::slice::from_ref(&seg),
            &open
        ));
        assert!(!field_needs_brute_fallback(
            "n",
            std::slice::from_ref(&seg),
            &open
        ));
        assert!(!field_needs_brute_fallback(
            "obj.r",
            std::slice::from_ref(&seg),
            &mapped_fields(&[])
        ));
    }

    // Regression: a genuinely nested JSON field (`geo.dest`, `machine.ram`)
    // has no column of its own at all — only its scalar leaves might, and
    // nested JSON leaves never become top-level columns in the first place,
    // so even the parent object's own name never resolves via `col()`
    // either (proven live: `col("geo")` returned `None` on a real index
    // despite `geo` being mapped `object`). The only reliable signal is the
    // SCHEMA: is the dotted path's root mapped `object`/`nested`?
    // `field_needs_brute_fallback` is the guard that makes `exec_agg` bail
    // to the correct brute-force path for these instead of silently
    // returning empty buckets / null metrics through the fast path. Found
    // live: `geo.dest` terms, `machine.ram` avg, and the doubly-nested
    // `machine.os.keyword` terms all went empty/null through fast_aggs on
    // real Kibana/OSD sample dashboards, while the identical query against
    // the brute-force path returned real data.
    #[test]
    fn nested_field_with_object_root_in_schema_needs_fallback() {
        let cols = std::collections::BTreeMap::new();
        let seg = seg_with_cols(cols);
        assert!(
            field_needs_brute_fallback("geo.dest", &[seg], &mapped_fields(&["geo"])),
            "geo.dest has no column of its own and geo is mapped object — must bail to brute force"
        );
    }

    /// The doubly-nested case (`machine.os.keyword`): only the TOP-LEVEL
    /// root (`machine`) needs to be mapped `object` — any depth below an
    /// object field is equally unreachable by the columnar path, so a
    /// single root check covers doubly (or deeper) nested paths too.
    #[test]
    fn doubly_nested_keyword_field_needs_fallback() {
        let cols = std::collections::BTreeMap::new();
        let seg = seg_with_cols(cols);
        assert!(
            field_needs_brute_fallback("machine.os.keyword", &[seg], &mapped_fields(&["machine"])),
            "machine.os.keyword's root (machine) is mapped object — must bail to brute force"
        );
    }

    /// A genuinely absent field (never indexed at all, e.g. a typo) must
    /// NOT be flagged — its root isn't mapped `object` (it isn't mapped at
    /// all), so the fast path's normal empty-result behavior is correct ES
    /// semantics, and forcing a brute-force fallback would just be wasted
    /// work for a legitimately-empty answer.
    #[test]
    fn genuinely_absent_dotted_field_does_not_need_fallback() {
        let cols = std::collections::BTreeMap::new();
        let seg = seg_with_cols(cols);
        assert!(
            !field_needs_brute_fallback("nonexistent.field", &[seg], &mapped_fields(&["geo"])),
            "the field's root isn't mapped object at all — a real absence, not a nested-path gap"
        );
    }

    /// A flat field that the schema does NOT map is a genuine absence — no
    /// column, no `_source` value for brute to find either — so it is never
    /// flagged and stays on the fast path as a real empty result.
    #[test]
    fn unmapped_flat_field_does_not_need_fallback() {
        let cols = std::collections::BTreeMap::new();
        let seg = seg_with_cols(cols);
        assert!(!field_needs_brute_fallback(
            "extension",
            &[seg],
            &mapped_fields(&[])
        ));
    }

    /// #128: a TOP-LEVEL field the schema maps but whose column was SUPPRESSED
    /// in every segment (an array-poisoned multi-valued field like `tags`, for
    /// which `build_doc_value_columns` ships no column) must bail — brute's
    /// `get_field_value` reads the `_source` array, so a columnar `Never`
    /// would report empty where brute reports data. Both the flat name and its
    /// `.raw` multi-field are covered, because the schema check keys off the
    /// top-level root.
    #[test]
    fn suppressed_top_level_array_field_needs_fallback() {
        let seg = seg_with_cols(std::collections::BTreeMap::new());
        for field in ["tags", "tags.raw"] {
            assert!(
                field_needs_brute_fallback(
                    field,
                    &[seg_with_cols(std::collections::BTreeMap::new())],
                    &mapped_fields(&["tags"])
                ),
                "`{field}` is a suppressed multi-valued field — brute resolves \
                 it, so the columnar path must bail"
            );
        }
        // Control: a genuinely unmapped sibling stays fast.
        assert!(!field_needs_brute_fallback(
            "nosuch.raw",
            &[seg],
            &mapped_fields(&["tags"])
        ));
    }

    /// #143: array suppression is PER-SEGMENT — `build_doc_value_columns`
    /// drops the column for exactly the segments whose docs hold arrays under
    /// the field — so a scalar-only segment carrying the column proves
    /// nothing about the others.  The executors `continue` past a column-less
    /// segment, so anything short of FULL coverage must bail: the old
    /// "ANY segment has it" check silently dropped the suppressed segment's
    /// docs from terms buckets, predicates and metric folds.
    #[test]
    fn mixed_segment_suppressed_field_needs_fallback() {
        let covered = || {
            let mut cols = std::collections::BTreeMap::new();
            cols.insert(
                "tags".to_string(),
                Column::Keyword(KeywordColumn::from_iter(vec![Some("a".to_string())]).unwrap()),
            );
            cols.insert(
                "score".to_string(),
                Column::Numeric(NumericColumn::from_iter(vec![Some(
                    5.0_f64.to_bits() as i64
                )])),
            );
            seg_with_cols(cols)
        };
        let suppressed = || seg_with_cols(std::collections::BTreeMap::new());
        let mapped = mapped_fields(&["tags", "score"]);
        // `tags.keyword` resolves through `dv_col`'s parent fallback in the
        // covered segment but not in the suppressed one, so it must bail the
        // same way the flat name does; `score` is the numeric-metric analogue.
        for field in ["tags", "tags.keyword", "score"] {
            assert!(
                field_needs_brute_fallback(field, &[covered(), suppressed()], &mapped),
                "`{field}` has no column in ONE segment while that segment's \
                 docs still exist — a single covered segment must not veto \
                 the bail"
            );
        }
        // Controls, both sides of the line:
        // full coverage stays fast — this is the common all-scalar corpus and
        // the perf-preserving half of the fix;
        assert!(
            !field_needs_brute_fallback("tags", &[covered(), covered()], &mapped),
            "a column present in EVERY segment needs no fallback"
        );
        // and an UNMAPPED name missing from a segment is a genuine absence
        // (never indexed — dynamic mapping would have mapped it), so it stays
        // on the fast path as a real empty result rather than paying brute.
        assert!(
            !field_needs_brute_fallback("unmapped", &[covered(), suppressed()], &mapped),
            "an unmapped name is genuinely absent — partial coverage of OTHER \
             fields must not send it to brute"
        );
    }

    /// The predicate half of #143: resolving a term predicate against the
    /// SUPPRESSED segment's columns must bail the request (`None`), not
    /// assert `SegPred::Never` — that segment's `_source` arrays hold rows
    /// brute matches.
    #[test]
    fn mixed_segment_suppressed_predicate_bails_instead_of_matching_nothing() {
        let mut cols = std::collections::BTreeMap::new();
        cols.insert(
            "tags".to_string(),
            Column::Keyword(KeywordColumn::from_iter(vec![Some("a".to_string())]).unwrap()),
        );
        let segs = vec![
            seg_with_cols(cols),
            seg_with_cols(std::collections::BTreeMap::new()),
        ];
        let mapped = mapped_fields(&["tags"]);
        let pred = Pred::TermKw {
            field: "tags".into(),
            value: "b".into(),
        };
        assert!(
            resolve_pred(&segs[1].cols, &pred, &segs, &mapped).is_none(),
            "the suppressed segment's rows can match `tags:b` — the miss must \
             bail to brute, not resolve to Never"
        );
    }

    /// #3444: a live-row view keeps every column the plan can reach — the
    /// named field, the parent of a `.keyword` name, dotted ancestors and
    /// descendants — copies everything when a script is present, and maps
    /// view rows back to the physical rows behind them.
    #[test]
    fn live_row_view_keeps_reachable_columns_and_maps_rows() {
        let aggs = json!({
            "a": { "terms": { "field": "ext.keyword" },
                   "aggs": { "m": { "avg": { "field": "geo.lat" } } } }
        });
        let filter = json!({ "term": { "status": "ok" } });
        let names = referenced_strings(&aggs, Some(&filter)).unwrap();
        for col in [
            "ext",
            "ext.keyword",
            "geo",
            "geo.lat",
            "geo.lat.x",
            "status",
        ] {
            assert!(column_is_referenced(col, &names), "{col}");
        }
        for col in ["extension", "geo_lat", "stat", "other"] {
            assert!(!column_is_referenced(col, &names), "{col}");
        }
        let scripted = json!({ "s": { "sum": { "script": "doc['x'].value" } } });
        assert!(referenced_strings(&scripted, None).is_none());

        let mut cols = std::collections::BTreeMap::new();
        cols.insert(
            "ext".to_string(),
            Column::Keyword(
                KeywordColumn::from_iter(["a", "b", "a", "c"].map(|s| Some(s.to_string())))
                    .unwrap(),
            ),
        );
        cols.insert(
            "unused".to_string(),
            Column::Numeric(NumericColumn::from_iter([
                Some(1),
                Some(2),
                Some(3),
                Some(4),
            ])),
        );
        let resident = crate::segment_cache_budget::CacheResident::uncached(cols);
        // Rows 0 and 2 are ghosts.
        let ghosts = vec![0b0101u64];
        let (entry, bytes) = live_row_view("seg1", &resident, 4, &ghosts, &Some(names)).unwrap();
        assert_eq!(entry.docs, 2);
        assert!(bytes > 0);
        assert_eq!(entry.row_map.as_deref(), Some(&vec![1u32, 3]));
        assert!(
            entry.col("unused").is_none(),
            "unreferenced columns are not copied"
        );
        let Some(Column::Keyword(k)) = entry.col("ext.keyword") else {
            panic!("ext column");
        };
        assert_eq!(k.terms, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(k.per_ord_count, vec![1, 1]);
    }

    /// The already-fixed `.keyword` multi-field case (`extension.keyword`)
    /// must NOT be flagged — `SegEntry::col` already resolves it via the
    /// `.keyword`-stripped fallback (the physical-column check short-circuits
    /// before the schema probe), so the fast path stays fast for this shape
    /// exactly as before this guard was added.
    #[test]
    fn keyword_multi_field_does_not_need_fallback() {
        let mut cols = std::collections::BTreeMap::new();
        cols.insert(
            "extension".to_string(),
            Column::Keyword(KeywordColumn::from_iter(vec![Some("css".to_string())]).unwrap()),
        );
        let seg = seg_with_cols(cols);
        assert!(!field_needs_brute_fallback(
            "extension.keyword",
            &[seg],
            &mapped_fields(&[])
        ));
    }

    /// A dotted field whose root DOES resolve as a physical column (the
    /// pre-existing `.keyword`-stripping case from #99) must not be flagged
    /// even if that root also happens to be schema-mapped `object` — the
    /// physical-column check runs first and already proves the fast path
    /// can serve it.
    #[test]
    fn field_resolving_via_physical_column_short_circuits_schema_check() {
        let mut cols = std::collections::BTreeMap::new();
        cols.insert(
            "geo".to_string(),
            Column::Keyword(KeywordColumn::from_iter(vec![Some("blob".to_string())]).unwrap()),
        );
        let seg = seg_with_cols(cols);
        assert!(!field_needs_brute_fallback(
            "geo.keyword",
            &[seg],
            &mapped_fields(&["geo"])
        ));
    }

    fn count(pred: &Pred, cols: &std::collections::BTreeMap<String, Column>, docs: u32) -> u64 {
        // These fixtures all resolve (or bail inside `resolve_pred` on a
        // type/width gate), never through the column-miss path, so the
        // segment set and schema map are unused here.
        let sp = resolve_pred(cols, pred, &[], &MappedFields::default()).expect("resolvable");
        let by_count = seg_pred_count(&sp, docs);
        let by_scan = (0..docs).filter(|r| seg_pred_matches(&sp, *r)).count() as u64;
        assert_eq!(by_count, by_scan, "seg_pred_count disagrees with row scan");
        by_count
    }

    fn rng(lo: Option<&str>, lo_incl: bool, hi: Option<&str>, hi_incl: bool) -> Pred {
        Pred::RangeKw {
            field: "ts".into(),
            lo: lo.map(str::to_string),
            lo_incl,
            hi: hi.map(str::to_string),
            hi_incl,
        }
    }

    #[test]
    fn half_open_day_window_is_exact() {
        let c = cols();
        // [day2 00:00, day3 00:00) == all 24 hours of day 2.
        let p = rng(Some(&ts(2, 0)), true, Some(&ts(3, 0)), false);
        assert_eq!(count(&p, &c, 72), 24);
    }

    #[test]
    fn inclusive_upper_includes_the_boundary_instant() {
        let c = cols();
        let p = rng(Some(&ts(2, 0)), true, Some(&ts(2, 23)), true);
        assert_eq!(count(&p, &c, 72), 24);
        // Exclusive upper drops exactly the last hour.
        let p = rng(Some(&ts(2, 0)), true, Some(&ts(2, 23)), false);
        assert_eq!(count(&p, &c, 72), 23);
    }

    #[test]
    fn exclusive_lower_drops_the_boundary_instant() {
        let c = cols();
        let p = rng(Some(&ts(2, 0)), false, Some(&ts(3, 0)), false);
        assert_eq!(count(&p, &c, 72), 23);
    }

    #[test]
    fn open_ended_bounds() {
        let c = cols();
        assert_eq!(count(&rng(None, true, Some(&ts(2, 0)), false), &c, 72), 24);
        assert_eq!(count(&rng(Some(&ts(3, 0)), true, None, true), &c, 72), 24);
        assert_eq!(count(&rng(None, true, None, true), &c, 72), 72);
    }

    #[test]
    fn empty_and_out_of_range_windows() {
        let c = cols();
        assert_eq!(
            count(
                &rng(Some("2026-07-01T00:00:00.000Z"), true, None, true),
                &c,
                72
            ),
            0
        );
        assert_eq!(
            count(
                &rng(None, true, Some("2026-05-01T00:00:00.000Z"), false),
                &c,
                72
            ),
            0
        );
    }

    /// The order-safety gate: a dictionary mixing widths (a hand-indexed
    /// `"2026-06-02"` next to full timestamps) must BAIL, not mis-range.
    #[test]
    fn ragged_dictionary_bails_to_brute() {
        let mut vals: Vec<Option<String>> = (0..24).map(|h| Some(ts(2, h))).collect();
        vals.push(Some("2026-06-02".to_string()));
        let k = KeywordColumn::from_iter(vals).expect("build column");
        let mut m = std::collections::BTreeMap::new();
        m.insert("ts".to_string(), Column::Keyword(k));
        let p = rng(Some(&ts(2, 0)), true, Some(&ts(3, 0)), false);
        assert!(
            resolve_pred(&m, &p, &[], &MappedFields::default()).is_none(),
            "ragged dictionary must bail"
        );
    }

    /// A bound whose width disagrees with the dictionary must bail too.
    #[test]
    fn unnormalised_bound_bails_to_brute() {
        let c = cols();
        let p = rng(Some("2026-06-02"), true, Some("2026-06-03"), false);
        assert!(
            resolve_pred(&c, &p, &[], &MappedFields::default()).is_none(),
            "short bound must bail"
        );
    }

    /// A numeric column under a lexicographic range must bail (the date/keyword
    /// split is decided by the stored JSON type, not the mapping).
    #[test]
    fn numeric_column_bails() {
        use xerj_storage::doc_values::NumericColumn;
        let mut m = std::collections::BTreeMap::new();
        let n = NumericColumn::from_iter((0..10).map(|i| Some((i as f64).to_bits() as i64)));
        m.insert("ts".to_string(), Column::Numeric(n));
        let p = rng(Some(&ts(2, 0)), true, None, true);
        assert!(resolve_pred(&m, &p, &[], &MappedFields::default()).is_none());
    }

    /// #3466: `query_node_to_agg_filter` hands a numeric `term` over as the
    /// point range `[N, N]`. On a numeric column that is exactly the rows
    /// holding `N`; a column that is not numeric must bail, not compare
    /// strings.
    #[test]
    fn point_range_serves_numeric_columns_and_bails_on_the_rest() {
        use xerj_storage::doc_values::NumericColumn;
        let pred = compile_top_pred(&json!({ "range": { "g": { "gte": 1, "lte": 1 } } }))
            .expect("a point range compiles");
        let mut numeric = std::collections::BTreeMap::new();
        let n =
            NumericColumn::from_iter((0..8u32).map(|i| Some(f64::from(i % 4).to_bits() as i64)));
        numeric.insert("g".to_string(), Column::Numeric(n));
        assert_eq!(count(&pred, &numeric, 8), 2);

        let mut keyword = std::collections::BTreeMap::new();
        let k = KeywordColumn::from_iter((0..8u32).map(|i| Some((i % 4).to_string())))
            .expect("build column");
        keyword.insert("g".to_string(), Column::Keyword(k));
        assert!(
            resolve_pred(&keyword, &pred, &[], &MappedFields::default()).is_none(),
            "a keyword column must bail"
        );
    }

    /// Regression: the *predicate* resolver must apply the same `.keyword`
    /// fallback as the agg targets do.
    ///
    /// `SegEntry::col` gained the fallback while the four lookups inside
    /// `resolve_pred` kept a raw map probe, and a miss there resolves to
    /// `SegPred::Never` — an assertion that the segment holds no matching
    /// row. So a filter on `<field>.keyword` matched nothing in any flushed
    /// segment while the memtable arm matched correctly: not an error, just
    /// a small wrong number (measured: `filters` on `extension.keyword`
    /// reported the 200 memtable docs out of 3 200, and a top-level
    /// `term group.keyword=b` query reported 0 hits out of 6 000).
    ///
    /// Every predicate variant that carries a field name is covered, since
    /// each one owned its own copy of the lookup.
    #[test]
    fn resolve_pred_falls_back_to_keyword_multi_field_parent() {
        use xerj_storage::doc_values::NumericColumn;
        let mut m = std::collections::BTreeMap::new();
        // Two docs under the parent name `extension` — exactly how a
        // flushed segment stores a text field's `.keyword` multi-field.
        m.insert(
            "extension".to_string(),
            Column::Keyword(
                // Equal-width terms: `Pred::RangeKw` refuses a ragged
                // dictionary outright (see `ragged_dictionary_bails_to_brute`),
                // and this fixture must reach the lookup, not that gate.
                KeywordColumn::from_iter(vec![Some("css".to_string()), Some("zip".to_string())])
                    .expect("build column"),
            ),
        );
        m.insert(
            "v".to_string(),
            Column::Numeric(NumericColumn::from_iter(
                [1.0f64, 2.0].iter().map(|f| Some(f.to_bits() as i64)),
            )),
        );

        let cases: Vec<(&str, Pred, Pred, u64)> = vec![
            (
                "term",
                Pred::TermKw {
                    field: "extension".into(),
                    value: "css".into(),
                },
                Pred::TermKw {
                    field: "extension.keyword".into(),
                    value: "css".into(),
                },
                1,
            ),
            (
                "terms",
                Pred::TermsKw {
                    field: "extension".into(),
                    values: vec!["css".into(), "zip".into()],
                },
                Pred::TermsKw {
                    field: "extension.keyword".into(),
                    values: vec!["css".into(), "zip".into()],
                },
                2,
            ),
            (
                "keyword range",
                Pred::RangeKw {
                    field: "extension".into(),
                    lo: Some("css".into()),
                    lo_incl: true,
                    hi: None,
                    hi_incl: true,
                },
                Pred::RangeKw {
                    field: "extension.keyword".into(),
                    lo: Some("css".into()),
                    lo_incl: true,
                    hi: None,
                    hi_incl: true,
                },
                2,
            ),
            (
                "numeric range",
                Pred::RangeNum {
                    field: "v".into(),
                    lo: 2.0,
                    lo_incl: true,
                    hi: f64::INFINITY,
                    hi_incl: true,
                },
                Pred::RangeNum {
                    field: "v.keyword".into(),
                    lo: 2.0,
                    lo_incl: true,
                    hi: f64::INFINITY,
                    hi_incl: true,
                },
                1,
            ),
        ];

        for (what, parent, suffixed, expect) in cases {
            assert_eq!(
                count(&parent, &m, 2),
                expect,
                "{what}: parent-name baseline"
            );
            assert_eq!(
                count(&suffixed, &m, 2),
                expect,
                "{what} on `<field>.keyword` must resolve against the parent's \
                 column, not fail closed to `Never`"
            );
        }
    }

    /// The fallback must not paper over a genuinely absent field: a
    /// predicate on a column this segment simply does not have still
    /// resolves to `Never` (correct — no row can match).
    #[test]
    fn resolve_pred_still_never_matches_an_absent_field() {
        let c = cols();
        let p = Pred::TermKw {
            field: "nope.keyword".into(),
            value: "x".into(),
        };
        assert!(matches!(
            resolve_pred(&c, &p, &[], &MappedFields::default()).expect("resolvable"),
            SegPred::Never
        ));
    }
}

/// #3467: the live-row view cache serves a repeat query, keeps a segment's
/// view across writes that leave that segment alone, rebuilds it when a row
/// of the segment is deleted or overwritten, and drops it when a merge
/// retires the segment. Every step checks the aggregation is still exact.
#[cfg(test)]
mod live_view_cache_tests {
    use super::super::Index;
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;
    use xerj_common::config::Config;
    use xerj_common::types::{FieldConfig, FieldType, Schema};

    const DOCS: u32 = 12_000;
    const CATS: u32 = 10;

    fn doc(i: u32, generation: u32) -> Value {
        json!({
            "cat": format!("c{}", i % CATS),
            "n": (i + generation * 100_000) as i64,
        })
    }

    /// The cached resident behind each segment's view, by segment id.
    fn cached(idx: &Index) -> HashMap<String, usize> {
        idx.dv_live_view_cache
            .iter()
            .map(|e| {
                let seg = e.key().split('\u{1}').next().unwrap().to_string();
                (seg, Arc::as_ptr(&e.value().2) as usize)
            })
            .collect()
    }

    /// `terms(cat)` with a `sum(n)` sub-agg (not the row-exact plan, so a
    /// dirty segment is read through a live-row view), under a fresh agg
    /// name so the request cache cannot answer it.
    async fn run(idx: &Arc<Index>, tag: &str) -> Value {
        let name = format!("a_{tag}");
        let body = json!({
            "size": 0,
            "aggs": { name.clone(): { "terms": { "field": "cat", "size": 100 },
                       "aggs": { "s": { "sum": { "field": "n" } } } } }
        });
        let res = idx
            .search(&xerj_query::parse_request(&body).unwrap())
            .await
            .unwrap();
        let mut rows: Vec<(String, u64, f64)> = res.aggs.unwrap()[&name]["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                (
                    b["key"].as_str().unwrap().to_string(),
                    b["doc_count"].as_u64().unwrap(),
                    b["s"]["value"].as_f64().unwrap(),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        json!(rows)
    }

    /// Bucket `(key, doc_count, sum)` per cat, from the live `n` of each id.
    fn want(live: &BTreeMap<u32, i64>) -> Value {
        let mut per: BTreeMap<String, (u64, i64)> = BTreeMap::new();
        for (&i, &n) in live {
            let e = per.entry(format!("c{}", i % CATS)).or_default();
            e.0 += 1;
            e.1 += n;
        }
        let rows: Vec<(String, u64, f64)> = per
            .into_iter()
            .map(|(k, (c, s))| (k, c, s as f64))
            .collect();
        json!(rows)
    }

    #[tokio::test]
    async fn live_view_cache_hits_survives_unrelated_writes_and_invalidates_3467() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let engine = crate::Engine::new(config).unwrap();
        let mut schema = Schema::empty();
        schema
            .fields
            .push(FieldConfig::new("cat", FieldType::Keyword));
        schema.fields.push(FieldConfig::new("n", FieldType::Long));
        engine.create_index("live-view-3467", schema).unwrap();
        let idx = engine.get_index("live-view-3467").unwrap();
        idx.abort_background_tasks();

        let mut live = BTreeMap::new();
        for i in 0..DOCS {
            idx.index_document(Some(format!("d{i}")), doc(i, 0))
                .await
                .unwrap();
            live.insert(i, i as i64);
        }
        idx.flush().await.unwrap();
        let first: std::collections::HashSet<String> = idx
            .store
            .snapshot()
            .segments
            .iter()
            .map(|m| m.id.clone())
            .collect();
        // Overwrite every even doc: each segment of the first flush keeps
        // ghosts, the segments of the second flush are clean.
        for i in (0..DOCS).step_by(2) {
            idx.index_document(Some(format!("d{i}")), doc(i, 1))
                .await
                .unwrap();
            live.insert(i, (i + 100_000) as i64);
        }
        idx.flush().await.unwrap();
        assert_eq!(idx.deleted_doc_count(), (DOCS / 2) as u64);
        let seg_of = |id: &str| -> String {
            let ver = idx.store.version_map.get(id).expect("indexed id");
            let seg: &str = ver.segment_id.as_ref();
            seg.to_string()
        };

        // 1. The first query builds one view per dirty segment and caches it.
        assert_eq!(run(&idx, "1").await, want(&live), "first query");
        let c1 = cached(&idx);
        assert_eq!(
            c1.keys().cloned().collect::<std::collections::HashSet<_>>(),
            first,
            "every first-flush segment is dirty, nothing else is"
        );

        // 2. A repeat query is served from the cache (same residents).
        assert_eq!(run(&idx, "2").await, want(&live), "repeat query");
        assert_eq!(cached(&idx), c1, "a repeat query must hit");

        // 3. Overwrite a doc that lives in a second-flush segment:
        // `ghost_events` moves, but no first-flush bitmap does, so their
        // views stay; that one segment gets a view of its own.
        let s0 = seg_of("d0");
        assert!(!first.contains(&s0));
        idx.index_document(Some("d0".into()), doc(0, 2))
            .await
            .unwrap();
        live.insert(0, 200_000);
        assert_eq!(run(&idx, "3").await, want(&live), "write elsewhere");
        let c3 = cached(&idx);
        for seg in &first {
            assert_eq!(c3[seg], c1[seg], "a write outside {seg} keeps its view");
        }
        assert!(c3.contains_key(&s0), "{s0} is dirty now");
        assert_eq!(c3.len(), first.len() + 1);

        // 4. Delete a doc of the first flush (odd ids were never
        // overwritten): its segment's bitmap changes, so that view alone is
        // rebuilt.
        let s1 = seg_of("d1");
        assert!(first.contains(&s1));
        assert!(idx.delete_document("d1").await.unwrap());
        live.remove(&1);
        assert_eq!(run(&idx, "4").await, want(&live), "delete in segment");
        let c4 = cached(&idx);
        assert_ne!(c4[&s1], c3[&s1], "a delete in {s1} must rebuild its view");
        for (seg, v) in &c3 {
            if *seg != s1 {
                assert_eq!(c4[seg], *v, "the delete left {seg} alone");
            }
        }

        // 5. Overwrite another first-flush doc: its segment is rebuilt.
        let s3 = seg_of("d3");
        idx.index_document(Some("d3".into()), doc(3, 3))
            .await
            .unwrap();
        live.insert(3, 300_003);
        assert_eq!(run(&idx, "5").await, want(&live), "overwrite in segment");
        assert_ne!(cached(&idx)[&s3], c4[&s3], "an overwrite must rebuild");

        // 6. A merge retires the segments, and with them their views.
        idx.flush().await.unwrap();
        idx.force_merge(1).await.unwrap();
        let ids: Vec<String> = idx
            .store
            .snapshot()
            .segments
            .iter()
            .map(|m| m.id.clone())
            .collect();
        assert!(
            first.iter().all(|seg| !ids.contains(seg)),
            "forcemerge must retire the first flush"
        );
        let c6 = cached(&idx);
        assert!(
            c6.keys().all(|seg| ids.contains(seg)),
            "views of retired segments must be evicted: {c6:?} vs {ids:?}"
        );
        assert_eq!(run(&idx, "6").await, want(&live), "after forcemerge");

        // 7. release_memory drops every view.
        idx.release_memory();
        assert!(idx.dv_live_view_cache.is_empty());
        assert_eq!(run(&idx, "7").await, want(&live), "after release_memory");
    }
}
