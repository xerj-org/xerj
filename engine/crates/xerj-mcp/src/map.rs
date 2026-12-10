//! `xerj_map` — the per-index field map from the autoindex catalog (#1055).
//!
//! The catalog index (`autoindex-catalog`) holds one `doc_kind: dataset`
//! document per dataset `xerj autoindex` indexed, and inside each of those,
//! `fields_json` carries the `FieldSpec` list the profiler inferred: name,
//! es_type, cardinality estimate, coverage, examples, and — since #1055 — the
//! sampled date/numeric min-max. The CLI renders that as `xerj autoindex
//! map`; an MCP agent had no way to reach it, which is why agents guessed
//! field names and ate unknown-field 400s on the DSL they then sent.
//!
//! This module is the READ side only and re-derives nothing: every fact in
//! the response comes from the catalog document verbatim. The catalog index
//! name is repeated here (a string constant in `xerj-autoindex/src/catalog.rs`)
//! because depending on that crate would drag the tree-sitter/SQLite/AWS
//! stack into this thin proxy; the name is a frozen on-disk contract there
//! (hashed into `index_identity`), which is what makes the copy safe — it
//! cannot be renamed in place.
//!
//! ## The per-index byte cap
//!
//! A response renders at most [`DEFAULT_MAX_BYTES`] of JSON per index entry.
//! The trim ladder, applied per entry until it fits and reported in the
//! entry's `trimmed` array (a stage that changes nothing is not reported):
//!
//! 1. per-field `examples` cut to the first example;
//! 2. `examples` dropped entirely;
//! 3. per-field `notes` dropped;
//! 4. fields dropped from the end of the list — it is sorted coverage
//!    descending, so the lowest-coverage fields go first — each counted in
//!    `fields_omitted`. A single field that alone exceeds the cap is dropped
//!    whole, which is what guarantees the ladder terminates.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::{tool_text, Ctx};

/// The catalog index, written by `xerj autoindex`. See the module docs for
/// why this is a copy and not a dependency.
pub const CATALOG_INDEX: &str = "autoindex-catalog";

/// Default per-index byte budget for the rendered entry (#1055 acceptance:
/// "default response ≤ 4 KB per index").
pub const DEFAULT_MAX_BYTES: usize = 4096;
/// Floor for a caller-supplied budget: below this not even one field entry
/// plus the index header renders, and the ladder would drop everything.
pub const MIN_MAX_BYTES: usize = 1024;
/// Datasets fetched (and rendered) per call. Each catalog doc carries the
/// whole `fields_json`, so this bounds the transfer; datasets past it are
/// reported in `indexes_omitted`.
pub const MAX_INDEXES: usize = 100;
/// Examples kept per field. The profiler caps at 3 today; this cap is the
/// published contract if that ever grows.
pub const MAX_EXAMPLES: usize = 5;

/// Past this many datasets, the default `xerj_map` answer is a summary page
/// (index, records, field names) instead of a full field entry per index.
/// A hundred 4 KB entries is what truncated the tool result.
pub const SUMMARY_AT: usize = 8;
/// Datasets in one default summary page.
pub const SUMMARY_PAGE: usize = 25;

/// The MCP clause of [`xerj_autoindex::catalog::MAP_NAMESPACE_HINT`].
const HINT_MCP_CLAUSE: &str = "(MCP `xerj_code_search`)";

/// The namespace hint `xerj_map` prints. `xerj_map` is a default tool and
/// `xerj_code_search` is not, so in a default session the hint says how the
/// tool gets listed instead of naming one the client cannot see.
pub(crate) fn namespace_hint(all_tools: bool) -> String {
    let hint = xerj_autoindex::catalog::MAP_NAMESPACE_HINT;
    if all_tools {
        hint.to_string()
    } else {
        hint.replace(
            HINT_MCP_CLAUSE,
            "(over MCP, `xerj_code_search` is listed when the server runs with \
             `xerj mcp --tools all`)",
        )
    }
}

/// Parsed, validated `xerj_map` arguments.
#[derive(Debug, Clone)]
pub(crate) struct MapArgs {
    /// Index name or `*`-glob; `None` = every catalogued index.
    pub index: Option<String>,
    /// Per-index byte budget for the rendered entry.
    pub max_bytes: usize,
    /// Skip this many datasets (record-count order) before rendering.
    pub offset: usize,
    /// How many datasets to return. `None` is the summary page when the
    /// catalog is large, and every fetched dataset otherwise.
    pub limit: Option<usize>,
    /// `Some(true)` forces full field entries. `Some(false)` forces the
    /// summary. `None` summarizes when no index filter is set and more than
    /// [`SUMMARY_AT`] datasets matched.
    pub detail: Option<bool>,
}

/// Parse and validate the tool arguments. Present-but-mistyped is an error,
/// never a silent drop (the `opt_typed` policy the rest of this crate holds).
pub(crate) fn parse_args(args: &Value) -> Result<MapArgs, String> {
    let index = match args.get("index") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Some(_) => return Err("`index` must be a string (index name or glob)".into()),
    };
    let max_bytes = match args.get("max_bytes") {
        None | Some(Value::Null) => DEFAULT_MAX_BYTES,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n >= MIN_MAX_BYTES)
            .ok_or_else(|| {
                format!(
                    "`max_bytes` must be an integer >= {MIN_MAX_BYTES} (default \
                     {DEFAULT_MAX_BYTES})"
                )
            })?,
    };
    let offset = match args.get("offset") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "`offset` must be an integer >= 0".to_string())?,
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| (1..=MAX_INDEXES).contains(n))
                .ok_or_else(|| format!("`limit` must be an integer from 1 to {MAX_INDEXES}"))?,
        ),
    };
    let detail = match args.get("detail") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("`detail` must be a boolean".into()),
    };
    Ok(MapArgs {
        index,
        max_bytes,
        offset,
        limit,
        detail,
    })
}

/// The `_search` body for the catalog read. Filter exact names with `term`
/// and globs with `wildcard` before the 100-result cap. Filtering a glob only
/// after the fetch could hide a matching dataset behind 100 larger ones.
pub(crate) fn catalog_body(args: &MapArgs) -> Value {
    let mut must = vec![json!({ "term": { "doc_kind": "dataset" } })];
    if let Some(name) = args.index.as_deref() {
        if name.contains('*') {
            must.push(json!({ "wildcard": { "index_name": name } }));
        } else {
            must.push(json!({ "term": { "index_name": name } }));
        }
    }
    let size = args.limit.unwrap_or(MAX_INDEXES).clamp(1, MAX_INDEXES);
    json!({
        "query": { "bool": { "must": must } },
        "from": args.offset,
        "size": size,
        "sort": [{ "record_count": "desc" }],
        // The dataset doc also carries sample_queries_json (by far its
        // largest field); project it out rather than transfer it to drop it.
        "_source": { "includes": [
            "index_name", "slug", "record_count", "file_count", "time_field", "time_min",
            "time_max", "semantic_field", "fields_json", "notes",
        ] },
    })
}

/// `*`-glob match — the only wildcard the tool documents. The first and last
/// segments are anchored at the ends of `s`; inner segments may sit
/// anywhere, in order. (So `ax-*` matches `ax-logs` but not `tax-logs`.)
pub(crate) fn glob_match(pattern: &str, s: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == s,
        Some((head, tail)) => {
            let Some(rest) = s.strip_prefix(head) else {
                return false;
            };
            if tail.is_empty() {
                return true; // trailing star: everything left matches
            }
            (0..=rest.len())
                .filter(|i| rest.is_char_boundary(*i))
                .any(|i| glob_match(tail, &rest[i..]))
        }
    }
}

/// Normalise one raw `FieldSpec` JSON object into the field entry the tool
/// returns: the FieldSpec keys an agent acts on, examples capped, absent
/// keys omitted. Unknown keys in the catalog's `fields_json` pass through —
/// this is a projection, not a re-derivation.
fn project_field(f: &Value) -> Value {
    let Some(obj) = f.as_object() else {
        return f.clone();
    };
    let mut out = Map::new();
    for (k, v) in obj {
        match k.as_str() {
            // `null_ratio` is 1−coverage and `avg_len` drove the semantic
            // election; neither changes a query an agent writes, and
            // `date_evidence` is restated more compactly by `date_enc`.
            "null_ratio" | "avg_len" | "date_evidence" => {}
            "examples" => {
                let capped: Vec<Value> = v
                    .as_array()
                    .map(|a| a.iter().take(MAX_EXAMPLES).cloned().collect())
                    .unwrap_or_default();
                if !capped.is_empty() {
                    out.insert(k.clone(), Value::Array(capped));
                }
            }
            // Only the overflow is information: an absent key already means
            // "counted, not capped", so `false` is noise on every field.
            "cardinality_overflow" => {
                if v.as_bool().unwrap_or(false) {
                    out.insert(k.clone(), v.clone());
                }
            }
            "coverage" => {
                // 3 decimals: byte-lean, and beyond the sample's precision
                // anyway.
                if let Some(c) = v.as_f64() {
                    out.insert(k.clone(), json!((c * 1000.0).round() / 1000.0));
                }
            }
            _ => {
                if !(v.is_null() || v.as_array().is_some_and(Vec::is_empty)) {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }
    Value::Object(out)
}

/// Build the full index entry from the dataset doc and the (possibly
/// trimmed) field list.
fn assemble_entry(
    doc: &Value,
    kept: &[Value],
    field_count: usize,
    trimmed: &[&'static str],
) -> Value {
    let mut entry = Map::new();
    entry.insert(
        "index".into(),
        doc.get("index_name").cloned().unwrap_or(Value::Null),
    );
    if let Some(n) = doc.get("record_count").filter(|v| v.is_number()) {
        entry.insert("records".into(), n.clone());
    }
    // #3275: the unit `records` is measured in is named by the top-level
    // `count_units`; `files` is the other number it refers to.
    if let Some(n) = doc.get("file_count").filter(|v| v.is_number()) {
        entry.insert("files".into(), n.clone());
    }
    for key in [
        "time_field",
        "time_min",
        "time_max",
        "semantic_field",
        "notes",
    ] {
        if let Some(v) = doc
            .get(key)
            .filter(|v| !v.is_null() && !v.as_array().is_some_and(Vec::is_empty))
        {
            entry.insert(key.into(), v.clone());
        }
    }
    entry.insert("field_count".into(), json!(field_count));
    entry.insert("fields".into(), Value::Array(kept.to_vec()));
    let omitted = field_count.saturating_sub(kept.len());
    if omitted > 0 {
        entry.insert("fields_omitted".into(), json!(omitted));
    }
    if !trimmed.is_empty() {
        entry.insert(
            "trimmed".into(),
            json!(trimmed.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
        );
    }
    Value::Object(entry)
}

/// Render one index entry under the byte budget. `fields` arrive already
/// projected and sorted (coverage desc, name asc) — the order the ladder's
/// "drop from the end" relies on.
fn render_entry(doc: &Value, mut kept: Vec<Value>, max_bytes: usize) -> Value {
    let field_count = kept.len();
    let mut trimmed: Vec<&'static str> = Vec::new();
    let fits = |entry: &Value| {
        serde_json::to_string(entry)
            .map(|s| s.len())
            .unwrap_or(usize::MAX)
            <= max_bytes
    };
    let mut entry = assemble_entry(doc, &kept, field_count, &trimmed);
    if fits(&entry) {
        return entry;
    }

    // Stage 1: examples cut to the first. Recorded only when it actually
    // cut something — an honest accounting, not a ritual label.
    let cut = kept.iter_mut().filter_map(|f| f.as_object_mut()).any(|o| {
        o.get("examples")
            .and_then(Value::as_array)
            .is_some_and(|ex| ex.len() > 1)
    });
    if cut {
        for f in &mut kept {
            if let Some(ex) = f.get("examples").and_then(Value::as_array) {
                if ex.len() > 1 {
                    let first = ex[..1].to_vec();
                    if let Some(o) = f.as_object_mut() {
                        o.insert("examples".into(), Value::Array(first));
                    }
                }
            }
        }
        trimmed.push("examples-cut-to-1");
        entry = assemble_entry(doc, &kept, field_count, &trimmed);
        if fits(&entry) {
            return entry;
        }
    }

    // Stage 2: examples dropped entirely.
    for f in &mut kept {
        if let Some(o) = f.as_object_mut() {
            o.remove("examples");
        }
    }
    trimmed.push("examples-dropped");
    entry = assemble_entry(doc, &kept, field_count, &trimmed);
    if fits(&entry) {
        return entry;
    }

    // Stage 3: per-field notes dropped.
    for f in &mut kept {
        if let Some(o) = f.as_object_mut() {
            o.remove("notes");
        }
    }
    trimmed.push("notes-dropped");
    entry = assemble_entry(doc, &kept, field_count, &trimmed);
    if fits(&entry) {
        return entry;
    }

    // Stage 4: drop fields from the end (lowest coverage first). A field
    // that alone exceeds the budget goes too — `kept` can reach empty, and
    // an entry with zero fields (but a truthful `field_count`) still
    // renders, which is what terminates this loop.
    trimmed.push("fields-dropped");
    while !kept.is_empty() {
        kept.pop();
        entry = assemble_entry(doc, &kept, field_count, &trimmed);
        if fits(&entry) {
            return entry;
        }
    }
    entry
}

/// Render the whole tool response from a catalog `_search` response.
/// Pure — every unit test below drives this with a hand-built catalog
/// response, no node required.
pub(crate) fn render_response(resp: &Value, args: &MapArgs) -> String {
    let hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total: u64 = resp
        .pointer("/hits/total/value")
        .and_then(Value::as_u64)
        .unwrap_or(hits.len() as u64);

    // Keep the local glob check so only the tool's documented `*` syntax
    // reaches the response even if the engine supports more wildcard syntax.
    let docs: Vec<Value> = hits
        .iter()
        .filter_map(|h| h.get("_source").cloned())
        .filter(|src| {
            args.index.as_deref().is_none_or(|p| {
                !p.contains('*')
                    || glob_match(
                        p,
                        src.get("index_name").and_then(Value::as_str).unwrap_or(""),
                    )
            })
        })
        .collect();

    let mut indexes: Vec<Value> = docs
        .iter()
        .map(|src| {
            let mut fields: Vec<Value> = src
                .get("fields_json")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .map(project_field)
                .collect();
            // Coverage desc, then name — the CLI map's order, and the order
            // the trim ladder's "drop from the end" relies on.
            fn cov_of(f: &Value) -> f64 {
                f.get("coverage").and_then(Value::as_f64).unwrap_or(0.0)
            }
            fn name_of(f: &Value) -> &str {
                f.get("name").and_then(Value::as_str).unwrap_or("")
            }
            fields.sort_by(|a, b| {
                cov_of(b)
                    .partial_cmp(&cov_of(a))
                    .unwrap()
                    .then_with(|| name_of(a).cmp(name_of(b)))
            });
            render_entry(src, fields, args.max_bytes)
        })
        .collect();
    // The engine already sorted by record_count desc; make the order total
    // so tied counts (and cap-truncated result sets) render deterministically.
    indexes.sort_by(|a, b| {
        let rc = |v: &Value| v.get("records").and_then(Value::as_u64).unwrap_or(0);
        rc(b).cmp(&rc(a)).then_with(|| {
            a.get("index")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(b.get("index").and_then(Value::as_str).unwrap_or(""))
        })
    });

    let summarize = match args.detail {
        Some(true) => false,
        Some(false) => true,
        None => args.index.is_none() && indexes.len() > SUMMARY_AT,
    };
    let page_limit = if summarize {
        args.limit.unwrap_or(SUMMARY_PAGE)
    } else {
        args.limit.unwrap_or(indexes.len())
    };
    let shown: Vec<Value> = if summarize {
        indexes.iter().take(page_limit).map(summary_entry).collect()
    } else {
        indexes.into_iter().take(page_limit).collect()
    };
    let mut out = Map::new();
    out.insert("matched".into(), json!(shown.len()));
    if summarize {
        out.insert("summary".into(), json!(true));
        out.insert(
            "hint".into(),
            json!(
                "summary page — pass `index` (name or glob) or `detail: true` with \
                 `offset`/`limit` for full field entries"
            ),
        );
    }
    if let Some(p) = &args.index {
        out.insert("pattern".into(), json!(p));
    }
    out.insert("indexes".into(), Value::Array(shown.clone()));
    // `from` already applied `offset` on a live fetch. Counting from the
    // rendered page (not the fetched page) is what makes a summary of 25
    // out of 161 say so, and it matches the old `total - hits` figure when
    // the whole fetch is rendered.
    let omitted = if summarize || args.limit.is_some() || args.offset > 0 {
        total.saturating_sub(args.offset as u64 + shown.len() as u64)
    } else {
        total.saturating_sub(hits.len() as u64)
    };
    if omitted > 0 {
        out.insert("indexes_omitted".into(), json!(omitted));
    }
    if docs.is_empty() {
        out.insert(
            "namespace_hint".into(),
            json!(namespace_hint(crate::profile::all_tools())),
        );
        out.insert(
            "hint".into(),
            json!(format!(
                "no datasets in {CATALOG_INDEX} match — the catalog is written by `xerj \
                 autoindex <folder>`; never-autoindexed indexes are not listed (ask the \
                 node's _cat/indices for those)"
            )),
        );
    }
    // #3275: top-level for the same reason — `records` and a match_all
    // `hits.total` differ by the file-card anchors, and without the unit an
    // agent reads them as two disagreeing live-doc counts.
    if !docs.is_empty() {
        out.insert(
            "count_units".into(),
            json!(xerj_autoindex::catalog::RECORD_COUNT_UNITS_HINT),
        );
    }
    // #2351: top-level, so a per-index byte trim cannot drop it. Indexes
    // written before the aliases still need `ax_path` and `line`.
    out.insert(
        "locator_hint".into(),
        json!(xerj_autoindex::HIT_LOCATOR_HINT),
    );
    Value::Object(out).to_string()
}

/// One summary row: enough to pick an index, not the field tables that
/// overflow the tool result.
fn summary_entry(entry: &Value) -> Value {
    let names: Vec<Value> = entry
        .get("fields")
        .and_then(Value::as_array)
        .map(|fs| {
            fs.iter()
                .filter_map(|f| f.get("name").cloned())
                .take(40)
                .collect()
        })
        .unwrap_or_default();
    json!({
        "index": entry.get("index").cloned().unwrap_or(Value::Null),
        "records": entry.get("records").cloned().unwrap_or(Value::Null),
        "files": entry.get("files").cloned().unwrap_or(Value::Null),
        "field_count": entry.get("field_count").cloned().unwrap_or(json!(0)),
        "field_names": names,
    })
}

/// Locator fields autoindex stamps on every record and maps as keyword
/// (`xerj_autoindex::PROVENANCE_FIELDS`). Copied here so this proxy does not
/// depend on that crate. The profiler never sees them, so a catalog written
/// before #2120 omits them from `fields_json` even though they are queryable.
const PROVENANCE_FIELDS: &[&str] = &[
    "ax_path",
    "ax_paths",
    "ax_file",
    "ax_locator",
    "ax_dataset",
    "ax_run",
    "ax_format",
];

fn provenance_field(name: &str) -> Value {
    json!({
        "name": name,
        "es_type": "keyword",
        "coverage": 1.0,
        "cardinality_est": 0,
        "notes": [
            "autoindex provenance locator, mapped keyword and stamped on every record; \
             not sampled, so cardinality_est 0 means unmeasured"
        ],
    })
}

fn mapped_only_field(name: &str, spec: &Value) -> Value {
    let es_type = spec.get("type").and_then(Value::as_str).unwrap_or("object");
    if PROVENANCE_FIELDS.contains(&name) {
        let mut field = provenance_field(name);
        if let Some(obj) = field.as_object_mut() {
            obj.insert("es_type".into(), json!(es_type));
        }
        field
    } else {
        json!({
            "name": name,
            "es_type": es_type,
            "notes": ["mapped on the index but absent from the profiled catalog"],
        })
    }
}

/// Union each dataset's `fields_json` with the index mapping's top-level
/// properties (or, when `mapping` is `None` because the mapping read failed,
/// with [`PROVENANCE_FIELDS`]).
///
/// A corrupt `fields_json` is left alone: the renderer already turns that
/// into an empty field list rather than an error, and inventing locators on
/// top of a parse failure would hide the corruption.
///
/// Names are appended in sorted order. `render_response` re-sorts by
/// coverage, so this order only matters for the bytes stored back into the
/// hit, which nothing else reads.
pub(crate) fn merge_mapped_fields(resp: &mut Value, mapping: Option<&Value>) {
    let Some(hits) = resp.pointer_mut("/hits/hits").and_then(Value::as_array_mut) else {
        return;
    };
    for hit in hits.iter_mut() {
        let Some(src) = hit.get_mut("_source").and_then(Value::as_object_mut) else {
            continue;
        };
        let index = src
            .get("index_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let raw = src
            .get("fields_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let Ok(mut fields) = serde_json::from_str::<Vec<Value>>(raw) else {
            continue;
        };
        if fields.iter().any(|f| !f.is_object()) {
            continue;
        }
        let present: std::collections::HashSet<String> = fields
            .iter()
            .filter_map(|f| f.get("name").and_then(Value::as_str).map(str::to_string))
            .collect();
        let properties = mapping.and_then(|m| {
            m.get(&index)
                .and_then(|v| v.pointer("/mappings/properties"))
                .and_then(Value::as_object)
        });
        if let Some(props) = properties {
            let mut names: Vec<&String> = props.keys().collect();
            names.sort();
            for name in names {
                if name.starts_with('_') || present.contains(name.as_str()) {
                    continue;
                }
                fields.push(mapped_only_field(name, &props[name]));
            }
        } else if mapping.is_none() {
            for name in PROVENANCE_FIELDS {
                if present.contains(*name) {
                    continue;
                }
                fields.push(provenance_field(name));
            }
        }
        if let Ok(encoded) = serde_json::to_string(&fields) {
            src.insert("fields_json".into(), Value::String(encoded));
        }
    }
}

fn field_count_means(mapping_read: bool) -> &'static str {
    if mapping_read {
        "each indexes[].field_count is the catalog's profiled fields union that index's \
         top-level mapping fields, the same set xerj_plan counts as top-level mapping fields. \
         ax_* locators the profiler did not sample are included"
    } else {
        "each indexes[].field_count is the catalog's profiled fields plus the ax_* provenance \
         locators autoindex maps as keyword. The live mapping could not be read, so other \
         mapped-but-unprofiled fields are not listed. xerj_plan's field count is top-level \
         mapping fields"
    }
}

/// Note attached to a map that has family warnings. The array itself is the
/// same objects the autoindex run summary stores on the catalog run document.
const FAMILY_JUNK_NOTE: &str = "Each entry is a file family where every file, or a strict \
     majority of its files, was junked during autoindex and not indexed. `top_reason` is the \
     most common junk reason (ties break by Unicode code-point order). Clean families and \
     minority junk are omitted. Exit codes are unchanged.";

/// Latest run per `prefix`, then that run's `family_junk_warnings`, if any.
///
/// An older run's warnings are not reported once a newer run of the same
/// prefix exists: the latest run is the summary. `started` is compared as a
/// string (RFC3339 sorts chronologically). Equal `started` values break by
/// `run_id`, code-point order, greater first — not by search hit order.
pub(crate) fn family_warnings_from_runs(runs: &[Value]) -> Vec<Value> {
    let mut latest: BTreeMap<&str, &Value> = BTreeMap::new();
    for run in runs {
        let prefix = run.get("prefix").and_then(Value::as_str).unwrap_or("");
        match latest.get(prefix) {
            Some(prev) if !run_is_newer(run, prev) => {}
            _ => {
                latest.insert(prefix, run);
            }
        }
    }
    let mut out = Vec::new();
    for (prefix, run) in latest {
        let Some(warnings) = run.get("family_junk_warnings").and_then(Value::as_array) else {
            continue;
        };
        for warning in warnings {
            let mut copy = warning.clone();
            if let Some(obj) = copy.as_object_mut() {
                if !prefix.is_empty() && !obj.contains_key("prefix") {
                    obj.insert("prefix".into(), json!(prefix));
                }
                if let Some(id) = run.get("run_id").filter(|_| !obj.contains_key("run_id")) {
                    obj.insert("run_id".into(), id.clone());
                }
            }
            out.push(copy);
        }
    }
    out.sort_by(|left, right| {
        let key = |value: &Value, field: &str| {
            value
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        key(left, "prefix")
            .cmp(&key(right, "prefix"))
            .then(key(left, "family").cmp(&key(right, "family")))
    });
    out
}

fn run_field<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or("")
}

fn run_is_newer(candidate: &Value, current: &Value) -> bool {
    match run_field(candidate, "started").cmp(run_field(current, "started")) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => run_field(candidate, "run_id") > run_field(current, "run_id"),
    }
}

/// Add `family_junk_warnings` to a rendered map. A map with nothing to warn
/// about is returned unchanged, so a clean catalog keeps the response it had.
pub(crate) fn attach_family_junk_warnings(rendered: &str, runs: &[Value]) -> String {
    let warnings = family_warnings_from_runs(runs);
    if warnings.is_empty() {
        return rendered.to_string();
    }
    let Ok(mut value) = serde_json::from_str::<Value>(rendered) else {
        return rendered.to_string();
    };
    let Some(obj) = value.as_object_mut() else {
        return rendered.to_string();
    };
    obj.insert("family_junk_warnings".into(), Value::Array(warnings));
    obj.insert("family_junk_warnings_note".into(), json!(FAMILY_JUNK_NOTE));
    value.to_string()
}

/// Commit at index time and now for a local git root (#3268). Both `None`
/// when the root is not a folder on this machine or not in a checkout.
fn local_commits(root: &str, indexed_at: &str) -> (Option<String>, Option<String>) {
    let path = std::path::Path::new(root);
    if root.is_empty() || !path.is_dir() {
        return (None, None);
    }
    let at = xerj_autoindex::staleness::parse_time(indexed_at);
    (
        at.and_then(|t| xerj_autoindex::gitref::head_at(path, t)),
        xerj_autoindex::gitref::head_now(path),
    )
}

/// Add `index_runs`: the latest run of each prefix that owns a listed
/// index, with `indexed_at` (`summary_generated_at`, else `started`),
/// `root`, and, when `commits` can read the root's git files,
/// `indexed_commit` and `head_commit`. A map with no listed index, or no
/// run for one, is returned unchanged.
pub(crate) fn attach_index_runs(
    rendered: &str,
    runs: &[Value],
    commits: impl Fn(&str, &str) -> (Option<String>, Option<String>),
) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(rendered) else {
        return rendered.to_string();
    };
    let listed: Vec<String> = value
        .get("indexes")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.get("index").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut latest: BTreeMap<&str, &Value> = BTreeMap::new();
    for run in runs {
        let prefix = run_field(run, "prefix");
        if prefix.is_empty() {
            continue;
        }
        let owns = listed.iter().any(|index| {
            index
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('-'))
        });
        if !owns {
            continue;
        }
        match latest.get(prefix) {
            Some(prev) if !run_is_newer(run, prev) => {}
            _ => {
                latest.insert(prefix, run);
            }
        }
    }
    if latest.is_empty() {
        return rendered.to_string();
    }
    let entries: Vec<Value> = latest
        .into_iter()
        .map(|(prefix, run)| {
            let indexed_at = match run_field(run, "summary_generated_at") {
                "" => run_field(run, "started"),
                done => done,
            };
            let root = run_field(run, "root");
            let mut entry = json!({
                "prefix": prefix,
                "run_id": run_field(run, "run_id"),
                "indexed_at": indexed_at,
                "root": root,
            });
            let (then, now) = commits(root, indexed_at);
            if let Some(then) = then {
                entry["indexed_commit"] = json!(then);
            }
            if let Some(now) = now {
                entry["head_commit"] = json!(now);
            }
            entry
        })
        .collect();
    let Some(obj) = value.as_object_mut() else {
        return rendered.to_string();
    };
    obj.insert("index_runs".into(), Value::Array(entries));
    value.to_string()
}

/// Run documents from the catalog. Failure is an empty list: the field map
/// is still returned. No server-side sort — `started` is not a date on every
/// catalog this binary still reads.
pub(crate) async fn fetch_run_sources(ctx: &Ctx) -> Vec<Value> {
    let body = json!({
        "size": 500,
        "query": {"term": {"doc_kind": "run"}},
        "_source": [
            "prefix",
            "run_id",
            "started",
            "summary_generated_at",
            "root",
            "family_junk_warnings"
        ]
    });
    let url = format!("{}/{CATALOG_INDEX}/_search", ctx.base_url);
    let mut req = ctx.client.post(&url).json(&body);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let Ok(resp) = req.send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(text) = resp.text().await else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| hit.get("_source").cloned())
                .collect()
        })
        .unwrap_or_default()
}

fn annotate_field_count(rendered: &str, mapping_read: bool) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(rendered) else {
        return rendered.to_string();
    };
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "field_count_means".into(),
            json!(field_count_means(mapping_read)),
        );
    }
    value.to_string()
}

async fn fetch_mappings(ctx: &Ctx, indexes: &[String]) -> Option<Value> {
    if indexes.is_empty() {
        return Some(json!({}));
    }
    let path = indexes
        .iter()
        .map(|name| super::enc(name))
        .collect::<Vec<_>>()
        .join(",");
    let url = format!("{}/{path}/_mapping", ctx.base_url);
    let mut req = ctx.client.get(&url);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    serde_json::from_str(&text).ok()
}

fn index_names(resp: &Value) -> Vec<String> {
    resp.pointer("/hits/hits")
        .and_then(Value::as_array)
        .map(|hits| {
            let mut names: Vec<String> = hits
                .iter()
                .filter_map(|h| {
                    h.pointer("/_source/index_name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            names.sort();
            names.dedup();
            names
        })
        .unwrap_or_default()
}

/// `xerj_map` dispatch: read the catalog, union each index's live mapping so
/// `ax_*` locators and any other mapped-but-unprofiled field are listed, then
/// render. A missing catalog (the node never ran autoindex) is an error with
/// the fix named — the response an agent can act on — while an empty-but-present
/// catalog is a normal empty result, not an error.
pub(crate) async fn run(ctx: &Ctx, args: &Value) -> Value {
    let parsed = match parse_args(args) {
        Ok(a) => a,
        Err(msg) => return tool_text(format!("xerj_map: {msg}"), true),
    };
    let body = catalog_body(&parsed);
    let url = format!("{}/{CATALOG_INDEX}/_search", ctx.base_url);
    let mut req = ctx.client.post(&url).json(&body);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_success() {
                match serde_json::from_str::<Value>(&text) {
                    Ok(mut v) => {
                        let mapping = fetch_mappings(ctx, &index_names(&v)).await;
                        let mapping_read = mapping.is_some();
                        merge_mapped_fields(&mut v, mapping.as_ref());
                        let rendered =
                            annotate_field_count(&render_response(&v, &parsed), mapping_read);
                        // #2370: the field map lists datasets that were indexed.
                        // A family that was entirely junked never becomes one,
                        // so the map used to look complete. The run document
                        // carries `family_junk_warnings` when that happened.
                        // A failed read leaves the map as it was — the field
                        // list is still the answer to "what can I query".
                        let runs = fetch_run_sources(ctx).await;
                        let rendered = attach_family_junk_warnings(&rendered, &runs);
                        // #3268: when each prefix was indexed, and at which
                        // commit. Reads git files under local roots.
                        let rendered = tokio::task::spawn_blocking(move || {
                            attach_index_runs(&rendered, &runs, local_commits)
                        })
                        .await
                        .unwrap_or_default();
                        tool_text(rendered, false)
                    }
                    Err(e) => tool_text(
                        format!("xerj_map: catalog reply was not JSON ({e}): {text}"),
                        true,
                    ),
                }
            } else if status.as_u16() == 404 {
                tool_text(
                    format!(
                        "xerj_map: no autoindex catalog on this node (index \
                         `{CATALOG_INDEX}` not found, HTTP 404). {} Engine said: {text}",
                        namespace_hint(crate::profile::all_tools())
                    ),
                    true,
                )
            } else if let Some(proxied) =
                crate::proxy_status_failure(&ctx.base_url, &url, status.as_u16(), &text)
            {
                tool_text(proxied, true)
            } else {
                tool_text(
                    format!("XERJ returned HTTP {status} from {CATALOG_INDEX}: {text}"),
                    true,
                )
            }
        }
        Err(e) => tool_text(crate::transport_failure_text(&ctx.base_url, &url, &e), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dataset_doc(index: &str, records: u64, fields_json: &str) -> Value {
        json!({
            "_index": CATALOG_INDEX,
            "_id": format!("ds:ax:{index}"),
            "_source": {
                "doc_kind": "dataset",
                "slug": index,
                "index_name": index,
                "record_count": records,
                "fields_json": fields_json,
            }
        })
    }

    fn catalog_response(hits: Vec<Value>) -> Value {
        json!({ "took": 1, "hits": {
            "total": { "value": hits.len(), "relation": "eq" }, "hits": hits
        } })
    }

    fn args(index: Option<&str>) -> MapArgs {
        MapArgs {
            index: index.map(str::to_string),
            max_bytes: DEFAULT_MAX_BYTES,
            offset: 0,
            limit: None,
            detail: None,
        }
    }

    fn disconnected_ctx() -> crate::Ctx {
        crate::Ctx {
            client: reqwest::Client::new(),
            base_url: "http://127.0.0.1:1".to_string(),
            auth: None,
        }
    }

    #[test]
    fn glob_match_handles_the_documented_shapes() {
        assert!(glob_match("ax-*", "ax-logs"));
        assert!(glob_match("ax-*", "ax-"));
        assert!(
            !glob_match("ax-*", "tax-logs"),
            "the star anchors the prefix"
        );
        assert!(glob_match("*", "anything"));
        assert!(glob_match("ax-logs", "ax-logs"), "no star = exact");
        assert!(!glob_match("ax-logs", "ax-logs2"));
        assert!(glob_match("ax-*-2026", "ax-logs-2026"));
        assert!(!glob_match("ax-*-2026", "ax-2026"));
    }

    #[test]
    fn empty_maps_explain_namespace_scope_without_inventing_corpus_existence() {
        let rendered: Value = serde_json::from_str(&render_response(
            &catalog_response(vec![]),
            &args(Some("managed-*")),
        ))
        .unwrap();
        assert_eq!(rendered["matched"], 0);
        assert_eq!(rendered["indexes"], json!([]));
        let hint = rendered["namespace_hint"].as_str().unwrap();
        assert!(hint.contains("managed corpus slug"));
        assert!(hint.contains("xerj corpus list"));
        assert!(hint.contains("no managed corpus existence was checked"));
        let positive: Value = serde_json::from_str(&render_response(
            &catalog_response(vec![dataset_doc("ax-code", 2, "[]")]),
            &args(None),
        ))
        .unwrap();
        assert_eq!(positive["matched"], 1);
        assert!(positive.get("namespace_hint").is_none());
    }

    #[test]
    fn the_default_hint_does_not_send_the_agent_to_a_hidden_tool() {
        assert!(xerj_autoindex::catalog::MAP_NAMESPACE_HINT.contains(HINT_MCP_CLAUSE));
        let lean = namespace_hint(false);
        assert!(!lean.contains(HINT_MCP_CLAUSE), "{lean}");
        assert!(lean.contains("xerj mcp --tools all"), "{lean}");
        assert!(lean.contains("xerj corpus list"), "{lean}");
        assert_eq!(
            namespace_hint(true),
            xerj_autoindex::catalog::MAP_NAMESPACE_HINT
        );
        assert!(!crate::profile::DEFAULT_TOOLS.contains(&"xerj_code_search"));
    }

    #[tokio::test]
    async fn namespace_guidance_is_added_to_404_but_not_authorization_refusals() {
        use std::io::{Read, Write};
        for (status, expected_hint) in [(404, true), (403, false)] {
            let listener = xerj_common::loopback_test::expect_loopback(
                std::net::TcpListener::bind("127.0.0.1:0"),
            );
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 2048];
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length: usize = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                assert!(request.starts_with(b"POST /autoindex-catalog/_search "));
                let body = "{\"error\":{\"reason\":\"fixture refusal\"}}";
                write!(stream, "HTTP/1.1 {status} Refused\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let ctx = crate::Ctx {
                client: reqwest::Client::new(),
                base_url: url,
                auth: None,
            };
            let result =
                crate::call_tool(&ctx, &json!({"params":{"name":"xerj_map","arguments":{}}})).await;
            server.join().unwrap();
            assert_eq!(result["isError"], true);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(&status.to_string()), "{text}");
            assert_eq!(text.contains("managed corpus"), expected_hint, "{text}");
            assert!(text.contains("fixture refusal"), "{text}");
        }
    }

    /// #3275: a field report saw `records` 42 next to a match_all
    /// `hits.total` of 63 for the same index. The difference is the
    /// file-card anchors, one per file; the map names the unit and shows
    /// the file count, in both the full and the summary form.
    #[test]
    fn records_are_labelled_with_their_unit_and_the_file_count() {
        let mut doc = dataset_doc("fx-docs", 42, "[]");
        doc["_source"]["file_count"] = json!(21);
        let resp = catalog_response(vec![doc]);
        for detail in [Some(true), Some(false)] {
            let mut a = args(None);
            a.detail = detail;
            let out: Value = serde_json::from_str(&render_response(&resp, &a)).unwrap();
            let idx = &out["indexes"][0];
            assert_eq!(idx["records"], 42, "{detail:?}");
            assert_eq!(idx["files"], 21, "{detail:?}");
            let units = out["count_units"].as_str().unwrap();
            for needle in [
                "docs.count",
                "_count",
                "match_all",
                "file-card",
                "ax_locator",
            ] {
                assert!(units.contains(needle), "{needle} missing from {units}");
            }
        }
        // An empty map has nothing to label.
        let empty: Value =
            serde_json::from_str(&render_response(&catalog_response(vec![]), &args(None))).unwrap();
        assert!(empty.get("count_units").is_none());
    }

    #[test]
    fn a_small_catalog_renders_every_field_untrimmed() {
        let fields = r#"[
            {"name":"ts","es_type":"date","date_enc":"rfc3339","cardinality_est":900,
             "cardinality_overflow":false,"coverage":1.0,"null_ratio":0.0,"avg_len":24.0,
             "examples":["2026-03-01T00:00:00.000Z"],"date_min":"2026-03-01T00:00:00.000Z",
             "date_max":"2026-03-02T00:00:00.000Z","date_evidence":["rfc3339: 900"]},
            {"name":"status","es_type":"long","cardinality_est":4,"coverage":0.5,
             "null_ratio":0.5,"avg_len":0.0,"examples":["200"],"num_min":200,"num_max":404}
        ]"#;
        let resp = catalog_response(vec![dataset_doc("ax-logs", 10, fields)]);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(out["matched"], 1);
        let hint = out["locator_hint"].as_str().unwrap();
        assert!(hint.contains("start_line"), "{hint}");
        assert!(hint.contains("ax_path"), "{hint}");
        let idx = &out["indexes"][0];
        assert_eq!(idx["index"], "ax-logs");
        assert_eq!(idx["records"], 10);
        assert_eq!(idx["field_count"], 2);
        assert!(idx.get("fields_omitted").is_none(), "nothing was dropped");
        assert!(idx.get("trimmed").is_none(), "nothing was trimmed: {idx}");
        let ts = &idx["fields"][0];
        assert_eq!(ts["name"], "ts");
        assert_eq!(ts["es_type"], "date");
        assert_eq!(ts["date_min"], "2026-03-01T00:00:00.000Z");
        assert_eq!(
            ts["num_min"],
            Value::Null,
            "a date field carries no numeric range"
        );
        let status = &idx["fields"][1];
        assert_eq!(status["num_min"], 200);
        assert_eq!(status["num_max"], 404);
        assert_eq!(status["coverage"], 0.5);
        // date_evidence / null_ratio / avg_len are projected out;
        // cardinality_overflow only appears when it is TRUE.
        for f in idx["fields"].as_array().unwrap() {
            assert!(f.get("date_evidence").is_none(), "{f}");
            assert!(f.get("null_ratio").is_none(), "{f}");
            assert!(f.get("avg_len").is_none(), "{f}");
            assert!(f.get("cardinality_overflow").is_none(), "{f}");
        }
        // ...and a capped field DOES carry the flag: cardinality_est is then
        // "at least this many".
        let capped = json!([{
            "name": "trace_id", "es_type": "keyword", "cardinality_est": 8192,
            "cardinality_overflow": true, "coverage": 1.0
        }]);
        let capped_json = serde_json::to_string(&capped).unwrap();
        let resp = catalog_response(vec![dataset_doc("ax-traces", 99, &capped_json)]);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(out["indexes"][0]["fields"][0]["cardinality_overflow"], true);
    }

    /// #1055's hard rule: every rendered index entry is <= the per-index byte
    /// cap, and when the cap binds, the accounting says what was cut.
    #[test]
    fn a_wide_dataset_is_trimmed_to_the_cap_with_accounting() {
        let mut fields = Vec::new();
        for i in 0..300 {
            fields.push(json!({
                "name": format!("field_with_a_deliberately_long_name_{i:03}"),
                "es_type": "keyword",
                "cardinality_est": i,
                "coverage": 1.0 - (i as f64) / 1000.0,
                "examples": [format!("example-value-{i:03}a"), format!("example-value-{i:03}b")],
                "notes": ["a note of ordinary length for the trim ladder to consider"],
            }));
        }
        let fields_json = serde_json::to_string(&Value::Array(fields)).unwrap();
        let resp = catalog_response(vec![dataset_doc("ax-wide", 5000, &fields_json)]);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        let idx = &out["indexes"][0];
        let raw = serde_json::to_string(idx).unwrap();
        assert!(
            raw.len() <= DEFAULT_MAX_BYTES,
            "entry is {} bytes",
            raw.len()
        );
        assert_eq!(idx["field_count"], 300);
        assert!(
            idx["fields_omitted"].as_u64().unwrap() > 0,
            "fields had to go"
        );
        // The whole ladder ran, in order — examples were still gone by the
        // time fields started going, which is what the order pins.
        let trimmed: Vec<&str> = idx["trimmed"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|v| v.as_str())
            .collect();
        assert_eq!(
            trimmed,
            [
                "examples-cut-to-1",
                "examples-dropped",
                "notes-dropped",
                "fields-dropped"
            ],
            "{idx}"
        );
        // Highest coverage survived: the ladder drops from the END.
        let kept = idx["fields"].as_array().unwrap();
        assert!(kept.len() >= 2, "ladder kept {} fields", kept.len());
        let cov = |f: &Value| f["coverage"].as_f64().unwrap();
        assert!(
            (cov(&kept[0]) - 1.0).abs() < 1e-9,
            "first kept field is the best covered"
        );
        assert!(cov(&kept[kept.len() - 1]) < cov(&kept[0]));
        assert!(
            kept.iter().all(|f| f.get("examples").is_none()),
            "examples were dropped before fields were"
        );
    }

    /// The ladder order itself: examples before notes, notes before fields.
    /// A dataset whose fields all fit once examples and notes are gone must
    /// keep every field, and a stage that cut nothing must not be reported.
    #[test]
    fn the_ladder_trims_examples_then_notes_then_fields() {
        let with_payload = |examples: bool, notes: bool| {
            let mut fields = Vec::new();
            for i in 0..30 {
                let mut f = json!({
                    "name": format!("f{i:02}"),
                    "es_type": "keyword",
                    "cardinality_est": i,
                    "coverage": 0.9,
                });
                if examples {
                    f["examples"] = json!([format!("ex-{i:02}")]);
                }
                if notes {
                    f["notes"] = json!(["note"]);
                }
                fields.push(f);
            }
            serde_json::to_string(&Value::Array(fields)).unwrap()
        };
        let resp_full =
            catalog_response(vec![dataset_doc("ax-ladder", 9, &with_payload(true, true))]);
        let resp_base = catalog_response(vec![dataset_doc(
            "ax-ladder",
            9,
            &with_payload(false, false),
        )]);
        let huge = MapArgs {
            index: None,
            max_bytes: 1_000_000,
            offset: 0,
            limit: None,
            detail: None,
        };
        let full_len = serde_json::to_string(
            &serde_json::from_str::<Value>(&render_response(&resp_full, &huge)).unwrap()["indexes"]
                [0],
        )
        .unwrap()
        .len();
        let base_len = serde_json::to_string(
            &serde_json::from_str::<Value>(&render_response(&resp_base, &huge)).unwrap()["indexes"]
                [0],
        )
        .unwrap()
        .len();
        // A budget the notes-trimmed entry fits but the examples-trimmed one
        // cannot: examples cost more bytes than the slack we leave.
        let budget = base_len + 300;
        assert!(
            full_len > budget,
            "test premise: the full entry ({full_len}) must overshoot {budget}"
        );
        let tight = MapArgs {
            index: None,
            max_bytes: budget,
            offset: 0,
            limit: None,
            detail: None,
        };
        let out: Value = serde_json::from_str(&render_response(&resp_full, &tight)).unwrap();
        let idx = &out["indexes"][0];
        let raw = serde_json::to_string(idx).unwrap();
        assert!(raw.len() <= budget, "{} > {budget}: {raw}", raw.len());
        assert!(
            idx.get("fields_omitted").is_none(),
            "all 30 fields fit once notes went: {idx}"
        );
        let trimmed: Vec<&str> = idx["trimmed"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|v| v.as_str())
            .collect();
        assert_eq!(
            trimmed,
            ["examples-dropped", "notes-dropped"],
            "examples were already 1 each, so the cut-to-1 stage must not be reported"
        );
    }

    #[test]
    fn a_single_field_that_alone_exceeds_the_budget_is_dropped_whole() {
        let huge = json!([{
            "name": format!("n{}", "x".repeat(3000)),
            "es_type": "keyword",
            "cardinality_est": 1,
            "coverage": 1.0,
        }]);
        let fields_json = serde_json::to_string(&huge).unwrap();
        let resp = catalog_response(vec![dataset_doc("ax-huge", 1, &fields_json)]);
        let tight = MapArgs {
            index: None,
            max_bytes: MIN_MAX_BYTES,
            offset: 0,
            limit: None,
            detail: None,
        };
        let out: Value = serde_json::from_str(&render_response(&resp, &tight)).unwrap();
        let idx = &out["indexes"][0];
        let raw = serde_json::to_string(idx).unwrap();
        assert!(raw.len() <= MIN_MAX_BYTES, "{raw}");
        assert_eq!(idx["fields"].as_array().unwrap().len(), 0);
        assert_eq!(idx["fields_omitted"], 1);
        assert_eq!(idx["field_count"], 1, "the count still tells the truth");
    }

    #[test]
    fn exact_names_and_globs_filter_engine_side() {
        let f = r#"[{"name":"a","es_type":"keyword","cardinality_est":1,"coverage":1.0,"examples":["a"]}]"#;
        let hits = vec![
            dataset_doc("ax-logs", 10, f),
            dataset_doc("ax-metrics", 20, f),
            dataset_doc("other", 30, f),
        ];
        let resp = catalog_response(hits);

        // Exact name: engine filters, so the renderer passes it through.
        let body = catalog_body(&args(Some("ax-logs")));
        assert_eq!(body["query"]["bool"]["must"].as_array().unwrap().len(), 2);

        // A glob must filter before the 100-result cap: otherwise a matching
        // low-record dataset can be omitted by unrelated larger datasets.
        let body = catalog_body(&args(Some("ax-*")));
        assert_eq!(
            body["query"]["bool"]["must"][1],
            json!({ "wildcard": { "index_name": "ax-*" } })
        );
        let out: Value =
            serde_json::from_str(&render_response(&resp, &args(Some("ax-*")))).unwrap();
        assert_eq!(out["matched"], 2);
        let names: Vec<&str> = out["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["index"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["ax-metrics", "ax-logs"],
            "records desc, deterministic"
        );
        assert_eq!(out["pattern"], "ax-*");

        // No match is NOT an error: 0 matched plus the hint.
        let out: Value =
            serde_json::from_str(&render_response(&resp, &args(Some("zz-*")))).unwrap();
        assert_eq!(out["matched"], 0);
        assert!(out["hint"].as_str().unwrap().contains("xerj autoindex"));
    }

    #[test]
    fn dataset_notes_ride_the_entry_and_survive_small_caps() {
        let f = r#"[{"name":"a","es_type":"keyword","cardinality_est":1,"coverage":1.0}]"#;
        let mut doc = dataset_doc("ax-notes", 7, f);
        doc["_source"]["notes"] = json!(["dataset-level note from the run"]);
        let resp = catalog_response(vec![doc]);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(
            out["indexes"][0]["notes"],
            json!(["dataset-level note from the run"])
        );
    }

    #[test]
    fn many_datasets_render_as_a_summary_page() {
        let f = r#"[{"name":"body","es_type":"text","cardinality_est":1,"coverage":1.0,"examples":["hello"]}]"#;
        let hits: Vec<Value> = (0..12)
            .map(|i| dataset_doc(&format!("ax-{i:02}"), 100 - i, f))
            .collect();
        let resp = catalog_response(hits);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(out["summary"], true);
        assert_eq!(out["matched"], SUMMARY_PAGE.min(12));
        assert!(out["indexes"][0].get("fields").is_none(), "{out}");
        assert_eq!(out["indexes"][0]["field_names"][0], "body");
        let mut full = args(None);
        full.detail = Some(true);
        let detailed: Value = serde_json::from_str(&render_response(&resp, &full)).unwrap();
        assert!(detailed.get("summary").is_none(), "{detailed}");
        assert_eq!(detailed["matched"], 12);
        assert!(detailed["indexes"][0].get("fields").is_some());
    }

    #[test]
    fn indexes_past_the_fetch_cap_are_reported_not_silently_dropped() {
        let f = r#"[{"name":"a","es_type":"keyword","cardinality_est":1,"coverage":1.0}]"#;
        let mut resp = catalog_response(vec![dataset_doc("ax-a", 1, f)]);
        resp["hits"]["total"]["value"] = json!(250);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(out["matched"], 1);
        assert_eq!(out["indexes_omitted"], 250 - 1);
    }

    #[test]
    fn mapped_fields_the_catalog_omitted_are_unioned_in() {
        let fields =
            r#"[{"name":"language","es_type":"keyword","cardinality_est":2,"coverage":1.0}]"#;
        let mut resp = catalog_response(vec![dataset_doc("ax-code", 28, fields)]);
        let mapping = json!({
            "ax-code": { "mappings": { "properties": {
                "language": {"type": "keyword"},
                "ax_path": {"type": "keyword"},
                "ax_file": {"type": "keyword"},
                "symbols": {"type": "object"},
                "_internal": {"type": "keyword"}
            }}}
        });
        merge_mapped_fields(&mut resp, Some(&mapping));
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        let idx = &out["indexes"][0];
        // language (catalog) + ax_path + ax_file + symbols. `_internal` is not
        // a user field, matching the planner's skip of `_`-prefixed names.
        assert_eq!(idx["field_count"], 4, "{idx}");
        let names: Vec<&str> = idx["fields"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert!(names.contains(&"ax_path"), "{names:?}");
        assert!(names.contains(&"ax_file"), "{names:?}");
        assert!(names.contains(&"symbols"), "{names:?}");
        assert!(!names.iter().any(|n| n.starts_with('_')), "{names:?}");
        let ax = idx["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "ax_path")
            .unwrap();
        assert_eq!(ax["es_type"], "keyword");
        assert_eq!(ax["coverage"], 1.0);
        let language = idx["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "language")
            .unwrap();
        assert_eq!(
            language["cardinality_est"], 2,
            "a profiled field keeps its catalog stats"
        );
    }

    #[test]
    fn a_failed_mapping_read_still_lists_the_provenance_locators() {
        let fields =
            r#"[{"name":"language","es_type":"keyword","cardinality_est":1,"coverage":1.0}]"#;
        let mut resp = catalog_response(vec![dataset_doc("ax-code", 1, fields)]);
        merge_mapped_fields(&mut resp, None);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(
            out["indexes"][0]["field_count"],
            1 + PROVENANCE_FIELDS.len()
        );
        let names: Vec<&str> = out["indexes"][0]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        for loc in PROVENANCE_FIELDS {
            assert!(names.contains(loc), "missing {loc} in {names:?}");
        }
    }

    #[test]
    fn a_mapping_that_omits_an_index_does_not_invent_locators() {
        let fields =
            r#"[{"name":"language","es_type":"keyword","cardinality_est":1,"coverage":1.0}]"#;
        let mut resp = catalog_response(vec![dataset_doc("ax-code", 1, fields)]);
        merge_mapped_fields(
            &mut resp,
            Some(&json!({"other": {"mappings": {"properties": {}}}})),
        );
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(out["indexes"][0]["field_count"], 1, "{out}");
    }

    #[test]
    fn corrupt_fields_json_is_not_rewritten_by_the_mapping_merge() {
        let mut resp = catalog_response(vec![dataset_doc("ax-bad", 5, "not json")]);
        merge_mapped_fields(&mut resp, None);
        assert_eq!(
            resp["hits"]["hits"][0]["_source"]["fields_json"],
            "not json"
        );
    }

    #[test]
    fn a_corrupt_fields_json_renders_an_empty_field_list_not_an_error() {
        let resp = catalog_response(vec![dataset_doc("ax-bad", 5, "not json")]);
        let out: Value = serde_json::from_str(&render_response(&resp, &args(None))).unwrap();
        assert_eq!(out["matched"], 1);
        assert_eq!(out["indexes"][0]["field_count"], 0);
        assert_eq!(out["indexes"][0]["fields"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn argument_validation_refuses_mistyped_and_sub_floor_budgets() {
        assert_eq!(parse_args(&json!({})).unwrap().max_bytes, DEFAULT_MAX_BYTES);
        assert!(parse_args(&json!({ "index": null, "max_bytes": null })).is_ok());
        assert_eq!(parse_args(&json!({ "index": "  " })).unwrap().index, None);
        assert_eq!(
            parse_args(&json!({ "index": "ax-*" }))
                .unwrap()
                .index
                .as_deref(),
            Some("ax-*")
        );
        let e = parse_args(&json!({ "index": 5 })).unwrap_err();
        assert!(e.contains("`index` must be a string"), "{e}");
        let e = parse_args(&json!({ "max_bytes": 100 })).unwrap_err();
        assert!(e.contains(">= 1024"), "{e}");
        let e = parse_args(&json!({ "max_bytes": "4096" })).unwrap_err();
        assert!(e.contains("`max_bytes` must be an integer"), "{e}");
        assert_eq!(
            parse_args(&json!({ "max_bytes": 2048 })).unwrap().max_bytes,
            2048
        );
    }

    /// The dispatch seam: a bad argument is an isError tool result BEFORE any
    /// request is made (the same shape as the `max_tokens` refusal test).
    #[tokio::test]
    async fn a_bad_argument_is_refused_at_dispatch() {
        let ctx = disconnected_ctx();
        for bad in [json!({ "max_bytes": 10 }), json!({ "index": 7 })] {
            let msg = json!({ "params": { "name": "xerj_map", "arguments": bad } });
            let res = crate::call_tool(&ctx, &msg).await;
            assert_eq!(res["isError"], true, "{bad}: {res}");
            assert!(
                res["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("xerj_map"),
                "{res}"
            );
        }
    }

    /// Transport failure reaches the agent as isError, not as an empty map.
    /// A silently empty map would be the worst failure mode: it reads as
    /// "no data". Connection refused names the URL and the start command
    /// (#2079); the catalog index is not the thing that is missing.
    #[tokio::test]
    async fn an_unreachable_node_is_an_error_not_an_empty_map() {
        let ctx = disconnected_ctx();
        let msg = json!({ "params": { "name": "xerj_map", "arguments": {} } });
        let res = crate::call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true);
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("no XERJ node is listening at http://127.0.0.1:1"),
            "{text}"
        );
        assert!(
            text.contains("xerj --detach --insecure --data-dir ~/xerj-data"),
            "{text}"
        );
        assert!(text.contains("xerj mcp does not start a node"), "{text}");
        assert!(!text.contains("\"indexes\""), "{text}");
    }

    fn warning(family: &str, files: u64, junk: u64, reason: &str) -> Value {
        json!({
            "family": family,
            "files": files,
            "junk_files": junk,
            "indexed_files": files - junk,
            "extent": if junk == files { "all" } else { "most" },
            "top_reason": reason,
            "top_reason_files": junk
        })
    }

    /// #3268: the map says when each listed prefix was indexed and, through
    /// the injected reader, at which commit. A run for an unlisted prefix
    /// and a longer prefix that only shares letters are not attached.
    #[test]
    fn index_runs_name_the_latest_run_of_each_listed_prefix() {
        let rendered = r#"{"matched":2,"indexes":[{"index":"proj-code"},{"index":"proj-docs"}]}"#;
        let runs = vec![
            json!({"prefix": "proj", "run_id": "r1", "started": "2026-11-01T00:00:00Z", "root": "/src/proj"}),
            json!({"prefix": "proj", "run_id": "r2", "started": "2026-11-02T00:00:00Z",
                   "summary_generated_at": "2026-11-02T00:05:00Z", "root": "/src/proj"}),
            json!({"prefix": "projx", "run_id": "r3", "started": "2026-11-03T00:00:00Z", "root": "/x"}),
            json!({"prefix": "other", "run_id": "r4", "started": "2026-11-03T00:00:00Z", "root": "/o"}),
        ];
        let out: Value = serde_json::from_str(&attach_index_runs(rendered, &runs, |root, at| {
            assert_eq!((root, at), ("/src/proj", "2026-11-02T00:05:00Z"));
            (Some("aaa".into()), Some("bbb".into()))
        }))
        .unwrap();
        assert_eq!(
            out["index_runs"],
            json!([{
                "prefix": "proj", "run_id": "r2", "indexed_at": "2026-11-02T00:05:00Z",
                "root": "/src/proj", "indexed_commit": "aaa", "head_commit": "bbb"
            }])
        );
        assert_eq!(
            attach_index_runs(rendered, &[], |_, _| (None, None)),
            rendered,
            "no run, no change"
        );
    }

    fn run_doc(prefix: &str, run_id: &str, started: &str, warnings: Vec<Value>) -> Value {
        json!({
            "prefix": prefix,
            "run_id": run_id,
            "started": started,
            "family_junk_warnings": warnings
        })
    }

    #[test]
    fn a_clean_map_response_is_unchanged() {
        let rendered = r#"{"matched":1,"indexes":[]}"#;
        assert_eq!(
            attach_family_junk_warnings(rendered, &[]),
            rendered,
            "no runs"
        );
        let clean = run_doc("ax", "run-2", "2026-10-24T00:00:02Z", vec![]);
        assert_eq!(
            attach_family_junk_warnings(rendered, &[clean]),
            rendered,
            "a run with an empty warning list adds nothing"
        );
    }

    #[test]
    fn the_map_names_an_all_junked_family_from_the_latest_run() {
        let older = run_doc(
            "ax",
            "run-1",
            "2026-10-24T00:00:01Z",
            vec![warning("html", 2, 2, "old reason")],
        );
        let latest = run_doc(
            "ax",
            "run-2",
            "2026-10-24T00:00:02Z",
            vec![warning(
                "pdf",
                4,
                4,
                "could not start the isolated PDF parser",
            )],
        );
        // Hit order is not the decision: the older run is listed last.
        let rendered =
            attach_family_junk_warnings(r#"{"matched":0,"indexes":[]}"#, &[latest, older]);
        let out: Value = serde_json::from_str(&rendered).unwrap();
        let warnings = out["family_junk_warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{out}");
        assert_eq!(warnings[0]["family"], "pdf");
        assert_eq!(warnings[0]["files"], 4);
        assert_eq!(warnings[0]["junk_files"], 4);
        assert_eq!(warnings[0]["extent"], "all");
        assert_eq!(
            warnings[0]["top_reason"],
            "could not start the isolated PDF parser"
        );
        assert_eq!(warnings[0]["prefix"], "ax");
        assert_eq!(warnings[0]["run_id"], "run-2");
        assert!(out["family_junk_warnings_note"]
            .as_str()
            .unwrap()
            .contains("majority"));
        // The field map itself is still there.
        assert_eq!(out["matched"], 0);
        assert!(out["indexes"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_mostly_junked_family_is_reported_and_a_clean_family_is_not() {
        let run = run_doc(
            "papers",
            "run-9",
            "2026-10-24T12:00:00Z",
            vec![warning("docx", 4, 3, "encrypted")],
        );
        let rendered = attach_family_junk_warnings(
            r#"{"matched":1,"indexes":[{"index":"papers-notes"}]}"#,
            &[run],
        );
        let out: Value = serde_json::from_str(&rendered).unwrap();
        let warnings = out["family_junk_warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0]["family"], "docx");
        assert_eq!(warnings[0]["extent"], "most");
        assert_eq!(warnings[0]["junk_files"], 3);
        assert_eq!(warnings[0]["files"], 4);
        assert_eq!(warnings[0]["indexed_files"], 1);
        assert!(
            warnings.iter().all(|w| w["family"] != "code"),
            "a clean family is not added by the map layer: {warnings:?}"
        );
    }

    #[test]
    fn equal_start_times_break_by_run_id_and_prefixes_stay_apart() {
        let low = run_doc(
            "ax",
            "run-a",
            "2026-10-24T00:00:00Z",
            vec![warning("pdf", 1, 1, "low")],
        );
        let high = run_doc(
            "ax",
            "run-b",
            "2026-10-24T00:00:00Z",
            vec![warning("pdf", 2, 2, "high")],
        );
        let other = run_doc(
            "bench",
            "run-1",
            "2026-10-23T00:00:00Z",
            vec![warning("csv", 3, 2, "header")],
        );
        let warnings = family_warnings_from_runs(&[low, other, high]);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        // Sorted by prefix, then family: ax before bench.
        assert_eq!(warnings[0]["prefix"], "ax");
        assert_eq!(warnings[0]["run_id"], "run-b");
        assert_eq!(warnings[0]["top_reason"], "high");
        assert_eq!(warnings[1]["prefix"], "bench");
        assert_eq!(warnings[1]["family"], "csv");
        assert_eq!(warnings[1]["extent"], "most");
    }
}
