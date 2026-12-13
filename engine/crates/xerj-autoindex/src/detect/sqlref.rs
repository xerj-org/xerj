//! sqlref@1 — explicit SQL schema, migration, and dbt model references between
//! SQL files (`REFERENCES <table>`, `ALTER TABLE <table>`, dbt
//! `{{ ref('model') }}`, and dbt `{{ source('src', 'table') }}`).
//!
//! Only SQL files (`.sql`, `.sql.gz`, `.pgsql`, `.ddl`, or staged records with
//! `language == "sql"`) are scanned — prose, Markdown, and non-SQL code never
//! produce SQL edges. SQL comments (`-- ...`, `/* ... */`), dbt Jinja comments
//! (`{# ... #}`), and SQL string literals (`'...'`) are blanked out in-place
//! (preserving byte offsets and newlines) before matching so commented-out DDL
//! or quoted text never emits false edges.
//!
//! ## Resolution (deterministic, never guessed)
//! 1. Immediate stem resolution against SQL files in `CorpusIndex::by_stem`
//!    (covers file-per-table schemas such as `schema/users.sql` and dbt models
//!    such as `models/staging/stg_users.sql`). When a schema/source qualifier
//!    narrowly matches a subset of candidates, that subset wins; ties pick the
//!    lexicographically smallest rel and increment `ambiguous`.
//! 2. Deferred corpus resolution in `detect_corpus` against `CREATE TABLE` /
//!    `CREATE VIEW` definitions observed across all SQL files (covers
//!    multi-table migration files like `migrations/0001_init.sql` whose file
//!    stem does not match the table name).
//! 3. Targets that resolve to nothing are counted as `unresolved`, never
//!    guessed to prose or unrelated file types. Self-edges are skipped silently.

use super::{
    line_at, CorpusFile, CorpusIndex, DetectorCounters, EdgeDetector, EdgeDraft, RecordCtx,
    SectionCtx,
};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const TAG: &str = "sqlref@1";
pub const EDGE_TYPE: &str = "sqlref";
pub const WEIGHT: f32 = 0.85;
pub const CONFIDENCE: f32 = 0.9;

#[derive(Clone, Debug, PartialEq, Eq)]
enum RefKind {
    ForeignKey,
    AlterTable,
    DbtRef,
    DbtSource { source: String },
}

#[derive(Clone, Debug)]
struct SqlRefHit {
    offset: usize,
    kind: RefKind,
    schema: Option<String>,
    target: String,
}

#[derive(Clone, Debug)]
struct PendingRef {
    src_doc_id: String,
    src_file: String,
    src_format: String,
    valid_at_ms: i64,
    offset: usize,
    quote: String,
    kind: RefKind,
    schema: Option<String>,
    target: String,
}

#[derive(Default)]
struct State {
    /// Lowercase table/view name (both bare `users` and schema-qualified
    /// `public.users` when present) -> defining SQL file rel paths.
    definitions: BTreeMap<String, Vec<String>>,
    /// References that did not resolve immediately by SQL file stem and wait
    /// for `detect_corpus` to match against `definitions`.
    pending: Vec<PendingRef>,
    /// `(src_doc_id, dst_anchor_doc_id)` pairs already emitted during Phase B,
    /// so `detect_corpus` never duplicates an edge already emitted inline.
    emitted: HashSet<(String, String)>,
}

#[derive(Default)]
pub struct SqlRef {
    state: Mutex<State>,
    unresolved: AtomicU64,
    ambiguous: AtomicU64,
}

/// True when `file` is a SQL source file by extension / format label.
pub(crate) fn is_sql_file(file: &CorpusFile) -> bool {
    matches!(file.format.as_str(), "sql" | "pgsql" | "ddl")
        || file.rel.to_ascii_lowercase().ends_with(".sql.gz")
}

fn is_sql_record(ctx: &RecordCtx<'_>) -> bool {
    is_sql_file(ctx.file)
        || ctx
            .fields
            .get("language")
            .and_then(Value::as_str)
            .is_some_and(|l| l.eq_ignore_ascii_case("sql"))
}

fn references_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\bREFERENCES\s+(?:(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_$]*))\s*\.\s*)?(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_$]*))"#,
        )
        .expect("static sql REFERENCES regex")
    })
}

fn alter_table_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\bALTER\s+TABLE\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?(?:(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_$]*))\s*\.\s*)?(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_$]*))"#,
        )
        .expect("static sql ALTER TABLE regex")
    })
}

fn create_object_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\bCREATE\s+(?:OR\s+REPLACE\s+)?(?:(?:TEMP|TEMPORARY|UNLOGGED|MATERIALIZED|FOREIGN|GLOBAL|LOCAL|RECURSIVE)\s+)*(?:TABLE|VIEW)\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_$]*))\s*\.\s*)?(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_$]*))"#,
        )
        .expect("static sql CREATE TABLE/VIEW regex")
    })
}

fn dbt_ref_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\{\{-?\s*ref\s*\(\s*['"]([^'"]+)['"](?:\s*,\s*['"]([^'"]+)['"])?[^}]*\}\}"#,
        )
        .expect("static dbt ref regex")
    })
}

fn dbt_source_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\{\{-?\s*source\s*\(\s*['"]([^'"]+)['"]\s*,\s*['"]([^'"]+)['"][^}]*\}\}"#,
        )
        .expect("static dbt source regex")
    })
}

fn first_cap<'a>(caps: &'a regex::Captures<'a>, indices: &[usize]) -> Option<&'a str> {
    indices
        .iter()
        .find_map(|&idx| caps.get(idx).map(|m| m.as_str()))
}

fn is_references_non_table_kw(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "on" | "to"
            | "from"
            | "all"
            | "in"
            | "is"
            | "as"
            | "by"
            | "null"
            | "not"
            | "select"
            | "values"
            | "table"
            | "text"
            | "int"
            | "integer"
            | "bigint"
            | "smallint"
            | "boolean"
            | "bool"
            | "json"
            | "jsonb"
            | "varchar"
            | "char"
            | "uuid"
            | "timestamp"
            | "timestamptz"
            | "date"
            | "numeric"
            | "decimal"
            | "float"
            | "double"
            | "bytea"
    )
}

/// Blank SQL comments (`-- ...`, `/* ... */`), dbt Jinja comments
/// (`{# ... #}`), and SQL single-quoted string literals (`'...'`) with ASCII
/// spaces while preserving every `\n` and keeping exact byte offsets.
/// dbt Jinja expressions (`{{ ... }}`) are copied verbatim so quoted model and
/// source names inside `{{ ref('...') }}` / `{{ source('...', '...') }}` remain
/// visible.
fn mask_sql_non_code(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // dbt Jinja comment: {# ... #}
        if bytes[i] == b'{' && bytes.get(i + 1) == Some(&b'#') {
            out.extend_from_slice(b"  ");
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'#' && bytes.get(i + 1) == Some(&b'}') {
                    out.extend_from_slice(b"  ");
                    i += 2;
                    break;
                }
                out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
            continue;
        }
        // dbt Jinja expression: {{ ... }} — preserve verbatim!
        if bytes[i] == b'{' && bytes.get(i + 1) == Some(&b'{') {
            out.extend_from_slice(b"{{");
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'}' && bytes.get(i + 1) == Some(&b'}') {
                    out.extend_from_slice(b"}}");
                    i += 2;
                    break;
                }
                out.push(bytes[i]);
                i += 1;
            }
            continue;
        }
        // SQL line comment: -- ...\n
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            out.extend_from_slice(b"  ");
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        // SQL block comment: /* ... */ (supports Postgres nesting)
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            out.extend_from_slice(b"  ");
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    out.extend_from_slice(b"  ");
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    out.extend_from_slice(b"  ");
                    i += 2;
                } else {
                    out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                    i += 1;
                }
            }
            continue;
        }
        // SQL single-quoted string literal: '...' (with '' escape)
        if bytes[i] == b'\'' {
            out.push(b' ');
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    out.push(b' ');
                    i += 1;
                    if bytes.get(i) == Some(&b'\'') {
                        out.push(b' ');
                        i += 1;
                        continue;
                    }
                    break;
                }
                out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    debug_assert_eq!(out.len(), bytes.len());
    // Safety: outside masked regions we copied valid UTF-8 slices verbatim, and
    // inside masked regions we replaced complete UTF-8 sequences with ASCII.
    String::from_utf8(out).expect("masked SQL preserves UTF-8 validity")
}

fn extract_refs(masked: &str) -> Vec<SqlRefHit> {
    let mut hits = Vec::new();
    let bytes = masked.as_bytes();

    for caps in references_re().captures_iter(masked) {
        let Some(whole) = caps.get(0) else { continue };
        // Ignore member access like `obj.references foo`.
        if whole.start() > 0 && bytes[whole.start() - 1] == b'.' {
            continue;
        }
        let schema = first_cap(&caps, &[1, 2, 3, 4]).map(str::to_string);
        let unquoted = caps.get(8).map(|m| m.as_str());
        let Some(target) = first_cap(&caps, &[5, 6, 7, 8]) else {
            continue;
        };
        if schema.is_none() && unquoted.is_some_and(is_references_non_table_kw) {
            continue;
        }
        hits.push(SqlRefHit {
            offset: whole.start(),
            kind: RefKind::ForeignKey,
            schema,
            target: target.to_string(),
        });
    }

    for caps in alter_table_re().captures_iter(masked) {
        let Some(whole) = caps.get(0) else { continue };
        let schema = first_cap(&caps, &[1, 2, 3, 4]).map(str::to_string);
        let Some(target) = first_cap(&caps, &[5, 6, 7, 8]) else {
            continue;
        };
        hits.push(SqlRefHit {
            offset: whole.start(),
            kind: RefKind::AlterTable,
            schema,
            target: target.to_string(),
        });
    }

    for caps in dbt_ref_re().captures_iter(masked) {
        let Some(whole) = caps.get(0) else { continue };
        let (schema, target) = match (caps.get(1), caps.get(2)) {
            (Some(pkg), Some(model)) => (
                Some(pkg.as_str().trim().to_string()),
                model.as_str().trim().to_string(),
            ),
            (Some(model), None) => (None, model.as_str().trim().to_string()),
            _ => continue,
        };
        if target.is_empty() {
            continue;
        }
        hits.push(SqlRefHit {
            offset: whole.start(),
            kind: RefKind::DbtRef,
            schema,
            target,
        });
    }

    for caps in dbt_source_re().captures_iter(masked) {
        let Some(whole) = caps.get(0) else { continue };
        let (Some(src), Some(tbl)) = (caps.get(1), caps.get(2)) else {
            continue;
        };
        let source = src.as_str().trim().to_string();
        let target = tbl.as_str().trim().to_string();
        if target.is_empty() {
            continue;
        }
        hits.push(SqlRefHit {
            offset: whole.start(),
            kind: RefKind::DbtSource {
                source: source.clone(),
            },
            schema: if source.is_empty() {
                None
            } else {
                Some(source)
            },
            target,
        });
    }

    hits.sort_by_key(|h| h.offset);
    hits
}

fn record_definitions_from_masked(state: &mut State, file_rel: &str, masked: &str) {
    for caps in create_object_re().captures_iter(masked) {
        let schema = first_cap(&caps, &[1, 2, 3, 4]);
        let Some(name) = first_cap(&caps, &[5, 6, 7, 8]) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        state
            .definitions
            .entry(lower.clone())
            .or_default()
            .push(file_rel.to_string());
        if let Some(sc) = schema {
            let qualified = format!("{}.{}", sc.to_ascii_lowercase(), lower);
            state
                .definitions
                .entry(qualified)
                .or_default()
                .push(file_rel.to_string());
        }
    }
}

fn record_definitions_from_fields(
    state: &mut State,
    file_rel: &str,
    fields: &serde_json::Map<String, Value>,
) {
    let Some(syms) = fields.get("symbols").and_then(Value::as_array) else {
        return;
    };
    for sym in syms {
        let kind = sym.get("kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "table" | "view") {
            continue;
        }
        let Some(name) = sym.get("name").and_then(Value::as_str) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.is_empty() {
            state
                .definitions
                .entry(lower)
                .or_default()
                .push(file_rel.to_string());
        }
    }
}

fn path_contains_segment(rel: &str, segment: &str) -> bool {
    let seg_lower = segment.to_ascii_lowercase();
    rel.split('/')
        .any(|part| part.eq_ignore_ascii_case(&seg_lower))
}

enum StemResolution<'a> {
    Hit(&'a CorpusFile),
    Ambiguous(&'a CorpusFile),
    Deferred,
}

fn resolve_by_stem<'a>(
    corpus: &'a CorpusIndex,
    src_rel: &str,
    hit: &SqlRefHit,
) -> StemResolution<'a> {
    let key = hit.target.to_ascii_lowercase();
    let Some(rels) = corpus.by_stem.get(&key) else {
        return StemResolution::Deferred;
    };
    let mut candidates: Vec<&CorpusFile> = rels
        .iter()
        .filter_map(|rel| corpus.files.get(rel))
        .filter(|f| {
            if f.rel == src_rel {
                return true; // keep self so self-refs don't get deferred as unresolved
            }
            if is_sql_file(f) {
                return true;
            }
            if let RefKind::DbtSource { source } = &hit.kind {
                let rel_lower = f.rel.to_ascii_lowercase();
                let src_lower = source.to_ascii_lowercase();
                return matches!(f.format.as_str(), "csv" | "tsv" | "parquet")
                    && (path_contains_segment(&f.rel, source)
                        || rel_lower.contains("seed")
                        || (!src_lower.is_empty() && rel_lower.contains(&src_lower)));
            }
            false
        })
        .collect();
    if candidates.is_empty() {
        return StemResolution::Deferred;
    }
    if candidates.len() > 1 {
        if let Some(schema) = &hit.schema {
            let narrowed: Vec<&CorpusFile> = candidates
                .iter()
                .copied()
                .filter(|f| path_contains_segment(&f.rel, schema))
                .collect();
            if !narrowed.is_empty() {
                candidates = narrowed;
            }
        }
    }
    match candidates.len() {
        0 => StemResolution::Deferred,
        1 => StemResolution::Hit(candidates[0]),
        // `by_stem` rels are already sorted lexicographically; first is smallest.
        _ => StemResolution::Ambiguous(candidates[0]),
    }
}

impl SqlRef {
    fn process_sql(
        &self,
        corpus: &CorpusIndex,
        file: &CorpusFile,
        src_doc_id: &str,
        text: &str,
        fields: Option<&serde_json::Map<String, Value>>,
        out: &mut Vec<EdgeDraft>,
    ) {
        let masked = mask_sql_non_code(text);
        let hits = extract_refs(&masked);

        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(f) = fields {
            record_definitions_from_fields(&mut state, &file.rel, f);
        }
        record_definitions_from_masked(&mut state, &file.rel, &masked);

        for hit in hits {
            match resolve_by_stem(corpus, &file.rel, &hit) {
                StemResolution::Hit(target) => {
                    if target.rel == file.rel {
                        continue;
                    }
                    if !state
                        .emitted
                        .insert((src_doc_id.to_string(), target.anchor_doc_id.clone()))
                    {
                        continue;
                    }
                    out.push(EdgeDraft {
                        src: src_doc_id.to_string(),
                        dst: target.anchor_doc_id.clone(),
                        edge_type: EDGE_TYPE,
                        weight: WEIGHT,
                        confidence: CONFIDENCE,
                        valid_at_ms: file.mtime_ms,
                        src_file: file.rel.clone(),
                        quote: line_at(text, hit.offset),
                        offset: hit.offset as u64,
                        src_format: file.format.clone(),
                        dst_format: target.format.clone(),
                    });
                }
                StemResolution::Ambiguous(target) => {
                    self.ambiguous.fetch_add(1, Ordering::Relaxed);
                    if target.rel == file.rel {
                        continue;
                    }
                    if !state
                        .emitted
                        .insert((src_doc_id.to_string(), target.anchor_doc_id.clone()))
                    {
                        continue;
                    }
                    out.push(EdgeDraft {
                        src: src_doc_id.to_string(),
                        dst: target.anchor_doc_id.clone(),
                        edge_type: EDGE_TYPE,
                        weight: WEIGHT,
                        confidence: CONFIDENCE,
                        valid_at_ms: file.mtime_ms,
                        src_file: file.rel.clone(),
                        quote: line_at(text, hit.offset),
                        offset: hit.offset as u64,
                        src_format: file.format.clone(),
                        dst_format: target.format.clone(),
                    });
                }
                StemResolution::Deferred => {
                    state.pending.push(PendingRef {
                        src_doc_id: src_doc_id.to_string(),
                        src_file: file.rel.clone(),
                        src_format: file.format.clone(),
                        valid_at_ms: file.mtime_ms,
                        offset: hit.offset,
                        quote: line_at(text, hit.offset),
                        kind: hit.kind,
                        schema: hit.schema,
                        target: hit.target,
                    });
                }
            }
        }
    }
}

impl EdgeDetector for SqlRef {
    fn tag(&self) -> &'static str {
        TAG
    }

    fn detect_record(&self, ctx: &RecordCtx<'_>, out: &mut Vec<EdgeDraft>) {
        // Only the whole-file SQL code document (`locator == "code"`):
        // per-symbol docs (`code:<line>:<name>`) would duplicate references,
        // and text-section docs (`s0`, `p0-s0`) for `.pgsql`/`.ddl` files are
        // handled by `detect_text`.
        if ctx.locator != "code" || !is_sql_record(ctx) {
            return;
        }
        let Some(body) = ctx.fields.get("body").and_then(Value::as_str) else {
            return;
        };
        self.process_sql(
            ctx.corpus,
            ctx.file,
            ctx.doc_id,
            body,
            Some(ctx.fields),
            out,
        );
    }

    fn detect_text(&self, ctx: &SectionCtx<'_>, out: &mut Vec<EdgeDraft>) {
        if !is_sql_file(ctx.file) {
            return;
        }
        self.process_sql(
            ctx.corpus,
            ctx.file,
            ctx.section_doc_id,
            ctx.text,
            None,
            out,
        );
    }

    fn detect_corpus(&self, corpus: &CorpusIndex, out: &mut Vec<EdgeDraft>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for rels in state.definitions.values_mut() {
            rels.sort();
            rels.dedup();
        }
        state.pending.sort_by(|a, b| {
            (&a.src_file, a.offset, &a.target).cmp(&(&b.src_file, b.offset, &b.target))
        });

        let pending = std::mem::take(&mut state.pending);
        for p in pending {
            let lower_target = p.target.to_ascii_lowercase();
            let rels: Option<&Vec<String>> = p
                .schema
                .as_ref()
                .and_then(|sc| {
                    let key = format!("{}.{}", sc.to_ascii_lowercase(), lower_target);
                    state.definitions.get(&key)
                })
                .or_else(|| state.definitions.get(&lower_target));

            let Some(rels) = rels else {
                self.unresolved.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            // If this file itself defines the table and is the only definer,
            // it's a self-reference (e.g. self-FK or CREATE + ALTER in the same
            // migration) — skip silently without counting unresolved.
            let non_self: Vec<&String> = rels.iter().filter(|r| **r != p.src_file).collect();
            if non_self.is_empty() {
                continue;
            }
            if non_self.len() > 1 {
                self.ambiguous.fetch_add(1, Ordering::Relaxed);
            }
            let Some(target) = corpus.files.get(non_self[0]) else {
                self.unresolved.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if !state
                .emitted
                .insert((p.src_doc_id.clone(), target.anchor_doc_id.clone()))
            {
                continue;
            }
            let _ = &p.kind;
            out.push(EdgeDraft {
                src: p.src_doc_id,
                dst: target.anchor_doc_id.clone(),
                edge_type: EDGE_TYPE,
                weight: WEIGHT,
                confidence: CONFIDENCE,
                valid_at_ms: p.valid_at_ms,
                src_file: p.src_file,
                quote: p.quote,
                offset: p.offset as u64,
                src_format: p.src_format,
                dst_format: target.format.clone(),
            });
        }
    }

    fn counters(&self) -> DetectorCounters {
        DetectorCounters {
            unresolved: self.unresolved.load(Ordering::Relaxed),
            ambiguous: self.ambiguous.load(Ordering::Relaxed),
            capped: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{corpus_file, CorpusIndex, RecordCtx, SectionCtx};
    use super::*;
    use serde_json::{json, Map};

    fn fields(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn detects_foreign_key_and_alter_table_by_stem_and_definition() {
        let corpus = CorpusIndex::build(vec![
            corpus_file("migrations/0001_init.sql", "k1", "d", "code", 10),
            corpus_file("migrations/0002_orders.sql", "k2", "d", "code", 20),
            corpus_file("migrations/0003_add_stripe.sql", "k3", "d", "code", 30),
            corpus_file("schema/accounts.sql", "k4", "d", "code", 40),
        ]);
        let det = SqlRef::default();
        let mut out = Vec::new();

        // 0001_init defines `users` and `organizations` (file stem does NOT match table names).
        let f1 = fields(json!({
            "language": "sql",
            "body": "CREATE TABLE public.users (id uuid PRIMARY KEY);\nCREATE TABLE organizations (id uuid PRIMARY KEY);\n",
            "symbols": [
                {"name": "users", "kind": "table", "line": 1},
                {"name": "organizations", "kind": "table", "line": 2}
            ]
        }));
        det.detect_record(
            &RecordCtx {
                corpus: &corpus,
                file: &corpus.files["migrations/0001_init.sql"],
                locator: "code",
                doc_id: "doc1",
                fields: &f1,
            },
            &mut out,
        );

        // 0002_orders references `public.users` (deferred to 0001_init) and `accounts` (stem match).
        let f2 = fields(json!({
            "language": "sql",
            "body": "CREATE TABLE orders (\n  id uuid PRIMARY KEY,\n  user_id uuid REFERENCES public.users(id),\n  account_id uuid REFERENCES \"accounts\"(id)\n);\n"
        }));
        det.detect_record(
            &RecordCtx {
                corpus: &corpus,
                file: &corpus.files["migrations/0002_orders.sql"],
                locator: "code",
                doc_id: "doc2",
                fields: &f2,
            },
            &mut out,
        );

        // 0003_add_stripe alters `users` (deferred to 0001_init).
        let f3 = fields(json!({
            "language": "sql",
            "body": "ALTER TABLE IF EXISTS ONLY \"public\".\"users\" ADD COLUMN stripe_customer_id text;\n"
        }));
        det.detect_record(
            &RecordCtx {
                corpus: &corpus,
                file: &corpus.files["migrations/0003_add_stripe.sql"],
                locator: "code",
                doc_id: "doc3",
                fields: &f3,
            },
            &mut out,
        );

        // Immediate stem match for accounts.sql already landed.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].src, "doc2");
        assert_eq!(
            out[0].dst,
            corpus.files["schema/accounts.sql"].anchor_doc_id
        );
        assert_eq!(out[0].edge_type, EDGE_TYPE);

        // Corpus pass resolves deferred references to 0001_init.sql.
        det.detect_corpus(&corpus, &mut out);
        assert_eq!(out.len(), 3);
        let init_anchor = &corpus.files["migrations/0001_init.sql"].anchor_doc_id;
        assert!(out.iter().any(|e| e.src == "doc2" && &e.dst == init_anchor));
        assert!(out.iter().any(|e| e.src == "doc3" && &e.dst == init_anchor));
        assert_eq!(det.counters(), DetectorCounters::default());
    }

    #[test]
    fn detects_dbt_ref_and_source_edges() {
        let corpus = CorpusIndex::build(vec![
            corpus_file("models/staging/stg_users.sql", "k1", "d", "code", 10),
            corpus_file("models/staging/stg_orders.sql", "k2", "d", "code", 20),
            corpus_file("models/marts/fct_revenue.sql", "k3", "d", "code", 30),
            corpus_file("seeds/raw/payments.csv", "k4", "d", "csv", 40),
            corpus_file("docs/stg_users.md", "k5", "d", "txt-prose", 50),
        ]);
        let det = SqlRef::default();
        let mut out = Vec::new();
        let body = "{{ config(materialized='table') }}\n\
                    WITH u AS (SELECT * FROM {{ ref('stg_users') }}),\n\
                         o AS (SELECT * FROM {{- ref('analytics', 'stg_orders') -}}),\n\
                         p AS (SELECT * FROM {{ source('raw', 'payments') }})\n\
                    SELECT * FROM u JOIN o ON u.id = o.user_id JOIN p ON o.id = p.order_id;\n";
        let f = fields(json!({ "language": "sql", "body": body }));
        det.detect_record(
            &RecordCtx {
                corpus: &corpus,
                file: &corpus.files["models/marts/fct_revenue.sql"],
                locator: "code",
                doc_id: "fct_doc",
                fields: &f,
            },
            &mut out,
        );
        det.detect_corpus(&corpus, &mut out);

        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0].dst, corpus.files["models/staging/stg_users.sql"].anchor_doc_id,
            "must resolve to SQL model, never docs/stg_users.md"
        );
        assert_eq!(
            out[1].dst,
            corpus.files["models/staging/stg_orders.sql"].anchor_doc_id
        );
        assert_eq!(
            out[2].dst,
            corpus.files["seeds/raw/payments.csv"].anchor_doc_id
        );
        assert_eq!(det.counters(), DetectorCounters::default());
    }

    #[test]
    fn never_emits_false_edges_on_prose_comments_or_strings() {
        let corpus = CorpusIndex::build(vec![
            corpus_file("docs/design.md", "k1", "d", "txt-prose", 10),
            corpus_file("schema/users.sql", "k2", "d", "code", 20),
            corpus_file("migrations/002_notes.sql", "k3", "d", "code", 30),
            corpus_file("schema/orders.pgsql", "k4", "d", "txt-prose", 40),
        ]);
        let det = SqlRef::default();
        let mut out = Vec::new();

        // 1. Prose markdown mentioning SQL keywords and dbt ref must emit NOTHING.
        let md_ctx = SectionCtx {
            corpus: &corpus,
            file: &corpus.files["docs/design.md"],
            section_label: "section 0",
            prev_section: None,
            section_doc_id: "md_sec",
            text: "Run `ALTER TABLE users ADD COLUMN x int;` or `REFERENCES users(id)` or `{{ ref('users') }}`.",
        };
        det.detect_text(&md_ctx, &mut out);
        assert!(out.is_empty(), "prose files must never emit sqlref edges");

        // 2. SQL comments, dbt Jinja comments, and string literals inside a SQL file must emit NOTHING.
        let sql_body = "-- ALTER TABLE users ADD COLUMN old int;\n\
                        /* REFERENCES users(id) and {{ ref('users') }} */\n\
                        {# {{ ref('users') }} {{ source('raw', 'users') }} #}\n\
                        SELECT 'ALTER TABLE users REFERENCES users(id)' AS doc_text;\n\
                        GRANT REFERENCES ON users TO readonly;\n";
        let f = fields(json!({ "language": "sql", "body": sql_body }));
        det.detect_record(
            &RecordCtx {
                corpus: &corpus,
                file: &corpus.files["migrations/002_notes.sql"],
                locator: "code",
                doc_id: "sql_doc",
                fields: &f,
            },
            &mut out,
        );
        det.detect_corpus(&corpus, &mut out);
        assert!(
            out.is_empty(),
            "comments and strings must never emit edges: {:?}",
            out.iter().map(|e| &e.quote).collect::<Vec<_>>()
        );
        assert_eq!(det.counters(), DetectorCounters::default());

        // 3. `.pgsql` file via `detect_text` DOES emit real edges.
        let pgsql_ctx = SectionCtx {
            corpus: &corpus,
            file: &corpus.files["schema/orders.pgsql"],
            section_label: "section 0",
            prev_section: None,
            section_doc_id: "pg_sec",
            text: "CREATE TABLE orders (id int, user_id int REFERENCES users(id));",
        };
        det.detect_text(&pgsql_ctx, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].dst, corpus.files["schema/users.sql"].anchor_doc_id);
        assert_eq!(out[0].src_format, "pgsql");
        assert_eq!(out[0].dst_format, "sql");
    }

    #[test]
    fn self_references_skip_and_dangling_targets_count_unresolved() {
        let corpus = CorpusIndex::build(vec![corpus_file(
            "schema/comments.ddl",
            "k1",
            "d",
            "txt-prose",
            10,
        )]);
        let det = SqlRef::default();
        let mut out = Vec::new();
        let ctx = SectionCtx {
            corpus: &corpus,
            file: &corpus.files["schema/comments.ddl"],
            section_label: "section 0",
            prev_section: None,
            section_doc_id: "ddl_sec",
            text: "CREATE TABLE comments (\n\
                     id int PRIMARY KEY,\n\
                     parent_id int REFERENCES comments(id),\n\
                     ghost_id int REFERENCES nonexistent_table(id)\n\
                   );\n\
                   ALTER TABLE comments ADD COLUMN edited_at timestamptz;\n",
        };
        det.detect_text(&ctx, &mut out);
        det.detect_corpus(&corpus, &mut out);
        assert!(out.is_empty());
        assert_eq!(det.counters().unresolved, 1);
        assert_eq!(det.counters().ambiguous, 0);
    }

    #[test]
    fn corpus_resolution_is_order_independent_and_deterministic_on_ambiguity() {
        let corpus = CorpusIndex::build(vec![
            corpus_file("a/init.sql", "k1", "d", "code", 10),
            corpus_file("b/init.sql", "k2", "d", "code", 20),
            corpus_file("c/alter.sql", "k3", "d", "code", 30),
        ]);
        let mut picked = Vec::new();
        for reverse in [false, true] {
            let det = SqlRef::default();
            let mut out = Vec::new();
            let fa = fields(json!({ "language": "sql", "body": "CREATE TABLE widgets (id int);" }));
            let fb = fields(json!({ "language": "sql", "body": "CREATE TABLE widgets (id int);" }));
            let fc = fields(
                json!({ "language": "sql", "body": "ALTER TABLE widgets ADD COLUMN sku text;" }),
            );
            let items: Vec<(&str, &str, &Map<String, Value>)> = if reverse {
                vec![
                    ("c/alter.sql", "dc", &fc),
                    ("b/init.sql", "db", &fb),
                    ("a/init.sql", "da", &fa),
                ]
            } else {
                vec![
                    ("a/init.sql", "da", &fa),
                    ("b/init.sql", "db", &fb),
                    ("c/alter.sql", "dc", &fc),
                ]
            };
            for (rel, doc_id, f) in items {
                det.detect_record(
                    &RecordCtx {
                        corpus: &corpus,
                        file: &corpus.files[rel],
                        locator: "code",
                        doc_id,
                        fields: f,
                    },
                    &mut out,
                );
            }
            det.detect_corpus(&corpus, &mut out);
            assert_eq!(out.len(), 1);
            assert_eq!(det.counters().ambiguous, 1);
            picked.push(out[0].dst.clone());
        }
        assert_eq!(picked[0], picked[1]);
        assert_eq!(picked[0], corpus.files["a/init.sql"].anchor_doc_id);
    }

    #[test]
    fn non_code_symbol_records_do_not_duplicate_edges() {
        let corpus = CorpusIndex::build(vec![
            corpus_file("schema/users.sql", "k1", "d", "code", 10),
            corpus_file("migrations/002_alter.sql", "k2", "d", "code", 20),
        ]);
        let det = SqlRef::default();
        let mut out = Vec::new();
        let body = "ALTER TABLE users ADD COLUMN bio text;";
        let f = fields(json!({ "language": "sql", "body": body }));
        for locator in ["code", "code:1:users", "code:1:users.bio"] {
            det.detect_record(
                &RecordCtx {
                    corpus: &corpus,
                    file: &corpus.files["migrations/002_alter.sql"],
                    locator,
                    doc_id: "doc_m2",
                    fields: &f,
                },
                &mut out,
            );
        }
        det.detect_corpus(&corpus, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn multibyte_comments_preserve_exact_offsets_and_quoted_schema_source_resolves() {
        let corpus = CorpusIndex::build(vec![
            corpus_file("migrations/0001_raw_schema.sql", "k1", "d", "code", 10),
            corpus_file("models/marts/orders_summary.sql", "k2", "d", "code", 20),
        ]);
        let det = SqlRef::default();
        let mut out = Vec::new();
        let f_schema = fields(json!({
            "language": "sql",
            "body": "-- 日本語コメント: CREATE TABLE fake (id int);\nCREATE TABLE `raw`.`orders` (id int);\n"
        }));
        det.detect_record(
            &RecordCtx {
                corpus: &corpus,
                file: &corpus.files["migrations/0001_raw_schema.sql"],
                locator: "code",
                doc_id: "schema_doc",
                fields: &f_schema,
            },
            &mut out,
        );
        let model_body = "-- 中文注释\n/* 块注释 {{ ref('fake') }} */\nSELECT * FROM {{ source('raw', 'orders') }};\n";
        let f_model = fields(json!({
            "language": "sql",
            "body": model_body
        }));
        det.detect_record(
            &RecordCtx {
                corpus: &corpus,
                file: &corpus.files["models/marts/orders_summary.sql"],
                locator: "code",
                doc_id: "model_doc",
                fields: &f_model,
            },
            &mut out,
        );
        det.detect_corpus(&corpus, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].dst,
            corpus.files["migrations/0001_raw_schema.sql"].anchor_doc_id
        );
        let expected_off = model_body.find("{{ source").unwrap() as u64;
        assert_eq!(out[0].offset, expected_off);
        assert!(out[0].quote.contains("{{ source('raw', 'orders') }}"));
    }
}
