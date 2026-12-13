//! OpenAI-compatible Chat Completions endpoint (`POST /v1/chat/completions`, #1790)
//! backed by deterministic, schema-validated, evidence-grounded extraction.
//!
//! # Honesty contract
//!
//! In the public XERJ build, **no generative LLM is loaded** behind this endpoint.
//! `POST /v1/chat/completions` performs deterministic evidence-based schema extraction
//! ([`crate::schema_extract`]) and strict JSON Schema validation ([`crate::schema_json`])
//! over the caller's message payloads (`user`/`tool` messages + optional `context`) and
//! optional local XERJ `index` passages. It **never** calls an external API and **never**
//! hallucinates field values absent from the evidence.
//!
//! The `model` field in the response is always reported truthfully as
//! [`DETERMINISTIC_MODEL_ID`] (`"xerj-deterministic-extract-1"`), never impersonating a
//! hosted model name; the caller's requested model name is echoed under
//! `xerj.requested_model`.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::schema_extract::{
    assemble_source_text, extract_from_text, ExtractionCitation, FieldExtraction, FieldStatus,
    DEFAULT_CONFIDENCE_THRESHOLD,
};
use crate::schema_json::{validate_instance, validate_schema_definition};
use crate::state::AppState;

/// Truthful model identifier emitted in `chat.completion.model`.
pub const DETERMINISTIC_MODEL_ID: &str = "xerj-deterministic-extract-1";

/// Request payload for `POST /v1/chat/completions`.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatCompletionsRequest {
    #[serde(default = "default_requested_model")]
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub response_format: Option<Value>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<usize>,
    /// Optional local XERJ index to retrieve grounding passages from.
    #[serde(default)]
    pub index: Option<String>,
    /// Optional retrieval query when `index` is supplied.
    #[serde(default)]
    pub query: Option<String>,
    /// Optional explicit grounding context appended to message payload evidence.
    #[serde(default)]
    pub context: Option<String>,
    /// Optional confidence threshold below which `xerj.escalate` becomes `true`.
    #[serde(default)]
    pub confidence_threshold: Option<f64>,
}

fn default_requested_model() -> String {
    DETERMINISTIC_MODEL_ID.to_string()
}

/// OpenAI chat message supporting both string and multi-part array content.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: MessageContent,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(untagged)]
pub enum MessageContent {
    #[default]
    Null,
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
}

impl MessageContent {
    fn as_text(&self) -> String {
        match self {
            MessageContent::Null => String::new(),
            MessageContent::Text(s) => s.clone(),
            MessageContent::Parts(parts) => parts
                .iter()
                .filter(|p| p.kind == "text")
                .filter_map(|p| p.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// Parsed OpenAI `response_format`.
#[derive(Debug, Clone)]
enum ParsedResponseFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        strict: bool,
        schema: Value,
    },
}

/// OpenAI-conformant `chat.completion` response plus `xerj` calibrated metadata.
#[derive(Debug, Clone, Serialize)]
pub struct ChatCompletionsResponse {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub model: &'static str,
    pub choices: Vec<ChatChoice>,
    pub usage: ChatUsage,
    pub xerj: XerjCompletionMetadata,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatChoice {
    pub index: usize,
    pub message: AssistantMessage,
    pub finish_reason: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct AssistantMessage {
    pub role: &'static str,
    pub content: String,
    pub refusal: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatUsage {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub total_tokens: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct XerjCompletionMetadata {
    pub requested_model: String,
    pub engine_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_name: Option<String>,
    pub schema_valid: bool,
    pub confidence: f64,
    pub abstain: bool,
    pub escalate: bool,
    pub missing_fields: Vec<String>,
    pub fields: BTreeMap<String, FieldExtraction>,
    pub citations: Vec<ExtractionCitation>,
}

/// HTTP handler for `POST /v1/chat/completions`.
pub async fn chat_completions_handler(
    State(state): State<AppState>,
    Json(req): Json<ChatCompletionsRequest>,
) -> Response {
    if req.messages.is_empty() && req.context.is_none() && req.index.is_none() {
        return openai_bad_request(
            "messages",
            "empty_messages",
            "`messages` must contain at least one message (or supply `context` / `index`)",
        );
    }

    if let Some(temp) = req.temperature {
        if !(0.0..=2.0).contains(&temp) || !temp.is_finite() {
            return openai_bad_request(
                "temperature",
                "invalid_value",
                "`temperature` must be between 0.0 and 2.0",
            );
        }
    }

    let format = match parse_response_format(req.response_format.as_ref()) {
        Ok(f) => f,
        Err((param, code, msg)) => return openai_bad_request(param, code, &msg),
    };

    // Assemble evidence strictly from payload messages (`user` / `tool`) and optional `context`,
    // never from `system` instruction prose unless no payload messages exist.
    let inline_evidence = collect_message_evidence(&req.messages, req.context.as_deref());
    let prompt_bytes = req
        .messages
        .iter()
        .map(|m| m.content.as_text().len())
        .sum::<usize>()
        + req.context.as_deref().map_or(0, str::len);

    let schema_for_query = match &format {
        ParsedResponseFormat::JsonSchema { schema, .. } => schema.clone(),
        _ => json!({}),
    };

    let (source_text, segments) = match assemble_source_text(
        &state,
        if inline_evidence.is_empty() {
            None
        } else {
            Some(inline_evidence.as_str())
        },
        req.index.as_deref(),
        req.query.as_deref(),
        &schema_for_query,
        None,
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

    let (content, refusal, xerj_meta) = match format {
        ParsedResponseFormat::JsonSchema {
            name,
            strict,
            schema,
        } => {
            let extracted = extract_from_text(&source_text, &schema, strict, threshold, &segments);

            let (content, refusal, schema_valid) = if extracted.schema_valid {
                // Defensive re-check guaranteeing zero schema violations on emitted JSON.
                debug_assert!(validate_instance(&schema, &extracted.data).is_ok());
                let serialized =
                    serde_json::to_string(&extracted.data).unwrap_or_else(|_| "{}".to_string());
                (serialized, None, true)
            } else {
                // Non-nullable required field lacked grounded evidence: abstain explicitly
                // rather than fabricating or emitting a schema-violating JSON object.
                let abstain_payload = json!({
                    "abstain": true,
                    "escalate": true,
                    "missing_fields": extracted.missing_fields,
                });
                let refusal_msg = format!(
                    "insufficient grounded evidence for required non-nullable fields: {}",
                    extracted.missing_fields.join(", ")
                );
                (
                    serde_json::to_string(&abstain_payload).unwrap_or_else(|_| "{}".to_string()),
                    Some(refusal_msg),
                    false,
                )
            };

            let meta = XerjCompletionMetadata {
                requested_model: req.model.clone(),
                engine_mode: "deterministic_evidence_extract",
                schema_name: Some(name),
                schema_valid,
                confidence: extracted.confidence,
                abstain: extracted.abstain,
                escalate: extracted.escalate,
                missing_fields: extracted.missing_fields,
                fields: extracted.fields,
                citations: extracted.citations,
            };
            (content, refusal, meta)
        }
        ParsedResponseFormat::JsonObject => {
            let (obj_value, fields, citations, confidence) =
                extract_freeform_json_object(&source_text, &segments);
            let abstain = fields.is_empty();
            let escalate = abstain || confidence < threshold;
            let serialized = serde_json::to_string(&obj_value).unwrap_or_else(|_| "{}".to_string());
            let meta = XerjCompletionMetadata {
                requested_model: req.model.clone(),
                engine_mode: "deterministic_evidence_extract",
                schema_name: None,
                schema_valid: obj_value.is_object(),
                confidence,
                abstain,
                escalate,
                missing_fields: Vec::new(),
                fields,
                citations,
            };
            (serialized, None, meta)
        }
        ParsedResponseFormat::Text => {
            let (obj_value, fields, citations, confidence) =
                extract_freeform_json_object(&source_text, &segments);
            let abstain = fields.is_empty();
            let escalate = abstain || confidence < threshold;
            let content = if fields.is_empty() {
                "No structured key-value evidence found (deterministic extraction mode; no generative LLM is loaded in the public build).".to_string()
            } else {
                serde_json::to_string(&obj_value).unwrap_or_else(|_| "{}".to_string())
            };
            let meta = XerjCompletionMetadata {
                requested_model: req.model.clone(),
                engine_mode: "deterministic_evidence_extract",
                schema_name: None,
                schema_valid: true,
                confidence,
                abstain,
                escalate,
                missing_fields: Vec::new(),
                fields,
                citations,
            };
            (content, None, meta)
        }
    };

    let prompt_tokens = estimate_tokens(prompt_bytes.max(source_text.len()));
    let completion_tokens = estimate_tokens(content.len());
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let resp = ChatCompletionsResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4().simple()),
        object: "chat.completion",
        created,
        model: DETERMINISTIC_MODEL_ID,
        choices: vec![ChatChoice {
            index: 0,
            message: AssistantMessage {
                role: "assistant",
                content,
                refusal,
            },
            finish_reason: "stop",
        }],
        usage: ChatUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        },
        xerj: xerj_meta,
    };

    (StatusCode::OK, Json(resp)).into_response()
}

fn parse_response_format(
    raw: Option<&Value>,
) -> Result<ParsedResponseFormat, (&'static str, &'static str, String)> {
    let Some(val) = raw else {
        return Ok(ParsedResponseFormat::Text);
    };
    let Some(obj) = val.as_object() else {
        return Err((
            "response_format",
            "invalid_response_format",
            "`response_format` must be a JSON object".to_string(),
        ));
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Err((
            "response_format.type",
            "missing_response_format_type",
            "`response_format.type` must be a string (`json_schema`, `json_object`, or `text`)"
                .to_string(),
        ));
    };
    match kind {
        "text" => Ok(ParsedResponseFormat::Text),
        "json_object" => Ok(ParsedResponseFormat::JsonObject),
        "json_schema" => {
            let Some(js) = obj.get("json_schema").and_then(Value::as_object) else {
                return Err((
                    "response_format.json_schema",
                    "missing_json_schema",
                    "`response_format.json_schema` object is required when type is `json_schema`"
                        .to_string(),
                ));
            };
            let name = js
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("response")
                .to_string();
            let strict = js.get("strict").and_then(Value::as_bool).unwrap_or(false);
            let Some(schema) = js.get("schema") else {
                return Err((
                    "response_format.json_schema.schema",
                    "missing_schema",
                    "`response_format.json_schema.schema` is required".to_string(),
                ));
            };
            if let Err(e) = validate_schema_definition(schema) {
                return Err((
                    "response_format.json_schema.schema",
                    "invalid_schema",
                    e.to_string(),
                ));
            }
            Ok(ParsedResponseFormat::JsonSchema {
                name,
                strict,
                schema: schema.clone(),
            })
        }
        other => Err((
            "response_format.type",
            "unsupported_response_format",
            format!("unsupported response_format.type `{other}`"),
        )),
    }
}

fn collect_message_evidence(messages: &[ChatMessage], extra_context: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ctx) = extra_context {
        if !ctx.trim().is_empty() {
            parts.push(ctx.to_string());
        }
    }
    let payload_msgs: Vec<String> = messages
        .iter()
        .filter(|m| m.role == "user" || m.role == "tool")
        .map(|m| m.content.as_text())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if !payload_msgs.is_empty() {
        parts.extend(payload_msgs);
    } else {
        for m in messages {
            let t = m.content.as_text();
            if !t.trim().is_empty() {
                parts.push(t);
            }
        }
    }
    parts.join("\n\n")
}

/// Deterministic `json_object` extractor: parses grounded `Key: Value` lines with exact
/// verbatim byte spans so `response_format: { "type": "json_object" }` always emits a valid
/// JSON object with provenance and zero hallucinated keys.
fn extract_freeform_json_object(
    text: &str,
    segments: &[crate::schema_extract::SourceSegment],
) -> (
    Value,
    BTreeMap<String, FieldExtraction>,
    Vec<ExtractionCitation>,
    f64,
) {
    let mut map = Map::new();
    let mut fields = BTreeMap::new();
    let mut citations = Vec::new();

    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let line_len = chunk.trim_end_matches(['\r', '\n']).len();
        let line = &text[offset..offset + line_len];
        let line_start = offset;
        offset += chunk.len();

        let Some(colon_idx) = find_plain_colon(line) else {
            continue;
        };
        let raw_key = line[..colon_idx]
            .trim()
            .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | '#'))
            .trim()
            .trim_matches(|c: char| matches!(c, '*' | '_' | '`' | '"'));
        if raw_key.is_empty() || raw_key.len() > 48 || raw_key.split_whitespace().count() > 5 {
            continue;
        }
        let key = normalize_json_key(raw_key);
        if key.is_empty() || map.contains_key(&key) {
            continue;
        }
        let val_slice = &line[colon_idx + 1..];
        let lead = val_slice.len() - val_slice.trim_start().len();
        let trail = val_slice.len() - val_slice.trim_end().len();
        let v_start = line_start + colon_idx + 1 + lead;
        let v_end = (line_start + line_len).saturating_sub(trail);
        if v_start >= v_end || !text.is_char_boundary(v_start) || !text.is_char_boundary(v_end) {
            continue;
        }
        let raw_val = &text[v_start..v_end];
        if raw_val.is_empty() {
            continue;
        }
        let typed_val = infer_scalar_json_value(raw_val);
        let conf = 0.85;
        let seg = segments
            .iter()
            .find(|s| v_start >= s.start && v_end <= s.end);
        map.insert(key.clone(), typed_val.clone());
        fields.insert(
            key.clone(),
            FieldExtraction {
                value: typed_val,
                status: FieldStatus::Found,
                source_passage: Some(raw_val.to_string()),
                byte_span: Some([v_start, v_end]),
                confidence: conf,
            },
        );
        citations.push(ExtractionCitation {
            field: key,
            source_passage: raw_val.to_string(),
            byte_span: [v_start, v_end],
            confidence: conf,
            index: seg.and_then(|s| s.index.clone()),
            doc_id: seg.and_then(|s| s.doc_id.clone()),
        });
    }

    let conf = if fields.is_empty() { 0.0 } else { 0.85 };
    (Value::Object(map), fields, citations, conf)
}

fn find_plain_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' {
            let before = &line[..i];
            if before.ends_with("http") || before.ends_with("https") || before.ends_with("mailto") {
                continue;
            }
            return Some(i);
        }
    }
    None
}

fn normalize_json_key(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    out.trim_end_matches('_').to_string()
}

fn infer_scalar_json_value(s: &str) -> Value {
    if s.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if s.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if let Ok(i) = s.parse::<i64>() {
        return json!(i);
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() {
            return json!(f);
        }
    }
    Value::String(s.to_string())
}

fn estimate_tokens(byte_len: usize) -> usize {
    if byte_len == 0 {
        0
    } else {
        byte_len.div_ceil(4)
    }
}

fn openai_bad_request(param: &str, code: &str, message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "param": param,
                "code": code,
            }
        })),
    )
        .into_response()
}
