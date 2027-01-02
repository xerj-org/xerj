//! Ordered, read-only batch retrieval over the existing `_msearch` endpoint.
//! No answer generation or confidence threshold is inferred from a BM25 score.
use serde_json::{json, Value};
use xerj_common::xccode::render::{
    leane_no_line, leane_weak_line, mark_weak_hits, one_hit_per_file, render_answer, AnswerFormat,
    AnswerOpts,
};

use crate::{
    build_search_with_mapping, fetch_mapping, search_index, token_budget, tool_text, vectors, Ctx,
};

/// Keys one `queries` item may carry (#2497). Named in the refusal, so an
/// agent that sent `index` or `prefix` on an item learns where they go.
const ITEM_KEYS: &[&str] = &["key", "query", "identifier", "field", "_source"];
/// Keys of the call itself.
const ENVELOPE_KEYS: &[&str] = &[
    "queries",
    "index",
    "prefix",
    "size",
    "max_tokens",
    "include_vectors",
    "format",
];

pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// #2497: the node-side deadline for one whole `_msearch`, sent as
/// `batch_timeout`. The node runs items one after another, and the HTTP
/// client gives the call 30 s (the MCP `REQUEST_TIMEOUT`, and `xerj
/// batch-search`'s client), the time it gives one search. Without a budget a
/// few slow items added up past 30 s and the client dropped the whole batch,
/// though each item alone finished. 25 s leaves the transfer 5 s; an item
/// the budget does not reach fails alone as `search_incomplete`.
pub(crate) const BATCH_TIME_BUDGET_MS: u64 = 25_000;

pub(crate) fn spec() -> Value {
    json!({
        "name":"xerj_batch_search",
        "description": "Search 1..50 IDs or questions in one call, in input order. Shares the CLI xerj batch-search adapter. Each result has its zero-based position, optional caller key, and status hits, abstain (only a complete empty search), or error. Hits carry citations: index/id plus file/line or record locator when available. This retrieves evidence, not generated answers or calibrated confidence. Use identifier plus an explicitly keyword-mapped field for exact IDs; query takes plain text or an ES query clause. One bad item never discards its siblings; identical inputs remain separate. The batch shares one 25 s time budget; an item it does not reach fails alone as search_incomplete. Uses one _msearch request, plus at most one mapping read; a response over 32 MiB is retried in halves, and an item still over it alone fails alone. Omitted or null max_tokens defaults to 4000 and caps the entire successful JSON response, a token counted as 4 UTF-8 bytes (an estimate of model tokens, not a tokenizer). Budgeting removes raw hit bodies, then extra hits, retaining each item's status and at least one citation per matched item. If that minimum cannot fit, returns an actionable tool error, never truncated JSON or a false abstention. Errors are not truncated.",
        "inputSchema":{
            "type":"object", "additionalProperties":false,
            "properties":{
                "queries":{"type":"array","minItems":1,"maxItems":50,
                    "description":"Ordered queries. A plain string item is shorthand for {\"query\": <string>}. Duplicate keys are allowed; position is authoritative. Entire input is limited to 1 MiB.",
                    "items":{"anyOf":[{"type":"string","minLength":1},{"type":"object",
                        "description":"Pass query, or identifier plus field. Items are checked one by one: an item with an unknown key, or with both query and identifier, fails alone and its error lists the allowed keys (key, query, identifier, field, _source); the other items still run.",
                        "properties":{
                        "key":{"type":"string","description":"Optional correlation key, at most 256 UTF-8 bytes."},
                        "query":{"oneOf":[{"type":"string","minLength":1},{"type":"object"}],
                            "description":"Plain text or ES query clause; a string that is a JSON object is read as the clause. Cannot be combined with identifier/field."},
                        "identifier":{"type":"string","minLength":1,"description":"Exact value, used verbatim in a term query; requires field."},
                        "field":{"type":"string","minLength":1,"description":"Flat keyword field for identifier. Must be mapped as keyword wherever present; unreadable, absent or conflicting mappings fail this item."},
                        "_source":{"description":"Source filtering for this item's hits (bool, field list, or {includes,excludes}). Default: the whole _source, minus embedding vectors."}
                    }}]}},
                "index":{"type":"string","description":"Index or pattern; alternative to prefix. Defaults to ax-*."},
                "prefix":{"type":"string","description":"Autoindex prefix, e.g. project searches project-*. Cannot combine with index."},
                "size":{"type":"integer","minimum":1,"maximum":50,"default":3,"description":"Maximum hits per item."},
                "include_vectors":vectors::arg_schema(),
                "format":crate::answer::json_format_schema(),
                "max_tokens":{"type":"integer","minimum":32,"default":token_budget::DEFAULT_JSON_MAX_TOKENS,"description":format!("Whole-response budget; a token is counted as {}; minimum 32. Omitted or null defaults to 4000; pass a larger integer for more. A successful response NEVER exceeds it. Preserves ordered item outcomes and at least one citation per matched item, removing raw bodies first. Refuses if that minimum cannot fit; split the batch or increase the budget. Errors are outside this budget.", token_budget::TOKENIZER_NAME)}
            },"required":["queries"]
        }
    })
}

fn known_keys(value: &Value, allowed: &[&str]) -> Result<(), String> {
    let obj = value.as_object().ok_or("arguments must be a JSON object")?;
    if let Some(key) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!(
            "unsupported argument `{key}`; allowed: {}",
            allowed.join(", ")
        ));
    }
    Ok(())
}

/// [`known_keys`] for one item. The refusal fails that item only, and names
/// the call-level keys too when the item carried one of them.
fn known_item_keys(item: &Value) -> Result<(), String> {
    let obj = item
        .as_object()
        .ok_or("each item must be a query string or an object")?;
    let unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !ITEM_KEYS.contains(k))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let mut msg = format!(
        "unsupported item key{} {}; an item takes: {}",
        if unknown.len() == 1 { "" } else { "s" },
        unknown
            .iter()
            .map(|k| format!("`{k}`"))
            .collect::<Vec<_>>()
            .join(", "),
        ITEM_KEYS.join(", ")
    );
    let call_level: Vec<&str> = unknown
        .iter()
        .copied()
        .filter(|k| ENVELOPE_KEYS.contains(k))
        .collect();
    if !call_level.is_empty() {
        msg.push_str(&format!(
            ". {} applies to the whole batch: pass it next to `queries`, or send items for another index in a separate call",
            call_level
                .iter()
                .map(|k| format!("`{k}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Err(msg)
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("`{key}` must be a non-blank string"))
}

pub(super) struct Batch<'a> {
    index: String,
    size: usize,
    limit: Option<usize>,
    items: &'a [Value],
    include_vectors: bool,
    /// `Some(true)` JSON, `Some(false)` LeanT, `None` the default.
    as_json: Option<bool>,
}

pub(super) fn envelope(args: &Value) -> Result<Batch<'_>, String> {
    known_keys(args, ENVELOPE_KEYS)?;
    if args.to_string().len() > MAX_INPUT_BYTES {
        return Err("batch input exceeds 1 MiB; split it into smaller batches".into());
    }
    let index = search_index(args)?;
    let queries = args
        .get("queries")
        .and_then(Value::as_array)
        .filter(|a| (1..=50).contains(&a.len()))
        .ok_or("`queries` must be an array of 1..50 items")?;
    let size = match args.get("size") {
        None => 3,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=50).contains(n))
            .ok_or("`size` must be an integer from 1 to 50")? as usize,
    };
    let budget = token_budget::opt_max_tokens(args)?;
    let include_vectors = vectors::opt_include_vectors(args)?;
    Ok(Batch {
        index,
        size,
        limit: budget,
        items: queries,
        include_vectors,
        as_json: crate::answer::opt_json_format(args)?,
    })
}

fn validate_item(item: &Value) -> Result<(), String> {
    known_item_keys(item)?;
    if item
        .get("key")
        .is_some_and(|v| v.as_str().is_none_or(|s| s.len() > 256))
    {
        return Err("`key` must be a string of at most 256 UTF-8 bytes".into());
    }
    if let Some(query) = item.get("query") {
        if item.get("identifier").is_some() || item.get("field").is_some() {
            return Err("use either query or identifier plus field, not both".into());
        }
        if !(query.as_str().is_some_and(|s| !s.trim().is_empty())
            || query.as_object().is_some_and(|o| !o.is_empty()))
        {
            return Err("`query` must be non-blank text or a nonempty ES query object".into());
        }
    } else {
        text(item, "identifier")?;
        let field = text(item, "field")?;
        if field.contains('.') {
            return Err(
                "`field` must name a flat keyword field; nested fields are not supported".into(),
            );
        }
    }
    Ok(())
}

fn item_body(
    item: &Value,
    index: &str,
    size: usize,
    mapping: Option<&Value>,
) -> Result<Value, String> {
    if item.get("identifier").is_some() {
        let field = text(item, "field")?;
        let mappings = mapping
            .and_then(Value::as_object)
            .ok_or("cannot verify exact identifier field: mapping unavailable")?;
        let mut present = false;
        for m in mappings.values() {
            if let Some(spec) = m.pointer("/mappings/properties").and_then(|p| p.get(field)) {
                present = true;
                if spec["type"] != "keyword" || spec["index"] == false {
                    return Err(format!("exact identifier field `{field}` must be indexed keyword in every mapping where present"));
                }
            }
        }
        if !present {
            return Err(format!("exact identifier field `{field}` is not mapped"));
        }
        return Ok(json!({"query":{"term":{(field):item["identifier"]}},"size":size}));
    }
    // #3272: the item's own `_source`, else the whole source (vectors are
    // dropped from the response unless `include_vectors`).
    let source = item
        .get("_source")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(json!(true));
    let args = json!({"index":index,"query":item["query"],"size":size,"_source":source});
    let (_, _, body) = build_search_with_mapping(&args, mapping)?;
    let mut body = body.expect("search builder always supplies a body");
    if crate::plain_search_demotes_test_paths(&args, mapping) {
        body["size"] = json!(xerj_autoindex::search::search_fetch_size(size));
    }
    Ok(body)
}

fn item_base(position: usize, item: &Value) -> Value {
    let mut out = json!({"position":position});
    if let Some(key) = item
        .get("key")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 256)
    {
        out["key"] = json!(key);
    }
    out
}

fn failed(mut base: Value, error: Value) -> Value {
    base["status"] = json!("error");
    base["error"] = error;
    base
}

fn citation(hit: &Value) -> Result<Value, String> {
    let mut out = serde_json::Map::new();
    for key in ["_index", "_id"] {
        out.insert(key.into(), json!(text(hit, key)?));
    }
    if let Some(source) = hit.get("_source") {
        for key in [
            "ax_path",
            "path",
            "ax_file",
            "ax_locator",
            "line",
            "start_line",
            "page",
            "cell",
        ] {
            if let Some(v) = source.get(key).filter(|v| v.is_string() || v.is_number()) {
                out.insert(key.into(), v.clone());
            }
        }
    }
    for key in ["match_line", "match_lines"] {
        if let Some(v) = hit.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    Ok(Value::Object(out))
}

fn item_result(
    mut base: Value,
    mut response: Value,
    item: &Value,
    size: usize,
    mapping: Option<&Value>,
    include_vectors: bool,
) -> Value {
    let dropped = if include_vectors {
        Vec::new()
    } else {
        vectors::strip(&mut response)
    };
    if response.get("error").is_some_and(|v| !v.is_null())
        || response["status"].as_u64().is_some_and(|s| s >= 400)
    {
        return failed(base, response);
    }
    if response["timed_out"] == true
        || response
            .pointer("/_shards/failed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    {
        return failed(
            base,
            json!({
                "reason":"search_incomplete",
                "message":"this item hit its time limit (the batch shares one 25 s budget), so its hits are partial or missing; run it alone with xerj_search, or narrow it",
                "response":response
            }),
        );
    }
    let query = item.get("query").map(|v| {
        v.as_str()
            .map(str::to_string)
            .unwrap_or_else(|| v.to_string())
    });
    if let Some(query) = query {
        xerj_common::xccode::passage::annotate_search_match_lines(&mut response, &query);
    }
    if crate::plain_search_demotes_test_paths(&json!({"query":item["query"]}), mapping) {
        if let Some(hits) = response
            .pointer_mut("/hits/hits")
            .and_then(Value::as_array_mut)
        {
            xerj_autoindex::def::penalize_demoted_paths(hits);
            // #2513: the same README/docs/markdown penalty and sparse-definition
            // pass `xerj_search` runs, so one question ranks the same alone or
            // in a batch.
            if let Some(q) = item.get("query").and_then(Value::as_str) {
                xerj_common::xccode::render::demote_sparse_definition_hits(hits, q);
            }
            hits.truncate(size);
        }
    }
    let Some(hits) = response.pointer("/hits/hits").and_then(Value::as_array) else {
        return failed(
            base,
            json!({"reason":"invalid_search_response","message":"missing hits.hits"}),
        );
    };
    if hits.is_empty() {
        let total = response
            .pointer("/hits/total/value")
            .and_then(Value::as_u64)
            .or_else(|| response.pointer("/hits/total").and_then(Value::as_u64));
        if total.is_some_and(|n| n > 0) {
            return failed(
                base,
                json!({"reason":"invalid_search_response","message":"empty page despite a positive total"}),
            );
        }
        base["status"] = json!("abstain");
        base["abstain"] = json!(true);
        base["reason"] = json!("no_hits");
        return base;
    }
    let mut cited = Vec::new();
    for hit in hits.iter().take(size) {
        let citation = match citation(hit) {
            Ok(c) => c,
            Err(e) => {
                return failed(
                    base,
                    json!({"reason":"invalid_search_response","message":e}),
                )
            }
        };
        cited.push(json!({"citation":citation,"hit":hit}));
    }
    base["status"] = json!("hits");
    base["abstain"] = json!(false);
    base["hits"] = json!(cited);
    base["hits_omitted"] = json!(hits.len().saturating_sub(cited.len()));
    if !dropped.is_empty() {
        base["vectors_omitted"] = json!(dropped);
    }
    base
}

/// Why one `_msearch` round trip failed. Only an oversized body is worth
/// retrying smaller; every other failure belongs to the whole request.
enum MsearchError {
    TooLarge,
    Failed(String),
}

/// #2694 — one search per entry (its header and body lines), answered in
/// entry order. A response past [`MAX_RESPONSE_BYTES`] is retried as two
/// halves, so large records cost the items that carry them, not the batch;
/// an entry still too large on its own fails alone. Any other failure fails
/// the whole call, as a single `_msearch` always did.
async fn msearch_split(
    ctx: &Ctx,
    entries: &[String],
) -> Result<Vec<Result<Value, String>>, String> {
    let mut out: Vec<Option<Result<Value, String>>> = vec![None; entries.len()];
    let mut ranges = vec![(0, entries.len())];
    while let Some((start, end)) = ranges.pop() {
        match msearch(ctx, entries[start..end].concat()).await {
            Ok(responses) if responses.len() == end - start => {
                for (slot, response) in out[start..end].iter_mut().zip(responses) {
                    *slot = Some(Ok(response));
                }
            }
            Ok(_) => return Err("batch endpoint returned the wrong number of responses; item correspondence cannot be trusted".into()),
            Err(MsearchError::TooLarge) if end - start > 1 => {
                let mid = start + (end - start) / 2;
                // Popped last-in first: the lower half runs first.
                ranges.push((mid, end));
                ranges.push((start, mid));
            }
            Err(MsearchError::TooLarge) => {
                out[start] = Some(Err(
                    "this item's search response alone exceeds 32 MiB; lower size or narrow the query".into(),
                ));
            }
            Err(MsearchError::Failed(e)) => return Err(e),
        }
    }
    Ok(out
        .into_iter()
        .map(|slot| slot.expect("every range is answered or split"))
        .collect())
}

async fn msearch(ctx: &Ctx, ndjson: String) -> Result<Vec<Value>, MsearchError> {
    let url = format!(
        "{}/_msearch?batch_timeout={BATCH_TIME_BUDGET_MS}ms",
        ctx.base_url
    );
    let mut req = ctx
        .client
        .post(&url)
        .header("Content-Type", "application/x-ndjson")
        .body(ndjson);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let mut resp = req.send().await.map_err(|e| {
        MsearchError::Failed(crate::transport_failure_text(&ctx.base_url, &url, &e))
    })?;
    let status = resp.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MsearchError::Failed(crate::error_detail(&e)))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(MsearchError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let body = String::from_utf8_lossy(&bytes);
        if let Some(proxied) =
            crate::proxy_status_failure(&ctx.base_url, &url, status.as_u16(), &body)
        {
            return Err(MsearchError::Failed(proxied));
        }
        return Err(MsearchError::Failed(format!(
            "batch endpoint returned HTTP {status}: {body}"
        )));
    }
    let response: Value = serde_json::from_slice(&bytes)
        .map_err(|_| MsearchError::Failed("batch endpoint returned invalid JSON".into()))?;
    response
        .get("responses")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| MsearchError::Failed("batch endpoint returned no responses array".into()))
}

/// Never discard an item's outcome to meet a budget. At least one citation
/// survives each matched item; errors and abstentions retain their meanings.
fn budget(mut response: Value, limit: Option<usize>) -> Result<String, String> {
    let Some(limit) = limit else {
        return Ok(response.to_string());
    };
    let count = |v: &Value| token_budget::count_tokens(&v.to_string());
    if count(&response) <= limit {
        return Ok(response.to_string());
    }
    response["_token_budget"] = json!({"tokenizer":token_budget::TOKENIZER_ID,"max_tokens":limit});
    let mut used = count(&response);
    // Lower ranked items lose raw bodies first, but never their citations.
    let n = response["results"].as_array().unwrap().len();
    for i in (0..n).rev() {
        let len = response["results"][i]["hits"]
            .as_array()
            .map_or(0, Vec::len);
        for j in (0..len).rev() {
            if let Some(hit) = response["results"][i]["hits"][j]
                .as_object_mut()
                .unwrap()
                .remove("hit")
            {
                // Count just the removed subtree rather than serializing a
                // 32 MiB response once for every hit. That estimate rounds
                // per subtree, so the crossing is measured on the whole
                // response before it is trusted.
                used = used.saturating_sub(count(&json!({"hit":hit})));
            }
            if used <= limit {
                used = count(&response);
                if used <= limit {
                    return checked_budget(&response, limit);
                }
            }
        }
    }
    for i in (0..n).rev() {
        while response["results"][i]["hits"]
            .as_array()
            .is_some_and(|a| a.len() > 1)
        {
            let hit = response["results"][i]["hits"]
                .as_array_mut()
                .unwrap()
                .pop()
                .unwrap();
            used = used.saturating_sub(count(&hit));
            let omitted = response["results"][i]["hits_omitted"].as_u64().unwrap_or(0);
            response["results"][i]["hits_omitted"] = json!(omitted + 1);
            if used <= limit {
                used = count(&response);
                if used <= limit {
                    return checked_budget(&response, limit);
                }
            }
        }
    }
    let minimum = token_budget::count_tokens(&response.to_string());
    Err(format!("max_tokens {limit} cannot preserve every item outcome and one citation per matched item; this response needs at least {minimum} tokens (4 bytes each). Increase max_tokens or split the batch. Nothing was written."))
}

fn checked_budget(response: &Value, limit: usize) -> Result<String, String> {
    let text = response.to_string();
    if token_budget::count_tokens(&text) <= limit {
        Ok(text)
    } else {
        Err("batch budget accounting could not preserve valid JSON; increase max_tokens or split the batch".into())
    }
}

/// Does the default answer print as LeanT? Not when the caller asked for
/// source fields or vectors, and not for records: a record has no file line
/// to cite, the document is the answer (as in `xerj_search`).
fn text_by_default(items: &[Value], include_vectors: bool, results: &[Value]) -> bool {
    !include_vectors
        && items
            .iter()
            .all(|i| i.get("_source").is_none_or(Value::is_null))
        && results
            .iter()
            .filter_map(|r| r["hits"].as_array())
            .flatten()
            .all(|h| {
                ["ax_path", "path"]
                    .iter()
                    .any(|k| h["citation"][k].is_string())
            })
}

/// The results as LeanT text (`https://leant.org/spec`): one `mode <n> <query>` line per item, then its
/// files; `no` for an empty result and `weak` for an item that failed.
/// Passages shrink to fit `limit`, item outcomes and citations never go.
fn leane(
    items: &[Value],
    results: &[Value],
    batch_error: Option<&str>,
    limit: Option<usize>,
) -> Result<String, String> {
    let build = |chars: usize| {
        let mut out = batch_error
            .map(|e| leane_weak_line(e, None))
            .unwrap_or_default();
        for (item, result) in items.iter().zip(results) {
            let words = match (item["query"].as_str(), item["identifier"].as_str()) {
                (Some(q), _) | (None, Some(q)) => q.to_string(),
                _ => item["query"].to_string(),
            };
            let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
            let n = result["position"].as_u64().unwrap_or(0);
            let name = match result["key"].as_str() {
                Some(key) => format!("{n} {key}"),
                None => n.to_string(),
            };
            out.push_str(&format!("mode {}\n", clean(&format!("{name}: {words}"))));
            match result["status"].as_str() {
                Some("hits") => {
                    let hits: Vec<Value> = result["hits"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|h| h["hit"].clone())
                        .collect();
                    let mut answer = one_hit_per_file(
                        xerj_autoindex::search::answer_hits(&hits, &crate::answer::NO_ROOTS),
                        hits.len(),
                    );
                    mark_weak_hits(&mut answer);
                    out.push_str(&render_answer(
                        &answer,
                        &AnswerOpts {
                            format: if chars == 0 {
                                AnswerFormat::Leane
                            } else {
                                AnswerFormat::LeanePassage
                            },
                            snippet_chars: chars,
                            show_score: false,
                            more_hint: None,
                            max_lines: Some(xerj_autoindex::search::CLI_PASSAGE_LINES),
                        },
                    ));
                }
                Some("abstain") => out.push_str(&leane_no_line(&words, "zero-hits")),
                _ => {
                    let e = &result["error"];
                    let why = ["message", "details", "reason"]
                        .iter()
                        .find_map(|k| e[k].as_str().map(str::to_string))
                        .or_else(|| e["error"]["reason"].as_str().map(str::to_string))
                        .unwrap_or_else(|| e.to_string());
                    out.push_str(&leane_weak_line(&format!("item {n} failed: {why}"), None));
                }
            }
        }
        out
    };
    let Some(limit) = limit else {
        return Ok(build(LEANE_PASSAGE_CHARS));
    };
    let mut need = 0;
    for chars in [
        LEANE_PASSAGE_CHARS,
        LEANE_PASSAGE_CHARS / 2,
        LEANE_PASSAGE_CHARS / 4,
        0,
    ] {
        let text = build(chars);
        need = token_budget::count_tokens(&text);
        if need <= limit {
            return Ok(text);
        }
    }
    Err(format!("max_tokens {limit} cannot preserve every item outcome and its citations; this response needs at least {need} tokens (4 bytes each). Increase max_tokens or split the batch. Nothing was written."))
}

/// Characters of one passage in a LeanT batch.
const LEANE_PASSAGE_CHARS: usize = 400;

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// A finished batch: what to print, and whether an item failed.
pub(crate) struct Reply {
    pub text: String,
    pub item_errors: bool,
}

pub(crate) async fn execute(ctx: &Ctx, args: &Value) -> Result<Reply, String> {
    let Batch {
        index,
        size,
        limit,
        items,
        include_vectors,
        as_json,
    } = envelope(args)?;
    // #2497: a bare string item is shorthand for {"query": <string>}.
    // #3272: an item `query` string that is a JSON object is the clause.
    let items: Vec<Value> = items
        .iter()
        .map(|item| {
            let mut item = match item {
                Value::String(s) => json!({ "query": s }),
                other => other.clone(),
            };
            if let Some(Value::String(q)) = item.get("query").cloned() {
                let mut probe = json!({ "query": q });
                if crate::read_dsl_string(&mut probe) {
                    item["query"] = probe["query"].take();
                }
            }
            item
        })
        .collect();
    // Validate locally before any I/O; invalid items do not sink siblings.
    let validation: Vec<_> = items.iter().map(validate_item).collect();
    let needs_mapping = items.iter().zip(&validation).any(|(item, valid)| {
        valid.is_ok() && (item.get("identifier").is_some() || item["query"].is_string())
    });
    let mapping = if needs_mapping {
        fetch_mapping(ctx, &index).await
    } else {
        None
    };
    let mut results: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(i, item)| item_base(i, item))
        .collect();
    let mut pending = Vec::new();
    let mut batch_error = None;
    let mut entries = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let built = validation[i]
            .clone()
            .and_then(|()| item_body(item, &index, size, mapping.as_ref()));
        match built {
            Ok(body) => {
                entries.push(format!("{}\n{}\n", json!({"index":index}), body));
                pending.push(i);
            }
            Err(message) => {
                results[i] = failed(
                    results[i].clone(),
                    json!({"reason":"invalid_item","message":message}),
                )
            }
        }
    }
    if !pending.is_empty() {
        match msearch_split(ctx, &entries).await {
            Ok(responses) => {
                for (i, response) in pending.into_iter().zip(responses) {
                    results[i] = match response {
                        Ok(response) => item_result(
                            results[i].clone(),
                            response,
                            &items[i],
                            size,
                            mapping.as_ref(),
                            include_vectors,
                        ),
                        Err(message) => failed(
                            results[i].clone(),
                            json!({"reason":"response_too_large","message":message}),
                        ),
                    };
                }
            }
            Err(message) => {
                for i in pending {
                    results[i] = failed(
                        results[i].clone(),
                        json!({"reason":"batch_request_failed","details":"see batch_error"}),
                    );
                }
                // Preserve the complete transport error once, rather than
                // multiplying a large HTTP error body by up to 50 items.
                batch_error = Some(message);
            }
        }
    }
    let item_errors = results.iter().any(|r| r["status"] == "error");
    if as_json.map_or_else(
        || text_by_default(&items, include_vectors, &results),
        |json| !json,
    ) {
        return leane(&items, &results, batch_error.as_deref(), limit)
            .map(|text| Reply { text, item_errors });
    }
    let mut response = json!({"results":results});
    if let Some(error) = batch_error {
        response["batch_error"] = json!(error);
    }
    budget(response, limit).map(|text| Reply { text, item_errors })
}

pub(crate) async fn run(ctx: &Ctx, args: &Value) -> Value {
    match execute(ctx, args).await {
        Ok(reply) => tool_text(reply.text, false),
        Err(error) => tool_text(error, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranked_paths(result: &Value) -> Vec<String> {
        result["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["citation"]["ax_path"].as_str().unwrap().to_string())
            .collect()
    }

    /// #2513: a batch item ran only the test/example penalty, so a markdown
    /// note that `xerj_search` ranks behind the code stayed first in
    /// `xerj_batch_search`. Both now run the same doc pass.
    #[test]
    fn batch_items_get_the_doc_demotion_xerj_search_gets() {
        let code_mapping = json!({"ax-src": {"mappings": {"properties": {
            "name": {"type": "keyword"}, "code": {"type": "keyword"},
            "defs": {"type": "text"}, "body": {"type": "text"}
        }}}});
        let hit = |path: &str, score: f64| {
            json!({"_index": "ax-src", "_id": path, "_score": score,
                   "_source": {"ax_path": path}})
        };
        let response = || {
            json!({"hits": {"total": {"value": 3}, "hits": [
                hit("user-feedback/2026-11-03-autoindex-resume.md", 11.0),
                hit("README.md", 10.5),
                hit("src/autoindex/state.rs", 8.0),
            ]}})
        };
        let question = json!({"query": "autoindex resume journal"});
        let out = item_result(
            json!({"position": 0}),
            response(),
            &question,
            2,
            Some(&code_mapping),
            false,
        );
        assert_eq!(
            ranked_paths(&out),
            vec![
                "src/autoindex/state.rs",
                "user-feedback/2026-11-03-autoindex-resume.md"
            ]
        );
        assert_eq!(out["hits_omitted"], json!(0));

        let lookup = json!({"query": "AutoindexState"});
        let out = item_result(
            json!({"position": 0}),
            response(),
            &lookup,
            3,
            Some(&code_mapping),
            false,
        );
        assert_eq!(
            ranked_paths(&out)[0],
            "user-feedback/2026-11-03-autoindex-resume.md",
            "a one-token lookup keeps the engine order"
        );
    }

    #[test]
    fn batch_budget_keeps_outcomes_and_citations_or_refuses() {
        let response = json!({"results":[
            {"position":0,"status":"hits","abstain":false,"hits_omitted":0,
             "hits":[{"citation":{"_index":"docs","_id":"one"},"hit":{"body":"word ".repeat(1000)}},
                     {"citation":{"_index":"docs","_id":"two"},"hit":{"body":"other ".repeat(1000)}}]},
            {"position":1,"status":"abstain","abstain":true,"reason":"no_hits"},
            {"position":2,"status":"error","error":{"reason":"backend_failed"}}
        ]});
        assert_eq!(
            budget(response.clone(), Some(10000)).unwrap(),
            response.to_string()
        );
        for limit in [32, 64, 80, 120, 300, 3000] {
            match budget(response.clone(), Some(limit)) {
                Ok(text) => {
                    assert!(token_budget::count_tokens(&text) <= limit);
                    let v: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(v["results"].as_array().unwrap().len(), 3);
                    assert_eq!(v["results"][0]["hits"][0]["citation"]["_id"], "one");
                    assert_eq!(v["results"][1]["status"], "abstain");
                    assert_eq!(v["results"][2]["status"], "error");
                }
                Err(e) => assert!(e.contains("needs at least"), "{e}"),
            }
        }
    }
}
