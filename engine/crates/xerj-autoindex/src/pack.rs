//! Query evidence export. Implementation decisions for #3861, not a tokenizer.
//! References: Repomix MIT 597d8773d6e8dd21203df1da02b9f17b957a4dd9,
//! src/core/output/outputGenerate.ts:39-48 (fences), :131-176 (XML shape).
//! src/core/output/xmlSerialize.ts:7-16 motivates explicit XML character validation.
//! Independently implemented; no third-party source copied.
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

pub const RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_HITS: usize = 50;
pub const DEFAULT_BUDGET: usize = 8000;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceIdentity {
    pub index: String,
    pub record: String,
    pub path: String,
    pub version: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceLocation {
    Lines { start: u64, end: u64 },
    Page(String),
    Cell(String),
    Record(String),
    Unknown,
}
#[derive(Debug, Clone)]
pub struct Evidence {
    pub source: SourceIdentity,
    pub location: SourceLocation,
    pub text: String,
    pub truncated: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Markdown,
    Xml,
}

#[derive(Debug)]
pub struct InsufficientBudget(pub &'static str);
impl std::fmt::Display for InsufficientBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "insufficient budget: {}", self.0)
    }
}
impl std::error::Error for InsufficientBudget {}

fn metadata(value: &str) -> Result<String> {
    ensure!(value.len() <= 4096, "source metadata exceeds export limit");
    Ok(value.to_string())
}

pub(crate) fn request_provenance(body: &mut Value) {
    body["version"] = serde_json::json!(true);
    if let Some(fields) = body.get_mut("_source").and_then(Value::as_array_mut) {
        if !fields.iter().any(|field| field.as_str() == Some("name")) {
            fields.push(serde_json::json!("name"));
        }
    }
}

/// Bound fields consumed by shared ranking before it allocates passage windows.
pub(crate) fn validate_retrieval_bounds(response: &Value) -> Result<()> {
    let rows = response
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .context("malformed search response")?;
    ensure!(rows.len() <= 256, "response exceeds export hit limit");
    for row in rows {
        let passage = row.pointer("/fields/_passage/0");
        let ordinal = passage
            .and_then(|p| p.get("ordinal"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let base = row
            .pointer("/_source/start_line")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        ensure!(
            base.checked_add(ordinal)
                .and_then(|n| n.checked_add(RESPONSE_BYTES as u64))
                .is_some(),
            "source range overflows export bounds"
        );
        if let Some(start) = passage
            .and_then(|p| p.get("start_offset"))
            .and_then(Value::as_u64)
        {
            ensure!(
                start.checked_add(RESPONSE_BYTES as u64).is_some(),
                "source range overflows export bounds"
            );
        }
        for text in [
            passage.and_then(|p| p.get("text")).and_then(Value::as_str),
            row.pointer("/_source/code").and_then(Value::as_str),
            row.pointer("/_source/heading").and_then(Value::as_str),
            row.pointer("/_source/title").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                text.len() <= 1024 * 1024
                    && text.bytes().filter(|b| *b == b'\n').take(65_536).count() < 65_536,
                "passage exceeds export ranking allocation limit"
            );
        }
        if let Some(name) = row.pointer("/_source/name").and_then(Value::as_str) {
            ensure!(name.len() <= 4096, "source metadata exceeds export limit");
        }
        for key in ["ax_path", "path", "file"] {
            if let Some(path) = row
                .get("_source")
                .and_then(|s| s.get(key))
                .and_then(Value::as_str)
            {
                ensure!(
                    path.len() <= 1024 && path.split('/').count() <= 32,
                    "source path exceeds export limit"
                );
            }
        }
    }
    Ok(())
}

fn code_origin(
    code: &str,
    name: Option<&str>,
    base: Option<u64>,
    name_line: Option<u64>,
    symbol_locator: bool,
) -> Result<Option<u64>> {
    if !symbol_locator || !code.contains('\n') {
        return Ok(base);
    }
    // extract/code.rs:603-629,1839-1845: line names the symbol; code can begin
    // earlier. Derive its origin only from a unique name in the stored slice.
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return Ok(base.filter(|line| *line == 1));
    };
    let mut matches = code.match_indices(name);
    let Some((offset, _)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Ok(None);
    }
    name_line
        .or(base)
        .map(|line| {
            line.checked_sub(code[..offset].bytes().filter(|b| *b == b'\n').count() as u64)
                .filter(|line| *line > 0)
                .context("inconsistent declaration source range")
        })
        .transpose()
}

/// Never parse a display citation or use match_line as a passage origin.
pub fn evidence(response: &Value) -> Result<Vec<Evidence>> {
    evidence_for_query(response, "")
}
pub fn evidence_for_query(response: &Value, question: &str) -> Result<Vec<Evidence>> {
    let hits = response
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .context("malformed search response: missing hits")?;
    ensure!(hits.len() <= 256, "response exceeds export hit limit");
    ensure!(
        response.get("timed_out").is_none_or(Value::is_boolean)
            && response
                .pointer("/_shards/failed")
                .is_none_or(Value::is_u64),
        "malformed search response metadata"
    );
    ensure!(
        response.get("timed_out").and_then(Value::as_bool) != Some(true),
        "partial search response"
    );
    ensure!(
        response
            .pointer("/_shards/failed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            == 0,
        "partial search response"
    );
    let mut result = Vec::new();
    for hit in hits.iter().take(MAX_HITS) {
        let src = hit
            .get("_source")
            .and_then(Value::as_object)
            .context("malformed source")?;
        let string = |key: &str| src.get(key).and_then(Value::as_str);
        let path = string("ax_path")
            .or_else(|| string("path"))
            .or_else(|| string("file"))
            .unwrap_or("unknown");
        ensure!(
            path.len() <= 1024 && path.split('/').count() <= 32,
            "source path exceeds export limit"
        );
        if let Some(body) = string("body").or_else(|| string("text")) {
            ensure!(body.len() <= 1024 * 1024, "snippet exceeds export limit");
        }
        let source = SourceIdentity {
            index: metadata(
                hit.get("_index")
                    .and_then(Value::as_str)
                    .context("malformed source index")?,
            )?,
            record: metadata(
                hit.get("_id")
                    .and_then(Value::as_str)
                    .context("malformed source identity")?,
            )?,
            path: metadata(path)?,
            version: hit
                .get("_version")
                .filter(|v| !v.is_null())
                .map(|v| {
                    v.as_u64()
                        .map(|version| version.to_string())
                        .context("malformed source version")
                })
                .transpose()?,
        };
        let text = crate::search::hit_display_text(hit)
            .or_else(|| {
                let body = string("body").or_else(|| string("text"))?;
                if body.len() > 1024 * 1024 {
                    return None;
                }
                let src_value = hit.get("_source")?;
                Some(
                    xerj_common::xccode::passage::symbol_passage(body, src_value, question, 4096)
                        .map(|(text, _)| text)
                        .unwrap_or_else(|| {
                            xerj_common::xccode::passage::best_window(body, question, 4096).0
                        }),
                )
            })
            .unwrap_or_default();
        ensure!(text.len() <= 1024 * 1024, "snippet exceeds export limit");
        if text.is_empty() {
            continue;
        }
        ensure!(
            hit.pointer("/fields/_passage/0/ordinal")
                .and_then(Value::as_u64)
                != Some(u64::MAX),
            "malformed passage range overflow"
        );
        let passage = crate::search::passage_text(hit);
        let base = src
            .get("start_line")
            .or_else(|| src.get("line"))
            .and_then(Value::as_u64)
            .filter(|n| *n > 0);
        let code_locator = string("ax_locator")
            .is_some_and(|locator| locator == "code" || locator.starts_with("code:"));
        let section_locator = string("ax_locator").is_some_and(|locator| {
            locator
                .strip_prefix('s')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        let non_line = src.contains_key("page")
            || src.contains_key("cell")
            || (src.contains_key("ax_locator") && !code_locator && !section_locator);
        let declaration_origin = |code: &str| {
            code_origin(
                code,
                string("name"),
                base,
                src.get("line")
                    .and_then(Value::as_u64)
                    .filter(|line| *line > 0),
                string("ax_locator").is_some_and(|locator| locator.starts_with("code:")),
            )
        };
        let start = if non_line {
            None
        } else if passage.is_some() {
            let implementation = hit
                .pointer("/fields/_passage/0/field")
                .and_then(Value::as_str)
                == Some("impl")
                && hit
                    .pointer("/fields/_passage/0/start_offset")
                    .and_then(Value::as_u64)
                    .zip(
                        hit.pointer("/fields/_passage/0/end_offset")
                            .and_then(Value::as_u64),
                    )
                    .is_some_and(|(start, end)| end.checked_sub(start) == Some(text.len() as u64));
            if implementation {
                base.zip(crate::search::passage_line(hit))
                    .map(|(base, line)| base.checked_add(line - 1).context("source range overflow"))
                    .transpose()?
            } else if let Some(code) = string("code") {
                let code_base = declaration_origin(code)?;
                if code == text {
                    code_base
                } else if let (Some(base), Some(offset), Some(end)) = (
                    code_base,
                    hit.pointer("/fields/_passage/0/start_offset")
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok()),
                    hit.pointer("/fields/_passage/0/end_offset")
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok()),
                ) {
                    if code.get(offset..end) == Some(text.as_str()) {
                        Some(
                            base.checked_add(
                                code[..offset].bytes().filter(|b| *b == b'\n').count() as u64,
                            )
                            .context("source range overflow")?,
                        )
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                base.zip(crate::search::passage_line(hit))
                    .map(|(base, line)| base.checked_add(line - 1).context("source range overflow"))
                    .transpose()?
            }
        } else if let Some(code) = string("code") {
            declaration_origin(code)?
        } else {
            None
        };
        let location = if let Some(start) = start {
            let extra = text.lines().count().saturating_sub(1) as u64;
            SourceLocation::Lines {
                start,
                end: start.checked_add(extra).context("source range overflow")?,
            }
        } else if let Some(page) = src.get("page").filter(|v| !v.is_null()) {
            let page = page
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| page.as_str().map(str::to_string))
                .context("malformed page location")?;
            SourceLocation::Page(metadata(&page)?)
        } else if let Some(cell) = src.get("cell").filter(|v| !v.is_null()) {
            let cell = cell
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| cell.as_str().map(str::to_string))
                .context("malformed cell location")?;
            SourceLocation::Cell(metadata(&cell)?)
        } else if let Some(record) = string("ax_locator") {
            SourceLocation::Record(metadata(record)?)
        } else {
            SourceLocation::Unknown
        };
        result.push(Evidence {
            source,
            location,
            text,
            truncated: false,
        });
    }
    ensure!(
        hits.is_empty() || !result.is_empty(),
        "search matched records but supplied no snippets"
    );
    Ok(result)
}

pub fn retrieve_local(
    es: &crate::esclient::Es,
    prefix: &str,
    question: &str,
) -> Result<Vec<Evidence>> {
    let resolved = crate::search::resolve_prefix(prefix).map_err(anyhow::Error::msg)?;
    let response =
        crate::search::retrieve_search(es, &resolved.pattern, question, MAX_HITS, false, true)?;
    evidence(&response)
}

pub fn validate_endpoint(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).context("invalid node URL")?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "node URL must be HTTP(S) without credentials, query or fragment"
    );
    Ok(())
}

pub fn estimated_tokens(document: &str) -> usize {
    document.len().div_ceil(4)
}

fn xml(text: &str) -> Result<String> {
    let mut out = String::new();
    for c in text.chars() {
        ensure!(
            matches!(c, '\t' | '\n' | '\r')
                || ('\u{20}'..='\u{d7ff}').contains(&c)
                || ('\u{e000}'..='\u{fffd}').contains(&c)
                || ('\u{10000}'..='\u{10ffff}').contains(&c),
            "invalid XML character"
        );
        match c {
            '\r' => out.push_str("&#13;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    Ok(out)
}
fn xml_attribute(text: &str) -> Result<String> {
    Ok(xml(text)?.replace('\n', "&#10;").replace('\t', "&#9;"))
}
fn markdown_metadata(text: &str) -> String {
    if text.chars().any(char::is_control) || text.contains('\\') {
        format!("{text:?}")
    } else {
        text.to_string()
    }
}
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.saturating_add(1).max(3))
}
fn block(out: &mut String, text: &str) {
    let f = fence(text);
    out.push_str(&format!("{f}\n{text}\n{f}\n\n"));
}
fn location(e: &Evidence) -> String {
    match &e.location {
        SourceLocation::Lines { start, end } => format!("lines {start}-{end}"),
        SourceLocation::Page(v) => format!("page {v}"),
        SourceLocation::Cell(v) => format!("cell {v}"),
        SourceLocation::Record(v) => format!("record {v}"),
        SourceLocation::Unknown => "range unknown".into(),
    }
}
fn document(
    question: &str,
    scope: &str,
    date: &str,
    rows: &[Evidence],
    format: Format,
    count: usize,
) -> Result<String> {
    // Sorted admitted paths only; directory prefixes are explicit and portable.
    let mut tree = BTreeSet::new();
    for row in rows {
        for (offset, character) in row.source.path.char_indices() {
            if character == '/' {
                tree.insert(if offset == 0 {
                    "/".to_string()
                } else {
                    row.source.path[..offset].to_string()
                });
            }
        }
        tree.insert(row.source.path.clone());
    }
    let tree = tree
        .into_iter()
        .map(|path| markdown_metadata(&path))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = String::new();
    match format {
        Format::Markdown => {
            out.push_str("# Context pack — made with xerj\n\n");
            block(
                &mut out,
                &format!(
                    "question: {}\nscope: {}\ndate: {}",
                    markdown_metadata(question),
                    markdown_metadata(scope),
                    markdown_metadata(date)
                ),
            );
            out.push_str("## Admitted file tree\n\n");
            block(&mut out, &tree);
            for row in rows {
                out.push_str("## Evidence\n\n");
                block(
                    &mut out,
                    &format!(
                        "path: {}\nindex: {}\nrecord: {}\nversion: {}\n{}\ntruncated: {}",
                        markdown_metadata(&row.source.path),
                        markdown_metadata(&row.source.index),
                        markdown_metadata(&row.source.record),
                        markdown_metadata(row.source.version.as_deref().unwrap_or("unknown")),
                        markdown_metadata(&location(row)),
                        row.truncated
                    ),
                );
                block(&mut out, &row.text);
            }
            out.push_str(&format!("{} snippet(s); estimated tokens: {count} (ceil UTF-8 bytes / 4, complete document).\n", rows.len()));
        }
        Format::Xml => {
            out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xerj_pack>\n<header><attribution>made with xerj</attribution>");
            out.push_str(&format!("<question>{}</question><scope>{}</scope><date>{}</date></header>\n<directory_structure>{}</directory_structure>\n<files>\n",xml(question)?,xml(scope)?,xml(date)?,xml(&tree)?));
            for row in rows {
                out.push_str(&format!("<file path=\"{}\" index=\"{}\" record=\"{}\" version=\"{}\" location=\"{}\" truncated=\"{}\"><snippet>{}</snippet></file>\n",xml_attribute(&row.source.path)?,xml_attribute(&row.source.index)?,xml_attribute(&row.source.record)?,xml_attribute(row.source.version.as_deref().unwrap_or("unknown"))?,xml_attribute(&location(row))?,row.truncated,xml(&row.text)?));
            }
            out.push_str(&format!("</files>\n<summary snippets=\"{}\" estimated_tokens=\"{count}\">estimated tokens: ceil UTF-8 bytes / 4, complete document</summary>\n</xerj_pack>\n", rows.len()));
        }
    }
    Ok(out)
}
fn counted(
    question: &str,
    scope: &str,
    date: &str,
    rows: &[Evidence],
    format: Format,
) -> Result<String> {
    let mut count = 0;
    for _ in 0..16 {
        let text = document(question, scope, date, rows, format, count)?;
        let next = estimated_tokens(&text);
        if next == count {
            return Ok(text);
        }
        count = next;
    }
    bail!("accounting footer did not converge")
}

/// Validate the mandatory envelope before any retrieval or output staging.
pub fn validate_request(
    question: &str,
    scope: &str,
    date: &str,
    format: Format,
    budget: usize,
) -> Result<()> {
    ensure!((32..=1_000_000).contains(&budget), "invalid token budget");
    ensure!(
        question.len() <= 16_384 && scope.len() <= 4096 && date.len() <= 128,
        "metadata exceeds export limit"
    );
    if estimated_tokens(&counted(question, scope, date, &[], format)?) > budget {
        return Err(InsufficientBudget("document envelope cannot fit").into());
    }
    Ok(())
}

/// Trim structured evidence, never serialized markup. Identity and unknown ranges
/// remain intact. A partial last line still identifies the same genuine source line.
pub fn render(
    question: &str,
    scope: &str,
    date: &str,
    evidence: &[Evidence],
    format: Format,
    budget: usize,
) -> Result<String> {
    validate_request(question, scope, date, format, budget)?;
    ensure!(evidence.len() <= MAX_HITS, "too many export snippets");
    for row in evidence {
        ensure!(
            row.text.len() <= 1024 * 1024,
            "snippet exceeds export limit"
        );
        ensure!(
            row.source.path.len() <= 1024 && row.source.path.split('/').count() <= 32,
            "source path exceeds export limit"
        );
        if let SourceLocation::Lines { start, end } = row.location {
            let actual_end = start
                .checked_add(row.text.lines().count().saturating_sub(1) as u64)
                .context("source range overflow")?;
            ensure!(
                start > 0 && actual_end == end,
                "inconsistent snippet source range"
            );
        }
        metadata(&row.source.path)?;
        metadata(&row.source.index)?;
        metadata(&row.source.record)?;
        if let Some(version) = &row.source.version {
            metadata(version)?;
        }
    }
    let mut admitted = Vec::new();
    let mut seen = BTreeSet::new();
    for row in evidence {
        // Only genuine line spans establish duplicate snippets.
        if matches!(&row.location, SourceLocation::Lines { .. })
            && !seen.insert((row.source.clone(), row.location.clone(), row.text.clone()))
        {
            continue;
        }
        admitted.push(row.clone());
        if estimated_tokens(&counted(question, scope, date, &admitted, format)?) <= budget {
            continue;
        }
        admitted.pop();
        let mut low = 0;
        let mut high = row.text.chars().count().saturating_sub(1);
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let mut trimmed = row.clone();
            trimmed.text = row.text.chars().take(mid).collect();
            trimmed.truncated = true;
            if let SourceLocation::Lines { start, .. } = trimmed.location {
                trimmed.location = SourceLocation::Lines {
                    start,
                    end: start + trimmed.text.lines().count().saturating_sub(1) as u64,
                };
            }
            admitted.push(trimmed);
            let fits =
                estimated_tokens(&counted(question, scope, date, &admitted, format)?) <= budget;
            admitted.pop();
            if fits {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        if low > 0 {
            let mut trimmed = row.clone();
            trimmed.text = row.text.chars().take(low).collect();
            trimmed.truncated = true;
            if let SourceLocation::Lines { start, .. } = trimmed.location {
                trimmed.location = SourceLocation::Lines {
                    start,
                    end: start + trimmed.text.lines().count().saturating_sub(1) as u64,
                };
            }
            admitted.push(trimmed);
        }
    }
    if admitted.is_empty() {
        return Err(InsufficientBudget("no evidence can fit").into());
    }
    let result = counted(question, scope, date, &admitted, format)?;
    if estimated_tokens(&result) > budget {
        return Err(InsufficientBudget("document cannot fit").into());
    }
    Ok(result)
}

/// Same-directory staging and persist_noclobber: map_report.rs:36-44,445-467.
pub fn prepare(path: &Path) -> Result<tempfile::NamedTempFile> {
    match path.symlink_metadata() {
        Ok(_) => bail!("output already exists"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("cannot inspect output"),
    }
    tempfile::NamedTempFile::new_in(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
    .context("cannot stage output")
}
pub fn publish(mut staged: tempfile::NamedTempFile, path: &Path, text: &str) -> Result<()> {
    ensure!(text.len() <= 4_000_000, "output exceeds byte limit");
    staged
        .write_all(text.as_bytes())
        .context("cannot write staged output")?;
    staged
        .as_file()
        .sync_all()
        .context("cannot sync staged output")?;
    staged.persist_noclobber(path).map_err(|_| {
        anyhow::anyhow!("cannot publish output: destination exists or is not writable")
    })?;
    Ok(())
}

/// The Hub pipeline uses the same bounded, authenticated client as local export.
pub struct ExportHttp<'a>(pub &'a crate::esclient::Es);
impl xerj_common::xccode::XcHttp for ExportHttp<'_> {
    fn get_mapping(&self, path: &str) -> std::result::Result<Value, String> {
        self.0.get_json(path).map_err(|e| e.to_string())
    }
    fn cat_indices_json(&self, pattern: &str) -> std::result::Result<Vec<String>, String> {
        let v = self
            .0
            .get_json(&format!("/_cat/indices/{pattern}?format=json&h=index"))
            .map_err(|e| e.to_string())?;
        let rows = v.as_array().ok_or("malformed scope response")?;
        ensure_rows(rows)
    }
    fn search(&self, index: &str, body: &Value) -> std::result::Result<Value, String> {
        let mut request = body.clone();
        request_provenance(&mut request);
        let v = self
            .0
            .search_without_savings(index, &request)
            .map_err(|e| e.to_string())?;
        let rows = v
            .pointer("/hits/hits")
            .and_then(Value::as_array)
            .ok_or("malformed search response")?;
        if rows.len() > 256 {
            return Err("response exceeds export hit limit".into());
        }
        validate_retrieval_bounds(&v).map_err(|e| e.to_string())?;
        Ok(v)
    }
}
fn ensure_rows(rows: &[Value]) -> std::result::Result<Vec<String>, String> {
    if rows.len() > 256 {
        return Err("scope exceeds export index limit".into());
    }
    rows.iter()
        .map(|r| {
            let s = r
                .get("index")
                .and_then(Value::as_str)
                .ok_or("malformed scope response")?;
            if s.len() > 4096 {
                return Err("scope metadata exceeds export limit".into());
            }
            Ok(s.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn row(index: &str, text: &str) -> Evidence {
        Evidence {
            source: SourceIdentity {
                index: index.into(),
                record: "1".into(),
                path: "src/a.rs".into(),
                version: None,
            },
            location: SourceLocation::Lines {
                start: 7,
                end: 7 + text.lines().count().saturating_sub(1) as u64,
            },
            text: text.into(),
            truncated: false,
        }
    }
    #[test]
    fn whole_document_budget_and_footer_are_independently_recounted() {
        for format in [Format::Markdown, Format::Xml] {
            let rows = [row("ax-docs", &"你好 😀 & < > ```\r\n".repeat(300))];
            for budget in [32, 150, 400, 8000] {
                let result = render("why", "ax-*", "2026-01-01", &rows, format, budget);
                if budget == 32 {
                    assert!(result.is_err());
                    continue;
                }
                if let Ok(text) = result {
                    let recount = text.as_bytes().chunks(4).count();
                    assert!(recount <= budget);
                    assert!(text.contains(&match format {
                        Format::Markdown => format!("estimated tokens: {recount} "),
                        Format::Xml => format!("estimated_tokens=\"{recount}\""),
                    }));
                    if format == Format::Xml {
                        let mut reader = quick_xml::Reader::from_str(&text);
                        loop {
                            if matches!(reader.read_event().unwrap(), quick_xml::events::Event::Eof)
                            {
                                break;
                            }
                        }
                        assert!(text.ends_with("</xerj_pack>\n"));
                    }
                } else {
                    assert!(budget < 400);
                }
            }
        }
    }
    #[test]
    fn fencing_and_xml_characters() {
        let rows = [row("ax-docs", "`````\n你好 & <x> 😀\r\n")];
        let md = render("```", "ax-*", "date", &rows, Format::Markdown, 8000).unwrap();
        assert!(md.contains("``````\n`````"));
        let xml = render("<&", "ax-*", "date", &rows, Format::Xml, 8000).unwrap();
        assert!(xml.contains("&lt;x&gt;"));
        assert!(render("bad\u{1}", "ax-*", "date", &rows, Format::Xml, 8000).is_err());
    }
    #[test]
    fn conservative_dedup_keeps_other_indices_and_overlapping_spans() {
        let a = row("one", "evidence");
        let mut overlap = a.clone();
        overlap.location = SourceLocation::Lines { start: 7, end: 8 };
        overlap.text = "evidence\nmore".into();
        let text = render(
            "q",
            "scope",
            "date",
            &[a.clone(), a, row("two", "evidence"), overlap],
            Format::Xml,
            8000,
        )
        .unwrap();
        assert_eq!(text.matches("<file ").count(), 3);
        assert!(text.contains("index=\"two\""));
        let mut unknown = row("one", "same text at an unknown span");
        unknown.location = SourceLocation::Unknown;
        let text = render(
            "q",
            "scope",
            "date",
            &[unknown.clone(), unknown],
            Format::Xml,
            8000,
        )
        .unwrap();
        assert_eq!(
            text.matches("<file ").count(),
            2,
            "unknown spans cannot establish duplicate evidence"
        );
    }
    #[test]
    fn source_identity_and_unknown_ranges_do_not_use_match_line() {
        let v = json!({"hits":{"hits":[{"_index":"one","_id":"record","_version":7,"match_line":99,"_source":{"ax_path":"a","title":"text"}}]}});
        let rows = evidence(&v).unwrap();
        assert_eq!(rows[0].location, SourceLocation::Unknown);
        assert_eq!(rows[0].source.record, "record");
        assert_eq!(rows[0].source.version.as_deref(), Some("7"));
        let mut unidentified = v.clone();
        unidentified["hits"]["hits"][0]["_source"] =
            json!({"ax_file":"content-identity","title":"text"});
        assert_eq!(evidence(&unidentified).unwrap()[0].source.path, "unknown");
        assert!(evidence(&json!({})).is_err());
        assert!(evidence(&json!({"hits":{"hits":[]}})).unwrap().is_empty());
    }
    #[test]
    fn trimmed_range_and_admitted_tree_are_truthful() {
        let mut excluded = row("one", "x");
        excluded.source.path = "excluded.rs".into();
        excluded.source.record = "2".into();
        let text = render(
            "q",
            "scope",
            "date",
            &[row("one", &"a\n".repeat(1000)), excluded],
            Format::Xml,
            250,
        )
        .unwrap();
        assert!(!text.contains("lines 7-1006"));
        assert!(text.contains("truncated=\"true\""));
        assert!(!text.contains("excluded.rs"));
    }
    #[test]
    fn failed_publication_preserves_concurrent_destination_and_cleans_staging() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack.md");
        let staged = prepare(&path).unwrap();
        std::fs::write(&path, "winner").unwrap();
        assert!(publish(staged, &path, "loser").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "winner");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    #[test]
    fn successful_publication_and_missing_parent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack.md");
        publish(prepare(&path).unwrap(), &path, "artifact").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "artifact");
        assert!(prepare(&dir.path().join("missing/out")).is_err());
    }
    #[test]
    fn failed_write_cleans_staging_without_publication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack.md");
        let (file, temporary_path) = prepare(&path).unwrap().into_parts();
        drop(file);
        let read_only = std::fs::File::open(&temporary_path).unwrap();
        let staged = tempfile::NamedTempFile::from_parts(read_only, temporary_path);
        assert!(publish(staged, &path, "artifact").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    #[cfg(unix)]
    #[test]
    fn a_concurrent_symlink_is_never_followed_or_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack.md");
        let target = dir.path().join("absent");
        let staged = prepare(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(publish(staged, &path, "artifact").is_err());
        assert_eq!(std::fs::read_link(path).unwrap(), target);
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    #[test]
    fn deterministic_golden_documents() {
        let rows = [row("one", "evidence")];
        assert_eq!(
            render("q", "scope", "date", &rows, Format::Markdown, 8000).unwrap(),
            include_str!("../tests/fixtures/pack/simple.md.txt")
        );
        assert_eq!(
            render("q", "scope", "date", &rows, Format::Xml, 8000).unwrap(),
            include_str!("../tests/fixtures/pack/simple.xml")
        );
    }
    #[test]
    fn malformed_ranges_partial_results_and_resource_bounds_are_refused() {
        let mut v = json!({"hits":{"hits":[{"_index":"ax-docs","_id":"1","_source":{"ax_path":"a","code":"text"},"fields":{"_passage":[{"field":"body","text":"text","ordinal":u64::MAX}]}}]}});
        assert!(evidence(&v).is_err());
        v["hits"]["hits"][0]["fields"] = json!({});
        v["_shards"] = json!({"failed":1});
        assert!(evidence(&v).is_err());
        v["_shards"] = json!({"failed":"1"});
        assert!(evidence(&v).is_err());
        v["_shards"] = json!({"failed":0});
        v["hits"]["hits"][0]["_source"]["code"] = json!("x".repeat(1024 * 1024 + 1));
        assert!(evidence(&v).is_err());
        let mut oversized = row("one", "text");
        oversized.source.path = "x".repeat(1025);
        assert!(render("q", "scope", "date", &[oversized], Format::Markdown, 8000).is_err());
    }
    #[test]
    fn page_and_verified_code_offsets_preserve_genuine_locations() {
        let page = json!({"hits":{"hits":[{"_index":"ax-docs","_id":"pdf","_source":{"ax_path":"book.pdf","page":3},"fields":{"_passage":[{"field":"body","text":"needle","ordinal":14}]}}]}});
        assert_eq!(
            evidence(&page).unwrap()[0].location,
            SourceLocation::Page("3".into())
        );
        let code = json!({"hits":{"hits":[{"_index":"ax-docs","_id":"code","_source":{"ax_path":"a.rs","ax_locator":"code:10:line1","name":"line1","line":10,"code":"line1\nfoo","start_line":10},"fields":{"_passage":[{"field":"code","text":"foo","ordinal":1,"start_offset":6,"end_offset":9}]}}]}});
        assert_eq!(
            evidence(&code).unwrap()[0].location,
            SourceLocation::Lines { start: 11, end: 11 }
        );
        let mut implementation = code.clone();
        implementation["hits"]["hits"][0]["_source"]["code"] = json!("fn foo()");
        implementation["hits"]["hits"][0]["_source"]["name"] = json!("foo");
        implementation["hits"]["hits"][0]["_source"]["ax_locator"] = json!("code:10:foo");
        implementation["hits"]["hits"][0]["fields"]["_passage"][0] = json!({
            "field":"impl", "text":"    foo();", "ordinal":1,
            "start_offset":11, "end_offset":21
        });
        assert_eq!(
            evidence(&implementation).unwrap()[0].location,
            SourceLocation::Lines { start: 11, end: 11 },
            "lexical impl offsets are relative to the implementation, not the shorter declaration"
        );
    }
    #[test]
    fn multiline_autoindex_declarations_do_not_confuse_name_and_snippet_origins() {
        let mut response = json!({"hits":{"hits":[{"_index":"ax-docs","_id":"symbol",
            "_source":{"ax_path":"a.rs","ax_locator":"code:2:foo","kind":"function",
                "name":"foo","line":2,"start_line":2,"code":"#[inline]\nfn foo()"}}]}});
        assert_eq!(
            evidence(&response).unwrap()[0].location,
            SourceLocation::Lines { start: 1, end: 2 }
        );
        response["hits"]["hits"][0]["_source"]["code"] = json!("#[attr(foo)]\nfn foo()");
        assert_eq!(
            evidence(&response).unwrap()[0].location,
            SourceLocation::Record("code:2:foo".into()),
            "ambiguous name positions cannot establish a line span"
        );
    }

    #[test]
    fn null_locations_and_versions_stay_unknown_and_absolute_paths_survive() {
        let v = json!({"hits":{"hits":[{"_index":"ax-docs","_id":"1","_version":null,"_source":{"ax_path":"/src/a.rs","title":"text","page":null}}]}});
        let rows = evidence(&v).unwrap();
        assert_eq!(rows[0].location, SourceLocation::Unknown);
        assert_eq!(rows[0].source.version, None);
        let text = render("q", "scope", "date", &rows, Format::Xml, 8000).unwrap();
        assert!(text.contains("<directory_structure>/\n/src\n/src/a.rs</directory_structure>"));
    }
    #[test]
    fn trailing_blank_lines_are_in_the_source_span() {
        for text in ["a\n\n", "a\r\n\r\n"] {
            let v = json!({"hits":{"hits":[{"_index":"ax-docs","_id":"1","_source":{"ax_path":"a","ax_locator":"code","code":text,"start_line":7}}]}});
            assert_eq!(
                evidence(&v).unwrap()[0].location,
                SourceLocation::Lines { start: 7, end: 8 }
            );
        }
    }

    #[test]
    fn section_bases_and_numeric_cells_preserve_only_known_locations() {
        let mut section = json!({"hits":{"hits":[{"_index":"ax-docs","_id":"section","_source":{"ax_path":"guide.md","ax_locator":"s2","start_line":100},"fields":{"_passage":[{"field":"body","text":"needle\nnext","ordinal":4}]}}]}});
        assert_eq!(
            evidence(&section).unwrap()[0].location,
            SourceLocation::Lines {
                start: 104,
                end: 105
            }
        );
        section["hits"]["hits"][0]["_source"] = json!({"ax_path":"guide.docx"});
        assert_eq!(
            evidence(&section).unwrap()[0].location,
            SourceLocation::Unknown
        );
        section["hits"]["hits"][0]["_source"] =
            json!({"ax_path":"book.ipynb","cell":2,"ax_locator":"cell2-s0"});
        assert_eq!(
            evidence(&section).unwrap()[0].location,
            SourceLocation::Cell("2".into())
        );
    }
    #[test]
    fn metadata_controls_do_not_forge_tree_entries_or_change_xml_identity() {
        let mut row = row("one", "line\r\nnext");
        row.source.path = "src/a\nb\tc\r\\z.rs".into();
        let document = render("q", "scope", "date", &[row.clone()], Format::Xml, 8000).unwrap();
        let mut reader = quick_xml::Reader::from_str(&document);
        let mut checked = false;
        loop {
            match reader.read_event().unwrap() {
                quick_xml::events::Event::Start(event) if event.name().as_ref() == b"file" => {
                    let attribute = event
                        .attributes()
                        .map(|attribute| attribute.unwrap())
                        .find(|a| a.key.as_ref() == b"path")
                        .unwrap();
                    assert!(!attribute
                        .value
                        .iter()
                        .any(|b| matches!(b, b'\n' | b'\r' | b'\t')));
                    assert_eq!(
                        quick_xml::escape::unescape(std::str::from_utf8(&attribute.value).unwrap())
                            .unwrap(),
                        row.source.path
                    );
                    checked = true;
                }
                quick_xml::events::Event::Eof => break,
                _ => {}
            }
        }
        assert!(checked && document.contains("line&#13;\nnext"));
        let markdown =
            render("q", "scope", "date", &[row.clone()], Format::Markdown, 8000).unwrap();
        assert!(!markdown.contains(&row.source.path));
        assert!(markdown.contains("src/a\\nb\\tc\\r\\\\z.rs"));
    }
    #[test]
    fn truncation_markers_always_mean_text_was_removed() {
        for format in [Format::Markdown, Format::Xml] {
            let mut checked = false;
            for padding in 0..8 {
                let row = row("one", &format!("evidence{}", "x".repeat(padding)));
                let full = render(
                    "q",
                    "scope",
                    "date",
                    std::slice::from_ref(&row),
                    format,
                    8000,
                )
                .unwrap();
                let budget = full.as_bytes().chunks(4).count() - 1;
                if let Ok(document) = render(
                    "q",
                    "scope",
                    "date",
                    std::slice::from_ref(&row),
                    format,
                    budget,
                ) {
                    assert!(!document.contains(&row.text));
                    assert!(document.as_bytes().chunks(4).count() <= budget);
                    checked = true;
                }
            }
            assert!(checked);
        }
    }
}
