//! Inter-node search and indexing message types.
//!
//! These messages are exchanged between a gateway node (which receives external
//! search requests) and data nodes (which hold the actual index shards).
//!
//! The protocol is intentionally simple:
//! - The gateway fans out a [`SearchMessage::SearchRequest`] to each relevant
//!   shard node.
//! - Each shard node replies with a [`SearchMessage::SearchResponse`] containing
//!   local hits.
//! - The gateway merges the partial results, re-ranks, and returns to the client.
//!
//! For document indexing the flow is reversed: the gateway forwards an
//! [`SearchMessage::IndexRequest`] to the node owning the target shard, which
//! indexes locally and replies with a [`SearchMessage::IndexResponse`].

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// ── Message types ─────────────────────────────────────────────────────────────

/// All messages exchanged between cluster nodes for search and indexing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum SearchMessage {
    // ── Search ────────────────────────────────────────────────────────────────
    /// Gateway → Search node: execute query on local shards.
    SearchRequest {
        /// Unique identifier for correlating requests and responses.
        request_id: String,
        /// Index (or alias / wildcard) to search.
        index: String,
        /// ES-compatible query JSON (the value of the `"query"` key).
        query_json: String,
        /// Maximum number of hits to return from this shard.
        size: usize,
        /// Starting offset for pagination.
        from: usize,
    },

    /// Search node → Gateway: partial results from a single shard.
    SearchResponse {
        /// Mirrors the `request_id` from the corresponding [`SearchRequest`].
        request_id: String,
        /// Scored hits from this shard, sorted by descending score.
        hits: Vec<SearchHit>,
        /// Total number of matching documents on this shard (before `from`/`size`).
        total: u64,
        /// Time taken to execute the query on this shard, in milliseconds.
        took_ms: u64,
    },

    // ── Indexing ──────────────────────────────────────────────────────────────
    /// Gateway → Node: forward a document for indexing on the target shard.
    IndexRequest {
        /// Index to write into.
        index: String,
        /// Document identifier.
        doc_id: String,
        /// Full document source as JSON.
        source_json: String,
    },

    /// Node → Gateway: acknowledgement of a successful index operation.
    IndexResponse {
        /// Document identifier that was indexed.
        doc_id: String,
        /// New document version number.
        version: u64,
        /// Human-readable result string, e.g. `"created"` or `"updated"`.
        result: String,
    },

    // ── Errors ────────────────────────────────────────────────────────────────
    /// Any node → requester: signals that a request could not be fulfilled.
    Error {
        /// The `request_id` from the original request, if available.
        request_id: Option<String>,
        /// Short machine-readable error code (e.g. `"index_not_found"`).
        code: String,
        /// Human-readable error description.
        message: String,
    },
}

impl SearchMessage {
    /// Returns the `request_id` for the message, if one is present.
    pub fn request_id(&self) -> Option<&str> {
        match self {
            SearchMessage::SearchRequest { request_id, .. } => Some(request_id),
            SearchMessage::SearchResponse { request_id, .. } => Some(request_id),
            SearchMessage::Error { request_id, .. } => request_id.as_deref(),
            SearchMessage::IndexRequest { .. } | SearchMessage::IndexResponse { .. } => None,
        }
    }

    /// Returns `true` if this is a response (i.e., flows back toward the gateway).
    pub fn is_response(&self) -> bool {
        matches!(
            self,
            SearchMessage::SearchResponse { .. }
                | SearchMessage::IndexResponse { .. }
                | SearchMessage::Error { .. }
        )
    }
}

// ── SearchHit ─────────────────────────────────────────────────────────────────

/// A single scored document returned from a shard.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchHit {
    /// Document identifier.
    pub id: String,
    /// Relevance score computed on this shard (BM25 / vector / hybrid).
    pub score: f32,
    /// Full document source JSON.
    pub source_json: String,
}

impl SearchHit {
    pub fn new(id: impl Into<String>, score: f32, source_json: impl Into<String>) -> Self {
        SearchHit {
            id: id.into(),
            score,
            source_json: source_json.into(),
        }
    }
}

// ── Merge helpers ─────────────────────────────────────────────────────────────

/// Merge partial search responses from multiple shards into a single result set.
///
/// * Concatenates all hits.
/// * Sorts by descending score (ties broken by document ID for stability).
/// * Trims to `[from, from+size)`.
/// * Sums `total` and takes the maximum `took_ms`.
pub fn merge_search_responses(
    responses: Vec<SearchMessage>,
    from: usize,
    size: usize,
) -> (Vec<SearchHit>, u64, u64) {
    let mut all_hits: Vec<SearchHit> = Vec::new();
    let mut total: u64 = 0;
    let mut took_ms: u64 = 0;

    for resp in responses {
        if let SearchMessage::SearchResponse {
            hits,
            total: t,
            took_ms: ms,
            ..
        } = resp
        {
            all_hits.extend(hits);
            total += t;
            took_ms = took_ms.max(ms);
        }
    }

    // Sort by descending score, then by id for determinism.
    all_hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });

    // Apply from/size window.
    let page: Vec<SearchHit> = all_hits.into_iter().skip(from).take(size).collect();

    (page, total, took_ms)
}

// ── Cross-shard aggregation merging ──────────────────────────────────────────

/// Strip internal `__xy_*` tracking keys from a merged aggregation tree before
/// sending the response to an external client.
pub fn strip_internal_agg_fields(v: &mut Value) {
    match v {
        Value::Object(map) => {
            map.retain(|k, _| !k.starts_with("__xy_"));
            for child in map.values_mut() {
                strip_internal_agg_fields(child);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                strip_internal_agg_fields(item);
            }
        }
        _ => {}
    }
}

/// Merge partial `aggregations` JSON objects returned by multiple shards.
///
/// `agg_specs` is the optional request `"aggs"` / `"aggregations"` object so
/// the merger knows exact aggregation types (even without `__xy_*` markers),
/// `terms` `size` / `min_doc_count` / `order`, `extended_stats` `sigma`, and
/// nested sub-aggregation specs.
///
/// Supports:
/// - `terms` (sum `doc_count`, `doc_count_error_upper_bound`, `sum_other_doc_count`,
///   recursively merge sub-aggs, re-sort & trim to `size`)
/// - `sum`, `min`, `max`, `value_count`
/// - `avg` (weighted by `__xy_count__` / `__xy_sum__` or `count` / `sum`)
/// - `weighted_avg` (`__xy_weight_sum__` / `__xy_weighted_sum__`)
/// - `stats` and `extended_stats` (Chan's parallel variance formula)
/// - `histogram` and `date_histogram` (merge by bucket key, ascending key sort)
/// - `cardinality` (exact union when `__xy_values__` is present, else max)
/// - Single-bucket (`filter`, `global`, `nested`, `reverse_nested`, `missing`)
///   and keyed bucket aggregations (`filters`, `keyed: true`).
pub fn merge_aggregations(shard_aggs: &[Value], agg_specs: Option<&Value>) -> Value {
    let mut acc: Option<Value> = None;
    for part in shard_aggs {
        let Some(part_obj) = part.as_object() else {
            continue;
        };
        if part_obj.is_empty() {
            continue;
        }
        match &mut acc {
            None => acc = Some(Value::Object(part_obj.clone())),
            Some(Value::Object(existing)) => {
                for (name, new_val) in part_obj {
                    let spec = agg_specs.and_then(|s| s.get(name));
                    if let Some(old_val) = existing.get(name).cloned() {
                        let merged = merge_agg_entry(&old_val, new_val, spec);
                        existing.insert(name.clone(), merged);
                    } else {
                        existing.insert(name.clone(), new_val.clone());
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = acc.unwrap_or_else(|| json!({}));
    if let Some(specs) = agg_specs {
        finalize_merged_aggs(&mut out, specs);
    }
    out
}

fn agg_kind_from_spec(spec: Option<&Value>) -> Option<&str> {
    let obj = spec?.as_object()?;
    for key in [
        "terms",
        "sum",
        "min",
        "max",
        "value_count",
        "avg",
        "weighted_avg",
        "stats",
        "extended_stats",
        "histogram",
        "date_histogram",
        "auto_date_histogram",
        "cardinality",
        "range",
        "date_range",
        "filters",
        "filter",
        "global",
        "nested",
        "reverse_nested",
        "missing",
        "composite",
    ] {
        if obj.contains_key(key) {
            return Some(key);
        }
    }
    None
}

fn sub_agg_specs(spec: Option<&Value>) -> Option<&Value> {
    let obj = spec?.as_object()?;
    obj.get("aggs").or_else(|| obj.get("aggregations"))
}

fn merge_agg_entry(old: &Value, new: &Value, spec: Option<&Value>) -> Value {
    let kind = agg_kind_from_spec(spec);
    if let Some(m) = merge_metric_agg(old, new, kind, spec) {
        return m;
    }
    if let Some(m) = merge_bucket_agg(old, new, kind, sub_agg_specs(spec)) {
        return m;
    }
    if let Some(m) = merge_single_bucket_agg(old, new, sub_agg_specs(spec)) {
        return m;
    }
    // Fallback: prefer non-empty buckets over empty ones, otherwise keep old.
    let old_empty = old
        .get("buckets")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let new_has_data = new
        .get("buckets")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if old_empty && new_has_data {
        new.clone()
    } else {
        old.clone()
    }
}

fn merge_single_bucket_agg(old: &Value, new: &Value, sub_specs: Option<&Value>) -> Option<Value> {
    let old_obj = old.as_object()?;
    let new_obj = new.as_object()?;
    if !old_obj.contains_key("doc_count") || !new_obj.contains_key("doc_count") {
        return None;
    }
    if old_obj.contains_key("buckets")
        || new_obj.contains_key("buckets")
        || old_obj.contains_key("key")
        || new_obj.contains_key("key")
    {
        return None;
    }
    let mut merged = old_obj.clone();
    let a = old_obj
        .get("doc_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let b = new_obj
        .get("doc_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    merged.insert("doc_count".to_string(), json!(a.saturating_add(b)));
    for (k, v) in new_obj {
        if k == "doc_count" || k.starts_with("__") {
            continue;
        }
        let child_spec = sub_specs.and_then(|s| s.get(k));
        if let Some(old_v) = merged.get(k).cloned() {
            merged.insert(k.clone(), merge_agg_entry(&old_v, v, child_spec));
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    Some(Value::Object(merged))
}

fn merge_extreme(
    old_obj: &serde_json::Map<String, Value>,
    new_obj: &serde_json::Map<String, Value>,
    key: &str,
    is_min: bool,
) -> Value {
    match (
        old_obj.get(key).and_then(Value::as_f64),
        new_obj.get(key).and_then(Value::as_f64),
    ) {
        (Some(a), Some(b)) => json!(if is_min { a.min(b) } else { a.max(b) }),
        (Some(a), None) => json!(a),
        (None, Some(b)) => json!(b),
        (None, None) => Value::Null,
    }
}

fn merge_extended_stats(
    old_obj: &serde_json::Map<String, Value>,
    new_obj: &serde_json::Map<String, Value>,
    spec: Option<&Value>,
) -> Option<Value> {
    let count_a = old_obj.get("count")?.as_u64()?;
    let count_b = new_obj.get("count")?.as_u64()?;
    let total_count = count_a.checked_add(count_b)?;

    let sigma = old_obj
        .get("__xy_sigma__")
        .and_then(Value::as_f64)
        .or_else(|| new_obj.get("__xy_sigma__").and_then(Value::as_f64))
        .or_else(|| {
            spec.and_then(|s| s.pointer("/extended_stats/sigma"))
                .and_then(Value::as_f64)
        })
        .unwrap_or(2.0);

    let sum_a = old_obj.get("sum").and_then(Value::as_f64).unwrap_or(0.0);
    let sum_b = new_obj.get("sum").and_then(Value::as_f64).unwrap_or(0.0);
    let sum = sum_a + sum_b;

    let ss_a = if count_a == 0 {
        0.0
    } else {
        old_obj
            .get("sum_of_squares")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    };
    let ss_b = if count_b == 0 {
        0.0
    } else {
        new_obj
            .get("sum_of_squares")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    };
    let ss = ss_a + ss_b;

    // Chan's parallel variance formula:
    // M2 = M2_a + M2_b + delta^2 * (n_a * n_b) / (n_a + n_b)
    // Numerically stable even for values with large offsets.
    let (avg, variance, sample_variance) = if total_count == 0 {
        (0.0, 0.0, 0.0)
    } else if count_a == 0 {
        let mean_b = sum_b / count_b as f64;
        let var_b = old_or_computed_variance(new_obj, count_b, mean_b, ss_b);
        let samp = if count_b > 1 {
            var_b * count_b as f64 / (count_b - 1) as f64
        } else {
            0.0
        };
        (mean_b, var_b, samp)
    } else if count_b == 0 {
        let mean_a = sum_a / count_a as f64;
        let var_a = old_or_computed_variance(old_obj, count_a, mean_a, ss_a);
        let samp = if count_a > 1 {
            var_a * count_a as f64 / (count_a - 1) as f64
        } else {
            0.0
        };
        (mean_a, var_a, samp)
    } else {
        let na = count_a as f64;
        let nb = count_b as f64;
        let n = total_count as f64;
        let mean_a = sum_a / na;
        let mean_b = sum_b / nb;
        let var_a = old_or_computed_variance(old_obj, count_a, mean_a, ss_a);
        let var_b = old_or_computed_variance(new_obj, count_b, mean_b, ss_b);
        let m2_a = var_a * na;
        let m2_b = var_b * nb;
        let delta = mean_b - mean_a;
        let m2 = (m2_a + m2_b + delta * delta * (na * nb) / n).max(0.0);
        let avg = sum / n;
        let variance = (m2 / n).max(0.0);
        let sample = if total_count > 1 {
            (m2 / (total_count - 1) as f64).max(0.0)
        } else {
            0.0
        };
        (avg, variance, sample)
    };

    let sd = variance.sqrt();
    let sample_sd = sample_variance.sqrt();
    let num = |v: f64| {
        if total_count == 0 {
            Value::Null
        } else {
            json!(v)
        }
    };
    Some(json!({
        "__xy_sigma__": sigma,
        "count": total_count,
        "min": merge_extreme(old_obj, new_obj, "min", true),
        "max": merge_extreme(old_obj, new_obj, "max", false),
        "avg": num(avg),
        "sum": sum,
        "sum_of_squares": num(ss),
        "variance": num(variance),
        "variance_population": num(variance),
        "variance_sampling": num(sample_variance),
        "std_deviation": num(sd),
        "std_deviation_population": num(sd),
        "std_deviation_sampling": num(sample_sd),
        "std_deviation_bounds": {
            "upper": num(avg + sigma * sd),
            "lower": num(avg - sigma * sd),
            "upper_population": num(avg + sigma * sd),
            "lower_population": num(avg - sigma * sd),
            "upper_sampling": num(avg + sigma * sample_sd),
            "lower_sampling": num(avg - sigma * sample_sd),
        }
    }))
}

fn old_or_computed_variance(
    obj: &serde_json::Map<String, Value>,
    count: u64,
    mean: f64,
    ss: f64,
) -> f64 {
    if count == 0 {
        return 0.0;
    }
    if let Some(v) = obj
        .get("variance_population")
        .or_else(|| obj.get("variance"))
        .and_then(Value::as_f64)
    {
        return v.max(0.0);
    }
    (ss / count as f64 - mean * mean).max(0.0)
}

fn merge_metric_agg(
    old: &Value,
    new: &Value,
    spec_kind: Option<&str>,
    spec: Option<&Value>,
) -> Option<Value> {
    let old_obj = old.as_object()?;
    let new_obj = new.as_object()?;

    // Propagate embedded shard errors.
    for side in [old, new] {
        if side.get("__error_status__").is_some() {
            return Some(side.clone());
        }
    }
    if old_obj.contains_key("buckets") || new_obj.contains_key("buckets") {
        return None;
    }

    // Extended stats (Chan's parallel variance).
    if spec_kind == Some("extended_stats")
        || (old_obj.contains_key("sum_of_squares") && new_obj.contains_key("sum_of_squares"))
    {
        return merge_extended_stats(old_obj, new_obj, spec);
    }

    // Basic stats.
    if spec_kind == Some("stats")
        || (!old_obj.contains_key("sum_of_squares")
            && !new_obj.contains_key("sum_of_squares")
            && old_obj.contains_key("min")
            && old_obj.contains_key("max")
            && old_obj.contains_key("avg")
            && old_obj.contains_key("count")
            && old_obj.contains_key("sum"))
    {
        let count_a = old_obj.get("count")?.as_u64()?;
        let count_b = new_obj.get("count")?.as_u64()?;
        let sum_a = old_obj.get("sum")?.as_f64()?;
        let sum_b = new_obj.get("sum")?.as_f64()?;
        let count = count_a.checked_add(count_b)?;
        let sum = sum_a + sum_b;
        return Some(json!({
            "count": count,
            "min": merge_extreme(old_obj, new_obj, "min", true),
            "max": merge_extreme(old_obj, new_obj, "max", false),
            "avg": if count == 0 { Value::Null } else { json!(sum / count as f64) },
            "sum": sum,
        }));
    }

    // Avg with internal tracking (`__xy_count__`/`__xy_sum__`) or explicit `count`/`sum`.
    let avg_parts = |o: &serde_json::Map<String, Value>| -> Option<(u64, f64)> {
        if let (Some(c), Some(s)) = (
            o.get("__xy_count__").and_then(Value::as_u64),
            o.get("__xy_sum__").and_then(Value::as_f64),
        ) {
            return Some((c, s));
        }
        if let Some(c) = o.get("count").and_then(Value::as_u64) {
            if let Some(s) = o.get("sum").and_then(Value::as_f64) {
                return Some((c, s));
            }
            if c == 0 {
                return Some((0, 0.0));
            }
            if let Some(v) = o.get("value").and_then(Value::as_f64) {
                return Some((c, v * c as f64));
            }
        }
        None
    };
    if let (Some((cnt_a, sum_a)), Some((cnt_b, sum_b))) = (avg_parts(old_obj), avg_parts(new_obj)) {
        let total_count = cnt_a.saturating_add(cnt_b);
        let total_sum = sum_a + sum_b;
        let value = if total_count == 0 {
            Value::Null
        } else {
            json!(total_sum / total_count as f64)
        };
        return Some(json!({
            "value": value,
            "__xy_count__": total_count,
            "__xy_sum__": total_sum,
        }));
    }

    let agg_type = old_obj
        .get("__xy_agg__")
        .and_then(Value::as_str)
        .or_else(|| new_obj.get("__xy_agg__").and_then(Value::as_str))
        .or(spec_kind);

    if let Some(t) = agg_type {
        match t {
            "weighted_avg" => {
                let sums = |o: &serde_json::Map<String, Value>| {
                    Some((
                        o.get("__xy_weight_sum__").and_then(Value::as_f64)?,
                        o.get("__xy_weighted_sum__").and_then(Value::as_f64)?,
                    ))
                };
                if let (Some((wa, va)), Some((wb, vb))) = (sums(old_obj), sums(new_obj)) {
                    let total_weight = wa + wb;
                    let value = if total_weight == 0.0 {
                        Value::Null
                    } else {
                        json!((va + vb) / total_weight)
                    };
                    return Some(json!({
                        "value": value,
                        "__xy_agg__": "weighted_avg",
                        "__xy_weight_sum__": total_weight,
                        "__xy_weighted_sum__": va + vb,
                    }));
                }
            }
            "cardinality" => {
                let has_values =
                    old_obj.contains_key("__xy_values__") || new_obj.contains_key("__xy_values__");
                if has_values {
                    let mut set: HashSet<String> = HashSet::new();
                    for arr in [old_obj.get("__xy_values__"), new_obj.get("__xy_values__")] {
                        if let Some(Value::Array(vs)) = arr {
                            for v in vs {
                                if let Some(s) = v.as_str() {
                                    set.insert(s.to_string());
                                }
                            }
                        }
                    }
                    let mut values: Vec<Value> = set.iter().cloned().map(Value::String).collect();
                    values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                    return Some(json!({
                        "value": set.len(),
                        "__xy_agg__": "cardinality",
                        "__xy_values__": values,
                    }));
                }
                // Without raw value sets (e.g. stripped ES JSON), take max so
                // overlapping keys across shards are never double-counted.
                let a = old_obj.get("value").and_then(Value::as_u64).unwrap_or(0);
                let b = new_obj.get("value").and_then(Value::as_u64).unwrap_or(0);
                return Some(json!({
                    "value": a.max(b),
                    "__xy_agg__": "cardinality",
                }));
            }
            "value_count" => {
                let count = |v: Option<&Value>| {
                    v.and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
                };
                let value = match (count(old_obj.get("value")), count(new_obj.get("value"))) {
                    (None, None) => Value::Null,
                    (x, y) => Value::from(x.unwrap_or(0).saturating_add(y.unwrap_or(0))),
                };
                return Some(json!({
                    "value": value,
                    "__xy_agg__": "value_count",
                }));
            }
            "sum" | "min" | "max" => {
                let a = old_obj.get("value").and_then(Value::as_f64);
                let b = new_obj.get("value").and_then(Value::as_f64);
                let merged = match (a, b) {
                    (Some(x), Some(y)) => Some(match t {
                        "sum" => x + y,
                        "min" => x.min(y),
                        "max" => x.max(y),
                        _ => unreachable!(),
                    }),
                    (Some(x), None) => Some(x),
                    (None, Some(y)) => Some(y),
                    (None, None) => None,
                };
                let value = merged
                    .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
                    .unwrap_or(Value::Null);
                let mut out = serde_json::Map::new();
                out.insert("value".to_string(), value);
                out.insert("__xy_agg__".to_string(), Value::String(t.to_string()));
                let formatted = match t {
                    "min" | "max" => {
                        let winner = match (a, b) {
                            (Some(x), Some(y))
                                if (t == "min" && x <= y) || (t == "max" && x >= y) =>
                            {
                                Some(old_obj)
                            }
                            (_, Some(_)) => Some(new_obj),
                            (Some(_), None) => Some(old_obj),
                            (None, None) => None,
                        };
                        winner.and_then(|o| o.get("value_as_string"))
                    }
                    _ => new_obj
                        .get("value_as_string")
                        .or_else(|| old_obj.get("value_as_string")),
                };
                if let Some(vas) = formatted.cloned() {
                    out.insert("value_as_string".to_string(), vas);
                }
                return Some(Value::Object(out));
            }
            "avg" => {
                // Fallback when shards sent only `value` without count/sum.
                let value = match (
                    old_obj.get("value").and_then(Value::as_f64),
                    new_obj.get("value").and_then(Value::as_f64),
                ) {
                    (Some(x), Some(y)) => json!((x + y) / 2.0),
                    (Some(x), None) => json!(x),
                    (None, Some(y)) => json!(y),
                    (None, None) => Value::Null,
                };
                return Some(json!({ "value": value, "__xy_agg__": "avg" }));
            }
            _ => {}
        }
    }

    match (old_obj.get("value"), new_obj.get("value")) {
        (Some(Value::Null), Some(b)) if !b.is_null() => Some(json!({ "value": b.clone() })),
        _ => None,
    }
}

fn canonical_bucket_key(b: &Value) -> String {
    fn num_to_canonical(n: &serde_json::Number) -> String {
        if let Some(f) = n.as_f64() {
            let trunc = f.trunc();
            if (f - trunc).abs() < f64::EPSILON && trunc.abs() < (1u64 << 53) as f64 {
                return (trunc as i64).to_string();
            }
            return format!("{f}");
        }
        n.to_string()
    }
    if let Some(k) = b.get("key_as_string").and_then(Value::as_str) {
        return format!("kas:{k}");
    }
    if let Some(raw) = b.get("__xy_composite_key__").and_then(Value::as_array) {
        let parts: Vec<String> = raw
            .iter()
            .map(|part| match part {
                Value::Number(n) => {
                    let canonical = if n.is_i64() || n.is_u64() {
                        n.to_string()
                    } else {
                        num_to_canonical(n)
                    };
                    format!("n:{canonical}")
                }
                other => format!("j:{other}"),
            })
            .collect();
        return format!(
            "composite:{}",
            serde_json::to_string(&parts).unwrap_or_default()
        );
    }
    match b.get("key") {
        Some(Value::String(s)) => format!("s:{s}"),
        Some(Value::Number(n)) => format!("n:{}", num_to_canonical(n)),
        Some(Value::Bool(flag)) => format!("b:{flag}"),
        Some(Value::Object(o)) => {
            let mut pairs: Vec<(String, String)> = o
                .iter()
                .map(|(k, v)| {
                    let v_s = match v {
                        Value::Number(n) => num_to_canonical(n),
                        _ => v.to_string(),
                    };
                    (k.clone(), v_s)
                })
                .collect();
            pairs.sort();
            let joined: Vec<String> = pairs.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
            format!("o:{}", joined.join(","))
        }
        Some(Value::Array(a)) => format!("a:{}", serde_json::to_string(a).unwrap_or_default()),
        _ => String::new(),
    }
}

fn merge_bucket_objects(
    existing_obj: &mut serde_json::Map<String, Value>,
    b_obj: &serde_json::Map<String, Value>,
    sub_specs: Option<&Value>,
) {
    let a_count = existing_obj
        .get("doc_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let b_count = b_obj.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
    existing_obj.insert(
        "doc_count".to_string(),
        json!(a_count.saturating_add(b_count)),
    );
    for (k, v) in b_obj {
        if matches!(
            k.as_str(),
            "doc_count"
                | "key"
                | "key_as_string"
                | "from"
                | "to"
                | "from_as_string"
                | "to_as_string"
        ) || k.starts_with("__")
        {
            continue;
        }
        let child_spec = sub_specs.and_then(|s| s.get(k));
        if let Some(old_v) = existing_obj.get(k).cloned() {
            existing_obj.insert(k.clone(), merge_agg_entry(&old_v, v, child_spec));
        } else {
            existing_obj.insert(k.clone(), v.clone());
        }
    }
}

fn merge_bucket_agg(
    old: &Value,
    new: &Value,
    spec_kind: Option<&str>,
    sub_specs: Option<&Value>,
) -> Option<Value> {
    let old_obj = old.as_object()?;
    let new_obj = new.as_object()?;
    let old_buckets_val = old_obj.get("buckets")?;
    let new_buckets_val = new_obj.get("buckets")?;

    let summable = |k: &str| {
        matches!(
            k,
            "sum_other_doc_count" | "doc_count_error_upper_bound" | "bg_count" | "doc_count"
        )
    };

    // Keyed bucket map (e.g. `filters`, keyed `terms`/`histogram`/`range`).
    if let (Some(old_map), Some(new_map)) =
        (old_buckets_val.as_object(), new_buckets_val.as_object())
    {
        let mut merged_map = old_map.clone();
        for (key, b) in new_map {
            let Some(b_obj) = b.as_object() else {
                continue;
            };
            match merged_map.get_mut(key) {
                Some(Value::Object(existing_obj)) => {
                    merge_bucket_objects(existing_obj, b_obj, sub_specs);
                }
                _ => {
                    merged_map.insert(key.clone(), b.clone());
                }
            }
        }
        let mut out = serde_json::Map::new();
        for (k, v) in old_obj.iter().chain(new_obj.iter()) {
            if k == "buckets" {
                continue;
            }
            match v {
                Value::Number(n) if summable(k) => {
                    let acc = out
                        .get(k)
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .saturating_add(n.as_u64().unwrap_or(0));
                    out.insert(k.clone(), json!(acc));
                }
                _ => {
                    out.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
        out.insert("buckets".to_string(), Value::Object(merged_map));
        return Some(Value::Object(out));
    }

    let old_buckets = old_buckets_val.as_array()?;
    let new_buckets = new_buckets_val.as_array()?;

    let mut merged: Vec<(String, Value)> = Vec::new();
    let mut key_idx: HashMap<String, usize> = HashMap::new();
    for b in old_buckets.iter().chain(new_buckets.iter()) {
        let key = canonical_bucket_key(b);
        if let Some(&idx) = key_idx.get(&key) {
            if let (Some(existing_obj), Some(b_obj)) =
                (merged[idx].1.as_object_mut(), b.as_object())
            {
                merge_bucket_objects(existing_obj, b_obj, sub_specs);
            }
        } else {
            key_idx.insert(key.clone(), merged.len());
            merged.push((key, b.clone()));
        }
    }

    let is_terms_like = spec_kind == Some("terms")
        || old_obj.contains_key("sum_other_doc_count")
        || new_obj.contains_key("sum_other_doc_count")
        || old_obj.contains_key("doc_count_error_upper_bound")
        || new_obj.contains_key("doc_count_error_upper_bound");
    let is_histogram_like = matches!(
        spec_kind,
        Some("histogram") | Some("date_histogram") | Some("auto_date_histogram")
    );
    let is_composite = spec_kind == Some("composite")
        || old_obj.contains_key("after_key")
        || new_obj.contains_key("after_key");

    if is_terms_like {
        merged.sort_by(|a, b| {
            let ac = a.1.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
            let bc = b.1.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
            bc.cmp(&ac).then_with(|| compare_bucket_keys(&a.1, &b.1))
        });
    } else if is_histogram_like {
        merged.sort_by(|a, b| compare_bucket_keys(&a.1, &b.1));
    }

    let mut out = serde_json::Map::new();
    for (k, v) in old_obj.iter().chain(new_obj.iter()) {
        if k == "buckets" {
            continue;
        }
        match v {
            Value::Number(n) if summable(k) => {
                let acc = out
                    .get(k)
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .saturating_add(n.as_u64().unwrap_or(0));
                out.insert(k.clone(), json!(acc));
            }
            _ => {
                out.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    }
    let merged_buckets: Vec<Value> = merged.into_iter().map(|(_, v)| v).collect();
    if is_composite {
        if let Some(last_key) = merged_buckets.last().and_then(|b| b.get("key")).cloned() {
            out.insert("after_key".to_string(), last_key);
        }
    }
    out.insert("buckets".to_string(), Value::Array(merged_buckets));
    Some(Value::Object(out))
}

fn compare_bucket_keys(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (
        a.get("key").and_then(Value::as_f64),
        b.get("key").and_then(Value::as_f64),
    ) {
        (Some(af), Some(bf)) => af.partial_cmp(&bf).unwrap_or(std::cmp::Ordering::Equal),
        _ => {
            let ak = a
                .get("key_as_string")
                .and_then(Value::as_str)
                .or_else(|| a.get("key").and_then(Value::as_str))
                .unwrap_or("");
            let bk = b
                .get("key_as_string")
                .and_then(Value::as_str)
                .or_else(|| b.get("key").and_then(Value::as_str))
                .unwrap_or("");
            ak.cmp(bk)
        }
    }
}

/// Apply post-merge `terms` ordering, `min_doc_count`, and `size` trimming
/// recursively across the merged aggregation tree.
fn finalize_merged_aggs(results: &mut Value, specs: &Value) {
    let (Some(res_obj), Some(specs_obj)) = (results.as_object_mut(), specs.as_object()) else {
        return;
    };
    for (name, spec) in specs_obj {
        let Some(res_val) = res_obj.get_mut(name) else {
            continue;
        };
        let sub_specs = sub_agg_specs(Some(spec));

        // Finalize nested sub-aggs inside buckets first so metric-based order works.
        if let Some(sub) = sub_specs {
            if let Some(buckets) = res_val.get_mut("buckets").and_then(Value::as_array_mut) {
                for bucket in buckets {
                    finalize_merged_aggs(bucket, sub);
                }
            } else if let Some(buckets) = res_val.get_mut("buckets").and_then(Value::as_object_mut)
            {
                for bucket in buckets.values_mut() {
                    finalize_merged_aggs(bucket, sub);
                }
            } else {
                finalize_merged_aggs(res_val, sub);
            }
        }

        // Apply `terms` post-merge sort, min_doc_count, and size truncation.
        if let Some(terms_spec) = spec.get("terms").and_then(Value::as_object) {
            let size = terms_spec.get("size").and_then(Value::as_u64).unwrap_or(10) as usize;
            let min_doc_count = terms_spec
                .get("min_doc_count")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let order = terms_spec.get("order");

            if let Some(res_map) = res_val.as_object_mut() {
                let mut trimmed_docs: u64 = 0;
                if let Some(buckets) = res_map.get_mut("buckets").and_then(Value::as_array_mut) {
                    if min_doc_count > 0 {
                        buckets.retain(|b| {
                            b.get("doc_count").and_then(Value::as_u64).unwrap_or(0) >= min_doc_count
                        });
                    }
                    sort_terms_buckets(buckets, order);
                    if buckets.len() > size {
                        for dropped in buckets.drain(size..) {
                            trimmed_docs = trimmed_docs.saturating_add(
                                dropped
                                    .get("doc_count")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                            );
                        }
                    }
                }
                if trimmed_docs > 0 {
                    let prev = res_map
                        .get("sum_other_doc_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    res_map.insert(
                        "sum_other_doc_count".to_string(),
                        json!(prev.saturating_add(trimmed_docs)),
                    );
                }
            }
        }
    }
}

fn sort_terms_buckets(buckets: &mut [Value], order: Option<&Value>) {
    let Some(order_obj) = order.and_then(Value::as_object) else {
        buckets.sort_by(|a, b| {
            let ac = a.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
            let bc = b.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
            bc.cmp(&ac).then_with(|| compare_bucket_keys(a, b))
        });
        return;
    };
    let rules: Vec<(&str, bool)> = order_obj
        .iter()
        .map(|(k, v)| {
            let asc = v
                .as_str()
                .map(|s| s.eq_ignore_ascii_case("asc"))
                .unwrap_or(false);
            (k.as_str(), asc)
        })
        .collect();
    buckets.sort_by(|a, b| {
        for &(field, asc) in &rules {
            let ord = match field {
                "_count" => {
                    let ac = a.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
                    let bc = b.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
                    ac.cmp(&bc)
                }
                "_key" => compare_bucket_keys(a, b),
                path => {
                    let av = metric_order_value(a, path);
                    let bv = metric_order_value(b, path);
                    match (av, bv) {
                        (Some(x), Some(y)) => {
                            x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
                        }
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => std::cmp::Ordering::Equal,
                    }
                }
            };
            let directed = if asc { ord } else { ord.reverse() };
            if directed != std::cmp::Ordering::Equal {
                return directed;
            }
        }
        compare_bucket_keys(a, b)
    });
}

fn metric_order_value(bucket: &Value, path: &str) -> Option<f64> {
    let mut cur = bucket;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    cur.as_f64()
        .or_else(|| cur.get("value").and_then(Value::as_f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_message_serde() {
        let msg = SearchMessage::SearchRequest {
            request_id: "req-001".to_string(),
            index: "products".to_string(),
            query_json: r#"{"match":{"title":"laptop"}}"#.to_string(),
            size: 10,
            from: 0,
        };

        let json = serde_json::to_string(&msg).unwrap();
        let decoded: SearchMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn test_search_response_serde() {
        let resp = SearchMessage::SearchResponse {
            request_id: "req-001".to_string(),
            hits: vec![
                SearchHit::new("doc-1", 1.5, r#"{"title":"laptop"}"#),
                SearchHit::new("doc-2", 1.2, r#"{"title":"gaming laptop"}"#),
            ],
            total: 42,
            took_ms: 3,
        };

        let json = serde_json::to_string(&resp).unwrap();
        let decoded: SearchMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(resp, decoded);
    }

    #[test]
    fn test_index_request_serde() {
        let req = SearchMessage::IndexRequest {
            index: "orders".to_string(),
            doc_id: "order-42".to_string(),
            source_json: r#"{"amount":99.99,"status":"shipped"}"#.to_string(),
        };

        let json = serde_json::to_string(&req).unwrap();
        let decoded: SearchMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(req, decoded);
    }

    #[test]
    fn test_index_response_serde() {
        let resp = SearchMessage::IndexResponse {
            doc_id: "order-42".to_string(),
            version: 1,
            result: "created".to_string(),
        };

        let json = serde_json::to_string(&resp).unwrap();
        let decoded: SearchMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(resp, decoded);
    }

    #[test]
    fn test_merge_search_responses() {
        let r1 = SearchMessage::SearchResponse {
            request_id: "r".to_string(),
            hits: vec![
                SearchHit::new("a", 2.0, "{}"),
                SearchHit::new("c", 0.5, "{}"),
            ],
            total: 10,
            took_ms: 5,
        };
        let r2 = SearchMessage::SearchResponse {
            request_id: "r".to_string(),
            hits: vec![
                SearchHit::new("b", 1.5, "{}"),
                SearchHit::new("d", 0.3, "{}"),
            ],
            total: 8,
            took_ms: 3,
        };

        let (hits, total, took_ms) = merge_search_responses(vec![r1, r2], 0, 3);

        assert_eq!(total, 18);
        assert_eq!(took_ms, 5);
        assert_eq!(hits.len(), 3);
        // Should be sorted by descending score: a(2.0), b(1.5), c(0.5)
        assert_eq!(hits[0].id, "a");
        assert_eq!(hits[1].id, "b");
        assert_eq!(hits[2].id, "c");
    }

    #[test]
    fn test_is_response() {
        assert!(!SearchMessage::SearchRequest {
            request_id: "r".into(),
            index: "i".into(),
            query_json: "{}".into(),
            size: 10,
            from: 0,
        }
        .is_response());

        assert!(SearchMessage::SearchResponse {
            request_id: "r".into(),
            hits: vec![],
            total: 0,
            took_ms: 0,
        }
        .is_response());
    }

    #[test]
    fn merge_terms_sums_counts_errors_resorts_and_trims() {
        let specs = json!({
            "by_cat": { "terms": { "field": "category", "size": 2 } }
        });
        let s1 = json!({
            "by_cat": {
                "doc_count_error_upper_bound": 2,
                "sum_other_doc_count": 3,
                "buckets": [
                    { "key": "books", "doc_count": 5 },
                    { "key": "music", "doc_count": 4 },
                    { "key": "games", "doc_count": 1 }
                ]
            }
        });
        let s2 = json!({
            "by_cat": {
                "doc_count_error_upper_bound": 5,
                "sum_other_doc_count": 1,
                "buckets": [
                    { "key": "music", "doc_count": 6 },
                    { "key": "toys", "doc_count": 7 },
                    { "key": "books", "doc_count": 1 }
                ]
            }
        });
        let mut merged = merge_aggregations(&[s1, s2], Some(&specs));
        strip_internal_agg_fields(&mut merged);
        let cat = &merged["by_cat"];
        assert_eq!(cat["doc_count_error_upper_bound"], 7);
        // books(6) and games(1) are trimmed past size=2 -> 3 + 1 + 6 + 1 = 11
        assert_eq!(cat["sum_other_doc_count"], 11);
        let buckets = cat["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0]["key"], "music");
        assert_eq!(buckets[0]["doc_count"], 10);
        assert_eq!(buckets[1]["key"], "toys");
        assert_eq!(buckets[1]["doc_count"], 7);
    }

    #[test]
    fn merge_scalar_metrics_sum_min_max_value_count_avg() {
        let specs = json!({
            "s": { "sum": { "field": "p" } },
            "lo": { "min": { "field": "p" } },
            "hi": { "max": { "field": "p" } },
            "vc": { "value_count": { "field": "p" } },
            "a": { "avg": { "field": "p" } }
        });
        let s1 = json!({
            "s": { "value": 30.0, "__xy_agg__": "sum" },
            "lo": { "value": 5.0, "__xy_agg__": "min" },
            "hi": { "value": 15.0, "__xy_agg__": "max" },
            "vc": { "value": 3, "__xy_agg__": "value_count" },
            "a": { "value": 10.0, "__xy_count__": 3, "__xy_sum__": 30.0 }
        });
        let s2 = json!({
            "s": { "value": 70.0, "__xy_agg__": "sum" },
            "lo": { "value": 2.0, "__xy_agg__": "min" },
            "hi": { "value": 40.0, "__xy_agg__": "max" },
            "vc": { "value": 1, "__xy_agg__": "value_count" },
            "a": { "value": 70.0, "__xy_count__": 1, "__xy_sum__": 70.0 }
        });
        let mut merged = merge_aggregations(&[s1, s2], Some(&specs));
        strip_internal_agg_fields(&mut merged);
        assert_eq!(merged["s"]["value"], 100.0);
        assert_eq!(merged["lo"]["value"], 2.0);
        assert_eq!(merged["hi"]["value"], 40.0);
        assert_eq!(merged["vc"]["value"], 4);
        // Weighted average: (30 + 70) / (3 + 1) = 25.0, NOT (10 + 70) / 2 = 40.0!
        assert_eq!(merged["a"]["value"], 25.0);
        assert!(!merged.to_string().contains("__xy_"));
    }

    #[test]
    fn merge_stats_and_extended_stats_chans_formula() {
        // Shard 1: [10, 20], Shard 2: [30, 40, 50]
        // Combined: [10, 20, 30, 40, 50] -> n=5, sum=150, mean=30,
        // pop var = ((400+100+0+100+400)/5) = 200, sample var = 1000/4 = 250,
        // sum_of_squares = 100+400+900+1600+2500 = 5500.
        let specs = json!({
            "st": { "stats": { "field": "v" } },
            "ext": { "extended_stats": { "field": "v", "sigma": 2.0 } }
        });
        let s1 = json!({
            "st": { "count": 2, "min": 10.0, "max": 20.0, "avg": 15.0, "sum": 30.0 },
            "ext": {
                "count": 2, "min": 10.0, "max": 20.0, "avg": 15.0, "sum": 30.0,
                "sum_of_squares": 500.0, "variance": 25.0, "variance_population": 25.0,
                "variance_sampling": 50.0, "std_deviation": 5.0,
                "__xy_sigma__": 2.0
            }
        });
        let s2 = json!({
            "st": { "count": 3, "min": 30.0, "max": 50.0, "avg": 40.0, "sum": 120.0 },
            "ext": {
                "count": 3, "min": 30.0, "max": 50.0, "avg": 40.0, "sum": 120.0,
                "sum_of_squares": 5000.0, "variance": 200.0 / 3.0, "variance_population": 200.0 / 3.0,
                "variance_sampling": 100.0, "std_deviation": (200.0_f64 / 3.0).sqrt(),
                "__xy_sigma__": 2.0
            }
        });
        let mut merged = merge_aggregations(&[s1, s2], Some(&specs));
        strip_internal_agg_fields(&mut merged);

        assert_eq!(merged["st"]["count"], 5);
        assert_eq!(merged["st"]["min"], 10.0);
        assert_eq!(merged["st"]["max"], 50.0);
        assert_eq!(merged["st"]["sum"], 150.0);
        assert_eq!(merged["st"]["avg"], 30.0);

        let ext = &merged["ext"];
        assert_eq!(ext["count"], 5);
        assert_eq!(ext["sum"], 150.0);
        assert_eq!(ext["avg"], 30.0);
        assert_eq!(ext["sum_of_squares"], 5500.0);
        assert!((ext["variance"].as_f64().unwrap() - 200.0).abs() < 1e-9);
        assert!((ext["variance_sampling"].as_f64().unwrap() - 250.0).abs() < 1e-9);
        assert!((ext["std_deviation"].as_f64().unwrap() - 200.0_f64.sqrt()).abs() < 1e-9);
        assert!(
            (ext["std_deviation_bounds"]["upper"].as_f64().unwrap()
                - (30.0 + 2.0 * 200.0_f64.sqrt()))
            .abs()
                < 1e-9
        );
    }

    #[test]
    fn merge_histogram_date_histogram_and_cardinality() {
        let specs = json!({
            "h": {
                "histogram": { "field": "price", "interval": 10 },
                "aggs": { "avg_p": { "avg": { "field": "price" } } }
            },
            "dh": { "date_histogram": { "field": "ts", "calendar_interval": "1d" } },
            "card_exact": { "cardinality": { "field": "user" } },
            "card_raw": { "cardinality": { "field": "user" } }
        });
        let s1 = json!({
            "h": { "buckets": [
                { "key": 20.0, "doc_count": 1, "avg_p": { "value": 24.0, "__xy_count__": 1, "__xy_sum__": 24.0 } }
            ] },
            "dh": { "buckets": [
                { "key": 1704153600000i64, "key_as_string": "2024-01-02T00:00:00.000Z", "doc_count": 2 }
            ] },
            "card_exact": { "value": 2, "__xy_agg__": "cardinality", "__xy_values__": ["u1", "u2"] },
            "card_raw": { "value": 3 }
        });
        let s2 = json!({
            "h": { "buckets": [
                { "key": 10.0, "doc_count": 2, "avg_p": { "value": 12.0, "__xy_count__": 2, "__xy_sum__": 24.0 } },
                { "key": 20.0, "doc_count": 3, "avg_p": { "value": 20.0, "__xy_count__": 3, "__xy_sum__": 60.0 } }
            ] },
            "dh": { "buckets": [
                { "key": 1704067200000i64, "key_as_string": "2024-01-01T00:00:00.000Z", "doc_count": 1 },
                { "key": 1704153600000i64, "key_as_string": "2024-01-02T00:00:00.000Z", "doc_count": 3 }
            ] },
            "card_exact": { "value": 2, "__xy_agg__": "cardinality", "__xy_values__": ["u2", "u3"] },
            "card_raw": { "value": 5 }
        });
        let mut merged = merge_aggregations(&[s1, s2], Some(&specs));
        strip_internal_agg_fields(&mut merged);

        let hb = merged["h"]["buckets"].as_array().unwrap();
        assert_eq!(hb.len(), 2);
        // Sorted ascending by key: 10.0 then 20.0
        assert_eq!(hb[0]["key"], 10.0);
        assert_eq!(hb[0]["doc_count"], 2);
        assert_eq!(hb[1]["key"], 20.0);
        assert_eq!(hb[1]["doc_count"], 4);
        assert_eq!(hb[1]["avg_p"]["value"], 21.0); // (24 + 60) / 4

        let dhb = merged["dh"]["buckets"].as_array().unwrap();
        assert_eq!(dhb.len(), 2);
        assert_eq!(dhb[0]["key_as_string"], "2024-01-01T00:00:00.000Z");
        assert_eq!(dhb[0]["doc_count"], 1);
        assert_eq!(dhb[1]["key_as_string"], "2024-01-02T00:00:00.000Z");
        assert_eq!(dhb[1]["doc_count"], 5);

        // Union of {u1, u2} and {u2, u3} is 3
        assert_eq!(merged["card_exact"]["value"], 3);
        // Without raw values, max(3, 5) = 5
        assert_eq!(merged["card_raw"]["value"], 5);
    }
}
