//! Compact answers for the code tools.
//!
//! `xerj_search` and `xerj_def` used to return the engine's JSON. For the
//! same twelve questions on one repository that was 8,253 model tokens per
//! natural-language answer and 3,418 per symbol answer, against 907 and 388
//! for `xerj search` on the command line. An agent pays for every byte of a
//! tool result, so the default is now the text the CLI prints, made leaner:
//! `path:line [kind]`, a short passage, five files, each file once. Raw JSON
//! is still there, on `format: "json"`.
//!
//! The hit list is printed by `xerj_common::xccode::render::render_answer`,
//! the function `xerj search` and `xerj def` print through, so the surfaces
//! share one renderer. The MEATL formats are the lines `--meatl` prints.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use xerj_common::xccode::render::{
    leane_no_line, leane_weak_line, mark_weak_hits, meatl_no_line, meatl_weak_line,
    one_hit_per_file, render_answer, AnswerFormat, AnswerHit, AnswerOpts,
};

use crate::token_budget;

/// Files in a text answer when the caller passes no `size` / `k`.
pub(crate) const DEFAULT_FILES: usize = 5;

/// Characters of each passage in a compact answer when the caller passes no
/// `full`. `xerj search` prints 600; five of those run past 900 model
/// tokens with the headers, and the default answer has to fit 1,000.
pub(crate) const DEFAULT_PASSAGE_CHARS: usize = 400;

/// Files listed after the ones that carry a passage, as locators only. A
/// right file ranked sixth to tenth costs about a dozen tokens to name and
/// a second search to miss.
pub(crate) const TAIL_FILES: usize = 5;

/// Largest `full` accepted.
pub(crate) const MAX_PASSAGE_CHARS: usize = 20_000;

/// What a code tool returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    /// LeanT wire with 1-space verbatim passages (default; https://leant.org/spec).
    LeanePassage,
    /// LeanT locator lines only (`ok <path:line> : <kind>`).
    Leane,
    /// Legacy `─── path:line [kind]` and a short passage per file.
    Compact,
    /// One MEATL `@ok` locator line per file.
    Meatl,
    /// MEATL lines that carry the passage in `p`.
    MeatlPassage,
    /// The engine's JSON response.
    Json,
}

impl Format {
    pub(crate) fn is_text(self) -> bool {
        self != Self::Json
    }

    fn layout(self) -> AnswerFormat {
        match self {
            Self::Leane => AnswerFormat::Leane,
            Self::LeanePassage => AnswerFormat::LeanePassage,
            Self::Meatl => AnswerFormat::Meatl,
            Self::MeatlPassage => AnswerFormat::MeatlPassage,
            Self::Compact | Self::Json => AnswerFormat::Lean,
        }
    }
}

/// The `format` values, for schemas and refusals.
pub(crate) const FORMATS: &[&str] = &[
    "leant_passage",
    "leant",
    "leane_passage",
    "leane",
    "compact",
    "meatl",
    "meatl_passage",
    "json",
];

/// Read the optional `format` argument. A value that is not one of
/// [`FORMATS`] is an error: an agent that asked for JSON and got text would
/// parse the wrong thing.
pub(crate) fn opt_format(args: &Value, default: Format) -> Result<Format, String> {
    match args.get("format") {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "leant_passage" | "leant-passage" | "leant+p" | "leane_passage" | "leane-passage"
            | "leane+p" => Ok(Format::LeanePassage),
            "leant" | "leane" => Ok(Format::Leane),
            "compact" | "text" => Ok(Format::Compact),
            "meatl" => Ok(Format::Meatl),
            "meatl_passage" | "meatl-passage" | "meatl+p" => Ok(Format::MeatlPassage),
            "json" | "raw" => Ok(Format::Json),
            other => Err(format!(
                "`format` must be one of {}; got {other:?}",
                FORMATS.join(", ")
            )),
        },
        Some(_) => Err(format!(
            "`format` must be a string, one of {}",
            FORMATS.join(", ")
        )),
    }
}

/// `format` of the tools whose answer is LeanT text or the JSON result
/// (`xerj_references`, `xerj_batch_search`): `Some(true)` is JSON, `None` is
/// not given.
pub(crate) fn opt_json_format(args: &Value) -> Result<Option<bool>, String> {
    match args.get("format") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("json") => Ok(Some(true)),
        Some(Value::String(s))
            if s.trim().eq_ignore_ascii_case("leant") || s.trim().eq_ignore_ascii_case("leane") =>
        {
            Ok(Some(false))
        }
        Some(other) => Err(format!(
            "`format` must be \"leant\" or \"json\"; got {other}"
        )),
    }
}

/// Schema of [`opt_json_format`].
pub(crate) fn json_format_schema() -> Value {
    serde_json::json!({
        "type": "string", "enum": ["leant", "json"], "default": "leant",
        "description": "leant (default): compact LeanT text (https://leant.org/spec), `ok path:line` then the lines. json: the full result object."
    })
}

/// Read the optional `full` argument: characters of each passage.
pub(crate) fn opt_full(args: &Value) -> Result<Option<usize>, String> {
    match args.get("full") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if n as usize <= MAX_PASSAGE_CHARS => Ok(Some(n as usize)),
            _ => Err(format!(
                "`full` must be an integer from 0 to {MAX_PASSAGE_CHARS} (characters of each passage)"
            )),
        },
    }
}

/// How many candidates to rank so that one-per-file still fills `files`
/// and the locator tail.
pub(crate) fn candidate_window(files: usize) -> usize {
    files
        .saturating_add(TAIL_FILES)
        .saturating_mul(3)
        .clamp(30, 200)
}

/// Which tool's hits are being printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Search,
    Def,
}

/// What a text answer is rendered from.
pub(crate) struct AnswerRequest<'a> {
    pub surface: Surface,
    pub format: Format,
    /// Files to return.
    pub files: usize,
    /// Characters of each passage; `None` is the format's default.
    pub full: Option<usize>,
    pub max_tokens: usize,
    /// The index pattern searched, for the footer.
    pub pattern: &'a str,
    pub query: &'a str,
    /// The catalog's index-to-folder map, read when the hits come from two
    /// or more indices ([`NO_ROOTS`] otherwise).
    pub roots: &'a BTreeMap<String, String>,
    /// The rg floor's literal leg (`floor.rs`), when it ran beside the
    /// search: its files join the page by the floor's rules.
    pub literal: Option<&'a crate::floor::Literal>,
    /// What ranked the page when it was not BM25 alone, for the count line
    /// (`"bm25 + semantic, neural"`). `None` prints nothing, as before.
    pub ranked: Option<&'a str>,
}

/// No folder roots: every hit's location prints as stored.
pub(crate) static NO_ROOTS: BTreeMap<String, String> = BTreeMap::new();

/// The indices a page's file hits come from. Two or more means the hits can
/// span folders, and the caller reads the folder roots before rendering.
pub(crate) fn file_hit_indices(resp: &Value) -> BTreeSet<String> {
    resp.pointer("/hits/hits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|h| {
            let src = h.get("_source");
            ["ax_path", "path"].iter().any(|key| {
                src.and_then(|s| s.get(*key))
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.is_empty())
            })
        })
        .filter_map(|h| h.get("_index").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Two indexed folders can hold the same relative path (`src/lib.rs` in
/// both). When the hits come from more than one folder, every file hit is
/// led by its folder, in its location and in the identity
/// [`one_hit_per_file`] merges on, the way `xerj search` prints it (#2644).
/// A folder the catalog does not name is shown as its index,
/// `[index] path:line`, so two files are never merged into one.
fn scope_by_folder(answer: &mut [AnswerHit], hits: &[Value], roots: &BTreeMap<String, String>) {
    let folders: Vec<Option<(String, bool)>> = answer
        .iter()
        .zip(hits)
        .map(|(shown, hit)| {
            if shown.path.is_empty() {
                return None;
            }
            let index = hit.get("_index").and_then(Value::as_str)?;
            Some(
                match xerj_autoindex::staleness::root_of_index(roots, index) {
                    Some(root) => (root.to_string(), true),
                    None => (index.to_string(), false),
                },
            )
        })
        .collect();
    let distinct: BTreeSet<&str> = folders.iter().flatten().map(|(f, _)| f.as_str()).collect();
    if distinct.len() < 2 {
        return;
    }
    for (shown, folder) in answer.iter_mut().zip(&folders) {
        let Some((folder, is_root)) = folder else {
            continue;
        };
        let lead = |s: &str| {
            if *is_root {
                xerj_autoindex::search::folder_location(folder, s)
            } else {
                format!("[{folder}] {s}")
            }
        };
        shown.loc = lead(&shown.loc);
        shown.path = lead(&shown.path);
    }
}

/// One `_xerj.hints` entry by code.
fn hint<'a>(resp: &'a Value, code: &str) -> Option<&'a Value> {
    resp.pointer("/_xerj/hints")?
        .as_array()?
        .iter()
        .find(|h| h.get("code").and_then(Value::as_str) == Some(code))
}

/// The reindex command a stale-index reason ends with.
fn stale_fix(reason: &str) -> Option<&str> {
    reason
        .split_once("Reindex with: ")
        .map(|(_, command)| command.trim())
        .filter(|command| !command.is_empty())
}

/// The lines above the hits: a stale index, and what the freshness pass did.
fn notes(resp: &Value, format: Format) -> String {
    let mut out = String::new();
    if let Some(stale) = hint(resp, "index_stale") {
        let reason = stale.get("reason").and_then(Value::as_str).unwrap_or("");
        let fix = stale_fix(reason);
        if format.layout().is_meatl() {
            out.push_str(&meatl_weak_line("index-stale", fix));
        } else if format.layout().is_leane() {
            out.push_str(&leane_weak_line("index-stale", fix));
        } else {
            let path = stale
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("a file");
            let change = match stale.get("change").and_then(Value::as_str) {
                Some("deleted") => "was removed",
                _ => "changed",
            };
            out.push_str(&format!(
                "stale index: `{path}` {change} after the last index run"
            ));
            if let Some(fix) = fix {
                out.push_str(&format!(". Reindex: {fix}"));
            }
            out.push('\n');
        }
    }
    out
}

/// Rare code/config identifiers explicitly named in a query (CamelCase with
/// >= 2 humps, snake_case, or SCREAMING_SNAKE >= 7 chars).
fn explicit_rare_identifiers(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in query.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if raw.len() < 7 {
            continue;
        }
        let has_snake = raw.contains('_')
            && raw.chars().any(|c| c.is_ascii_alphabetic())
            && !raw.starts_with('_')
            && !raw.ends_with('_');
        let has_camel = raw
            .as_bytes()
            .windows(2)
            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
            && raw.chars().any(|c| c.is_ascii_lowercase());
        if has_snake || has_camel {
            let low = raw.to_ascii_lowercase();
            if !out.contains(&low) {
                out.push(low);
            }
        }
    }
    out
}

fn value_contains_any_ci(v: &Value, needles: &[String]) -> bool {
    match v {
        Value::String(s) => {
            let low = s.to_ascii_lowercase();
            needles.iter().any(|n| low.contains(n.as_str()))
        }
        Value::Array(arr) => arr.iter().any(|item| value_contains_any_ci(item, needles)),
        Value::Object(map) => map.values().any(|val| value_contains_any_ci(val, needles)),
        _ => false,
    }
}

/// Abstain cleanly when a plain-string `xerj_search` query names explicit rare
/// code/config identifiers and zero returned engine hits actually contain any
/// of them — preventing semantic or BM25 OR-match noise from masquerading as a
/// match. Clears `hits.hits` and stamps `zero_hits_reason`/`zero_hits_hint` so
/// [`render`] prints an explicit `no match` (unless the literal disk floor
/// found the identifier on disk).
pub(crate) fn apply_rare_identifier_abstention(resp: &mut Value, query: &str) {
    let ids = explicit_rare_identifiers(query);
    if ids.is_empty() {
        return;
    }
    if resp.get("zero_hits_reason").and_then(Value::as_str)
        == Some(xerj_autoindex::zero_hits::REASON_NO_INDEX)
    {
        return;
    }
    let any_hit_matches_id = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .is_some_and(|hits| {
            hits.iter().any(|h| {
                h.get("_id").is_some_and(|v| value_contains_any_ci(v, &ids))
                    || h.get("_source")
                        .is_some_and(|v| value_contains_any_ci(v, &ids))
                    || h.get("fields")
                        .is_some_and(|v| value_contains_any_ci(v, &ids))
            })
        });
    if !any_hit_matches_id {
        if let Some(hits_obj) = resp.get_mut("hits").and_then(Value::as_object_mut) {
            hits_obj.insert("hits".into(), json!([]));
            hits_obj.insert("total".into(), json!({ "value": 0, "relation": "eq" }));
        }
        if let Some(obj) = resp.as_object_mut() {
            obj.insert("not_found".into(), json!(true));
            obj.insert(
                "zero_hits_reason".into(),
                json!(xerj_autoindex::zero_hits::REASON_NO_MATCH),
            );
            obj.insert(
                "zero_hits_hint".into(),
                json!(format!(
                    "none of the requested identifier(s) ({}) matched any indexed document",
                    ids.join(", ")
                )),
            );
        }
    }
}

/// The answer when the page is empty: say so, and say why when known.
fn no_hits(resp: &Value, req: &AnswerRequest) -> String {
    let reason = resp.get("zero_hits_reason").and_then(Value::as_str);
    let detail = resp.get("zero_hits_hint").and_then(Value::as_str);
    let lexical = hint(resp, xerj_autoindex::search::LEXICAL_EMBEDDER_HINT).is_some();
    if req.format.layout().is_meatl() {
        let why = match reason {
            Some(xerj_autoindex::zero_hits::REASON_NO_INDEX) => "no-index-under-prefix",
            _ => "no-match",
        };
        let mut out = meatl_no_line(req.query, why);
        if let Some(detail) = detail {
            out.push_str(&format!("@mode {}\n", detail.replace('\n', " ")));
        }
        return out;
    }
    if req.format.layout().is_leane() {
        let why = match reason {
            Some(xerj_autoindex::zero_hits::REASON_NO_INDEX) => "no-index-under-prefix",
            _ => "zero-hits",
        };
        let mut out = leane_no_line(req.query, why);
        if let Some(detail) = detail {
            out.push_str(&format!("mode {}\n", detail.replace('\n', " ")));
        }
        return out;
    }
    let what = match req.surface {
        Surface::Search => "match",
        Surface::Def => "definition",
    };
    let mut out = format!("no {what} in {} for: {}\n", req.pattern, req.query);
    if let Some(detail) = detail {
        out.push_str(detail);
        out.push('\n');
    } else if req.surface == Surface::Def {
        out.push_str("Try xerj_search with plain words.\n");
    }
    if lexical {
        out.push_str(
            "The index is lexical: it matches words, not meaning. Use words the code uses.\n",
        );
    }
    out
}

/// A file's path the way the literal leg names it: relative to its folder.
/// An answer over two or more folders prints each file under its folder
/// ([`scope_by_folder`]): the folder (or `[index] `) is cut off again.
fn bare_path(hit: &AnswerHit, roots: &BTreeMap<String, String>) -> String {
    if let Some((_, rest)) = hit.path.strip_prefix('[').and_then(|r| r.split_once("] ")) {
        return rest.to_string();
    }
    for root in roots.values() {
        let lead = xerj_autoindex::search::folder_location(root, "");
        if let Some(rest) = hit.path.strip_prefix(lead.as_str()) {
            return rest.to_string();
        }
    }
    hit.path.clone()
}

/// The lines under the hits of a compact answer: the locator tail, then
/// the count and how to get more.
fn footer(shown: &[AnswerHit], tail: &[AnswerHit], cut: bool, req: &AnswerRequest) -> String {
    let mut out = String::new();
    if !tail.is_empty() {
        let locators: Vec<&str> = tail.iter().map(|h| h.loc.as_str()).collect();
        out.push_str(&format!("also: {}\n", locators.join(" ")));
    }
    let records = shown.iter().all(|h| h.path.is_empty());
    let unit = match req.surface {
        Surface::Search if records => "result(s)",
        Surface::Search => "file(s)",
        Surface::Def => "definition file(s)",
    };
    let cite = if records { "index/id" } else { "path:line" };
    let more = if cut {
        " `…` marks a cut passage: pass `full` for more."
    } else {
        ""
    };
    let ranked = req
        .ranked
        .map(|how| format!(" (ranked by {how})"))
        .unwrap_or_default();
    out.push_str(&format!(
        "{} {unit} from '{}'{ranked}. Cite {cite}.{more}\n",
        shown.len(),
        req.pattern
    ));
    out
}

/// Compute the 1-based file line of line 0 of a symbol's `code` block.
///
/// `_source.line` is the line of the declaration name/signature, whereas
/// `_source.code` starts at the first attached attribute, decorator, or doc
/// comment above it (`declaration_head`). Subtracting the 0-based index of the
/// declaration line keeps attribute/decorator lines at their true earlier line
/// numbers instead of shifting the whole block down.
fn declaration_origin(code: &str, sym_line: u64, name: Option<&str>) -> u64 {
    let lines: Vec<&str> = code.lines().collect();
    if lines.len() <= 1 {
        return sym_line;
    }
    let is_word_match = |line: &str, nm: &str| -> bool {
        let mut search = line;
        while let Some(pos) = search.find(nm) {
            let before_ok = pos == 0
                || !search[..pos]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let after = &search[pos + nm.len()..];
            let after_ok = after
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            if before_ok && after_ok {
                return true;
            }
            let step = pos + nm.len();
            search = &search[step..];
        }
        false
    };
    let mut bracket_depth: i32 = 0;
    let mut in_block_comment = false;
    let mut first_code_idx: Option<usize> = None;
    for (idx, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if in_block_comment {
            if t.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if bracket_depth > 0 {
            for b in t.bytes() {
                if b == b'[' || b == b'(' {
                    bracket_depth += 1;
                } else if b == b']' || b == b')' {
                    bracket_depth = (bracket_depth - 1).max(0);
                }
            }
            continue;
        }
        if t.is_empty()
            || t.starts_with("//")
            || t.starts_with("///")
            || t.starts_with("//!")
            || t.starts_with('*')
        {
            continue;
        }
        if t.starts_with("/*") {
            if !t.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if t.starts_with("#[") || t.starts_with("#![") || t.starts_with('@') {
            let mut depth = 0i32;
            for b in t.bytes() {
                if b == b'[' || b == b'(' {
                    depth += 1;
                } else if b == b']' || b == b')' {
                    depth -= 1;
                }
            }
            bracket_depth = depth.max(0);
            continue;
        }
        if first_code_idx.is_none() {
            first_code_idx = Some(idx);
        }
        if let Some(nm) = name.filter(|s| !s.is_empty()) {
            if is_word_match(t, nm) {
                return sym_line.saturating_sub(idx as u64).max(1);
            }
        } else {
            return sym_line.saturating_sub(idx as u64).max(1);
        }
    }
    first_code_idx
        .map(|idx| sym_line.saturating_sub(idx as u64).max(1))
        .unwrap_or(sym_line)
}

/// For compact `xerj_def` hits whose `_source.code` begins with leading
/// attributes, decorators, or doc comments above `_source.line`, prefix each
/// rendered line with its true 1-based file line number so attribute lines keep
/// their earlier line numbers and the declaration line matches `loc`.
fn number_attributed_def_hits(answer: &mut [AnswerHit], hits: &[Value]) {
    for (shown, hit) in answer.iter_mut().zip(hits) {
        let Some(src) = hit.get("_source") else {
            continue;
        };
        let Some(code) = src.get("code").and_then(Value::as_str) else {
            continue;
        };
        let Some(sym_line) = src.get("line").and_then(Value::as_u64).filter(|&n| n > 0) else {
            continue;
        };
        let name = src
            .get("name")
            .or_else(|| src.get("title"))
            .and_then(Value::as_str);
        let origin = declaration_origin(code, sym_line, name);
        if origin >= sym_line {
            continue;
        }
        if let Some(text) = shown.text.as_mut() {
            let numbered = text
                .lines()
                .enumerate()
                .map(|(i, line)| format!("{}: {line}", origin + i as u64))
                .collect::<Vec<_>>()
                .join("\n");
            *text = numbered;
        }
    }
}

/// True when `path` is a high-volume noise-sponge file (raw logs, JSONL
/// scrapes, wordlists/dictionaries, lockfiles, bundles, or dissected data
/// dumps) that should not crowd out source code or documentation unless
/// explicitly asked for.
pub(crate) fn path_is_noise_sponge(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    let file = low.rsplit('/').next().unwrap_or(&low);
    low.ends_with(".log")
        || low.ends_with(".jsonl")
        || low.ends_with(".ndjson")
        || low.ends_with(".lock")
        || low.ends_with(".arb")
        || low.ends_with(".min.js")
        || low.ends_with(".min.css")
        || file == "dissections.json"
        || file == "package-lock.json"
        || file == "cargo.lock"
        || file == "yarn.lock"
        || file.contains("english_words")
        || file.contains("wordlist")
        || file.contains("dictionary")
        || (low.ends_with(".json") && (low.contains("grafana") || low.contains("dashboards/")))
        || (file.starts_with("raw.") && low.ends_with(".json"))
}

/// Demote noise-sponge hits behind source and documentation hits unless the
/// query explicitly asks for logs/jsonl/wordlists or names that file's stem.
fn demote_noise_sponges(hits: &mut Vec<AnswerHit>, query: &str) {
    if hits.len() <= 1 {
        return;
    }
    let q_low = query.to_ascii_lowercase();
    let wants_logs = q_low.contains(".log")
        || q_low.contains(".jsonl")
        || q_low.contains("jsonl")
        || q_low.contains("ndjson")
        || q_low.contains("wordlist")
        || q_low.contains("english_words")
        || q_low.contains("dissections")
        || q_low.contains("cargo.lock");
    if wants_logs {
        return;
    }
    let is_sponge = |h: &AnswerHit| {
        if h.path.is_empty() || !path_is_noise_sponge(&h.path) {
            return false;
        }
        let fname = h
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&h.path)
            .to_ascii_lowercase();
        let stem = fname.split('.').next().unwrap_or(&fname);
        !(stem.len() >= 4 && q_low.contains(stem))
    };
    if !hits.iter().any(is_sponge) || hits.iter().all(is_sponge) {
        return;
    }
    let (sponges, mut keep): (Vec<AnswerHit>, Vec<AnswerHit>) = hits.drain(..).partition(is_sponge);
    keep.extend(sponges);
    *hits = keep;
}

/// Promote hits whose filename or stem matches an explicit query token
/// (>= 4 chars, case-insensitive) ahead of non-matching hits, keeping relative
/// order inside each group.
fn boost_filename_matches(hits: &mut Vec<AnswerHit>, query: &str) {
    if hits.len() <= 1 {
        return;
    }
    let tokens: Vec<String> = query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .map(|t| t.trim_matches('.').to_ascii_lowercase())
        .filter(|t| t.len() >= 4)
        .collect();
    if tokens.is_empty() {
        return;
    }
    let match_tier = |h: &AnswerHit| -> u8 {
        if h.path.is_empty() {
            return 0;
        }
        let fname = h
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&h.path)
            .to_ascii_lowercase();
        let stem = fname.rsplit_once('.').map_or(fname.as_str(), |(s, _)| s);
        if tokens.iter().any(|t| t == &fname || t == stem) {
            2
        } else if tokens
            .iter()
            .any(|t| t.len() >= 8 && (stem.starts_with(t.as_str()) || stem.contains(t.as_str())))
        {
            1
        } else {
            0
        }
    };
    if hits.iter().all(|h| match_tier(h) == 0) {
        return;
    }
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    let mut rest = Vec::new();
    for h in hits.drain(..) {
        match match_tier(&h) {
            2 => exact.push(h),
            1 => partial.push(h),
            _ => rest.push(h),
        }
    }
    exact.extend(partial);
    exact.extend(rest);
    *hits = exact;
}

/// Render the hits of a search or definition response as a text answer that
/// fits `max_tokens`.
///
/// One hit per file. The first `files` files carry a passage; up to
/// [`TAIL_FILES`] more follow as locators. A hit that scores below half of
/// the best one keeps a quarter of its passage. When the page does not fit,
/// the passages shrink (half, a quarter, then locators alone) before any
/// file is dropped; a final cut holds the budget whatever the input.
pub(crate) fn render(resp: &Value, req: &AnswerRequest) -> String {
    let hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let head = notes(resp, req.format);
    // The rg floor answers for the ranked search when that found nothing
    // and a literal search of the words did (`floor::fuse`'s pages).
    let literal_files = req.literal.is_some_and(|lit| !lit.files.is_empty());
    if hits.is_empty() && !literal_files {
        return token_budget::truncate_to_budget(
            &format!("{head}{}", no_hits(resp, req)),
            req.max_tokens,
        );
    }
    let mut answer: Vec<AnswerHit> = match req.surface {
        Surface::Search => xerj_autoindex::search::answer_hits(hits, &NO_ROOTS),
        Surface::Def => xerj_autoindex::def::answer_hits(hits),
    };
    if req.surface == Surface::Def && matches!(req.format, Format::Compact | Format::LeanePassage) {
        number_attributed_def_hits(&mut answer, hits);
    }
    scope_by_folder(&mut answer, hits, req.roots);
    // A document that is not an autoindexed file has no path to cite: name
    // it by index and id, which is what a follow-up `query_dsl` needs.
    for (shown, hit) in answer.iter_mut().zip(hits) {
        if shown.path.is_empty() {
            let part = |key: &str| hit.get(key).and_then(Value::as_str).unwrap_or("?");
            shown.loc = format!("{}/{}", part("_index"), part("_id"));
        }
    }
    render_files(answer, req, &head).unwrap_or_else(|| {
        // Only the rg floor could have filled an empty ranked page, and none
        // of its files met its rules.
        token_budget::truncate_to_budget(&format!("{head}{}", no_hits(resp, req)), req.max_tokens)
    })
}

/// Files on a text answer's page and the locator tail after them, for
/// [`render`] and [`render_literal`].
fn page_files(files: usize) -> usize {
    let files = files.max(1);
    files + TAIL_FILES.min(files)
}

/// The page of a text answer from its hits (one or more per file, in rank
/// order), under `head`: one hit per file, the rg floor when the request
/// carries its literal leg, then passages that shrink to fit `max_tokens`.
/// `None` when no file is left to show.
fn render_files(answer: Vec<AnswerHit>, req: &AnswerRequest, head: &str) -> Option<String> {
    let files = req.files.max(1);
    let page = page_files(files);
    let mut answer = one_hit_per_file(answer, page);
    if let Some(lit) = req.literal {
        // The rg floor (`floor.rs`): files a literal search of the query's
        // words puts first join the page, and each file shows its best
        // literal line. Files the answer prints under their folder stay so.
        let folders = answer.iter().any(|h| bare_path(h, req.roots) != h.path);
        let bare = |h: &AnswerHit| bare_path(h, req.roots);
        answer = crate::floor::fuse_answer(answer, lit, page, &bare, folders);
    }
    if answer.is_empty() {
        return None;
    }
    if req.surface == Surface::Search {
        boost_filename_matches(&mut answer, req.query);
        demote_noise_sponges(&mut answer, req.query);
    }
    mark_weak_hits(&mut answer);
    let tail = answer.split_off(files.min(answer.len()));
    let layout = req.format.layout();
    let widest = req.full.unwrap_or(match req.format {
        Format::MeatlPassage => xerj_autoindex::search::MEATL_PASSAGE_CHARS,
        _ => DEFAULT_PASSAGE_CHARS,
    });
    let page = |chars: usize| {
        let body = render_answer(
            &answer,
            &AnswerOpts {
                format: layout,
                snippet_chars: chars,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        if layout.is_meatl() {
            // The tail is locator lines whatever the head carries.
            let locators = render_answer(
                &tail,
                &AnswerOpts {
                    format: AnswerFormat::Meatl,
                    snippet_chars: 0,
                    show_score: false,
                    more_hint: None,
                    max_lines: None,
                },
            );
            format!("{head}{body}{locators}")
        } else if layout.is_leane() {
            let locators = render_answer(
                &tail,
                &AnswerOpts {
                    format: AnswerFormat::Leane,
                    snippet_chars: 0,
                    show_score: false,
                    more_hint: None,
                    max_lines: None,
                },
            );
            format!("{head}{body}{locators}")
        } else {
            let cut = body.contains("\n…\n");
            format!("{head}{body}{}", footer(&answer, &tail, cut, req))
        }
    };
    let mut text = page(widest);
    for chars in [widest / 2, widest / 4, 0] {
        if token_budget::count_tokens(&text) <= req.max_tokens {
            break;
        }
        text = page(chars);
    }
    Some(token_budget::truncate_to_budget(&text, req.max_tokens))
}

/// The literal leg's own page (`floor::reply`) as a text answer: what
/// `xerj prefetch` prints when the ranked search missed its time budget,
/// failed or found nothing. Empty when the leg found no file.
pub(crate) fn render_literal(lit: &crate::floor::Literal, req: &AnswerRequest) -> String {
    let hits = crate::floor::reply_answer(lit, page_files(req.files));
    if hits.is_empty() {
        return String::new();
    }
    // The page rules already ran (`floor::reply`): no second fusion.
    let req = AnswerRequest {
        literal: None,
        ..*req
    };
    render_files(hits, &req, "").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn symbol(path: &str, line: u64, kind: &str, code: &str) -> Value {
        json!({
            "_index": "tv-docs", "_id": format!("{path}:{line}"), "_score": 10.0,
            "_source": {"ax_path": path, "path": path, "line": line, "start_line": line,
                        "kind": kind, "code": code, "title": "x",
                        "ax_file": "axf2-b6fcc992f770cf5ec390efb7d6495856-3b68",
                        "ax_locator": format!("code:{line}:x")},
            "fields": {"_passage": [{"field": "code", "ordinal": 0, "text": code}]}
        })
    }

    fn response(hits: Vec<Value>) -> Value {
        json!({"took": 0, "timed_out": false,
               "_shards": {"total": 4, "successful": 4, "skipped": 0, "failed": 0},
               "hits": {"total": {"value": hits.len(), "relation": "eq"}, "hits": hits}})
    }

    fn request(format: Format) -> AnswerRequest<'static> {
        AnswerRequest {
            surface: Surface::Search,
            format,
            files: DEFAULT_FILES,
            full: None,
            max_tokens: token_budget::DEFAULT_MAX_TOKENS,
            pattern: "tv-*",
            query: "LogMergePolicy",
            roots: &NO_ROOTS,
            literal: None,
            ranked: None,
        }
    }

    fn page() -> Value {
        response(vec![
            symbol(
                "src/indexer/log_merge_policy.rs",
                20,
                "struct",
                "pub struct LogMergePolicy",
            ),
            symbol(
                "src/indexer/log_merge_policy.rs",
                131,
                "function",
                "fn default() -> LogMergePolicy",
            ),
            symbol(
                "src/indexer/log_merge_policy.rs",
                214,
                "function",
                "fn test_merge_policy() -> LogMergePolicy",
            ),
            symbol(
                "src/indexer/mod.rs",
                50,
                "type",
                "pub type DefaultMergePolicy = LogMergePolicy;",
            ),
        ])
    }

    #[test]
    fn the_compact_answer_is_text_with_each_file_once() {
        let text = render(&page(), &request(Format::Compact));
        assert_eq!(
            text,
            "─── src/indexer/log_merge_policy.rs:20 [struct] (also :131 :214)\n\
             pub struct LogMergePolicy\n\
             ─── src/indexer/mod.rs:50 [type]\n\
             pub type DefaultMergePolicy = LogMergePolicy;\n\
             2 file(s) from 'tv-*'. Cite path:line.\n"
        );
        // No Elasticsearch envelope, no internal ids.
        for leaked in ["_shards", "_source", "axf2-", "took", "{\""] {
            assert!(!text.contains(leaked), "{leaked} leaked into: {text}");
        }
    }

    #[test]
    fn the_meatl_formats_are_grammar_checked_lines() {
        let locators = render(&page(), &request(Format::Meatl));
        assert_eq!(
            locators,
            "@ok f=src/indexer/log_merge_policy.rs:20 kind=struct more=:131,:214\n\
             @ok f=src/indexer/mod.rs:50 kind=type\n"
        );
        let passages = render(&page(), &request(Format::MeatlPassage));
        assert!(
            passages.starts_with(
                "@ok f=src/indexer/log_merge_policy.rs:20 kind=struct more=:131,:214 \
                 p=\"pub struct LogMergePolicy\"\n"
            ),
            "{passages}"
        );
        for line in locators.lines().chain(passages.lines()) {
            assert_eq!(
                xerj_common::xccode::render::meatl_check(line),
                Ok(()),
                "{line}"
            );
        }
    }

    #[test]
    fn at_most_the_requested_files_come_back() {
        let hits: Vec<Value> = (0..12)
            .map(|i| symbol(&format!("src/f{i}.rs"), 1 + i, "function", "fn f()"))
            .collect();
        let text = render(&response(hits.clone()), &request(Format::Compact));
        assert_eq!(text.matches("─── ").count(), DEFAULT_FILES, "{text}");
        // The next five files follow as locators, on one line.
        assert!(
            text.contains(
                "\nalso: src/f5.rs:6 src/f6.rs:7 src/f7.rs:8 src/f8.rs:9 src/f9.rs:10\n\
                 5 file(s) from 'tv-*'. Cite path:line.\n"
            ),
            "{text}"
        );
        assert!(!text.contains("src/f10.rs"), "{text}");
        let mut three = request(Format::Compact);
        three.files = 3;
        let text = render(&response(hits.clone()), &three);
        assert_eq!(text.matches("─── ").count(), 3, "{text}");
        assert!(
            text.contains("\nalso: src/f3.rs:4 src/f4.rs:5 src/f5.rs:6\n"),
            "{text}"
        );
        // MEATL: the tail is locator lines, the head carries the passage.
        let meatl = render(&response(hits), &request(Format::MeatlPassage));
        assert_eq!(meatl.lines().count(), 10, "{meatl}");
        assert_eq!(meatl.matches(" p=\"").count(), DEFAULT_FILES, "{meatl}");
    }

    #[test]
    fn a_weak_hit_gets_a_quarter_of_the_passage() {
        let long = "let value = compute_something(argument_one, argument_two);\n".repeat(20);
        let mut strong = symbol("src/a.rs", 20, "struct", "pub struct LogMergePolicy");
        strong["_score"] = json!(146.5);
        let mut weak = symbol("src/core/tests.rs", 357, "function", &long);
        weak["_score"] = json!(55.6);
        let text = render(&response(vec![strong, weak]), &request(Format::Compact));
        let block = text.split("─── ").nth(2).unwrap();
        assert!(
            block.len() < DEFAULT_PASSAGE_CHARS / 2,
            "weak passage is cut to a quarter: {block}"
        );
        assert!(text.contains("pub struct LogMergePolicy\n"), "{text}");
    }

    #[test]
    fn a_tight_budget_shrinks_passages_before_it_drops_a_file() {
        let body = "let value = compute_something(argument_one, argument_two);\n".repeat(40);
        let hits: Vec<Value> = (0..5)
            .map(|i| symbol(&format!("src/f{i}.rs"), 10, "function", &body))
            .collect();
        let resp = response(hits);
        let default = render(&resp, &request(Format::Compact));
        assert!(
            token_budget::count_tokens(&default) <= token_budget::DEFAULT_MAX_TOKENS,
            "{}",
            token_budget::count_tokens(&default)
        );
        assert_eq!(default.matches("─── ").count(), 5, "{default}");
        assert!(default.contains("pass `full` for more"), "{default}");
        for budget in [32usize, 64, 100, 200, 400] {
            let mut req = request(Format::Compact);
            req.max_tokens = budget;
            let text = render(&resp, &req);
            assert!(
                token_budget::count_tokens(&text) <= budget,
                "budget {budget}: {} tokens\n{text}",
                token_budget::count_tokens(&text)
            );
        }
        let mut tight = request(Format::Compact);
        tight.max_tokens = 100;
        let text = render(&resp, &tight);
        assert_eq!(
            text.matches("─── ").count(),
            5,
            "locators for every file fit 100 tokens: {text}"
        );
    }

    #[test]
    fn an_empty_page_says_why() {
        let mut resp = response(vec![]);
        resp["zero_hits_reason"] = json!("no_index");
        resp["zero_hits_hint"] = json!("no index under nope-*; prefixes on this node: tv");
        let text = render(&resp, &request(Format::Compact));
        assert_eq!(
            text,
            "no match in tv-* for: LogMergePolicy\n\
             no index under nope-*; prefixes on this node: tv\n"
        );
        let meatl = render(&resp, &request(Format::Meatl));
        assert_eq!(
            meatl,
            "@no q=\"LogMergePolicy\" why=no-index-under-prefix\n\
             @mode no index under nope-*; prefixes on this node: tv\n"
        );
        for line in meatl.lines() {
            assert_eq!(xerj_common::xccode::render::meatl_check(line), Ok(()));
        }
    }

    #[test]
    fn a_stale_index_is_one_line_above_the_hits() {
        let mut resp = page();
        resp["_xerj"] = json!({"hints": [{
            "code": "index_stale",
            "reason": "The index for prefix `tv` was last built at 2026-10-23T23:46:52Z. `src/a.rs` is newer than that index, so a page on disk can be missing from these results. Reindex with: xerj autoindex /repo --prefix tv",
            "path": "src/a.rs", "change": "newer"
        }]});
        let text = render(&resp, &request(Format::Compact));
        assert!(
            text.starts_with(
                "stale index: `src/a.rs` changed after the last index run. \
                 Reindex: xerj autoindex /repo --prefix tv\n─── "
            ),
            "{text}"
        );
        let meatl = render(&resp, &request(Format::Meatl));
        assert!(
            meatl.starts_with(
                "@weak why=index-stale fix=\"xerj autoindex /repo --prefix tv\"\n@ok "
            ),
            "{meatl}"
        );
    }

    #[test]
    fn a_document_with_no_path_is_named_by_index_and_id() {
        let resp = response(vec![json!({
            "_index": "project-docs", "_id": "1", "_score": 1.0,
            "_source": {"title": "retry policy"}
        })]);
        let text = render(&resp, &request(Format::Compact));
        assert_eq!(
            text,
            "─── project-docs/1\nretry policy\n1 result(s) from 'tv-*'. Cite index/id.\n"
        );
    }

    #[test]
    fn format_and_full_are_validated() {
        assert_eq!(opt_format(&json!({}), Format::Compact), Ok(Format::Compact));
        assert_eq!(opt_format(&json!({}), Format::Json), Ok(Format::Json));
        assert_eq!(
            opt_format(&json!({"format": "leant_passage"}), Format::Compact),
            Ok(Format::LeanePassage)
        );
        assert_eq!(
            opt_format(&json!({"format": "leant-passage"}), Format::Compact),
            Ok(Format::LeanePassage)
        );
        assert_eq!(
            opt_format(&json!({"format": "leant+p"}), Format::Compact),
            Ok(Format::LeanePassage)
        );
        assert_eq!(
            opt_format(&json!({"format": "leant"}), Format::Compact),
            Ok(Format::Leane)
        );
        assert_eq!(
            opt_format(&json!({"format": "leane_passage"}), Format::Compact),
            Ok(Format::LeanePassage)
        );
        assert_eq!(
            opt_format(&json!({"format": "leane-passage"}), Format::Compact),
            Ok(Format::LeanePassage)
        );
        assert_eq!(
            opt_format(&json!({"format": "leane+p"}), Format::Compact),
            Ok(Format::LeanePassage)
        );
        assert_eq!(
            opt_format(&json!({"format": "leane"}), Format::Compact),
            Ok(Format::Leane)
        );
        assert_eq!(
            opt_format(&json!({"format": "JSON"}), Format::Compact),
            Ok(Format::Json)
        );
        assert_eq!(
            opt_format(&json!({"format": "meatl_passage"}), Format::Compact),
            Ok(Format::MeatlPassage)
        );
        let err = opt_format(&json!({"format": "yaml"}), Format::Compact).unwrap_err();
        assert!(
            err.contains(
                "leant_passage, leant, leane_passage, leane, compact, meatl, meatl_passage, json"
            ),
            "{err}"
        );
        assert!(opt_format(&json!({"format": 1}), Format::Compact).is_err());

        assert_eq!(opt_json_format(&json!({})), Ok(None));
        assert_eq!(
            opt_json_format(&json!({"format": "leant"})),
            Ok(Some(false))
        );
        assert_eq!(
            opt_json_format(&json!({"format": "LEANT"})),
            Ok(Some(false))
        );
        assert_eq!(
            opt_json_format(&json!({"format": "leane"})),
            Ok(Some(false))
        );
        assert_eq!(opt_json_format(&json!({"format": "json"})), Ok(Some(true)));
        let json_err = opt_json_format(&json!({"format": "yaml"})).unwrap_err();
        assert!(json_err.contains("\"leant\" or \"json\""), "{json_err}");

        assert_eq!(opt_full(&json!({})), Ok(None));
        assert_eq!(opt_full(&json!({"full": 1200})), Ok(Some(1200)));
        assert!(opt_full(&json!({"full": "wide"})).is_err());
        assert!(opt_full(&json!({"full": 1_000_000})).is_err());
    }

    fn literal(
        files: &[(&str, usize, &str)],
        terms: &[&str],
        single: bool,
    ) -> crate::floor::Literal {
        crate::floor::Literal {
            files: files
                .iter()
                .map(|(p, n, t)| crate::floor::LitFile {
                    path: p.to_string(),
                    score: 1.0,
                    coverage: 1.0,
                    window: 1.0,
                    best: vec![(*n, 1.0, t.to_string())],
                    count: 1,
                    terms_held: terms.len(),
                    term_lines: 1,
                    ..Default::default()
                })
                .collect(),
            terms: terms.iter().map(|s| s.to_string()).collect(),
            single,
            ..Default::default()
        }
    }

    /// The rg floor on the text answer: a ranked miss becomes the files a
    /// literal search found, tagged and with their lines; with nothing the
    /// floor's rules keep, it is still a miss.
    #[test]
    fn a_ranked_miss_shows_the_literal_files_or_stays_a_miss() {
        let empty = response(Vec::new());
        let lit = literal(
            &[("big/index.rs", 51292, "const HNSW_EF_FLOOR: usize = 800;")],
            &["HNSW_EF_FLOOR"],
            true,
        );
        let text = render(
            &empty,
            &AnswerRequest {
                literal: Some(&lit),
                query: "HNSW_EF_FLOOR",
                ..request(Format::Compact)
            },
        );
        assert!(
            text.starts_with("─── big/index.rs:51292 [on disk]\n"),
            "{text}"
        );
        assert!(
            text.contains("51292: const HNSW_EF_FLOOR: usize = 800;"),
            "{text}"
        );
        assert!(text.contains("1 file(s) from 'tv-*'"), "{text}");
        // A sentence whose literal file holds too little of it: no slot.
        let mut weak = literal(
            &[("notes.md", 3, "merge")],
            &["merge", "policy", "tier"],
            false,
        );
        weak.files[0].coverage = 0.2;
        weak.files[0].window = 0.2;
        let text = render(
            &empty,
            &AnswerRequest {
                literal: Some(&weak),
                query: "which merge policy picks the tier",
                ..request(Format::Compact)
            },
        );
        assert!(
            text.starts_with("no match in tv-* for: which merge policy"),
            "{text}"
        );
    }

    /// The count line says what ranked the page only when it was not BM25
    /// alone; a lexical node's answer is unchanged.
    #[test]
    fn the_count_line_names_the_hybrid_legs_only_when_they_ran() {
        let plain = render(&page(), &request(Format::Compact));
        assert!(!plain.contains("ranked by"), "{plain}");
        let hybrid = render(
            &page(),
            &AnswerRequest {
                ranked: Some("bm25 + semantic, embedder neural"),
                ..request(Format::Compact)
            },
        );
        assert!(
            hybrid.contains("from 'tv-*' (ranked by bm25 + semantic, embedder neural). Cite"),
            "{hybrid}"
        );
    }

    #[test]
    fn rare_identifier_abstention_clears_unrelated_noise_and_keeps_real_matches() {
        let mut noisy = response(vec![symbol(
            "src/config.rs",
            10,
            "function",
            "pub fn configure_server() {}",
        )]);
        let q = "where is NonExistentWidgetFactory configured";
        apply_rare_identifier_abstention(&mut noisy, q);
        assert_eq!(noisy["not_found"], json!(true));
        assert_eq!(noisy["hits"]["hits"], json!([]));
        let compact = render(
            &noisy,
            &AnswerRequest {
                query: q,
                ..request(Format::Compact)
            },
        );
        assert!(
            compact.contains("no match in tv-* for:")
                && compact.contains("nonexistentwidgetfactory"),
            "{compact}"
        );
        let meatl = render(
            &noisy,
            &AnswerRequest {
                query: q,
                ..request(Format::Meatl)
            },
        );
        assert!(meatl.starts_with("@no "), "{meatl}");
        for line in meatl.lines() {
            assert_eq!(xerj_common::xccode::render::meatl_check(line), Ok(()));
        }

        // When a hit actually mentions the rare identifier, keep it intact.
        let mut real = response(vec![symbol(
            "src/widgets.rs",
            42,
            "struct",
            "pub struct RealWidgetFactory;",
        )]);
        apply_rare_identifier_abstention(&mut real, "where is RealWidgetFactory defined");
        assert!(real.get("not_found").is_none());
        assert_eq!(real["hits"]["hits"].as_array().unwrap().len(), 1);

        // Plain prose queries are never abstained.
        let mut prose = response(vec![symbol("src/a.rs", 1, "function", "fn f() {}")]);
        apply_rare_identifier_abstention(&mut prose, "how does retry policy work");
        assert!(prose.get("not_found").is_none());
        assert_eq!(prose["hits"]["hits"].as_array().unwrap().len(), 1);

        // Zero-hit engine responses with a rare identifier also stamp not_found + hint.
        let mut empty = response(vec![]);
        apply_rare_identifier_abstention(
            &mut empty,
            "where is nonExistentYjsSubtreeRecovery defined",
        );
        assert_eq!(empty["not_found"], json!(true));
        assert!(empty["zero_hits_hint"]
            .as_str()
            .unwrap_or_default()
            .contains("nonexistentyjssubtreerecovery"));
    }

    #[test]
    fn attributed_def_hits_keep_true_earlier_line_numbers() {
        let rust_hit = json!({
            "_index": "ax-docs", "_id": "src/cache.rs:6", "_score": 10.0,
            "_source": {
                "ax_path": "src/cache.rs", "path": "src/cache.rs",
                "line": 6, "start_line": 6, "kind": "struct",
                "name": "ResponseCacheConfig",
                "code": "#[derive(Debug, Clone)]\n#[allow(dead_code)]\npub struct ResponseCacheConfig {\n    pub cap: usize,\n}"
            }
        });
        let py_hit = json!({
            "_index": "ax-docs", "_id": "src/limiter.py:9", "_score": 10.0,
            "_source": {
                "ax_path": "src/limiter.py", "path": "src/limiter.py",
                "line": 9, "start_line": 9, "kind": "function",
                "name": "refill_bucket",
                "code": "@trace_call\ndef refill_bucket(tokens: int, capacity: int) -> int:\n    return tokens"
            }
        });
        let rust_out = render(
            &response(vec![rust_hit]),
            &AnswerRequest {
                surface: Surface::Def,
                query: "ResponseCacheConfig",
                ..request(Format::Compact)
            },
        );
        assert!(
            rust_out.contains("4: #[derive(Debug, Clone)]"),
            "{rust_out}"
        );
        assert!(rust_out.contains("5: #[allow(dead_code)]"), "{rust_out}");
        assert!(
            rust_out.contains("6: pub struct ResponseCacheConfig {"),
            "{rust_out}"
        );
        assert!(!rust_out.contains("6: #[derive"), "{rust_out}");

        let py_out = render(
            &response(vec![py_hit]),
            &AnswerRequest {
                surface: Surface::Def,
                query: "refill_bucket",
                ..request(Format::Compact)
            },
        );
        assert!(py_out.contains("8: @trace_call"), "{py_out}");
        assert!(py_out.contains("9: def refill_bucket("), "{py_out}");
        assert!(!py_out.contains("9: @trace_call"), "{py_out}");
    }

    #[test]
    fn noise_sponges_demote_behind_source_files() {
        let resp = response(vec![
            symbol(
                "docs/research/dissections.json",
                2,
                "json",
                "\"neon-bench-repo hnsw benchmark\"",
            ),
            symbol("examples/english_words.txt", 1, "text", "benchmark\nhnsw"),
            symbol(
                "benches/all.rs",
                3,
                "function",
                "pub fn bench_build_hnsw_graph() {}",
            ),
        ]);
        let out = render(
            &resp,
            &AnswerRequest {
                query: "neon-bench-repo benchmark build hnsw",
                ..request(Format::Compact)
            },
        );
        let pos_bench = out.find("benches/all.rs").unwrap();
        let pos_sponge = out.find("dissections.json").unwrap();
        assert!(pos_bench < pos_sponge, "{out}");
    }

    #[test]
    fn leane_formats_are_grammar_checked_and_factor_directories() {
        let locators = render(&page(), &request(Format::Leane));
        assert!(locators.starts_with("in src/indexer/\n"), "{locators}");
        assert!(
            locators.contains("ok log_merge_policy.rs:20,131,214 : struct\n"),
            "{locators}"
        );
        assert!(locators.contains("ok mod.rs:50 : type\n"), "{locators}");
        assert_eq!(
            xerj_common::xccode::render::leane_check(&locators),
            Ok(()),
            "{locators}"
        );

        let passages = render(&page(), &request(Format::LeanePassage));
        assert!(passages.starts_with("in src/indexer/\n"), "{passages}");
        assert!(
            passages.contains("\n pub struct LogMergePolicy"),
            "{passages}"
        );
        assert!(!passages.contains("\\n"), "{passages}");
        assert_eq!(
            xerj_common::xccode::render::leane_check(&passages),
            Ok(()),
            "{passages}"
        );

        // Stale index + miss lines conform to LeanT wire grammar.
        let miss = response(vec![]);
        let miss_out = render(&miss, &request(Format::LeanePassage));
        assert!(
            miss_out.starts_with("no \"LogMergePolicy\" : zero-hits\n"),
            "{miss_out}"
        );
        assert_eq!(
            xerj_common::xccode::render::leane_check(&miss_out),
            Ok(()),
            "{miss_out}"
        );
    }
}
