//! Path- and prefix-scoped context notes (`xerj autoindex context`, #3802).
//!
//! Lets operators attach plain-text notes to folders or index prefixes so search
//! and MCP results carry the nearest matching note ("inherited down the tree,
//! deepest wins"). Notes are stored as `doc_kind: "context"` documents in
//! `autoindex-catalog`, so no extra config files or query-engine rewrites are
//! needed, and reads are pure prefix lookups at result time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::catalog::{CATALOG_INDEX, CORPUS_SCOPE_FIELD};
use crate::cli::{prefix_rewrite_note, DEFAULT_URL};
use crate::dataset::sanitize_prefix;
use crate::esclient::Es;
use crate::search::display_root;
use crate::staleness::{latest_stamp, root_of_index};

/// `doc_kind` stored in `autoindex-catalog` for context notes.
pub const CONTEXT_DOC_KIND: &str = "context";

/// Hit-level JSON field carrying the winning context note (`EsHit::_context`).
pub const CONTEXT_FIELD: &str = "_context";

const CONTEXT_ID_PREFIX: &str = "ctx:";
const CONTEXT_FETCH_SIZE: usize = 1000;
const RUN_FETCH_SIZE: usize = 500;

/// One persisted folder/prefix context rule from `autoindex-catalog`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRule {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs_path: Option<String>,
    #[serde(default)]
    pub target: String,
    pub note: String,
    #[serde(default)]
    pub updated_at: String,
}

/// Normalise a relative POSIX path fragment (`./notes/2024/` -> `notes/2024`, `.` -> `""`).
pub fn normalize_rel_path(raw: &str) -> String {
    let clean = strip_windows_verbatim(raw.trim()).replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in clean.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Normalise a filesystem path into a forward-slashed, clean canonical string.
pub fn normalize_fs_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    normalize_fs_path_str(&resolved.to_string_lossy())
}

/// Normalise an already-absolute path string cleanly without hitting disk.
pub fn normalize_fs_path_str(raw: &str) -> String {
    let shown = display_root(raw.trim()).replace('\\', "/");
    let mut prefix = String::new();
    let rest = if let Some(after) = shown.strip_prefix("//") {
        prefix.push_str("//");
        after
    } else if shown.as_bytes().get(1) == Some(&b':')
        && shown
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
    {
        let drive = &shown[..2];
        prefix.push_str(drive);
        prefix.push('/');
        shown[2..].trim_start_matches('/')
    } else if shown.starts_with('/') {
        prefix.push('/');
        shown.trim_start_matches('/')
    } else {
        shown.as_str()
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    if stack.is_empty() {
        prefix
    } else {
        format!("{prefix}{}", stack.join("/"))
    }
}

fn strip_windows_verbatim(raw: &str) -> &str {
    raw.strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\"))
        .unwrap_or(raw)
}

fn fs_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Relative POSIX path of `abs` under `root`, checked on path-segment boundaries.
pub fn abs_relative_to(abs: &str, root: &str) -> Option<String> {
    let abs = normalize_fs_path_str(abs);
    let root = normalize_fs_path_str(root);
    if abs.is_empty() || root.is_empty() {
        return None;
    }
    if fs_eq(&abs, &root) {
        return Some(String::new());
    }
    let root_prefix = if root.ends_with('/') {
        root.clone()
    } else {
        format!("{root}/")
    };
    let matches_prefix = if cfg!(windows) {
        abs.len() > root_prefix.len()
            && abs
                .get(..root_prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(&root_prefix))
    } else {
        abs.starts_with(&root_prefix)
    };
    matches_prefix.then(|| abs[root_prefix.len()..].to_string())
}

fn path_depth(rel: &str) -> usize {
    if rel.is_empty() {
        0
    } else {
        rel.split('/').filter(|s| !s.is_empty()).count()
    }
}

fn path_matches(rule_path: &str, hit_path: &str) -> Option<usize> {
    if rule_path.is_empty() {
        return Some(0);
    }
    if hit_path.is_empty() {
        return None;
    }
    if hit_path == rule_path
        || (hit_path.len() > rule_path.len()
            && hit_path.starts_with(rule_path)
            && hit_path.as_bytes().get(rule_path.len()) == Some(&b'/'))
    {
        Some(path_depth(rule_path))
    } else {
        None
    }
}

fn prefix_matches(rule_prefix: &str, hit_index: &str) -> bool {
    hit_index == rule_prefix
        || hit_index
            .strip_prefix(rule_prefix)
            .is_some_and(|rest| rest.starts_with('-'))
}

fn looks_like_abs_fs_path(raw: &str) -> bool {
    let p = raw.trim();
    p.starts_with('/')
        || p.starts_with(r"\\")
        || (p.as_bytes().get(1) == Some(&b':')
            && p.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
}

fn looks_like_explicit_path(raw: &str) -> bool {
    let p = raw.trim();
    p == "."
        || p == ".."
        || p.starts_with("./")
        || p.starts_with("../")
        || p.starts_with(".\\")
        || p.starts_with("..\\")
        || p.contains('/')
        || p.contains('\\')
        || looks_like_abs_fs_path(p)
}

/// Extract normalized path candidates from a hit `_source` (`ax_path` first, then fallbacks).
fn extract_hit_paths(source: Option<&Value>) -> (Vec<String>, Option<String>) {
    let Some(src) = source.and_then(Value::as_object) else {
        return (Vec::new(), None);
    };
    let mut rels = Vec::new();
    let mut raw_abs = None;
    for key in ["ax_path", "path", "filepath", "file", "ax_file"] {
        if let Some(raw) = src.get(key).and_then(Value::as_str).map(str::trim) {
            if !raw.is_empty() && raw != "?" {
                if raw_abs.is_none() && looks_like_abs_fs_path(raw) {
                    raw_abs = Some(normalize_fs_path_str(raw));
                }
                let norm = normalize_rel_path(raw);
                if !norm.is_empty() && !rels.contains(&norm) {
                    rels.push(norm);
                }
            }
        }
    }
    if rels.is_empty() {
        if let Some(arr) = src.get("ax_paths").and_then(Value::as_array) {
            for item in arr {
                if let Some(raw) = item.as_str().map(str::trim) {
                    if !raw.is_empty() && raw != "?" {
                        if raw_abs.is_none() && looks_like_abs_fs_path(raw) {
                            raw_abs = Some(normalize_fs_path_str(raw));
                        }
                        let norm = normalize_rel_path(raw);
                        if !norm.is_empty() && !rels.contains(&norm) {
                            rels.push(norm);
                        }
                    }
                }
            }
        }
    }
    (rels, raw_abs)
}

/// Build a `ContextRule` from a catalog hit `_source` and `_id`.
pub fn rule_from_catalog_doc(id: &str, source: &Value) -> Option<ContextRule> {
    if source.get("doc_kind").and_then(Value::as_str) != Some(CONTEXT_DOC_KIND) {
        return None;
    }
    let note = source
        .get("note")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let prefix = source
        .get("prefix")
        .or_else(|| source.get(CORPUS_SCOPE_FIELD))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let path = source
        .get("path")
        .and_then(Value::as_str)
        .map(normalize_rel_path)
        .unwrap_or_default();
    let abs_path = source
        .get("abs_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_fs_path_str);
    let target = source
        .get("target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format_target(prefix.as_deref(), &path, abs_path.as_deref()));
    let updated_at = source
        .get("updated_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(ContextRule {
        id: id.to_string(),
        prefix,
        path,
        abs_path,
        target,
        note,
        updated_at,
    })
}

/// Collect prefix -> latest root path from raw `doc_kind: "run"` catalog documents.
pub fn roots_from_runs(runs: &[Value]) -> BTreeMap<String, String> {
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for run in runs {
        if run.get("doc_kind").and_then(Value::as_str) != Some("run") {
            continue;
        }
        if let Some(p) = run
            .get("prefix")
            .or_else(|| run.get(CORPUS_SCOPE_FIELD))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            names.insert(p);
        }
    }
    names
        .into_iter()
        .filter_map(|p| {
            latest_stamp(runs, p).map(|s| (p.to_string(), normalize_fs_path_str(&s.root)))
        })
        .collect()
}

/// Resolves the deepest matching context note for search hits.
#[derive(Clone, Debug, Default)]
pub struct ContextResolver {
    rules: Vec<ContextRule>,
    roots: BTreeMap<String, String>,
}

impl ContextResolver {
    pub fn new(rules: Vec<ContextRule>, roots: BTreeMap<String, String>) -> Self {
        let roots = roots
            .into_iter()
            .map(|(k, v)| (k, normalize_fs_path_str(&v)))
            .collect();
        Self { rules, roots }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn needs_roots(&self) -> bool {
        self.rules.iter().any(|r| r.abs_path.is_some())
    }

    /// Return the nearest (deepest matching) note for a single search hit.
    pub fn resolve(&self, hit_index: &str, hit_source: Option<&Value>) -> Option<&str> {
        if self.rules.is_empty() {
            return None;
        }
        let (rel_candidates, raw_abs) = extract_hit_paths(hit_source);
        let index_root = root_of_index(&self.roots, hit_index);

        type MatchKey<'a> = (usize, u8, u8, usize, &'a str, &'a str);
        let mut best: Option<(MatchKey<'_>, &str)> = None;
        for rule in &self.rules {
            let (prefix_scoped, prefix_len) = match rule.prefix.as_deref() {
                Some(rp) => {
                    if !prefix_matches(rp, hit_index) {
                        continue;
                    }
                    (1u8, rp.len())
                }
                None => (0u8, 0usize),
            };

            let matched =
                self.match_rule_path(rule, index_root, &rel_candidates, raw_abs.as_deref());
            let Some((depth, root_scoped)) = matched else {
                continue;
            };
            let key = (
                depth,
                prefix_scoped,
                root_scoped,
                prefix_len,
                rule.updated_at.as_str(),
                rule.id.as_str(),
            );
            let replace = match &best {
                None => true,
                Some((prev_key, _)) => key > *prev_key,
            };
            if replace {
                best = Some((key, rule.note.as_str()));
            }
        }
        best.map(|(_, note)| note)
    }

    fn match_rule_path(
        &self,
        rule: &ContextRule,
        index_root: Option<&str>,
        rel_candidates: &[String],
        raw_abs: Option<&str>,
    ) -> Option<(usize, u8)> {
        if let Some(abs) = rule.abs_path.as_deref() {
            if let Some(hit_abs) = raw_abs {
                if let Some(rel) = abs_relative_to(hit_abs, abs) {
                    let _ = rel;
                    return Some((path_depth(abs), 1));
                }
            }
            if let Some(root) = index_root {
                let rel_under_root = abs_relative_to(abs, root)?;
                return best_path_match(&rel_under_root, rel_candidates).map(|d| (d, 1));
            }
            // No catalog run root is recorded for this index. Avoid leaking a
            // filesystem path bound to another cataloged root into an unrelated
            // uncataloged index unless the rule explicitly targets this prefix.
            let owned_by_other_root = rule.prefix.is_none()
                && self
                    .roots
                    .values()
                    .any(|other_root| abs_relative_to(abs, other_root).is_some());
            if owned_by_other_root {
                return None;
            }
            return best_path_match(&rule.path, rel_candidates).map(|d| (d, 0));
        }

        best_path_match(&rule.path, rel_candidates).map(|d| (d, 0))
    }
}

fn best_path_match(rule_path: &str, rel_candidates: &[String]) -> Option<usize> {
    if rule_path.is_empty() {
        return Some(0);
    }
    rel_candidates
        .iter()
        .filter_map(|hp| path_matches(rule_path, hp))
        .max()
}

fn format_target(prefix: Option<&str>, path: &str, abs_path: Option<&str>) -> String {
    match (prefix, path.is_empty(), abs_path) {
        (Some(p), true, _) => format!("--prefix {p}"),
        (Some(p), false, _) => format!("{p}:{path}"),
        (None, false, Some(abs)) => abs.to_string(),
        (None, true, Some(abs)) => abs.to_string(),
        (None, false, None) => path.to_string(),
        (None, true, None) => ".".to_string(),
    }
}

fn context_doc_id(prefix: Option<&str>, path: &str, abs_path: Option<&str>) -> String {
    let mut h = Sha256::new();
    h.update(prefix.unwrap_or("").as_bytes());
    h.update([0]);
    h.update(path.as_bytes());
    h.update([0]);
    h.update(abs_path.unwrap_or("").as_bytes());
    let hex: String = h
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{CONTEXT_ID_PREFIX}{hex}")
}

// ─────────────────────────────── CLI parsing ────────────────────────────────

/// Action under `xerj autoindex context`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextAction {
    Add {
        target: Option<String>,
        note: String,
    },
    List,
    Rm {
        target: Option<String>,
    },
    Help,
}

#[derive(Debug, Clone)]
pub struct ContextCfg {
    pub url: String,
    pub api_key: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub prefix: Option<String>,
    pub json: bool,
    pub xerj_url_note: Option<String>,
    pub action: ContextAction,
}

pub fn help_text() -> String {
    "xerj autoindex context — attach plain-text notes to folders or index prefixes (#3802)\n\
     \n\
     USAGE:\n\
     \x20   xerj autoindex context add <PATH|PREFIX> \"<NOTE>\" [OPTIONS]\n\
     \x20   xerj autoindex context add --prefix <P> \"<NOTE>\" [OPTIONS]\n\
     \x20   xerj autoindex context list [--prefix <P>] [--json] [OPTIONS]\n\
     \x20   xerj autoindex context rm <PATH|PREFIX|ID> [--prefix <P>] [OPTIONS]\n\
     \n\
     OPTIONS:\n\
     \x20   --prefix <P>      scope note/filter/removal to index prefix <P>\n\
     \x20   --url <U>         XERJ endpoint (default http://localhost:9200). XERJ_URL is ignored.\n\
     \x20   --api-key <K>     Authorization header (or env XERJ_API_KEY)\n\
     \x20   --ca-cert <FILE>  trust only this PEM certificate (or env XERJ_CA_CERT)\n\
     \x20   --json            machine-readable JSON output\n\
     \n\
     HOW IT WORKS:\n\
     \x20   Notes are stored in `autoindex-catalog` (`doc_kind: context`). Search and MCP\n\
     \x20   results under that path return the deepest matching note in `_context`.\n"
        .to_string()
}

/// True when argv invokes the `xerj autoindex context ...` subcommand.
pub fn is_context_command(args: &[String]) -> bool {
    let mut it = args.iter().peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--url"
            | "--api-key"
            | "--ca-cert"
            | "--workers"
            | "--pdf-workers"
            | "--pdf-timeout-secs"
            | "--bulk-mb"
            | "--bulk-timeout-secs"
            | "--snapshot-max-gb"
            | "--in-flight"
            | "--prefix"
            | "--state-dir"
            | "--endpoint-url"
            | "--stub"
            | "--exclude"
            | "--max-file-gb"
            | "--max-file-mb"
            | "--max-file-bytes"
            | "--sample"
            | "--code-analyzer"
            | "--brain"
            | "--debounce-ms"
            | "--max-minutes"
            | "--max-index-size"
            | "--plan"
            | "--approve"
            | "--html"
            | "--md"
            | "--dataset"
            | "--offset"
            | "--limit"
            | "--root"
            | "--worktree"
            | "--progress"
            | "--progress-interval-secs"
            | "--poll-interval-secs"
            | "--max-cycles"
            | "--region"
            | "--max-object-mb"
            | "--max-monthly-ops"
            | "--max-monthly-gets"
            | "--page-size"
            | "--events-out"
            | "--status-file"
            | "--label"
            | "--facts" => {
                let _ = it.next();
            }
            s if s.starts_with('-') => {}
            first => return first == "context",
        }
    }
    false
}

/// Parse `xerj autoindex ... context <action> ...`.
pub fn parse_args(args: &[String]) -> Result<ContextCfg, String> {
    let mut url = DEFAULT_URL.to_string();
    let mut url_explicit = false;
    let mut api_key = std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty());
    let mut ca_cert: Option<PathBuf> = None;
    let mut prefix: Option<String> = None;
    let mut json = false;
    let mut sub_seen = false;
    let mut action_name: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();

    let mut it = args.iter().cloned();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(ContextCfg {
                    url,
                    api_key,
                    ca_cert,
                    prefix,
                    json,
                    xerj_url_note: None,
                    action: ContextAction::Help,
                });
            }
            "--url" => {
                url = it.next().ok_or("--url needs a value")?;
                url_explicit = true;
            }
            "--api-key" => api_key = Some(it.next().ok_or("--api-key needs a value")?),
            "--ca-cert" => {
                ca_cert = Some(PathBuf::from(it.next().ok_or("--ca-cert needs a value")?))
            }
            "--prefix" => {
                let raw = it.next().ok_or("--prefix needs a value")?;
                let clean = sanitize_prefix(&raw);
                if clean.is_empty() {
                    return Err("--prefix must contain at least one [a-z0-9] character".into());
                }
                if let Some(err) = crate::dataset::index_prefix_error(&clean) {
                    return Err(err);
                }
                if let Some(note) = prefix_rewrite_note(&raw, &clean) {
                    eprintln!("autoindex: {note}");
                }
                prefix = Some(clean);
            }
            "--json" => json = true,
            xerj_common::feedback::DISABLE_FLAG => {}
            other if !sub_seen && other == "context" => sub_seen = true,
            other if sub_seen && action_name.is_none() && !other.starts_with('-') => {
                action_name = Some(other.to_string());
            }
            other if action_name.as_deref() == Some("add") => {
                positionals.push(other.to_string());
            }
            other if !other.starts_with('-') => positionals.push(other.to_string()),
            other => {
                return Err(format!("unknown argument for `autoindex context`: {other}"));
            }
        }
    }

    let ca_cert = crate::cli::resolve_ca_cert(ca_cert, std::env::var("XERJ_CA_CERT").ok());
    let url = url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err("--url cannot be empty".into());
    }
    let xerj_url_note = crate::cli::xerj_url_ignored_note(
        "autoindex",
        std::env::var("XERJ_URL").ok().as_deref(),
        url_explicit,
    );

    let action = match action_name.as_deref() {
        None => {
            return Err("`autoindex context` needs an action: `add`, `list`, or `rm`".to_string());
        }
        Some("add") => {
            let (target, raw_note) = match positionals.len() {
                2 => (Some(positionals[0].clone()), positionals[1].clone()),
                1 if prefix.is_some() => (None, positionals[0].clone()),
                1 => {
                    return Err(
                        "`autoindex context add` needs `<target> <note>` (or `--prefix <P> <note>`)"
                            .to_string(),
                    );
                }
                0 => {
                    return Err(
                        "`autoindex context add` needs `<target> <note>` (or `--prefix <P> <note>`)"
                            .to_string(),
                    );
                }
                _ => {
                    return Err(
                        "`autoindex context add` takes `<target> <note>`, got extra arguments"
                            .to_string(),
                    );
                }
            };
            let note = raw_note.trim().to_string();
            if note.is_empty() {
                return Err("`autoindex context add`: note cannot be empty".to_string());
            }
            ContextAction::Add { target, note }
        }
        Some("list") => {
            if !positionals.is_empty() {
                return Err(format!(
                    "`autoindex context list` takes no positional arguments, got `{}`",
                    positionals[0]
                ));
            }
            ContextAction::List
        }
        Some("rm") | Some("remove") => {
            let target = match positionals.len() {
                1 => Some(positionals[0].clone()),
                0 if prefix.is_some() => None,
                0 => {
                    return Err(
                        "`autoindex context rm` needs `<path|prefix|id>` (or `--prefix <P>`)"
                            .to_string(),
                    );
                }
                _ => {
                    return Err(
                        "`autoindex context rm` takes one target, got extra arguments".to_string(),
                    );
                }
            };
            ContextAction::Rm { target }
        }
        Some(other) => {
            return Err(format!(
                "unknown `autoindex context` action `{other}`; expected `add`, `list`, or `rm`"
            ));
        }
    };

    Ok(ContextCfg {
        url,
        api_key,
        ca_cert,
        prefix,
        json,
        xerj_url_note,
        action,
    })
}

// ─────────────────────────────── Node I/O ───────────────────────────────────

/// Run `xerj autoindex context ...` against the configured XERJ node.
pub fn run(mut cfg: ContextCfg) -> Result<i32> {
    if matches!(cfg.action, ContextAction::Help) {
        print!("{}", help_text());
        return Ok(0);
    }
    if let Some(note) = &cfg.xerj_url_note {
        eprintln!("autoindex: {note}");
    }
    xerj_common::localnode::ensure_for_cli("autoindex context", &cfg.url);
    if cfg.api_key.is_none() && xerj_common::localauth::url_is_loopback(&cfg.url) {
        if let Some(found) =
            xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&cfg.url)
        {
            eprintln!(
                "autoindex: no --api-key/XERJ_API_KEY given; using the admin key at {} ({})",
                found.path.display(),
                found.provenance()
            );
            if let Some(warning) = found.foreign_warning("--api-key or XERJ_API_KEY") {
                eprintln!("autoindex: warning: {warning}");
            }
            cfg.api_key = Some(found.key);
        }
    }

    let es = Es::with_ca_cert(&cfg.url, cfg.api_key.clone(), cfg.ca_cert.clone())?;
    if let Err(e) = es.ping() {
        anyhow::bail!("{}", crate::node_ping_failure(&cfg.url, &e));
    }

    match &cfg.action {
        ContextAction::Help => unreachable!(),
        ContextAction::Add { target, note } => {
            let rule = add_context(&es, target.as_deref(), cfg.prefix.as_deref(), note)?;
            if cfg.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rule).unwrap_or_default()
                );
            } else {
                println!(
                    "context saved ({}): {} -> {}",
                    rule.id, rule.target, rule.note
                );
            }
            Ok(0)
        }
        ContextAction::List => {
            let rules = list_contexts(&es, cfg.prefix.as_deref())?;
            if cfg.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rules).unwrap_or_default()
                );
            } else if rules.is_empty() {
                if let Some(p) = &cfg.prefix {
                    println!("no context notes for prefix {p} (catalog {CATALOG_INDEX})");
                } else {
                    println!(
                        "no context notes stored (add one with: xerj autoindex context add ./notes \"<note>\")"
                    );
                }
            } else {
                for r in &rules {
                    println!("{}  [{}]  {}", r.target, r.id, r.note);
                }
            }
            Ok(0)
        }
        ContextAction::Rm { target } => {
            let removed = remove_context(&es, target.as_deref(), cfg.prefix.as_deref())?;
            if removed.is_empty() {
                eprintln!(
                    "xerj autoindex context rm: no context note matches {}{}",
                    target
                        .as_deref()
                        .map(|t| format!("{t:?}"))
                        .unwrap_or_else(|| "root".to_string()),
                    cfg.prefix
                        .as_deref()
                        .map(|p| format!(" under prefix {p}"))
                        .unwrap_or_default()
                );
                return Ok(1);
            }
            if cfg.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&removed).unwrap_or_default()
                );
            } else {
                for r in &removed {
                    println!("removed context {} ({})", r.id, r.target);
                }
            }
            Ok(0)
        }
    }
}

fn fetch_catalog_docs(es: &Es, doc_kind: &str, size: usize) -> Result<Vec<(String, Value)>> {
    let body = json!({
        "query": { "term": { "doc_kind": doc_kind } },
        "size": size,
        "_source": true,
    });
    let Some(res) = es.search_present(CATALOG_INDEX, &body)? else {
        return Ok(Vec::new());
    };
    let hits = res
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let Some(id) = hit.get("_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(src) = hit.get("_source").cloned() else {
            continue;
        };
        out.push((id.to_string(), src));
    }
    Ok(out)
}

fn fetch_roots_and_indices(es: &Es) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let runs: Vec<Value> = fetch_catalog_docs(es, "run", RUN_FETCH_SIZE)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, src)| src)
        .collect();
    let roots = roots_from_runs(&runs);
    let indices: BTreeSet<String> = es
        .cat_indices()
        .unwrap_or_default()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    (roots, indices)
}

fn resolve_add_target(
    raw_target: Option<&str>,
    explicit_prefix: Option<&str>,
    roots: &BTreeMap<String, String>,
    indices: &BTreeSet<String>,
) -> (Option<String>, String, Option<String>, String) {
    let Some(raw) = raw_target.map(str::trim).filter(|s| !s.is_empty()) else {
        let p = explicit_prefix.map(str::to_string);
        let disp = format_target(p.as_deref(), "", None);
        return (p, String::new(), None, disp);
    };

    if let Some(p) = explicit_prefix {
        let path_obj = Path::new(raw);
        let exists = path_obj.exists();
        let abs = (exists || path_obj.is_absolute()).then(|| normalize_fs_path(path_obj));
        let rel = if let (Some(abs_str), Some(root)) = (abs.as_deref(), roots.get(p)) {
            abs_relative_to(abs_str, root).unwrap_or_else(|| normalize_rel_path(raw))
        } else {
            normalize_rel_path(raw)
        };
        let target = format_target(Some(p), &rel, abs.as_deref());
        return (Some(p.to_string()), rel, abs, target);
    }

    let path_obj = Path::new(raw);
    let exists = path_obj.exists();
    if exists || looks_like_explicit_path(raw) {
        let abs = (exists || path_obj.is_absolute()).then(|| normalize_fs_path(path_obj));
        if let Some(abs_str) = abs.as_deref() {
            if let Some((best_prefix, best_rel)) = find_matching_root(abs_str, roots) {
                let target = format_target(Some(&best_prefix), &best_rel, Some(abs_str));
                return (
                    Some(best_prefix),
                    best_rel,
                    Some(abs_str.to_string()),
                    target,
                );
            }
        }
        let rel = if path_obj.is_absolute() {
            String::new()
        } else {
            normalize_rel_path(raw)
        };
        let target = if let Some(abs_str) = abs.as_deref() {
            abs_str.to_string()
        } else {
            raw.to_string()
        };
        return (None, rel, abs, target);
    }

    // Bare single token that does not exist on disk: check if it names a prefix or index on the node.
    let clean_prefix = sanitize_prefix(raw);
    let matches_known_prefix = !clean_prefix.is_empty()
        && (roots.contains_key(&clean_prefix)
            || indices.iter().any(|idx| prefix_matches(&clean_prefix, idx)));
    if indices.contains(raw) {
        return (Some(raw.to_string()), String::new(), None, raw.to_string());
    }
    if matches_known_prefix {
        return (Some(clean_prefix), String::new(), None, raw.to_string());
    }

    let rel = normalize_rel_path(raw);
    (None, rel, None, raw.to_string())
}

fn find_matching_root(
    abs_path: &str,
    roots: &BTreeMap<String, String>,
) -> Option<(String, String)> {
    roots
        .iter()
        .filter_map(|(prefix, root)| {
            abs_relative_to(abs_path, root).map(|rel| (root.len(), prefix.clone(), rel))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, prefix, rel)| (prefix, rel))
}

/// Upsert one context rule into `autoindex-catalog` and refresh the catalog index.
pub fn add_context(
    es: &Es,
    target: Option<&str>,
    explicit_prefix: Option<&str>,
    note: &str,
) -> Result<ContextRule> {
    let note = note.trim();
    anyhow::ensure!(!note.is_empty(), "context note cannot be empty");

    crate::ensure_catalog_index_ready(es)?;
    let (roots, indices) = fetch_roots_and_indices(es);
    let (prefix, path, abs_path, display_target) =
        resolve_add_target(target, explicit_prefix, &roots, &indices);
    let id = context_doc_id(prefix.as_deref(), &path, abs_path.as_deref());
    let updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    // Clean up any pre-index rule pointing at the identical abs_path so updates never shadow.
    let existing = list_contexts(es, None)?;
    let mut stale_ids: Vec<String> = Vec::new();
    if let Some(abs) = abs_path.as_deref() {
        for r in &existing {
            if r.id != id
                && r.abs_path.as_deref().is_some_and(|old| fs_eq(old, abs))
                && (r.prefix == prefix || r.prefix.is_none())
            {
                stale_ids.push(r.id.clone());
            }
        }
    }

    let mut doc = json!({
        "doc_kind": CONTEXT_DOC_KIND,
        "path": path,
        "target": display_target,
        "note": note,
        "updated_at": updated_at,
    });
    if let Some(p) = prefix.as_deref() {
        doc["prefix"] = json!(p);
        doc[CORPUS_SCOPE_FIELD] = json!(p);
    }
    if let Some(abs) = abs_path.as_deref() {
        doc["abs_path"] = json!(abs);
    }

    let mut bulk = Vec::new();
    for old_id in &stale_ids {
        let del = json!({ "delete": { "_index": CATALOG_INDEX, "_id": old_id } });
        bulk.extend_from_slice(serde_json::to_string(&del)?.as_bytes());
        bulk.push(b'\n');
    }
    let action = json!({ "index": { "_index": CATALOG_INDEX, "_id": &id } });
    bulk.extend_from_slice(serde_json::to_string(&action)?.as_bytes());
    bulk.push(b'\n');
    bulk.extend_from_slice(serde_json::to_string(&doc)?.as_bytes());
    bulk.push(b'\n');

    let outcome = es
        .bulk(bulk)
        .context("write context rule to autoindex-catalog")?;
    ensure_bulk_ok(&outcome, "write")?;
    es.refresh_once(CATALOG_INDEX)?;

    Ok(ContextRule {
        id,
        prefix,
        path,
        abs_path,
        target: display_target,
        note: note.to_string(),
        updated_at,
    })
}

/// List context notes stored in `autoindex-catalog`, optionally filtered by prefix.
pub fn list_contexts(es: &Es, prefix: Option<&str>) -> Result<Vec<ContextRule>> {
    let docs = fetch_catalog_docs(es, CONTEXT_DOC_KIND, CONTEXT_FETCH_SIZE)?;
    let (roots, _) = if prefix.is_some() {
        fetch_roots_and_indices(es)
    } else {
        (BTreeMap::new(), BTreeSet::new())
    };
    let mut rules: Vec<ContextRule> = docs
        .into_iter()
        .filter_map(|(id, src)| rule_from_catalog_doc(&id, &src))
        .filter(|r| match prefix {
            None => true,
            Some(p) => {
                r.prefix.as_deref() == Some(p)
                    || (r.prefix.is_none()
                        && r.abs_path.as_deref().is_some_and(|abs| {
                            roots
                                .get(p)
                                .is_some_and(|root| abs_relative_to(abs, root).is_some())
                        }))
            }
        })
        .collect();
    rules.sort_by(|a, b| {
        a.prefix
            .cmp(&b.prefix)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.target.cmp(&b.target))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(rules)
}

/// Remove context note(s) matching `target` (or the prefix root when `target`
/// is `None` and `explicit_prefix` is `Some`).
pub fn remove_context(
    es: &Es,
    target: Option<&str>,
    explicit_prefix: Option<&str>,
) -> Result<Vec<ContextRule>> {
    let all = list_contexts(es, None)?;
    if all.is_empty() {
        return Ok(Vec::new());
    }
    let raw = target.map(str::trim).filter(|s| !s.is_empty());
    let (roots, indices) = fetch_roots_and_indices(es);
    let effective_target = raw.filter(|t| explicit_prefix.is_none_or(|p| *t != p));
    let (res_prefix, res_path, res_abs, _) =
        resolve_add_target(effective_target, explicit_prefix, &roots, &indices);
    let expected_id = context_doc_id(res_prefix.as_deref(), &res_path, res_abs.as_deref());
    let norm_rel = raw.map(normalize_rel_path).unwrap_or_default();
    let norm_fs = raw
        .filter(|r| Path::new(r).is_absolute())
        .map(normalize_fs_path_str);
    let clean_prefix = raw.map(sanitize_prefix).unwrap_or_default();

    let matches: Vec<ContextRule> = all
        .into_iter()
        .filter(|r| {
            if let Some(p) = explicit_prefix {
                let prefix_ok = r.prefix.as_deref() == Some(p)
                    || (r.prefix.is_none()
                        && r.abs_path.as_deref().is_some_and(|abs| {
                            roots
                                .get(p)
                                .is_some_and(|root| abs_relative_to(abs, root).is_some())
                        }));
                if !prefix_ok {
                    return false;
                }
            }
            if r.id == expected_id {
                return true;
            }
            if let Some(raw_str) = raw {
                if r.id == raw_str || r.target == raw_str {
                    return true;
                }
            }
            if let (Some(a), Some(b)) = (res_abs.as_deref(), r.abs_path.as_deref()) {
                if fs_eq(a, b) {
                    return true;
                }
            }
            if let (Some(a), Some(b)) = (norm_fs.as_deref(), r.abs_path.as_deref()) {
                if fs_eq(a, b) {
                    return true;
                }
            }
            if r.prefix == res_prefix && r.path == res_path && res_abs.is_none() {
                return true;
            }
            if explicit_prefix.is_none()
                && !norm_rel.is_empty()
                && r.path == norm_rel
                && r.prefix.is_none()
            {
                return true;
            }
            if let Some(raw_str) = raw {
                if explicit_prefix.is_none()
                    && !looks_like_explicit_path(raw_str)
                    && r.path.is_empty()
                    && (r.prefix.as_deref() == Some(raw_str)
                        || (!clean_prefix.is_empty()
                            && r.prefix.as_deref() == Some(clean_prefix.as_str())))
                {
                    return true;
                }
            }
            false
        })
        .collect();

    if matches.is_empty() {
        return Ok(Vec::new());
    }

    let mut bulk = Vec::new();
    for r in &matches {
        let action = json!({ "delete": { "_index": CATALOG_INDEX, "_id": &r.id } });
        bulk.extend_from_slice(serde_json::to_string(&action)?.as_bytes());
        bulk.push(b'\n');
    }
    let outcome = es
        .bulk(bulk)
        .context("delete context rule from autoindex-catalog")?;
    ensure_bulk_ok(&outcome, "delete")?;
    es.refresh_once(CATALOG_INDEX)?;
    Ok(matches)
}

fn ensure_bulk_ok(outcome: &crate::esclient::BulkOutcome, op: &str) -> Result<()> {
    let total = outcome.item_errors + outcome.server_errors;
    if total == 0 {
        return Ok(());
    }
    let detail = outcome
        .first_error
        .as_deref()
        .or(outcome.first_server_error.as_deref())
        .unwrap_or("unknown error");
    anyhow::bail!("autoindex-catalog bulk {op} reported {total} error(s): {detail}");
}

/// Canonical folder name helper for relative path resolution when constructing tests/docs.
#[allow(dead_code)]
fn clean_relative_components(path: &Path) -> String {
    let mut out = Vec::new();
    for comp in path.components() {
        if let Component::Normal(s) = comp {
            out.push(s.to_string_lossy().into_owned());
        }
    }
    out.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(
        id: &str,
        prefix: Option<&str>,
        path: &str,
        abs_path: Option<&str>,
        note: &str,
    ) -> ContextRule {
        ContextRule {
            id: id.into(),
            prefix: prefix.map(str::to_string),
            path: normalize_rel_path(path),
            abs_path: abs_path.map(normalize_fs_path_str),
            target: path.into(),
            note: note.into(),
            updated_at: "2026-12-04T12:00:00Z".into(),
        }
    }

    #[test]
    fn deepest_matching_folder_wins_down_the_tree() {
        let resolver = ContextResolver::new(
            vec![
                rule("c1", Some("vault"), "", None, "Vault root"),
                rule(
                    "c2",
                    Some("vault"),
                    "./notes",
                    None,
                    "Personal notes, not client work",
                ),
                rule(
                    "c3",
                    Some("vault"),
                    "notes/2024",
                    None,
                    "2024 personal journal",
                ),
            ],
            BTreeMap::new(),
        );

        assert_eq!(
            resolver.resolve("vault-docs", Some(&json!({"ax_path": "notes/2024/jan.md"}))),
            Some("2024 personal journal")
        );
        assert_eq!(
            resolver.resolve("vault-docs", Some(&json!({"ax_path": "notes/2023/dec.md"}))),
            Some("Personal notes, not client work")
        );
        assert_eq!(
            resolver.resolve("vault-docs", Some(&json!({"ax_path": "client/spec.md"}))),
            Some("Vault root")
        );
        assert_eq!(
            resolver.resolve(
                "vault-docs",
                Some(&json!({"ax_path": "notes-archive/old.md"}))
            ),
            Some("Vault root")
        );
        assert_eq!(
            resolver.resolve("other-docs", Some(&json!({"ax_path": "notes/2024/jan.md"}))),
            None
        );
    }

    #[test]
    fn path_segment_boundary_prevents_prefix_bleed() {
        let resolver = ContextResolver::new(
            vec![rule("c1", None, "notes", None, "Personal notes")],
            BTreeMap::new(),
        );
        assert_eq!(
            resolver.resolve("ax-docs", Some(&json!({"ax_path": "notes/todo.md"}))),
            Some("Personal notes")
        );
        assert_eq!(
            resolver.resolve("ax-docs", Some(&json!({"ax_path": "notes"}))),
            Some("Personal notes")
        );
        assert_eq!(
            resolver.resolve("ax-docs", Some(&json!({"ax_path": "notes-old/todo.md"}))),
            None
        );
    }

    #[test]
    fn abs_path_resolves_against_catalog_run_roots_and_isolates_siblings() {
        let mut roots = BTreeMap::new();
        roots.insert("vault".into(), "/data/personal".into());
        roots.insert("work".into(), "/data/work".into());

        let resolver = ContextResolver::new(
            vec![
                rule(
                    "c1",
                    None,
                    "notes",
                    Some("/data/personal/notes"),
                    "Personal notes",
                ),
                rule("c2", Some("work"), "", None, "Client work"),
            ],
            roots,
        );

        assert_eq!(
            resolver.resolve("vault-docs", Some(&json!({"ax_path": "notes/idea.md"}))),
            Some("Personal notes")
        );
        assert_eq!(
            resolver.resolve("work-docs", Some(&json!({"ax_path": "notes/client.md"}))),
            Some("Client work")
        );
    }

    #[test]
    fn windows_backslashes_and_verbatim_roots_normalize_cleanly() {
        let mut roots = BTreeMap::new();
        roots.insert("ax".into(), r"\\?\C:\Users\Alice\Vault".into());
        let resolver = ContextResolver::new(
            vec![rule(
                "c1",
                Some("ax"),
                r"notes\2024",
                Some(r"\\?\C:\Users\Alice\Vault\notes\2024"),
                "2024 notes",
            )],
            roots,
        );
        assert_eq!(
            resolver.resolve("ax-docs", Some(&json!({"ax_path": r".\notes\2024\log.md"}))),
            Some("2024 notes")
        );
    }

    #[test]
    fn cli_parses_add_list_and_rm() {
        let cfg = parse_args(&[
            "context".into(),
            "add".into(),
            "./notes".into(),
            "Personal notes, not client work".into(),
        ])
        .unwrap();
        assert_eq!(
            cfg.action,
            ContextAction::Add {
                target: Some("./notes".into()),
                note: "Personal notes, not client work".into(),
            }
        );

        let prefix_only = parse_args(&[
            "context".into(),
            "add".into(),
            "--prefix".into(),
            "work".into(),
            "Client work".into(),
        ])
        .unwrap();
        assert_eq!(prefix_only.prefix.as_deref(), Some("work"));
        assert_eq!(
            prefix_only.action,
            ContextAction::Add {
                target: None,
                note: "Client work".into(),
            }
        );

        let listed = parse_args(&["context".into(), "list".into(), "--json".into()]).unwrap();
        assert!(listed.json);
        assert_eq!(listed.action, ContextAction::List);

        let rm = parse_args(&["context".into(), "rm".into(), "./notes".into()]).unwrap();
        assert_eq!(
            rm.action,
            ContextAction::Rm {
                target: Some("./notes".into())
            }
        );

        let rm_prefix = parse_args(&[
            "context".into(),
            "rm".into(),
            "--prefix".into(),
            "work".into(),
        ])
        .unwrap();
        assert_eq!(rm_prefix.prefix.as_deref(), Some("work"));
        assert_eq!(rm_prefix.action, ContextAction::Rm { target: None });
    }

    #[test]
    fn cli_rejects_blank_note_and_bad_actions() {
        assert!(parse_args(&[
            "context".into(),
            "add".into(),
            "./notes".into(),
            "   ".into(),
        ])
        .is_err());
        assert!(parse_args(&["context".into()]).is_err());
        assert!(parse_args(&["context".into(), "bogus".into()]).is_err());
    }

    #[test]
    fn help_mentions_context_subcommand() {
        let help = crate::cli::help_text_with(false);
        assert!(help.contains("xerj autoindex context"), "{help}");
        assert!(crate::cli::parse(vec!["context".into(), "list".into(), "--json".into(),]).is_ok());
    }

    #[test]
    fn catalog_add_list_and_rm_round_trip_over_http() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let docs: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let catalog_created = Arc::new(Mutex::new(false));
        let docs_srv = docs.clone();
        let cat_srv = catalog_created.clone();

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let Some(end) = header_end else { continue };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let body = String::from_utf8_lossy(&buf[end..end + content_len]).to_string();
                let first_line = head.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                let (status, resp_body) = if method == "GET" && path == "/" {
                    ("200 OK", r#"{"version":{"number":"8.0.0"}}"#.to_string())
                } else if method == "PUT" && path == "/autoindex-catalog" {
                    *cat_srv.lock().unwrap() = true;
                    ("200 OK", r#"{"acknowledged":true}"#.to_string())
                } else if method == "GET" && path.starts_with("/_cat/indices") {
                    ("200 OK", "[]".to_string())
                } else if method == "POST" && path == "/_bulk" {
                    let mut store = docs_srv.lock().unwrap();
                    let mut items = Vec::new();
                    let mut lines = body.lines();
                    while let Some(action_line) = lines.next() {
                        if action_line.trim().is_empty() {
                            continue;
                        }
                        let action: Value = serde_json::from_str(action_line).unwrap();
                        if let Some(idx) = action.get("index") {
                            let doc_line = lines.next().unwrap_or("{}");
                            let doc: Value = serde_json::from_str(doc_line).unwrap();
                            let id = idx["_id"].as_str().unwrap().to_string();
                            store.retain(|(existing_id, _)| existing_id != &id);
                            store.push((id.clone(), doc));
                            items.push(json!({"index": {"_id": id, "status": 201}}));
                        } else if let Some(del) = action.get("delete") {
                            let id = del["_id"].as_str().unwrap().to_string();
                            store.retain(|(existing_id, _)| existing_id != &id);
                            items.push(json!({"delete": {"_id": id, "status": 200}}));
                        }
                    }
                    (
                        "200 OK",
                        json!({"errors": false, "items": items}).to_string(),
                    )
                } else if method == "POST" && path == "/autoindex-catalog/_refresh" {
                    ("200 OK", r#"{"_shards":{"successful":1}}"#.to_string())
                } else if method == "POST" && path == "/autoindex-catalog/_search" {
                    if !*cat_srv.lock().unwrap() {
                        (
                            "404 Not Found",
                            r#"{"error":"index_not_found_exception"}"#.to_string(),
                        )
                    } else {
                        let q: Value = serde_json::from_str(&body).unwrap_or_default();
                        let want_kind = q.pointer("/query/term/doc_kind").and_then(Value::as_str);
                        let hits: Vec<Value> = docs_srv
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(_, d)| {
                                want_kind.is_none_or(|k| {
                                    d.get("doc_kind").and_then(Value::as_str) == Some(k)
                                })
                            })
                            .map(|(id, d)| json!({"_id": id, "_source": d}))
                            .collect();
                        (
                            "200 OK",
                            json!({"hits": {"total": {"value": hits.len()}, "hits": hits}})
                                .to_string(),
                        )
                    }
                } else {
                    ("404 Not Found", r#"{"error":"unhandled"}"#.to_string())
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let url = format!("http://{addr}");
        let es = Es::new(&url, None).unwrap();

        assert!(list_contexts(&es, None).unwrap().is_empty());

        let added = add_context(
            &es,
            Some("./notes"),
            None,
            "Personal notes, not client work",
        )
        .unwrap();
        assert_eq!(added.path, "notes");
        assert_eq!(added.note, "Personal notes, not client work");

        let work = add_context(&es, None, Some("work"), "Client work").unwrap();
        assert_eq!(work.prefix.as_deref(), Some("work"));
        assert_eq!(work.path, "");

        let all = list_contexts(&es, None).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(list_contexts(&es, Some("work")).unwrap().len(), 1);

        let removed = remove_context(&es, Some("./notes"), None).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(list_contexts(&es, None).unwrap().len(), 1);

        let removed_missing = remove_context(&es, Some("./notes"), None).unwrap();
        assert!(removed_missing.is_empty());

        let removed_work = remove_context(&es, Some("work"), Some("work")).unwrap();
        assert_eq!(removed_work.len(), 1);
        assert!(list_contexts(&es, None).unwrap().is_empty());
        drop(handle);
    }
}
