//! Evidence-grounded structured extraction to a JSON Schema (`POST /v1/extract`, #1797).
//!
//! Given raw `text` and/or an `index` (+ optional `query`) on this XERJ node, extracts values for
//! every property declared in `schema` using deterministic, type-aware, context-scored extraction
//! and validates the resulting JSON document against [`crate::schema_json`].
//!
//! # Security & privacy posture
//!
//! This module makes **zero outbound network requests** (no URL fetching, no HTTP clients). All
//! extraction runs strictly in-process over caller-supplied `text` and/or indices the caller is
//! authorized to read through `xerj_engine::index_guard`.
//!
//! # Strict No-Evidence-No-Value Invariant
//!
//! Every field entry in the response carries:
//! `{ value, status, source_passage, byte_span, confidence }`.
//!
//! A field is **never** emitted with `status == "found"` unless:
//! 1. `byte_span = Some([start, end])` is a valid UTF-8 slice within the source text,
//! 2. `source_passage = Some(s)` equals `&source_text[start..end]` verbatim, and
//! 3. `value` validates against the field's sub-schema with zero violations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use xerj_common::XerjError;
use xerj_query::parse_request;

use crate::error::ApiError;
use crate::schema_json::{
    compile_bounded_regex, project_to_schema, schema_primary_type, unwrap_nullable_schema,
    validate_instance, validate_schema_definition, SchemaType,
};
use crate::state::AppState;

/// Default character cap when `max_chars` is omitted (200k chars ≈ 200 KB ASCII).
pub const DEFAULT_MAX_CHARS: usize = 200_000;
/// Hard ceiling on `max_chars` to keep extraction memory/CPU strictly bounded.
pub const MAX_ALLOWED_CHARS: usize = 1_000_000;
/// Default calibrated confidence threshold below which `escalate` is set to `true`.
pub const DEFAULT_CONFIDENCE_THRESHOLD: f64 = 0.60;

/// Request payload for `POST /v1/extract`.
#[derive(Debug, Clone, Deserialize)]
pub struct ExtractRequest {
    /// Raw document text to extract from.
    #[serde(default)]
    pub text: Option<String>,
    /// Optional local XERJ index to retrieve grounding passages from.
    #[serde(default)]
    pub index: Option<String>,
    /// Optional search query used when `index` is supplied.
    #[serde(default)]
    pub query: Option<String>,
    /// Target JSON Schema (Draft 2020-12 / OpenAI `response_format` subset).
    pub schema: Value,
    /// Optional maximum characters of source text to scan (capped at 1,000,000).
    #[serde(default)]
    pub max_chars: Option<usize>,
    /// Optional confidence threshold below which `escalate` is `true` (default 0.60).
    #[serde(default)]
    pub confidence_threshold: Option<f64>,
    /// Optional strict-object enforcement flag.
    #[serde(default)]
    pub strict: Option<bool>,
    /// Explicitly rejected if supplied without `text`/`index`: XERJ never performs outbound URL fetching.
    #[serde(default)]
    pub url: Option<String>,
}

/// Whether a field was grounded in verbatim source evidence or absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldStatus {
    Found,
    NotFound,
}

/// Per-field evidence record enforcing the No-Evidence-No-Value invariant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldExtraction {
    pub value: Value,
    pub status: FieldStatus,
    pub source_passage: Option<String>,
    pub byte_span: Option<[usize; 2]>,
    pub confidence: f64,
}

/// Provenance citation for an extracted field (and optional index document).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionCitation {
    pub field: String,
    pub source_passage: String,
    pub byte_span: [usize; 2],
    pub confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
}

/// Tracked segment within the assembled source buffer for index-backed citations.
#[derive(Debug, Clone)]
pub struct SourceSegment {
    pub start: usize,
    pub end: usize,
    pub index: Option<String>,
    pub doc_id: Option<String>,
}

/// Complete response envelope for `POST /v1/extract`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractResponse {
    pub data: Value,
    pub fields: BTreeMap<String, FieldExtraction>,
    pub schema_valid: bool,
    pub confidence: f64,
    pub abstain: bool,
    pub escalate: bool,
    pub missing_fields: Vec<String>,
    pub citations: Vec<ExtractionCitation>,
}

/// HTTP handler for `POST /v1/extract`.
pub async fn extract_handler(
    State(state): State<AppState>,
    Json(req): Json<ExtractRequest>,
) -> Response {
    if let Err(err) = validate_schema_definition(&req.schema) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "invalid_schema",
                    "reason": err.to_string(),
                },
                "status": 400
            })),
        )
            .into_response();
    }

    if req.url.is_some() && req.text.is_none() && req.index.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "outbound_fetch_disabled",
                    "reason": "outbound URL fetching is disabled to prevent SSRF and unregistered egress; pass `text` or a local `index` instead",
                },
                "status": 400
            })),
        )
            .into_response();
    }

    if req.text.is_none() && req.index.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "missing_input",
                    "reason": "either `text` or `index` must be provided",
                },
                "status": 400
            })),
        )
            .into_response();
    }

    let (source_text, segments) = match assemble_source_text(
        &state,
        req.text.as_deref(),
        req.index.as_deref(),
        req.query.as_deref(),
        &req.schema,
        req.max_chars,
    )
    .await
    {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let threshold = req
        .confidence_threshold
        .unwrap_or(DEFAULT_CONFIDENCE_THRESHOLD)
        .clamp(0.0, 1.0);
    let strict = req.strict.unwrap_or(false);

    let out = extract_from_text(&source_text, &req.schema, strict, threshold, &segments);
    (StatusCode::OK, Json(out)).into_response()
}

/// Assemble the combined source text from inline `text` and/or local `index` retrieval hits.
pub async fn assemble_source_text(
    state: &AppState,
    inline_text: Option<&str>,
    index: Option<&str>,
    query: Option<&str>,
    schema: &Value,
    max_chars: Option<usize>,
) -> Result<(String, Vec<SourceSegment>), Response> {
    let char_cap = max_chars
        .unwrap_or(DEFAULT_MAX_CHARS)
        .clamp(1, MAX_ALLOWED_CHARS);
    let mut combined = String::new();
    let mut segments = Vec::new();

    if let Some(txt) = inline_text {
        let start = combined.len();
        combined.push_str(txt);
        let end = combined.len();
        segments.push(SourceSegment {
            start,
            end,
            index: None,
            doc_id: None,
        });
    }

    if let Some(index_name) = index {
        let idx = state.engine.get_index(index_name).map_err(|_| {
            ApiError::from(XerjError::IndexNotFound {
                name: index_name.to_string(),
            })
            .into_response()
        })?;

        let query_str = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(String::from)
            .unwrap_or_else(|| derive_query_from_schema(schema));

        let search_body = if query_str.is_empty() {
            json!({ "size": 5, "query": { "match_all": {} } })
        } else {
            json!({
                "size": 5,
                "query": {
                    "query_string": {
                        "query": query_str,
                        "lenient": true
                    }
                }
            })
        };

        let parsed = parse_request(&search_body).map_err(|e| {
            ApiError::from(XerjError::InvalidQuery {
                reason: e.to_string(),
            })
            .into_response()
        })?;

        let search_res = idx
            .search(&parsed)
            .await
            .map_err(|e| ApiError::from(XerjError::from(e)).into_response())?;

        for hit in &search_res.hits {
            let doc_text = flatten_doc_text(&hit.source);
            if doc_text.is_empty() {
                continue;
            }
            if !combined.is_empty() {
                combined.push_str("\n\n");
            }
            let start = combined.len();
            combined.push_str(&doc_text);
            let end = combined.len();
            segments.push(SourceSegment {
                start,
                end,
                index: Some(index_name.to_string()),
                doc_id: Some(hit.id.clone()),
            });
        }
    }

    // Truncate cleanly at a UTF-8 character boundary if needed.
    if combined.chars().count() > char_cap {
        let byte_cut = combined
            .char_indices()
            .nth(char_cap)
            .map(|(i, _)| i)
            .unwrap_or(combined.len());
        combined.truncate(byte_cut);
        segments.retain_mut(|seg| {
            if seg.start >= byte_cut {
                false
            } else {
                seg.end = seg.end.min(byte_cut);
                true
            }
        });
    }

    Ok((combined, segments))
}

fn derive_query_from_schema(schema: &Value) -> String {
    let mut terms = Vec::new();
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for key in props.keys().take(12) {
            for tok in tokenize_identifier(key) {
                if tok.len() >= 3 && !terms.contains(&tok) {
                    terms.push(tok);
                }
            }
        }
    }
    terms.join(" ")
}

fn flatten_doc_text(src: &Value) -> String {
    let Some(obj) = src.as_object() else {
        return src.as_str().unwrap_or("").to_string();
    };
    let mut parts = Vec::new();
    let priority = ["title", "content", "body", "text", "passage", "description"];
    let mut seen = BTreeSet::new();
    for key in priority {
        if let Some(v) = obj.get(key) {
            seen.insert(key.to_string());
            collect_string_leaves(v, Some(key), &mut parts);
        }
    }
    let mut rest_keys: Vec<&String> = obj.keys().collect();
    rest_keys.sort();
    for key in rest_keys {
        if key.starts_with('_') || seen.contains(key) {
            continue;
        }
        if let Some(v) = obj.get(key) {
            collect_string_leaves(v, Some(key), &mut parts);
        }
    }
    parts.join("\n")
}

fn collect_string_leaves(v: &Value, key: Option<&str>, out: &mut Vec<String>) {
    match v {
        Value::String(s) if !s.trim().is_empty() => {
            if let Some(k) = key {
                if !matches!(k, "content" | "body" | "text" | "passage") {
                    out.push(format!("{k}: {s}"));
                    return;
                }
            }
            out.push(s.clone());
        }
        Value::Number(n) => {
            if let Some(k) = key {
                out.push(format!("{k}: {n}"));
            }
        }
        Value::Bool(b) => {
            if let Some(k) = key {
                out.push(format!("{k}: {b}"));
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_string_leaves(item, key, out);
            }
        }
        Value::Object(map) => {
            let mut ks: Vec<&String> = map.keys().collect();
            ks.sort();
            for k in ks {
                collect_string_leaves(&map[k], Some(k), out);
            }
        }
        _ => {}
    }
}

/// Core deterministic evidence-grounded extractor over `source_text`.
///
/// Guarantees:
/// - Every `FieldStatus::Found` entry has `byte_span = Some([s, e])` with
///   `&source_text[s..e] == source_passage`.
/// - Whenever `schema_valid == true`, `validate_instance(schema, &response.data).is_ok()`.
pub fn extract_from_text(
    source_text: &str,
    schema: &Value,
    strict: bool,
    confidence_threshold: f64,
    segments: &[SourceSegment],
) -> ExtractResponse {
    let lines = index_lines(source_text);
    let mut fields = BTreeMap::new();
    let mut candidates = BTreeMap::new();

    extract_object_fields(
        source_text,
        &lines,
        schema,
        schema,
        "",
        0,
        &mut fields,
        &mut candidates,
    );

    // Enforce the verbatim byte-span invariant across EVERY field before projection.
    for (path, entry) in fields.iter_mut() {
        let valid_verbatim = match (entry.status, &entry.source_passage, entry.byte_span) {
            (FieldStatus::Found, Some(passage), Some([start, end])) => {
                !passage.is_empty()
                    && start < end
                    && end <= source_text.len()
                    && source_text.is_char_boundary(start)
                    && source_text.is_char_boundary(end)
                    && &source_text[start..end] == passage.as_str()
            }
            _ => false,
        };
        if entry.status == FieldStatus::Found && !valid_verbatim {
            entry.status = FieldStatus::NotFound;
            entry.value = Value::Null;
            entry.source_passage = None;
            entry.byte_span = None;
            entry.confidence = 0.0;
            candidates.remove(path);
        }
    }

    let projection = project_to_schema(schema, &candidates, strict);

    // Any field whose candidate was rejected by strict schema projection is marked not_found.
    // (For example, an invalid sub-value that failed a combinator constraint.)
    let mut citations = Vec::new();
    for (path, entry) in &fields {
        if entry.status == FieldStatus::Found {
            if let (Some(passage), Some(span)) = (&entry.source_passage, entry.byte_span) {
                let seg = segments
                    .iter()
                    .find(|s| span[0] >= s.start && span[1] <= s.end);
                citations.push(ExtractionCitation {
                    field: path.clone(),
                    source_passage: passage.clone(),
                    byte_span: span,
                    confidence: round4(entry.confidence),
                    index: seg.and_then(|s| s.index.clone()),
                    doc_id: seg.and_then(|s| s.doc_id.clone()),
                });
            }
        }
    }

    // Compute calibrated overall confidence.
    let required_leaf_paths = collect_required_leaf_paths(schema, schema, "", 0);
    let confidence = if !required_leaf_paths.is_empty() {
        let sum: f64 = required_leaf_paths
            .iter()
            .map(|p| {
                fields
                    .get(p)
                    .filter(|f| f.status == FieldStatus::Found)
                    .map(|f| f.confidence)
                    .unwrap_or(0.0)
            })
            .sum();
        round4(sum / required_leaf_paths.len() as f64)
    } else if !fields.is_empty() {
        let found_confs: Vec<f64> = fields
            .values()
            .filter(|f| f.status == FieldStatus::Found)
            .map(|f| f.confidence)
            .collect();
        if found_confs.is_empty() {
            0.0
        } else {
            let found_mean = found_confs.iter().sum::<f64>() / found_confs.len() as f64;
            let coverage = found_confs.len() as f64 / fields.len() as f64;
            round4(found_mean * (0.5 + 0.5 * coverage))
        }
    } else {
        0.0
    };

    let any_found = fields.values().any(|f| f.status == FieldStatus::Found);
    let abstain = projection.abstain || (!fields.is_empty() && !any_found);
    let escalate = projection.escalate || abstain || confidence < confidence_threshold;

    ExtractResponse {
        data: projection.value,
        fields,
        schema_valid: projection.schema_valid,
        confidence,
        abstain,
        escalate,
        missing_fields: projection.missing_fields,
        citations,
    }
}

fn collect_required_leaf_paths(
    root: &Value,
    schema: &Value,
    prefix: &str,
    depth: usize,
) -> Vec<String> {
    if depth > 16 {
        return Vec::new();
    }
    let node = unwrap_nullable_schema(root, schema);
    let Some(obj) = node.as_object() else {
        return Vec::new();
    };
    let required: Vec<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let props = obj.get("properties").and_then(Value::as_object);
    let mut out = Vec::new();
    for req in required {
        let full = if prefix.is_empty() {
            req.to_string()
        } else {
            format!("{prefix}.{req}")
        };
        if let Some(prop_schema) = props.and_then(|p| p.get(req)) {
            let sub = unwrap_nullable_schema(root, prop_schema);
            if schema_primary_type(root, prop_schema) == Some(SchemaType::Object)
                && sub.get("properties").and_then(Value::as_object).is_some()
            {
                let nested = collect_required_leaf_paths(root, prop_schema, &full, depth + 1);
                if nested.is_empty() {
                    out.push(full);
                } else {
                    out.extend(nested);
                }
                continue;
            }
        }
        out.push(full);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn extract_object_fields(
    text: &str,
    lines: &[LineSlice<'_>],
    root: &Value,
    schema: &Value,
    prefix: &str,
    depth: usize,
    fields: &mut BTreeMap<String, FieldExtraction>,
    candidates: &mut BTreeMap<String, Value>,
) {
    if depth > 16 {
        return;
    }
    let node = unwrap_nullable_schema(root, schema);
    let Some(props) = node.get("properties").and_then(Value::as_object) else {
        return;
    };

    let mut keys: Vec<&String> = props.keys().collect();
    keys.sort();

    for key in keys {
        let prop_schema = &props[key];
        let full_path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let unwrapped = unwrap_nullable_schema(root, prop_schema);

        if schema_primary_type(root, prop_schema) == Some(SchemaType::Object)
            && unwrapped
                .get("properties")
                .and_then(Value::as_object)
                .is_some()
        {
            extract_object_fields(
                text,
                lines,
                root,
                prop_schema,
                &full_path,
                depth + 1,
                fields,
                candidates,
            );
            continue;
        }

        let extracted = extract_leaf_field(text, lines, root, key, &full_path, prop_schema);
        if extracted.status == FieldStatus::Found {
            candidates.insert(full_path.clone(), extracted.value.clone());
        }
        fields.insert(full_path, extracted);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Line indexing & field profiling
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct LineSlice<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

fn index_lines(text: &str) -> Vec<LineSlice<'_>> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let trimmed_len = chunk.trim_end_matches(['\r', '\n']).len();
        out.push(LineSlice {
            text: &text[offset..offset + trimmed_len],
            start: offset,
            end: offset + trimmed_len,
        });
        offset += chunk.len();
    }
    if offset < text.len() {
        out.push(LineSlice {
            text: &text[offset..],
            start: offset,
            end: text.len(),
        });
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemanticHint {
    Email,
    Url,
    ApplyUrl,
    Date,
    SlaUptime,
    Percentage,
    PriceCurrency,
    PaymentTerms,
    Phone,
    Generic,
}

#[derive(Debug, Clone)]
struct FieldProfile {
    name: String,
    primary_type: SchemaType,
    semantic: SemanticHint,
    tokens: Vec<String>,
    specific_tokens: Vec<String>,
    aliases: Vec<String>,
    description_tokens: Vec<String>,
    enum_values: Option<Vec<Value>>,
    const_value: Option<Value>,
    pattern: Option<String>,
}

fn build_field_profile(
    root: &Value,
    leaf_name: &str,
    full_path: &str,
    prop_schema: &Value,
) -> FieldProfile {
    let unwrapped = unwrap_nullable_schema(root, prop_schema);
    let primary_type = schema_primary_type(root, prop_schema).unwrap_or(SchemaType::String);

    let tokens = tokenize_identifier(full_path);
    let leaf_tokens = tokenize_identifier(leaf_name);
    let desc = unwrapped
        .get("description")
        .and_then(Value::as_str)
        .or_else(|| prop_schema.get("description").and_then(Value::as_str))
        .unwrap_or("");
    let description_tokens = tokenize_prose(desc);

    let format = unwrapped
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    let combined_lower = format!(
        "{} {}",
        full_path.to_ascii_lowercase(),
        desc.to_ascii_lowercase()
    );

    let semantic = classify_semantic(
        &leaf_tokens,
        &tokens,
        &combined_lower,
        &format,
        primary_type,
    );
    let aliases = build_aliases(&leaf_tokens, semantic);

    let generic_type_words: BTreeSet<&str> = [
        "link", "url", "uri", "href", "email", "mail", "str", "string", "num", "number", "val",
        "value", "pct", "percent", "usd", "eur", "gbp", "text", "field", "is", "has", "flag",
        "the", "of", "for", "and", "to", "in",
    ]
    .into_iter()
    .collect();

    let specific_tokens: Vec<String> = tokens
        .iter()
        .filter(|t| !generic_type_words.contains(t.as_str()))
        .cloned()
        .collect();

    let enum_values = unwrapped
        .get("enum")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| prop_schema.get("enum").and_then(Value::as_array).cloned());
    let const_value = unwrapped
        .get("const")
        .cloned()
        .or_else(|| prop_schema.get("const").cloned());
    let pattern = unwrapped
        .get("pattern")
        .and_then(Value::as_str)
        .map(String::from);

    FieldProfile {
        name: leaf_name.to_string(),
        primary_type,
        semantic,
        tokens,
        specific_tokens,
        aliases,
        description_tokens,
        enum_values,
        const_value,
        pattern,
    }
}

fn classify_semantic(
    leaf_tokens: &[String],
    all_tokens: &[String],
    combined_lower: &str,
    format: &str,
    primary_type: SchemaType,
) -> SemanticHint {
    let has = |w: &str| leaf_tokens.iter().any(|t| t == w) || all_tokens.iter().any(|t| t == w);

    if format == "email" || has("email") || has("mail") {
        return SemanticHint::Email;
    }
    if format == "uri"
        || format == "url"
        || has("url")
        || has("link")
        || has("uri")
        || has("website")
        || has("homepage")
        || has("endpoint")
    {
        if has("apply")
            || has("signup")
            || has("register")
            || has("join")
            || has("enroll")
            || has("application")
            || has("affiliate")
            || has("partner")
            || combined_lower.contains("apply")
            || combined_lower.contains("sign up")
            || combined_lower.contains("signup")
        {
            return SemanticHint::ApplyUrl;
        }
        return SemanticHint::Url;
    }
    if has("payment") && has("terms")
        || has("payout") && (has("terms") || has("schedule"))
        || has("billing") && has("terms")
        || has("net") && has("terms")
        || combined_lower.contains("payment terms")
        || combined_lower.contains("payout terms")
    {
        return SemanticHint::PaymentTerms;
    }
    if has("sla") || has("uptime") || has("availability") {
        return SemanticHint::SlaUptime;
    }
    if has("pct")
        || has("percent")
        || has("percentage")
        || has("commission")
        || has("discount")
        || (has("rate") && combined_lower.contains('%'))
    {
        return SemanticHint::Percentage;
    }
    if has("price")
        || has("pricing")
        || has("cost")
        || has("fee")
        || has("usd")
        || has("eur")
        || has("gbp")
        || has("payout")
        || has("budget")
        || has("salary")
        || has("revenue")
    {
        return SemanticHint::PriceCurrency;
    }
    if format == "date"
        || format == "date-time"
        || has("date")
        || has("deadline")
        || has("expires")
        || has("effective")
    {
        return SemanticHint::Date;
    }
    if has("phone") || has("telephone") || has("hotline") {
        return SemanticHint::Phone;
    }
    let _ = primary_type;
    SemanticHint::Generic
}

fn build_aliases(leaf_tokens: &[String], semantic: SemanticHint) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        let low = s.to_ascii_lowercase();
        if !out.contains(&low) {
            out.push(low);
        }
    };
    if !leaf_tokens.is_empty() {
        push(&leaf_tokens.join(" "));
    }
    match semantic {
        SemanticHint::Email => {
            for a in [
                "contact email",
                "email",
                "e-mail",
                "contact",
                "partner email",
                "affiliate email",
                "support email",
                "sales email",
                "reach us",
                "inquiries",
            ] {
                push(a);
            }
        }
        SemanticHint::ApplyUrl => {
            for a in [
                "apply link",
                "apply url",
                "apply now",
                "apply here",
                "application link",
                "application url",
                "application",
                "apply",
                "sign up",
                "signup",
                "join program",
                "join now",
                "register",
                "partner portal",
                "affiliate signup",
                "affiliate portal",
                "enroll",
            ] {
                push(a);
            }
        }
        SemanticHint::Url => {
            for a in [
                "url", "link", "website", "homepage", "portal", "docs", "endpoint",
            ] {
                push(a);
            }
        }
        SemanticHint::PaymentTerms => {
            for a in [
                "payment terms",
                "payout terms",
                "payout schedule",
                "payment schedule",
                "billing terms",
                "net terms",
                "payouts",
                "settlement",
                "remittance",
                "payout cadence",
            ] {
                push(a);
            }
        }
        SemanticHint::SlaUptime => {
            for a in [
                "sla",
                "uptime sla",
                "uptime guarantee",
                "uptime",
                "service level agreement",
                "service level",
                "availability",
                "availability sla",
            ] {
                push(a);
            }
        }
        SemanticHint::PriceCurrency => {
            for a in [
                "price",
                "pricing",
                "starting price",
                "monthly price",
                "base price",
                "starting at",
                "starts at",
                "plan price",
                "cost",
                "fee",
                "minimum payout",
                "min payout",
            ] {
                push(a);
            }
        }
        SemanticHint::Percentage => {
            for a in [
                "commission",
                "commission rate",
                "rate",
                "percentage",
                "discount",
            ] {
                push(a);
            }
        }
        SemanticHint::Date => {
            for a in [
                "date",
                "effective date",
                "updated",
                "last updated",
                "deadline",
                "valid until",
            ] {
                push(a);
            }
        }
        SemanticHint::Phone => {
            for a in ["phone", "telephone", "tel", "call", "hotline"] {
                push(a);
            }
        }
        SemanticHint::Generic => {}
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Candidate extraction per leaf field
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Candidate {
    value: Value,
    span: [usize; 2],
    score: f64,
}

fn not_found() -> FieldExtraction {
    FieldExtraction {
        value: Value::Null,
        status: FieldStatus::NotFound,
        source_passage: None,
        byte_span: None,
        confidence: 0.0,
    }
}

fn extract_leaf_field(
    text: &str,
    lines: &[LineSlice<'_>],
    root: &Value,
    leaf_name: &str,
    full_path: &str,
    prop_schema: &Value,
) -> FieldExtraction {
    if text.trim().is_empty() {
        return not_found();
    }

    let profile = build_field_profile(root, leaf_name, full_path, prop_schema);
    let unwrapped = unwrap_nullable_schema(root, prop_schema);

    // 1. Explicit `const` constraint
    if let Some(const_val) = &profile.const_value {
        if let Some(cand) = extract_const_candidate(text, const_val, &profile) {
            return finalize_candidate(text, root, prop_schema, cand);
        }
        return not_found();
    }

    // 2. Explicit `enum` constraint
    if let Some(enum_vals) = &profile.enum_values {
        if let Some(cand) = extract_enum_candidate(text, lines, enum_vals, &profile) {
            return finalize_candidate(text, root, prop_schema, cand);
        }
        return not_found();
    }

    // 3. Array type
    if profile.primary_type == SchemaType::Array {
        if let Some(cand) = extract_array_candidate(text, lines, root, unwrapped, &profile) {
            return finalize_candidate(text, root, prop_schema, cand);
        }
        return not_found();
    }

    // 4. Boolean type
    if profile.primary_type == SchemaType::Boolean {
        if let Some(cand) = extract_boolean_candidate(text, lines, &profile) {
            return finalize_candidate(text, root, prop_schema, cand);
        }
        return not_found();
    }

    // Check if an explicitly labelled line declares this field absent (e.g. `SLA: N/A`,
    // `Apply Link: Not available`, `Payment Terms: Not disclosed`).
    if has_explicit_absence_declaration(lines, &profile) {
        return not_found();
    }

    // 5. Collect typed + labelled candidates, filter by sub-schema validity, pick top scorer.
    let mut cands: Vec<Candidate> = Vec::new();

    match profile.semantic {
        SemanticHint::Email => {
            cands.extend(extract_email_candidates(text, lines, &profile));
        }
        SemanticHint::ApplyUrl | SemanticHint::Url => {
            cands.extend(extract_url_candidates(text, lines, &profile));
        }
        SemanticHint::SlaUptime => {
            cands.extend(extract_sla_candidates(text, lines, &profile));
        }
        SemanticHint::Percentage => {
            cands.extend(extract_percentage_candidates(text, lines, &profile));
        }
        SemanticHint::PriceCurrency => {
            cands.extend(extract_price_candidates(text, lines, &profile));
        }
        SemanticHint::PaymentTerms => {
            cands.extend(extract_payment_terms_candidates(text, lines, &profile));
        }
        SemanticHint::Date => {
            cands.extend(extract_date_candidates(text, lines, &profile));
        }
        SemanticHint::Phone => {
            cands.extend(extract_phone_candidates(text, lines, &profile));
        }
        SemanticHint::Generic => {
            if let Some(pat) = &profile.pattern {
                cands.extend(extract_pattern_candidates(text, pat, &profile));
            }
            match profile.primary_type {
                SchemaType::Number | SchemaType::Integer => {
                    cands.extend(extract_numeric_candidates(text, lines, &profile));
                }
                SchemaType::String => {
                    cands.extend(extract_labelled_string_candidates(text, lines, &profile));
                }
                _ => {}
            }
        }
    }

    // Filter to candidates that pass the property's sub-schema AND have a valid verbatim span.
    cands.retain(|c| {
        let [s, e] = c.span;
        s < e
            && e <= text.len()
            && text.is_char_boundary(s)
            && text.is_char_boundary(e)
            && !is_absence_marker(&text[s..e])
            && validate_subschema(root, prop_schema, &c.value)
    });

    // Deterministic tie-breaking: highest score first, then earliest byte offset.
    cands.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.span[0].cmp(&b.span[0]))
            .then_with(|| a.span[1].cmp(&b.span[1]))
    });

    if let Some(best) = cands.into_iter().next() {
        if best.score >= 0.45 {
            return finalize_candidate(text, root, prop_schema, best);
        }
    }

    not_found()
}

fn finalize_candidate(
    text: &str,
    root: &Value,
    prop_schema: &Value,
    cand: Candidate,
) -> FieldExtraction {
    let [start, end] = cand.span;
    if start >= end
        || end > text.len()
        || !text.is_char_boundary(start)
        || !text.is_char_boundary(end)
        || !validate_subschema(root, prop_schema, &cand.value)
    {
        return not_found();
    }
    let passage = text[start..end].to_string();
    if passage.is_empty() {
        return not_found();
    }
    FieldExtraction {
        value: cand.value,
        status: FieldStatus::Found,
        source_passage: Some(passage),
        byte_span: Some([start, end]),
        confidence: round4(cand.score.clamp(0.0, 0.99)),
    }
}

fn validate_subschema(root: &Value, prop_schema: &Value, value: &Value) -> bool {
    // Wrap local `$defs` if the sub-schema uses `$ref`.
    if root.get("$defs").is_some() || root.get("definitions").is_some() {
        let mut synthetic = Map::new();
        if let Some(d) = root.get("$defs") {
            synthetic.insert("$defs".to_string(), d.clone());
        }
        if let Some(d) = root.get("definitions") {
            synthetic.insert("definitions".to_string(), d.clone());
        }
        synthetic.insert("type".to_string(), json!("object"));
        synthetic.insert("properties".to_string(), json!({ "v": prop_schema }));
        synthetic.insert("required".to_string(), json!(["v"]));
        validate_instance(&Value::Object(synthetic), &json!({ "v": value })).is_ok()
    } else {
        validate_instance(prop_schema, value).is_ok()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Precompiled regexes (OnceLock)
// ─────────────────────────────────────────────────────────────────────────────

fn re_email() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,24}\b").expect("email regex")
    })
}

fn re_url() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"https?://[^\s<>"'\)\]\},;]+"#).expect("url regex"))
}

fn re_percent() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(\d{1,3}(?:\.\d{1,4})?)\s*%").expect("percent regex"))
}

fn re_currency() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:(?:\$|USD\s*|€|EUR\s*|£|GBP\s*)(\d{1,3}(?:,\d{3})*(?:\.\d{1,2})?|\d+(?:\.\d{1,2})?)(?:\s*(?:/\s*(?:mo(?:nth)?|yr|year|hr|hour|wk|week)|per\s+(?:month|year|hour|week|seat|user)|USD|EUR|GBP))?|(\d{1,3}(?:,\d{3})*(?:\.\d{1,2})?|\d+(?:\.\d{1,2})?)\s*(?:USD|EUR|GBP)(?:\s*(?:/\s*(?:mo(?:nth)?|yr|year)|per\s+(?:month|year)))?)",
        )
        .expect("currency regex")
    })
}

fn re_payment_terms() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:Net[-\s]?\d{1,3}(?:\s*\([^)\n]{1,40}\))?|upon\s+receipt|due\s+on\s+receipt|within\s+\d{1,3}\s+(?:business\s+|calendar\s+)?days(?:\s+of\s+(?:invoice|month[- ]end|conversion|approval))?|monthly(?:\s+on\s+the\s+\d{1,2}(?:st|nd|rd|th))?|bi-?weekly|weekly|quarterly|prepaid|COD|cash\s+on\s+delivery|\d{1,3}-day\s+(?:hold|payout|settlement|net))\b",
        )
        .expect("payment terms regex")
    })
}

fn re_date() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}:\d{2}(?:Z|[+-]\d{2}:\d{2})?)?|(?:Jan(?:uary)?|Feb(?:ruary)?|Mar(?:ch)?|Apr(?:il)?|May|Jun(?:e)?|Jul(?:y)?|Aug(?:ust)?|Sep(?:t(?:ember)?)?|Oct(?:ober)?|Nov(?:ember)?|Dec(?:ember)?)\s+\d{1,2},?\s+\d{4}|\d{1,2}/\d{1,2}/\d{4})\b",
        )
        .expect("date regex")
    })
}

fn re_phone() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\+\d{1,3}[\s.\-]?)?(?:\(\d{2,4}\)|\d{2,4})[\s.\-]\d{3,4}[\s.\-]\d{3,4}")
            .expect("phone regex")
    })
}

fn re_number() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[^A-Za-z0-9_.])(-?\d{1,3}(?:,\d{3})*(?:\.\d+)?|-?\d+(?:\.\d+)?)")
            .expect("number regex")
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Label / KV line parsing & absence detection
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct LabelValueSpan<'a> {
    value: &'a str,
    value_start: usize,
    value_end: usize,
    label_score: f64,
}

/// Find labelled key-value pairs (`Label: Value`, `| Label | Value |`, `## Heading\nValue`)
/// matching `profile`.
fn find_labelled_spans<'a>(
    text: &'a str,
    lines: &[LineSlice<'a>],
    profile: &FieldProfile,
) -> Vec<LabelValueSpan<'a>> {
    let mut out = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let raw = line.text;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Markdown table row: `| Label | Value |`
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            let cells: Vec<(usize, &str)> = split_pipe_cells(raw, line.start);
            if cells.len() >= 2 {
                let label = clean_label(cells[0].1);
                let lscore = score_label(&label, profile);
                if lscore >= 0.50 {
                    let (vstart, vraw) = cells[1];
                    if let Some((s, e, val)) = trim_span(text, vstart, vstart + vraw.len()) {
                        if !val.is_empty() && !val.chars().all(|c| c == '-' || c == ':') {
                            out.push(LabelValueSpan {
                                value: val,
                                value_start: s,
                                value_end: e,
                                label_score: lscore,
                            });
                        }
                    }
                }
            }
            continue;
        }

        // Heading followed by value on next non-empty line: `## Payment Terms`
        if trimmed.starts_with('#') {
            let heading = clean_label(trimmed.trim_start_matches('#'));
            let lscore = score_label(&heading, profile);
            if lscore >= 0.55 {
                if let Some(next_line) = lines
                    .iter()
                    .skip(idx + 1)
                    .take(3)
                    .find(|l| !l.text.trim().is_empty() && !l.text.trim().starts_with('#'))
                {
                    if let Some((s, e, val)) = trim_span(text, next_line.start, next_line.end) {
                        out.push(LabelValueSpan {
                            value: val,
                            value_start: s,
                            value_end: e,
                            label_score: (lscore * 0.92).min(0.95),
                        });
                    }
                }
            }
            continue;
        }

        // Key-value separator (`:` or `=`), avoiding `http://` / `https://` colons.
        if let Some(sep_rel) = find_kv_separator(raw) {
            let label_part = &raw[..sep_rel];
            let label_clean = clean_label(label_part);
            if label_clean.len() > 64 || label_clean.split_whitespace().count() > 8 {
                continue;
            }
            let lscore = score_label(&label_clean, profile);
            if lscore >= 0.45 {
                let val_abs_start = line.start + sep_rel + 1;
                if let Some((s, e, val)) = trim_span(text, val_abs_start, line.end) {
                    if !val.is_empty() {
                        out.push(LabelValueSpan {
                            value: val,
                            value_start: s,
                            value_end: e,
                            label_score: lscore,
                        });
                        continue;
                    }
                }
                // `Label:\n  Value` on next line.
                if let Some(next_line) = lines.get(idx + 1) {
                    if let Some((s, e, val)) = trim_span(text, next_line.start, next_line.end) {
                        if !val.is_empty() && !val.starts_with('#') {
                            out.push(LabelValueSpan {
                                value: val,
                                value_start: s,
                                value_end: e,
                                label_score: lscore * 0.90,
                            });
                        }
                    }
                }
            }
        }
    }

    out.sort_by(|a, b| {
        b.label_score
            .total_cmp(&a.label_score)
            .then_with(|| a.value_start.cmp(&b.value_start))
    });
    out
}

fn split_pipe_cells<'a>(raw: &'a str, base: usize) -> Vec<(usize, &'a str)> {
    let mut cells = Vec::new();
    let mut start = 0usize;
    let bytes = raw.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'|' {
            if i > start {
                cells.push((base + start, &raw[start..i]));
            }
            start = i + 1;
        }
    }
    if start < raw.len() {
        cells.push((base + start, &raw[start..]));
    }
    cells
}

fn find_kv_separator(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' {
            // Skip URL schemes (`http://`, `https://`, `mailto:`).
            let before = &line[..i];
            if before.ends_with("http") || before.ends_with("https") || before.ends_with("mailto") {
                continue;
            }
            // Skip time formats like `12:30`.
            if i > 0
                && i + 1 < bytes.len()
                && bytes[i - 1].is_ascii_digit()
                && bytes[i + 1].is_ascii_digit()
            {
                continue;
            }
            return Some(i);
        }
    }
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'=' {
            // Avoid URL query params `?...=...` or HTML attributes `href="..."`.
            let before = &line[..i];
            if before.contains("http://") || before.contains("https://") || before.contains('<') {
                continue;
            }
            return Some(i);
        }
    }
    None
}

fn clean_label(raw: &str) -> String {
    let s = raw
        .trim()
        .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | '>' | '#' | '|'))
        .trim()
        .trim_matches(|c: char| matches!(c, '*' | '_' | '`' | '"' | '\''))
        .trim();
    s.to_ascii_lowercase()
}

fn score_label(label_lower: &str, profile: &FieldProfile) -> f64 {
    if label_lower.is_empty() {
        return 0.0;
    }
    let clean_name = profile.name.replace('_', " ").to_ascii_lowercase();
    if label_lower == clean_name || label_lower == profile.name.to_ascii_lowercase() {
        return 0.98;
    }
    for alias in &profile.aliases {
        if label_lower == *alias {
            return 0.94;
        }
    }

    let label_tokens = tokenize_prose(label_lower);
    if label_tokens.is_empty() {
        return 0.0;
    }

    // Check alias phrase containment
    for alias in &profile.aliases {
        if alias.contains(' ') && label_lower.contains(alias.as_str()) {
            return 0.88;
        }
    }

    // Token overlap against field tokens + description tokens
    let mut matched = 0usize;
    let mut specific_matched = 0usize;
    for tok in &profile.tokens {
        if label_tokens
            .iter()
            .any(|lt| lt == tok || stems_close(lt, tok))
        {
            matched += 1;
            if profile.specific_tokens.contains(tok) {
                specific_matched += 1;
            }
        }
    }

    if matched > 0 {
        let recall = matched as f64 / profile.tokens.len().max(1) as f64;
        let precision = matched as f64 / label_tokens.len().max(1) as f64;
        let mut score = 0.45 + 0.35 * recall + 0.15 * precision;
        if !profile.specific_tokens.is_empty() && specific_matched == 0 {
            // Matched only a generic type word like "url" or "price" while missing the specific qualifier.
            score *= 0.55;
        }
        return score.min(0.95);
    }

    // Single-word alias exact token match
    for alias in &profile.aliases {
        if !alias.contains(' ') && label_tokens.iter().any(|lt| lt == alias) {
            if profile.specific_tokens.is_empty()
                || label_tokens
                    .iter()
                    .any(|lt| profile.specific_tokens.iter().any(|st| stems_close(lt, st)))
            {
                return 0.78;
            }
            return 0.58;
        }
    }

    // Description keyword overlap (secondary fallback)
    if !profile.description_tokens.is_empty() {
        let desc_hits = profile
            .description_tokens
            .iter()
            .filter(|dt| label_tokens.iter().any(|lt| lt == *dt))
            .count();
        if desc_hits >= 2 {
            return (0.50 + 0.10 * desc_hits as f64).min(0.75);
        }
    }

    0.0
}

fn has_explicit_absence_declaration(lines: &[LineSlice<'_>], profile: &FieldProfile) -> bool {
    let full = lines.iter().map(|l| l.text).collect::<Vec<_>>().join("\n");
    let _ = full;
    for line in lines {
        let raw = line.text;
        let trimmed = raw.trim();
        if let Some(sep) = find_kv_separator(raw) {
            let label = clean_label(&raw[..sep]);
            if score_label(&label, profile) >= 0.65 {
                let val = raw[sep + 1..].trim();
                if is_absence_marker(val) {
                    return true;
                }
            }
        }
        // Standalone explicit negative sentence for SLA / apply / pricing
        let low = trimmed.to_ascii_lowercase();
        match profile.semantic {
            SemanticHint::SlaUptime => {
                if (low.contains("no sla")
                    || low.contains("no uptime guarantee")
                    || low.contains("sla: none")
                    || low.contains("sla not offered")
                    || low.contains("without an sla")
                    || low.contains("does not offer an sla"))
                    && !re_percent().is_match(trimmed)
                {
                    return true;
                }
            }
            SemanticHint::ApplyUrl => {
                if (low.contains("invite-only")
                    || low.contains("invite only")
                    || low.contains("applications closed")
                    || low.contains("currently closed")
                    || low.contains("no public application"))
                    && !re_url().is_match(trimmed)
                {
                    return true;
                }
            }
            SemanticHint::PriceCurrency => {
                if (low.contains("contact sales for pricing")
                    || low.contains("pricing: custom")
                    || low.contains("custom pricing only")
                    || low.contains("pricing not disclosed")
                    || low.contains("quote on request"))
                    && !re_currency().is_match(trimmed)
                {
                    return true;
                }
            }
            SemanticHint::PaymentTerms => {
                if (low.contains("payment terms not disclosed")
                    || low.contains("payment terms: tbd")
                    || low.contains("payment terms: n/a")
                    || low.contains("payout terms not listed"))
                    && !re_payment_terms().is_match(trimmed)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn is_absence_marker(raw: &str) -> bool {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | ';' | '"' | '\'' | '*' | '_' | '`' | '—' | '–' | '-'
            )
        })
        .trim()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        return true;
    }
    matches!(
        cleaned.as_str(),
        "n/a"
            | "na"
            | "none"
            | "null"
            | "nil"
            | "tbd"
            | "tba"
            | "unknown"
            | "unspecified"
            | "not specified"
            | "not disclosed"
            | "not available"
            | "not listed"
            | "not provided"
            | "not offered"
            | "not applicable"
            | "unavailable"
            | "none listed"
            | "none offered"
            | "contact sales"
            | "contact us"
            | "upon request"
            | "custom quote"
            | "invite only"
            | "invite-only"
    ) || cleaned.starts_with("n/a ")
        || cleaned.starts_with("n/a(")
        || cleaned.starts_with("not disclosed")
        || cleaned.starts_with("not specified")
        || cleaned.starts_with("not available")
        || cleaned.starts_with("no sla")
        || cleaned.starts_with("none (")
}

// ─────────────────────────────────────────────────────────────────────────────
// Domain & typed extractors
// ─────────────────────────────────────────────────────────────────────────────

fn extract_email_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);

    for m in re_email().find_iter(text) {
        let email = m.as_str();
        let email_low = email.to_ascii_lowercase();
        let local = email_low.split('@').next().unwrap_or("");
        let span = [m.start(), m.end()];

        let mut score = 0.62;

        // Check if inside a matching labelled span
        let mut on_labelled = false;
        for lv in &labelled {
            if span[0] >= lv.value_start && span[1] <= lv.value_end {
                score = (0.55 + 0.42 * lv.label_score).min(0.98);
                on_labelled = true;
                break;
            }
        }

        // Context window around match
        let ctx = context_window(text, span[0], span[1], 140, 80).to_ascii_lowercase();
        if !on_labelled {
            let ctx_hits = count_profile_hits(&ctx, profile);
            if ctx_hits > 0 {
                score += (0.12 * ctx_hits as f64).min(0.28);
            }
            if ctx.contains("mailto:") || ctx.contains("email") || ctx.contains("contact") {
                score += 0.08;
            }
        }

        // Role alignment on local part
        let noisy_locals = [
            "noreply",
            "no-reply",
            "donotreply",
            "do-not-reply",
            "bounce",
            "mailer-daemon",
            "postmaster",
            "dmca",
            "abuse",
            "privacy",
            "gdpr",
            "dpo",
            "legal",
            "security",
        ];
        let asks_for_noisy = profile
            .specific_tokens
            .iter()
            .any(|t| noisy_locals.iter().any(|n| n.contains(t.as_str())));
        if !asks_for_noisy
            && noisy_locals
                .iter()
                .any(|n| local == *n || local.starts_with(n))
        {
            if !on_labelled {
                continue;
            }
            score -= 0.55;
        }
        if profile
            .specific_tokens
            .iter()
            .any(|t| local.contains(t.as_str()))
        {
            score += 0.14;
        }
        if matches!(
            local,
            "partners"
                | "partner"
                | "affiliates"
                | "affiliate"
                | "contact"
                | "hello"
                | "info"
                | "sales"
                | "support"
                | "team"
        ) && !asks_for_noisy
        {
            score += 0.06;
        }

        cands.push(Candidate {
            value: Value::String(email.to_string()),
            span,
            score: score.clamp(0.0, 0.98),
        });
    }

    cands
}

fn extract_url_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);
    let is_apply = profile.semantic == SemanticHint::ApplyUrl;

    for m in re_url().find_iter(text) {
        let raw_url = m.as_str();
        // Trim trailing sentence punctuation while preserving exact byte span.
        let trimmed = raw_url.trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
        if trimmed.len() < 10 {
            continue;
        }
        let span = [m.start(), m.start() + trimmed.len()];
        let url_low = trimmed.to_ascii_lowercase();

        let mut score = if is_apply { 0.20 } else { 0.52 };

        // Inside matching labelled span
        let mut on_labelled = false;
        for lv in &labelled {
            if span[0] >= lv.value_start && span[1] <= lv.value_end {
                score = (0.58 + 0.39 * lv.label_score).min(0.98);
                on_labelled = true;
                break;
            }
        }

        let ctx = context_window(text, span[0], span[1], 140, 80).to_ascii_lowercase();

        if is_apply {
            let apply_path_cues = [
                "/apply",
                "/signup",
                "/sign-up",
                "/register",
                "/join",
                "/enroll",
                "/application",
                "/affiliate",
                "/affiliates",
                "/partner",
                "/partners",
                "partners.",
                "affiliates.",
                "apply.",
                "impact.com",
                "partnerstack.com",
                "shareasale.com",
                "cj.com",
                "firstpromoter",
            ];
            let apply_ctx_cues = [
                "apply",
                "application",
                "sign up",
                "signup",
                "register",
                "join the program",
                "join our",
                "join now",
                "become a partner",
                "become an affiliate",
                "enroll",
                "partner portal",
                "affiliate portal",
            ];
            let path_hit = apply_path_cues.iter().any(|c| url_low.contains(c));
            let ctx_hit = apply_ctx_cues.iter().any(|c| ctx.contains(c));
            if path_hit {
                score += 0.44;
            }
            if ctx_hit {
                score += 0.30;
            }
            if !on_labelled && !path_hit && !ctx_hit {
                score = 0.15;
            }
        } else if !on_labelled {
            let ctx_hits = count_profile_hits(&ctx, profile);
            score += (0.14 * ctx_hits as f64).min(0.32);
            for tok in &profile.specific_tokens {
                if url_low.contains(tok.as_str()) {
                    score += 0.18;
                }
            }
        }

        // Penalize social / boilerplate / legal links unless specifically requested
        let noise_urls = [
            "twitter.com",
            "x.com/",
            "facebook.com",
            "linkedin.com",
            "instagram.com",
            "youtube.com",
            "/privacy",
            "/terms",
            "/legal",
            "/cookies",
            "/cookie-policy",
            "/gdpr",
            "/unsubscribe",
            "/status",
            "status.",
            "/blog",
        ];
        let asks_noise = profile
            .specific_tokens
            .iter()
            .any(|t| noise_urls.iter().any(|n| n.contains(t.as_str())));
        if !asks_noise && noise_urls.iter().any(|n| url_low.contains(n)) {
            score -= 0.45;
        }

        cands.push(Candidate {
            value: Value::String(trimmed.to_string()),
            span,
            score: score.clamp(0.0, 0.98),
        });
    }

    cands
}

fn extract_sla_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);

    for cap in re_percent().captures_iter(text) {
        let full = cap.get(0).expect("full");
        let num_str = cap.get(1).expect("num").as_str();
        let Ok(pct) = num_str.parse::<f64>() else {
            continue;
        };
        if !(0.0..=100.0).contains(&pct) {
            continue;
        }
        let span = [full.start(), full.end()];
        let ctx = context_window(text, span[0], span[1], 120, 80).to_ascii_lowercase();

        let on_labelled = labelled
            .iter()
            .find(|lv| span[0] >= lv.value_start && span[1] <= lv.value_end);

        let has_sla_ctx = ctx.contains("sla")
            || ctx.contains("uptime")
            || ctx.contains("availability")
            || ctx.contains("service level")
            || ctx.contains("guaranteed");

        if on_labelled.is_none() && !has_sla_ctx {
            continue;
        }

        // Avoid confusing commission/discount percentages (`30% commission`) with uptime SLA.
        if on_labelled.is_none()
            && pct < 90.0
            && (ctx.contains("commission") || ctx.contains("discount") || ctx.contains("off"))
        {
            continue;
        }

        let mut score = if let Some(lv) = on_labelled {
            (0.60 + 0.37 * lv.label_score).min(0.98)
        } else {
            0.78
        };
        if pct >= 95.0 {
            score = (score + 0.08).min(0.98);
        }
        if ctx.contains("sla") && ctx.contains("uptime") {
            score = (score + 0.05).min(0.98);
        }

        let value = match profile.primary_type {
            SchemaType::Number => number_to_value(pct, false),
            SchemaType::Integer => number_to_value(pct, true),
            _ => Value::String(full.as_str().to_string()),
        };

        cands.push(Candidate { value, span, score });
    }

    cands
}

fn extract_percentage_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);

    for cap in re_percent().captures_iter(text) {
        let full = cap.get(0).expect("full");
        let num_str = cap.get(1).expect("num").as_str();
        let Ok(pct) = num_str.parse::<f64>() else {
            continue;
        };
        let span = [full.start(), full.end()];
        let ctx = context_window(text, span[0], span[1], 120, 80).to_ascii_lowercase();

        let on_labelled = labelled
            .iter()
            .find(|lv| span[0] >= lv.value_start && span[1] <= lv.value_end);

        let hits = count_profile_hits(&ctx, profile);
        if on_labelled.is_none() && hits == 0 {
            continue;
        }

        let score = if let Some(lv) = on_labelled {
            (0.60 + 0.37 * lv.label_score).min(0.98)
        } else {
            (0.62 + 0.12 * hits as f64).min(0.90)
        };

        let value = match profile.primary_type {
            SchemaType::Number => number_to_value(pct, false),
            SchemaType::Integer => number_to_value(pct, true),
            _ => Value::String(full.as_str().to_string()),
        };
        cands.push(Candidate { value, span, score });
    }

    cands
}

fn extract_price_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);
    let wants_payout = profile
        .tokens
        .iter()
        .any(|t| matches!(t.as_str(), "payout" | "threshold" | "withdrawal"));
    let wants_monthly = profile.tokens.iter().any(|t| {
        matches!(
            t.as_str(),
            "monthly" | "starting" | "plan" | "price" | "pricing"
        )
    });

    for cap in re_currency().captures_iter(text) {
        let full = cap.get(0).expect("full");
        let num_str = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        let clean_num = num_str.replace(',', "");
        let Ok(amount) = clean_num.parse::<f64>() else {
            continue;
        };
        let span = [full.start(), full.end()];
        let full_low = full.as_str().to_ascii_lowercase();
        let ctx = context_window(text, span[0], span[1], 110, 70).to_ascii_lowercase();

        let on_labelled = labelled
            .iter()
            .find(|lv| span[0] >= lv.value_start && span[1] <= lv.value_end);

        let mut score = if let Some(lv) = on_labelled {
            (0.62 + 0.35 * lv.label_score).min(0.98)
        } else {
            let hits = count_profile_hits(&ctx, profile);
            if hits == 0
                && !ctx.contains("price")
                && !ctx.contains("pricing")
                && !ctx.contains("starting")
                && !ctx.contains("starts at")
                && !ctx.contains("plan")
                && !ctx.contains("payout")
                && !ctx.contains("/mo")
                && !ctx.contains("per month")
            {
                0.30
            } else {
                (0.58 + 0.10 * hits as f64).min(0.88)
            }
        };

        if wants_payout {
            if ctx.contains("payout") || ctx.contains("threshold") || ctx.contains("minimum") {
                score = (score + 0.15).min(0.98);
            } else if ctx.contains("/mo")
                || ctx.contains("per month")
                || ctx.contains("starting at")
            {
                score -= 0.35;
            }
        } else if wants_monthly && on_labelled.is_none() {
            if full_low.contains("/mo")
                || full_low.contains("per month")
                || ctx.contains("starting at")
                || ctx.contains("starts at")
                || ctx.contains("from ")
                || ctx.contains("monthly")
                || ctx.contains("starter")
            {
                score = (score + 0.14).min(0.95);
            }
            if (ctx.contains("minimum payout")
                || ctx.contains("min payout")
                || ctx.contains("payout threshold"))
                && !ctx.contains("starting")
                && !full_low.contains("/mo")
            {
                score -= 0.35;
            }
        }

        let value = match profile.primary_type {
            SchemaType::Number => number_to_value(amount, false),
            SchemaType::Integer => number_to_value(amount, true),
            _ => Value::String(full.as_str().trim().to_string()),
        };

        cands.push(Candidate {
            value,
            span,
            score: score.clamp(0.0, 0.98),
        });
    }

    // Fallback: if numeric price is on a strongly labelled line without `$` (e.g. `monthly_price_usd: 29.50`)
    if cands.is_empty() {
        cands.extend(extract_numeric_candidates(text, lines, profile));
    }

    cands
}

fn extract_payment_terms_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);

    // 1. Direct pattern matches (`Net-30`, `Net 45`, `Monthly on the 15th`, `Within 30 days`, etc.)
    for m in re_payment_terms().find_iter(text) {
        let span = [m.start(), m.end()];
        let matched_text = m.as_str();
        let ctx = context_window(text, span[0], span[1], 120, 80).to_ascii_lowercase();

        let on_labelled = labelled
            .iter()
            .find(|lv| span[0] >= lv.value_start && span[1] <= lv.value_end);

        let is_explicit_net = matched_text.to_ascii_lowercase().starts_with("net");
        let has_pay_ctx = ctx.contains("pay")
            || ctx.contains("payout")
            || ctx.contains("billing")
            || ctx.contains("invoice")
            || ctx.contains("settlement")
            || ctx.contains("disburs")
            || ctx.contains("wire")
            || ctx.contains("paypal")
            || ctx.contains("ach")
            || ctx.contains("commission");

        if on_labelled.is_none() && !is_explicit_net && !has_pay_ctx {
            continue;
        }

        let score = if let Some(lv) = on_labelled {
            (0.66 + 0.32 * lv.label_score).min(0.98)
        } else if is_explicit_net {
            if has_pay_ctx {
                0.90
            } else {
                0.78
            }
        } else {
            0.76
        };

        cands.push(Candidate {
            value: Value::String(matched_text.to_string()),
            span,
            score,
        });
    }

    // 2. Full labelled payment-terms line value (e.g. `Payment Terms: Net-30 via ACH or wire`)
    for lv in &labelled {
        if lv.label_score >= 0.70 && !is_absence_marker(lv.value) && lv.value.len() <= 140 {
            cands.push(Candidate {
                value: Value::String(lv.value.to_string()),
                span: [lv.value_start, lv.value_end],
                score: (0.62 + 0.34 * lv.label_score).min(0.96),
            });
        }
    }

    cands
}

fn extract_date_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);

    for m in re_date().find_iter(text) {
        let span = [m.start(), m.end()];
        let on_labelled = labelled
            .iter()
            .find(|lv| span[0] >= lv.value_start && span[1] <= lv.value_end);
        let ctx = context_window(text, span[0], span[1], 100, 60).to_ascii_lowercase();
        let hits = count_profile_hits(&ctx, profile);

        let score = if let Some(lv) = on_labelled {
            (0.62 + 0.35 * lv.label_score).min(0.98)
        } else if hits > 0 {
            (0.64 + 0.10 * hits as f64).min(0.90)
        } else {
            0.52
        };

        cands.push(Candidate {
            value: Value::String(m.as_str().to_string()),
            span,
            score,
        });
    }

    cands
}

fn extract_phone_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);

    for m in re_phone().find_iter(text) {
        let span = [m.start(), m.end()];
        let on_labelled = labelled
            .iter()
            .find(|lv| span[0] >= lv.value_start && span[1] <= lv.value_end);
        let ctx = context_window(text, span[0], span[1], 100, 50).to_ascii_lowercase();
        let hits = count_profile_hits(&ctx, profile);
        if on_labelled.is_none()
            && hits == 0
            && !ctx.contains("phone")
            && !ctx.contains("tel")
            && !ctx.contains("call")
        {
            continue;
        }
        let score = if let Some(lv) = on_labelled {
            (0.62 + 0.34 * lv.label_score).min(0.96)
        } else {
            0.74
        };
        cands.push(Candidate {
            value: Value::String(m.as_str().to_string()),
            span,
            score,
        });
    }
    cands
}

fn extract_pattern_candidates(text: &str, pattern: &str, profile: &FieldProfile) -> Vec<Candidate> {
    // Strip leading `^` / trailing `$` when searching inside a larger document,
    // while sub-schema validation still enforces the exact anchored pattern.
    let search_pat = pattern
        .strip_prefix('^')
        .unwrap_or(pattern)
        .strip_suffix('$')
        .unwrap_or_else(|| pattern.strip_prefix('^').unwrap_or(pattern));

    let Ok(re) = compile_bounded_regex(search_pat) else {
        return Vec::new();
    };
    let mut cands = Vec::new();
    for m in re.find_iter(text).take(64) {
        if m.as_str().is_empty() {
            continue;
        }
        let span = [m.start(), m.end()];
        let ctx = context_window(text, span[0], span[1], 100, 60).to_ascii_lowercase();
        let hits = count_profile_hits(&ctx, profile);
        let score = (0.62 + 0.14 * hits as f64).min(0.94);
        cands.push(Candidate {
            value: Value::String(m.as_str().to_string()),
            span,
            score,
        });
    }
    cands
}

fn extract_numeric_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    let labelled = find_labelled_spans(text, lines, profile);
    let is_int = profile.primary_type == SchemaType::Integer;

    // 1. Strongly prefer numbers on labelled lines.
    for lv in &labelled {
        if is_absence_marker(lv.value) {
            continue;
        }
        if let Some(cap) = re_number().captures(lv.value) {
            let m = cap.get(1).expect("num");
            let clean = m.as_str().replace(',', "");
            if let Ok(num) = clean.parse::<f64>() {
                if is_int && num.fract() != 0.0 {
                    continue;
                }
                let span = [lv.value_start + m.start(), lv.value_start + m.end()];
                cands.push(Candidate {
                    value: number_to_value(num, is_int),
                    span,
                    score: (0.60 + 0.36 * lv.label_score).min(0.97),
                });
            }
        }
    }

    // 2. Contextual prose numbers near field tokens (e.g. `30-day cookie window`).
    if cands.is_empty() && !profile.specific_tokens.is_empty() {
        for cap in re_number().captures_iter(text).take(256) {
            let m = cap.get(1).expect("num");
            let span = [m.start(), m.end()];
            let clean = m.as_str().replace(',', "");
            let Ok(num) = clean.parse::<f64>() else {
                continue;
            };
            if is_int && num.fract() != 0.0 {
                continue;
            }
            let ctx = context_window(text, span[0], span[1], 70, 50).to_ascii_lowercase();
            let hits = count_profile_hits(&ctx, profile);
            if hits > 0 {
                cands.push(Candidate {
                    value: number_to_value(num, is_int),
                    span,
                    score: (0.55 + 0.14 * hits as f64).min(0.86),
                });
            }
        }
    }

    cands
}

fn extract_labelled_string_candidates(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Vec<Candidate> {
    let mut cands = Vec::new();
    for lv in find_labelled_spans(text, lines, profile) {
        if is_absence_marker(lv.value) {
            continue;
        }
        // Strip balanced outer quotes while preserving exact inner byte span.
        let (s, e, val) = strip_outer_quotes_span(text, lv.value_start, lv.value_end);
        if val.is_empty() || is_absence_marker(val) {
            continue;
        }
        cands.push(Candidate {
            value: Value::String(val.to_string()),
            span: [s, e],
            score: (0.55 + 0.38 * lv.label_score).min(0.95),
        });
    }
    cands
}

fn extract_boolean_candidate(
    text: &str,
    lines: &[LineSlice<'_>],
    profile: &FieldProfile,
) -> Option<Candidate> {
    // 1. Check labelled lines first (`Free SSL: Yes`, `API Available: false`).
    for lv in find_labelled_spans(text, lines, profile) {
        if let Some((b, rel_s, rel_e)) = parse_bool_phrase(lv.value) {
            let span = [lv.value_start + rel_s, lv.value_start + rel_e];
            if span[0] < span[1] && span[1] <= text.len() {
                return Some(Candidate {
                    value: Value::Bool(b),
                    span,
                    score: (0.64 + 0.33 * lv.label_score).min(0.97),
                });
            }
        }
    }

    // 2. Check lines mentioning all specific tokens of the boolean field.
    if !profile.specific_tokens.is_empty() {
        for line in lines {
            let low = line.text.to_ascii_lowercase();
            let hits = profile
                .specific_tokens
                .iter()
                .filter(|t| low.contains(t.as_str()))
                .count();
            if hits == profile.specific_tokens.len() {
                if let Some((b, rel_s, rel_e)) = parse_bool_phrase(line.text) {
                    let span = [line.start + rel_s, line.start + rel_e];
                    if span[0] < span[1] && span[1] <= text.len() {
                        return Some(Candidate {
                            value: Value::Bool(b),
                            span,
                            score: 0.78,
                        });
                    }
                }
            }
        }
    }

    None
}

fn parse_bool_phrase(raw: &str) -> Option<(bool, usize, usize)> {
    let low = raw.to_ascii_lowercase();
    // Check negative multi-word phrases before positive words (`not included` vs `included`).
    let negatives = [
        "not included",
        "not available",
        "not supported",
        "not offered",
        "not certified",
        "not enabled",
        "unavailable",
        "unsupported",
        "disabled",
        "false",
        "no",
    ];
    for pat in negatives {
        if let Some(pos) = find_word_boundary(&low, pat) {
            return Some((false, pos, pos + pat.len()));
        }
    }
    let positives = [
        "included",
        "available",
        "supported",
        "offered",
        "certified",
        "enabled",
        "true",
        "yes",
    ];
    for pat in positives {
        if let Some(pos) = find_word_boundary(&low, pat) {
            return Some((true, pos, pos + pat.len()));
        }
    }
    None
}

fn extract_const_candidate(
    text: &str,
    const_val: &Value,
    profile: &FieldProfile,
) -> Option<Candidate> {
    let needle = match const_val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    let low_text = text.to_ascii_lowercase();
    let low_needle = needle.to_ascii_lowercase();
    let pos = find_word_boundary(&low_text, &low_needle)?;
    let end = pos + low_needle.len();
    if !text.is_char_boundary(pos) || !text.is_char_boundary(end) {
        return None;
    }
    let ctx = context_window(text, pos, end, 100, 60).to_ascii_lowercase();
    let hits = count_profile_hits(&ctx, profile);
    Some(Candidate {
        value: const_val.clone(),
        span: [pos, end],
        score: (0.76 + 0.08 * hits as f64).min(0.96),
    })
}

fn extract_enum_candidate(
    text: &str,
    lines: &[LineSlice<'_>],
    enum_vals: &[Value],
    profile: &FieldProfile,
) -> Option<Candidate> {
    let labelled = find_labelled_spans(text, lines, profile);
    let mut best: Option<Candidate> = None;

    for variant in enum_vals {
        let needle = match variant {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => continue,
            _ => continue,
        };
        if needle.is_empty() {
            continue;
        }
        let pat = format!(r"(?i)\b{}\b", regex::escape(&needle));
        let Ok(re) = compile_bounded_regex(&pat) else {
            continue;
        };
        for m in re.find_iter(text).take(32) {
            let span = [m.start(), m.end()];
            let on_labelled = labelled
                .iter()
                .find(|lv| span[0] >= lv.value_start && span[1] <= lv.value_end);
            let ctx = context_window(text, span[0], span[1], 110, 60).to_ascii_lowercase();
            let hits = count_profile_hits(&ctx, profile);

            let score = if let Some(lv) = on_labelled {
                (0.65 + 0.33 * lv.label_score).min(0.98)
            } else if hits > 0 {
                (0.66 + 0.10 * hits as f64).min(0.92)
            } else if needle.len() >= 3 {
                0.56
            } else {
                0.35
            };

            let cand = Candidate {
                value: variant.clone(),
                span,
                score,
            };
            if best.as_ref().is_none_or(|b| cand.score > b.score) {
                best = Some(cand);
            }
        }
    }

    best.filter(|c| c.score >= 0.48)
}

fn extract_array_candidate(
    text: &str,
    lines: &[LineSlice<'_>],
    root: &Value,
    unwrapped: &Value,
    profile: &FieldProfile,
) -> Option<Candidate> {
    let items_schema = unwrapped.get("items")?;
    let item_unwrapped = unwrap_nullable_schema(root, items_schema);
    let item_type = schema_primary_type(root, items_schema).unwrap_or(SchemaType::String);

    // 1. If items have an `enum`, collect every matching enum variant present in text.
    if let Some(Value::Array(enum_vals)) = item_unwrapped.get("enum") {
        let mut found_items: Vec<(usize, usize, Value)> = Vec::new();
        for variant in enum_vals {
            let Some(needle) = variant.as_str() else {
                continue;
            };
            let pat = format!(r"(?i)\b{}\b", regex::escape(needle));
            if let Ok(re) = compile_bounded_regex(&pat) {
                if let Some(m) = re.find(text) {
                    found_items.push((m.start(), m.end(), variant.clone()));
                }
            }
        }
        if !found_items.is_empty() {
            found_items.sort_by_key(|(s, _, _)| *s);
            let span_start = found_items.first().expect("non-empty").0;
            let span_end = found_items.last().expect("non-empty").1;
            let vals: Vec<Value> = found_items.into_iter().map(|(_, _, v)| v).collect();
            return Some(Candidate {
                value: Value::Array(vals),
                span: [span_start, span_end],
                score: 0.84,
            });
        }
    }

    // 2. Labelled comma/semicolon-separated list (`Regions: US-East, EU-West, AP-South`).
    for lv in find_labelled_spans(text, lines, profile) {
        if is_absence_marker(lv.value) {
            continue;
        }
        let parts: Vec<&str> = lv
            .value
            .split([',', ';', '|'])
            .map(str::trim)
            .filter(|p| !p.is_empty() && !is_absence_marker(p))
            .collect();
        if parts.is_empty() {
            continue;
        }
        let mut arr = Vec::new();
        for part in parts {
            let parsed = match item_type {
                SchemaType::String => Some(Value::String(part.to_string())),
                SchemaType::Integer => part
                    .replace(',', "")
                    .parse::<i64>()
                    .ok()
                    .map(|i| Value::Number(Number::from(i))),
                SchemaType::Number => part
                    .replace([',', '$', '%'], "")
                    .parse::<f64>()
                    .ok()
                    .and_then(Number::from_f64)
                    .map(Value::Number),
                SchemaType::Boolean => parse_bool_phrase(part).map(|(b, _, _)| Value::Bool(b)),
                _ => None,
            };
            if let Some(v) = parsed {
                if validate_subschema(root, items_schema, &v) {
                    arr.push(v);
                }
            }
        }
        if !arr.is_empty() {
            return Some(Candidate {
                value: Value::Array(arr),
                span: [lv.value_start, lv.value_end],
                score: (0.60 + 0.34 * lv.label_score).min(0.95),
            });
        }
    }

    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Utility helpers (UTF-8 safe slicing, tokenization, scoring)
// ─────────────────────────────────────────────────────────────────────────────

fn number_to_value(n: f64, as_int: bool) -> Value {
    if as_int {
        Value::Number(Number::from(n.round() as i64))
    } else if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
        // Keep clean integer JSON representation when exact, or float otherwise.
        Number::from_f64(n)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    } else {
        Number::from_f64(n)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

fn context_window(text: &str, start: usize, end: usize, before: usize, after: usize) -> &str {
    let mut lo = start.saturating_sub(before);
    while lo > 0 && !text.is_char_boundary(lo) {
        lo -= 1;
    }
    let mut hi = (end + after).min(text.len());
    while hi < text.len() && !text.is_char_boundary(hi) {
        hi += 1;
    }
    &text[lo..hi]
}

fn trim_span(text: &str, start: usize, end: usize) -> Option<(usize, usize, &str)> {
    if start > end
        || end > text.len()
        || !text.is_char_boundary(start)
        || !text.is_char_boundary(end)
    {
        return None;
    }
    let slice = &text[start..end];
    let lead = slice.len() - slice.trim_start().len();
    let trail = slice.len() - slice.trim_end().len();
    let s = start + lead;
    let e = end.saturating_sub(trail);
    if s >= e {
        None
    } else {
        Some((s, e, &text[s..e]))
    }
}

fn strip_outer_quotes_span(text: &str, start: usize, end: usize) -> (usize, usize, &str) {
    let slice = &text[start..end];
    if slice.len() >= 2 {
        let bytes = slice.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"')
            || (first == b'\'' && last == b'\'')
            || (first == b'`' && last == b'`')
        {
            return (start + 1, end - 1, &text[start + 1..end - 1]);
        }
    }
    (start, end, slice)
}

fn find_word_boundary(haystack_lower: &str, needle_lower: &str) -> Option<usize> {
    let bytes = haystack_lower.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = haystack_lower[search_from..].find(needle_lower) {
        let pos = search_from + rel;
        let end = pos + needle_lower.len();
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return Some(pos);
        }
        search_from = pos + 1;
        while search_from < haystack_lower.len() && !haystack_lower.is_char_boundary(search_from) {
            search_from += 1;
        }
    }
    None
}

fn tokenize_identifier(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = name.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                out.push(cur.to_ascii_lowercase());
                cur.clear();
            }
            continue;
        }
        if c.is_ascii_uppercase() && i > 0 && chars[i - 1].is_ascii_lowercase() && !cur.is_empty() {
            out.push(cur.to_ascii_lowercase());
            cur.clear();
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur.to_ascii_lowercase());
    }
    out
}

fn tokenize_prose(s: &str) -> Vec<String> {
    let stopwords: BTreeSet<&str> = [
        "the", "a", "an", "of", "for", "to", "in", "on", "at", "by", "or", "and", "is", "be",
        "with", "from", "that", "this", "as", "it",
    ]
    .into_iter()
    .collect();
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|t| t.len() >= 2 && !stopwords.contains(t.as_str()))
        .collect()
}

fn stems_close(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a_s = a.strip_suffix('s').unwrap_or(a);
    let b_s = b.strip_suffix('s').unwrap_or(b);
    a_s == b_s && a_s.len() >= 3
}

fn count_profile_hits(ctx_lower: &str, profile: &FieldProfile) -> usize {
    let mut hits = 0usize;
    for tok in &profile.specific_tokens {
        if find_word_boundary(ctx_lower, tok).is_some() {
            hits += 1;
        }
    }
    for alias in &profile.aliases {
        if alias.contains(' ') && ctx_lower.contains(alias.as_str()) {
            hits += 1;
        }
    }
    hits
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_extract_verbatim_byte_spans_and_no_hallucination() {
        let doc = "Acme Cloud Hosting Partner Program\n\
                   Contact Email: partners@acmecloud.io\n\
                   Apply Link: https://partners.acmecloud.io/apply\n\
                   Payment Terms: Net-30 via ACH or wire\n\
                   Starting Price: $19.99/mo\n\
                   Uptime SLA: 99.95%\n";
        let schema = json!({
            "type": "object",
            "properties": {
                "contact_email": { "type": ["string", "null"] },
                "apply_link": { "type": ["string", "null"] },
                "payment_terms": { "type": ["string", "null"] },
                "starting_price_usd": { "type": ["number", "null"] },
                "sla_uptime_pct": { "type": ["number", "null"] }
            },
            "required": ["contact_email", "apply_link", "payment_terms", "starting_price_usd", "sla_uptime_pct"],
            "additionalProperties": false
        });
        let res = extract_from_text(doc, &schema, true, 0.60, &[]);
        assert!(res.schema_valid);
        assert!(!res.abstain);
        assert!(!res.escalate);
        assert!(res.missing_fields.is_empty());
        assert_eq!(res.data["contact_email"], "partners@acmecloud.io");
        assert_eq!(
            res.data["apply_link"],
            "https://partners.acmecloud.io/apply"
        );
        assert_eq!(res.data["starting_price_usd"], 19.99);
        assert_eq!(res.data["sla_uptime_pct"], 99.95);

        for (k, f) in &res.fields {
            assert_eq!(f.status, FieldStatus::Found, "field {k} should be found");
            let [s, e] = f.byte_span.expect("byte_span");
            assert_eq!(
                &doc[s..e],
                f.source_passage.as_deref().unwrap(),
                "verbatim slice mismatch for {k}"
            );
        }
    }

    #[test]
    fn schema_extract_handles_utf8_and_missing_fields_honestly() {
        let doc = "Nordic Host — Cloud Infrastructure (€)\n\
                   Support: support@nordichost.eu\n\
                   Uptime SLA: Not disclosed\n\
                   Website: https://nordichost.eu/privacy\n";
        let schema = json!({
            "type": "object",
            "properties": {
                "contact_email": { "type": ["string", "null"] },
                "apply_link": { "type": ["string", "null"] },
                "sla_uptime_pct": { "type": ["number", "null"] }
            },
            "required": ["contact_email", "apply_link", "sla_uptime_pct"],
            "additionalProperties": false
        });
        let res = extract_from_text(doc, &schema, true, 0.60, &[]);
        assert!(res.schema_valid);
        assert!(res.abstain);
        assert!(res.escalate);
        assert_eq!(res.fields["contact_email"].status, FieldStatus::Found);
        assert_eq!(res.fields["apply_link"].status, FieldStatus::NotFound);
        assert_eq!(res.fields["sla_uptime_pct"].status, FieldStatus::NotFound);
        assert_eq!(res.data["apply_link"], Value::Null);
        assert_eq!(res.data["sla_uptime_pct"], Value::Null);
    }
}
