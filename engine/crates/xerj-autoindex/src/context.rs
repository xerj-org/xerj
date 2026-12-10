//! Companion-index context notes, independent of autoindex generations.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use xerj_common::context_notes::{
    normalize_rel_path, path_is_under, validate_text, ContextNote, ScopeKind,
};
use xerj_common::{AUTOINDEX_CATALOG_INDEX, AUTOINDEX_CONTEXT_INDEX};

use crate::{cli, dataset, esclient::Es};

pub const MAX_CONTEXT_NOTES: usize = 1024;
const HELP: &str = "xerj autoindex context add <folder> <note> [--prefix P]
       xerj autoindex context add <note> --prefix P
       xerj autoindex context list [folder] [--prefix P]
       xerj autoindex context rm [folder] [--prefix P]

Flags: --url URL --api-key KEY --ca-cert FILE --json --prefix P
Folder targets resolve against the catalog's latest run root. Prefix-only add/rm
requires --prefix. Notes are at most 4096 UTF-8 bytes; LF is the only control
character allowed. rm is idempotent: missing notes report not_found.
A literal folder named context is indexed with `xerj autoindex ./context`.";

#[derive(Debug, Clone)]
pub enum ContextAction {
    Add {
        target: Option<PathBuf>,
        text: String,
    },
    List {
        target: Option<PathBuf>,
    },
    Remove {
        target: Option<PathBuf>,
    },
    Help,
}

#[derive(Debug, Clone)]
pub struct ContextCfg {
    pub url: String,
    pub api_key: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub prefix: Option<String>,
    pub action: ContextAction,
    pub json: bool,
    pub xerj_url_note: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ContextReport {
    pub operation: &'static str,
    pub result: &'static str,
    pub notes: Vec<ContextNote>,
}

impl ContextReport {
    pub fn render(&self, as_json: bool) -> Result<String> {
        if as_json {
            return Ok(serde_json::to_string_pretty(self)?);
        }
        let mut output = format!("context {}: {}\n", self.operation, self.result);
        for note in &self.notes {
            let target = match note.scope_kind {
                ScopeKind::Prefix => format!("prefix {}", note.prefix),
                ScopeKind::Folder => format!(
                    "folder {} /{} (root {})",
                    note.prefix,
                    note.rel_path,
                    note.root.as_deref().unwrap_or("")
                ),
            };
            output.push_str(&format!("{target}\n"));
            for line in note.text.lines() {
                output.push_str(&format!("  {line}\n"));
            }
        }
        Ok(output)
    }
}

pub fn run_cli(cfg: &ContextCfg) -> Result<i32> {
    if matches!(cfg.action, ContextAction::Help) {
        println!("{HELP}");
        return Ok(0);
    }
    if let Some(note) = &cfg.xerj_url_note {
        eprintln!("{note}");
    }
    println!("{}", execute(cfg)?.render(cfg.json)?);
    Ok(0)
}

/// Only the first positional token is a subcommand; ./context remains a path.
pub(crate) fn is_context_command(args: &[String]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" | "--api-key" | "--ca-cert" | "--prefix" => {
                args.next();
            }
            "--json" | "--disable-feedback" => {}
            _ => return arg == "context",
        }
    }
    false
}

pub(crate) fn parse_args(args: &[String]) -> Result<ContextCfg, String> {
    let mut transport = vec!["map".to_string()];
    let mut positional = Vec::new();
    let mut literal = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if literal {
            positional.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => literal = true,
            "--help" | "-h" => {
                return Ok(ContextCfg {
                    url: cli::DEFAULT_URL.into(),
                    api_key: None,
                    ca_cert: None,
                    prefix: None,
                    action: ContextAction::Help,
                    json: false,
                    xerj_url_note: None,
                })
            }
            "--url" | "--api-key" | "--ca-cert" | "--prefix" => {
                let value = it
                    .next()
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("{arg} needs a value"))?;
                if arg == "--prefix" {
                    normalized_prefix(value)?;
                }
                transport.extend([arg.clone(), value.clone()]);
            }
            "--json" | "--disable-feedback" => transport.push(arg.clone()),
            other if other.starts_with('-') => {
                return Err(format!("unsupported context flag: {other}"))
            }
            _ => positional.push(arg.clone()),
        }
    }
    let cli::Cmd::Map(connection) = cli::parse(transport)? else {
        return Err("invalid context connection options".into());
    };
    let Some(command) = positional.get(1).map(String::as_str) else {
        return Err(HELP.into());
    };
    let operands = &positional[2..];
    let action = match (command, operands) {
        ("add", [target, text]) => ContextAction::Add {
            target: Some(PathBuf::from(target)),
            text: validate_text(text)?,
        },
        ("add", [text]) if connection.prefix.is_some() => ContextAction::Add {
            target: None,
            text: validate_text(text)?,
        },
        ("list", []) => ContextAction::List { target: None },
        ("list", [target]) => ContextAction::List {
            target: Some(PathBuf::from(target)),
        },
        ("rm", []) if connection.prefix.is_some() => ContextAction::Remove { target: None },
        ("rm", [target]) => ContextAction::Remove {
            target: Some(PathBuf::from(target)),
        },
        _ => return Err(HELP.into()),
    };
    Ok(ContextCfg {
        url: connection.url,
        api_key: connection.api_key,
        ca_cert: connection.ca_cert,
        prefix: connection.prefix,
        action,
        json: connection.json,
        xerj_url_note: connection.xerj_url_note,
    })
}

fn normalized_prefix(prefix: &str) -> Result<String, String> {
    if prefix.contains([',', '*', '?', '/', '\\']) {
        return Err("ambiguous context prefix; select one prefix, not a path or pattern".into());
    }
    let normalized = dataset::sanitize_prefix(prefix);
    if normalized.is_empty() {
        return Err("--prefix needs at least one [a-z0-9] character".into());
    }
    if let Some(error) = dataset::index_prefix_error(&normalized) {
        return Err(error);
    }
    Ok(normalized)
}

pub fn canonical_folder(path: &Path) -> Result<PathBuf> {
    if path.components().any(|c| c == Component::ParentDir) {
        bail!("context folder must not contain '..' components");
    }
    let canonical = path
        .canonicalize()
        .with_context(|| format!("resolve context folder {}", path.display()))?;
    if !canonical.is_dir() {
        bail!("context target is not a folder: {}", path.display());
    }
    if canonical
        .to_str()
        .is_none_or(|s| s.chars().any(char::is_control))
    {
        bail!("context folder must be UTF-8 without control characters");
    }
    Ok(canonical)
}

fn checked_response(status: u16, response: Value, operation: &str) -> Result<Value> {
    if !(200..300).contains(&status) || !response.is_object() {
        bail!("context {operation} HTTP {status}: {response}");
    }
    Ok(response)
}

fn search_sources(es: &impl NoteReader, index: &str, query: Value) -> Result<Vec<Value>> {
    let body = json!({"query": query, "size": MAX_CONTEXT_NOTES + 1, "track_total_hits": true, "timeout":"5s"});
    let (status, response) = es.request_json("POST", &format!("/{index}/_search"), Some(&body))?;
    if status == 404 {
        return Ok(Vec::new());
    }
    let response = checked_response(status, response, "read")?;
    if response.get("timed_out") == Some(&Value::Bool(true))
        || response
            .pointer("/_shards/failed")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    {
        bail!("context read returned partial results; no complete context snapshot is available");
    }
    let hits = response
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .context("context read is missing hits.hits")?;
    let total = response
        .pointer("/hits/total/value")
        .or_else(|| response.pointer("/hits/total"))
        .and_then(Value::as_u64)
        .context("context read is missing an exact total")?;
    if response
        .pointer("/hits/total/relation")
        .and_then(Value::as_str)
        .is_some_and(|s| s != "eq")
        || total > MAX_CONTEXT_NOTES as u64
        || total != hits.len() as u64
    {
        bail!("context read exceeds the {MAX_CONTEXT_NOTES}-row bound or is incomplete; narrow --prefix");
    }
    Ok(hits.clone())
}

/// Explicit read used by retrieval adapters; a missing companion is empty.
pub fn read_notes(es: &impl NoteReader, prefix: Option<&str>) -> Result<Vec<ContextNote>> {
    let normalized = prefix
        .map(normalized_prefix)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let prefix = normalized.as_deref();
    let query = match prefix {
        Some(prefix) => {
            json!({"term":{"prefix":prefix}})
        }
        None => json!({"match_all":{}}),
    };
    let mut notes = Vec::new();
    for hit in search_sources(es, AUTOINDEX_CONTEXT_INDEX, query)? {
        let note = decode_note(
            hit.get("_source")
                .context("context hit is missing _source")?
                .clone(),
        )?;
        if prefix.is_some_and(|p| p != note.prefix)
            || hit.get("_id").and_then(Value::as_str) != Some(note.id().as_str())
        {
            bail!("context response has an unexpected scope or document identity");
        }
        notes.push(note);
    }
    notes.sort_by(|a, b| (&a.prefix, &a.root, &a.rel_path).cmp(&(&b.prefix, &b.root, &b.rel_path)));
    Ok(notes)
}

fn decode_note(value: Value) -> Result<ContextNote> {
    let note: ContextNote = serde_json::from_value(value).context("invalid stored context note")?;
    note.validate().map_err(anyhow::Error::msg)?;
    Ok(note)
}

fn folder_scope(
    es: &impl NoteReader,
    folder: &Path,
    prefix: Option<&str>,
) -> Result<(String, String, String)> {
    let mut filters = vec![json!({"term":{"doc_kind":"run"}})];
    if let Some(prefix) = prefix {
        filters.push(json!({"match_phrase":{"prefix":prefix}}));
    }
    let hits = search_sources(
        es,
        AUTOINDEX_CATALOG_INDEX,
        json!({"bool":{"filter":filters}}),
    )?;
    let mut latest: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for hit in hits {
        let source = &hit["_source"];
        let Some(p) = source
            .get("prefix")
            .and_then(Value::as_str)
            .filter(|p| prefix.is_none_or(|wanted| wanted == *p))
        else {
            continue;
        };
        let started = source.get("started").and_then(Value::as_str).unwrap_or("");
        let root = source
            .get("root")
            .and_then(Value::as_str)
            .context("catalog run has no root")?;
        let entry = latest.entry(p.to_owned()).or_default();
        if started > entry.0.as_str() {
            entry.0 = started.into();
            entry.1.clear();
        }
        if started == entry.0 {
            entry.1.insert(root.into());
        }
    }
    let mut candidates = Vec::new();
    for (p, (_, roots)) in latest {
        let mut canonical_roots = BTreeSet::new();
        for root in roots {
            // Only local folder identities participate; object URLs remain untouched.
            if Path::new(&root).is_absolute() {
                let root_path = Path::new(&root);
                if root_path.is_dir() {
                    canonical_roots.insert(canonical_folder(root_path)?);
                } else if prefix == Some(p.as_str()) {
                    bail!("catalog root is not a local folder: {root}");
                }
            }
        }
        if canonical_roots.len() > 1 {
            bail!("ambiguous catalog roots for prefix {p}");
        }
        for root in canonical_roots {
            if let Ok(relative) = folder.strip_prefix(&root) {
                let rel = relative
                    .components()
                    .map(|c| c.as_os_str().to_str().context("context path is not UTF-8"))
                    .collect::<Result<Vec<_>>>()?
                    .join("/");
                candidates.push((
                    root.components().count(),
                    p.clone(),
                    root.to_string_lossy().into_owned(),
                    rel,
                ));
            }
        }
    }
    let depth =
        candidates.iter().map(|c| c.0).max().context(
            "folder has no matching catalog run; autoindex it first or select its --prefix",
        )?;
    let mut deepest = candidates.into_iter().filter(|c| c.0 == depth);
    let (_, prefix, root, path) = deepest.next().context("missing context root")?;
    if deepest.next().is_some() {
        bail!("ambiguous folder scope; select one --prefix");
    }
    Ok((
        prefix,
        root,
        normalize_rel_path(&path).map_err(anyhow::Error::msg)?,
    ))
}

fn mapping() -> Value {
    json!({"mappings":{"dynamic":"strict","properties":{
        "scope_kind":{"type":"keyword"},"prefix":{"type":"keyword"},
        "rel_path":{"type":"keyword"},"root":{"type":"keyword"},"text":{"type":"text"}
    }}})
}

pub fn execute(cfg: &ContextCfg) -> Result<ContextReport> {
    let prefix = cfg
        .prefix
        .as_deref()
        .map(normalized_prefix)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let (target, text) = match &cfg.action {
        ContextAction::Add { target, text } => (
            target,
            Some(validate_text(text).map_err(anyhow::Error::msg)?),
        ),
        ContextAction::List { target } | ContextAction::Remove { target } => (target, None),
        ContextAction::Help => bail!("context help does not access persistence"),
    };
    let folder = target.as_deref().map(canonical_folder).transpose()?;
    if !matches!(cfg.action, ContextAction::List { .. }) && folder.is_none() && prefix.is_none() {
        bail!("a prefix-only context write requires --prefix");
    }
    let auth = cfg.api_key.as_ref().map(|key| format!("ApiKey {key}"));
    let es = RetrievalReader::with_ca(&cfg.url, auth.as_deref(), cfg.ca_cert.as_deref())?;
    let scope = folder
        .as_deref()
        .map(|f| folder_scope(&es, f, prefix.as_deref()))
        .transpose()?;
    if matches!(cfg.action, ContextAction::List { .. }) {
        let selected = scope.as_ref().map(|s| s.0.as_str()).or(prefix.as_deref());
        let mut notes = read_notes(&es, selected)?;
        if let Some((_, root, path)) = scope {
            notes.retain(|n| {
                n.scope_kind == ScopeKind::Prefix
                    || n.root.as_deref() == Some(root.as_str()) && path_is_under(&n.rel_path, &path)
            });
        }
        return Ok(ContextReport {
            operation: "list",
            result: "listed",
            notes,
        });
    }
    let (kind, prefix, root, rel) = match scope {
        Some((prefix, root, rel)) => (ScopeKind::Folder, prefix, Some(root), rel),
        None => (
            ScopeKind::Prefix,
            prefix.context("missing context prefix")?,
            None,
            String::new(),
        ),
    };
    let note = ContextNote::new(
        kind,
        &prefix,
        &rel,
        root.as_deref(),
        text.as_deref().unwrap_or("lookup"),
    )
    .map_err(anyhow::Error::msg)?;
    let path = format!("/{AUTOINDEX_CONTEXT_INDEX}/_doc/{}", note.id());
    let (status, response) = es.request_json("GET", &path, None)?;
    let missing_index = status == 404
        && response.pointer("/error/type").and_then(Value::as_str)
            == Some("index_not_found_exception");
    let missing = status == 404;
    if !missing {
        let existing = checked_response(status, response, "read prior note")?;
        let previous = decode_note(
            existing
                .get("_source")
                .context("prior note is missing _source")?
                .clone(),
        )?;
        if previous.id() != note.id() || previous.root != note.root {
            bail!("context target belongs to another run root; refusing mutation");
        }
    } else if !missing_index && response.get("found") != Some(&Value::Bool(false)) {
        bail!("context note lookup returned an unrecognized HTTP 404: {response}");
    }
    if matches!(cfg.action, ContextAction::Remove { .. }) {
        let result = if missing {
            "not_found"
        } else {
            let (status, response) =
                es.request_json("DELETE", &format!("{path}?refresh=wait_for"), None)?;
            if status == 404 {
                "not_found"
            } else {
                checked_response(status, response, "rm")?;
                "deleted"
            }
        };
        return Ok(ContextReport {
            operation: "rm",
            result,
            notes: Vec::new(),
        });
    }
    if missing_index {
        let (status, response) = es.request_json(
            "PUT",
            &format!("/{AUTOINDEX_CONTEXT_INDEX}"),
            Some(&mapping()),
        )?;
        if status != 400
            || response.pointer("/error/type").and_then(Value::as_str)
                != Some("resource_already_exists_exception")
        {
            checked_response(status, response, "create index")?;
        }
    }
    let (status, response) = es.request_json(
        "PUT",
        &format!("{path}?refresh=wait_for"),
        Some(&serde_json::to_value(&note)?),
    )?;
    let response = checked_response(status, response, "add")?;
    let result = match response.get("result").and_then(Value::as_str) {
        Some("created") => "created",
        Some("updated") => "updated",
        _ => bail!("context add response did not confirm a created or updated document"),
    };
    Ok(ContextReport {
        operation: "add",
        result,
        notes: vec![note],
    })
}

/// Select only metadata owned by the folder being removed. Prefix defaults
/// remain when another root of the prefix survives.
pub fn removal_notes(
    notes: &[ContextNote],
    prefix: &str,
    root: &str,
    other_roots: bool,
) -> Vec<ContextNote> {
    notes
        .iter()
        .filter(|note| {
            note.prefix == prefix
                && match note.scope_kind {
                    ScopeKind::Prefix => !other_roots,
                    ScopeKind::Folder => note.root.as_deref().is_some_and(|r| {
                        crate::remove::root_key(r) == crate::remove::root_key(root)
                    }),
                }
        })
        .cloned()
        .collect()
}

/// The same snapshot decoder serves CLI persistence and retrieval adapters.
pub trait NoteReader {
    fn request_json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)>;
}
impl NoteReader for Es {
    fn request_json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        Es::request_json(self, method, path, body)
    }
}

pub const CONTEXT_RESPONSE_BYTES: u64 = 256 * 1024;
const CONTEXT_HITS: usize = 512;

struct RetrievalReader {
    client: reqwest::blocking::Client,
    endpoint: String,
    auth: Option<String>,
    deadline: std::time::Instant,
}
impl RetrievalReader {
    fn new(endpoint: &str, auth: Option<&str>) -> Result<Self> {
        Self::with_ca(endpoint, auth, None)
    }
    fn with_ca(endpoint: &str, auth: Option<&str>, ca_cert: Option<&Path>) -> Result<Self> {
        let fallback = crate::esclient::env_ca_cert();
        let cert = ca_cert
            .or(fallback.as_deref())
            .map(crate::esclient::load_ca_cert)
            .transpose()?;
        let builder = crate::esclient::with_node_tls_policy(
            crate::esclient::node_blocking_builder(endpoint),
            endpoint,
            cert.as_ref(),
        )?;
        Ok(Self {
            client: builder
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            endpoint: endpoint.trim_end_matches('/').into(),
            auth: auth.map(str::to_owned),
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(3),
        })
    }
}
impl NoteReader for RetrievalReader {
    fn request_json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        use std::io::Read;
        let remaining = self
            .deadline
            .checked_duration_since(std::time::Instant::now())
            .context("context snapshot deadline")?;
        let mut request = self
            .client
            .request(
                reqwest::Method::from_bytes(method.as_bytes())?,
                format!("{}{path}", self.endpoint),
            )
            .timeout(remaining);
        if let Some(auth) = &self.auth {
            request = request.header("Authorization", auth);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send()?;
        let status = response.status().as_u16();
        if method == "HEAD" {
            return Ok((status, Value::Null));
        }
        if response
            .content_length()
            .is_some_and(|n| n > CONTEXT_RESPONSE_BYTES)
        {
            bail!("context response is oversized");
        }
        let mut bytes = Vec::new();
        response
            .take(CONTEXT_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > CONTEXT_RESPONSE_BYTES {
            bail!("context response is oversized");
        }
        Ok((status, serde_json::from_slice(&bytes)?))
    }
}

/// Stateless and caller-authenticated: no admin discovery and no cross-request
/// cache. A failed snapshot cannot leave partially decorated hits.
pub fn decorate(endpoint: &str, auth: Option<&str>, response: &mut Value, mapping: Option<&Value>) {
    let mut candidate = response.clone();
    let result = RetrievalReader::new(endpoint, auth)
        .and_then(|reader| decorate_with(&reader, &mut candidate, mapping));
    match result {
        Ok(()) => *response = candidate,
        Err(_) => {
            if let Some(object) = response.as_object_mut() {
                let metadata = object.entry("_xerj").or_insert_with(|| json!({}));
                if let Some(metadata) = metadata.as_object_mut() {
                    metadata.insert("context_status".into(), json!("unavailable"));
                }
            }
        }
    }
}

pub fn decorate_with(
    reader: &impl NoteReader,
    response: &mut Value,
    mapping: Option<&Value>,
) -> Result<()> {
    use xerj_common::context_notes::{nearest_context, ScopeKind};
    let hits = response
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .context("context response has no hits")?;
    if hits.is_empty() {
        return Ok(());
    }
    if hits.len() > CONTEXT_HITS {
        bail!("too many hits for a context snapshot");
    }
    let indices: BTreeSet<String> = hits
        .iter()
        .filter_map(|h| h.get("_index").and_then(Value::as_str))
        .filter(|n| !n.is_empty() && *n != AUTOINDEX_CONTEXT_INDEX && *n != AUTOINDEX_CATALOG_INDEX)
        .map(str::to_owned)
        .collect();
    if indices.is_empty() {
        return Ok(());
    }
    for index in &indices {
        xerj_common::IndexName::validate(index)?;
    }
    let fetched;
    let mapping = match mapping {
        Some(mapping) => mapping,
        None => {
            let names = indices.iter().cloned().collect::<Vec<_>>();
            let mut combined = serde_json::Map::new();
            for chunk in names.chunks(16) {
                let (status, body) =
                    reader.request_json("GET", &format!("/{}/_mapping", chunk.join(",")), None)?;
                let body = checked_response(status, body, "mapping")?;
                combined.extend(body.as_object().context("invalid context mapping")?.clone());
            }
            fetched = Value::Object(combined);
            &fetched
        }
    };
    let eligible: BTreeSet<String> = indices
        .into_iter()
        .filter(|index| {
            mapping
                .get(index)
                .and_then(|m| m.pointer("/mappings/properties/ax_run"))
                .is_some()
        })
        .collect();
    if eligible.is_empty() {
        return Ok(());
    }
    let (status, _) = reader.request_json("HEAD", &format!("/{AUTOINDEX_CONTEXT_INDEX}"), None)?;
    if status == 404 {
        return Ok(());
    }
    if !(200..300).contains(&status) {
        bail!("context index unavailable");
    }
    let catalog = search_sources(
        reader,
        AUTOINDEX_CATALOG_INDEX,
        json!({"terms":{"doc_kind":["run","dataset"]}}),
    )?;
    let mut roots: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for hit in &catalog {
        let doc = &hit["_source"];
        if doc["doc_kind"] == "run" {
            if let (Some(prefix), Some(run), Some(root)) = (
                doc["prefix"].as_str(),
                doc["run_id"].as_str(),
                doc["root"].as_str(),
            ) {
                roots
                    .entry((prefix.into(), run.into()))
                    .or_default()
                    .insert(root.into());
            }
        }
    }
    let mut owners: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for hit in &catalog {
        let doc = &hit["_source"];
        if doc["doc_kind"] != "dataset" {
            continue;
        }
        let (Some(index), Some(slug)) = (doc["index_name"].as_str(), doc["slug"].as_str()) else {
            continue;
        };
        if !eligible.contains(index) {
            continue;
        }
        let prefix = index
            .strip_suffix(&format!("-{slug}"))
            .context("invalid catalog owner")?;
        let run = doc["run_id"].as_str().map(str::to_owned);
        if owners.insert(index.into(), (prefix.into(), run)).is_some() {
            bail!("ambiguous catalog dataset");
        }
    }
    if owners.is_empty() {
        return Ok(());
    }
    let prefixes: BTreeSet<&str> = owners.values().map(|(p, _)| p.as_str()).collect();
    let mut notes = Vec::new();
    for prefix in prefixes {
        notes.extend(read_notes(reader, Some(prefix))?);
        if notes.len() > MAX_CONTEXT_NOTES {
            bail!("context snapshot exceeds row bound");
        }
    }
    if notes.is_empty() {
        return Ok(());
    }
    let mut paths: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut runs: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut missing = Vec::new();
    for hit in hits {
        let (Some(index), Some(id)) = (hit["_index"].as_str(), hit["_id"].as_str()) else {
            continue;
        };
        if !owners.contains_key(index) {
            continue;
        }
        if let Some(run) = hit.pointer("/_source/ax_run").and_then(Value::as_str) {
            runs.insert((index.into(), id.into()), run.into());
        }
        if hit.pointer("/_source/ax_run").is_none() && hit.get("_source").is_none() {
            missing.push(json!({"_index":index,"_id":id,"_source":["ax_path","ax_run"]}));
        }
        if let Some(path) = hit.pointer("/_source/ax_path").and_then(Value::as_str) {
            paths.insert((index.into(), id.into()), path.into());
        } else {
            missing.push(json!({"_index":index,"_id":id,"_source":["ax_path","ax_run"]}));
        }
    }
    if !missing.is_empty() {
        let (status, body) =
            reader.request_json("POST", "/_mget", Some(&json!({"docs":missing})))?;
        let body = checked_response(status, body, "source location")?;
        for doc in body["docs"]
            .as_array()
            .context("missing context source locations")?
        {
            if let (Some(index), Some(id), Some(path)) = (
                doc["_index"].as_str(),
                doc["_id"].as_str(),
                doc.pointer("/_source/ax_path").and_then(Value::as_str),
            ) {
                paths.insert((index.into(), id.into()), path.into());
                if let Some(run) = doc.pointer("/_source/ax_run").and_then(Value::as_str) {
                    runs.insert((index.into(), id.into()), run.into());
                }
            }
        }
    }
    for hit in response
        .pointer_mut("/hits/hits")
        .and_then(Value::as_array_mut)
        .context("context response has no hits")?
    {
        let (Some(index), Some(id)) = (hit["_index"].as_str(), hit["_id"].as_str()) else {
            continue;
        };
        let Some((prefix, dataset_run)) = owners.get(index) else {
            continue;
        };
        let run = hit
            .pointer("/_source/ax_run")
            .and_then(Value::as_str)
            .or_else(|| runs.get(&(index.into(), id.into())).map(String::as_str))
            .or(dataset_run.as_deref());
        let root = run
            .and_then(|run| roots.get(&(prefix.clone(), run.to_owned())))
            .filter(|roots| roots.len() == 1)
            .and_then(|roots| roots.first());
        let selected;
        let candidates = if root.is_some() {
            &notes
        } else {
            selected = notes
                .iter()
                .filter(|n| n.scope_kind == ScopeKind::Prefix)
                .cloned()
                .collect::<Vec<_>>();
            &selected
        };
        let path = paths.get(&(index.into(), id.into()));
        if path.is_none()
            && candidates
                .iter()
                .any(|n| n.prefix == *prefix && n.scope_kind == ScopeKind::Folder)
        {
            bail!("context source location unavailable");
        }
        if let Some(note) = nearest_context(
            candidates,
            prefix,
            root.map(String::as_str),
            path.map(String::as_str).unwrap_or(""),
        )
        .map_err(anyhow::Error::msg)?
        {
            hit["context"] = serde_json::to_value(note)?;
        }
    }
    Ok(())
}

pub fn read_for_cleanup(
    endpoint: &str,
    api_key: Option<&str>,
    ca_cert: Option<&Path>,
    prefix: &str,
) -> Result<Vec<ContextNote>> {
    let auth = api_key.map(|key| format!("ApiKey {key}"));
    let reader = RetrievalReader::with_ca(endpoint, auth.as_deref(), ca_cert)?;
    let (status, _) = reader.request_json("HEAD", &format!("/{AUTOINDEX_CONTEXT_INDEX}"), None)?;
    if status == 404 {
        return Ok(Vec::new());
    }
    if !(200..300).contains(&status) {
        bail!("context cleanup preflight HTTP {status}; nothing was deleted");
    }
    read_notes(&reader, Some(prefix))
}

/// Resolve affected wildcard scopes on the client. The upstream baseline
/// ignores negative selectors, so sending an exclusion alone is insufficient.
/// Alias identifiers stay in the request so their server-side filters survive.
pub fn isolate_scope(endpoint: &str, auth: Option<&str>, scope: &str) -> Result<Option<String>> {
    use xerj_common::context_notes::{index_selector_matches, search_scope};
    let marker = format!(",-{AUTOINDEX_CONTEXT_INDEX}");
    if !scope.ends_with(&marker) && search_scope(scope) == scope {
        return Ok(Some(scope.into()));
    }
    let scope = scope.strip_suffix(&marker).unwrap_or(scope);
    let parts = scope.split(',').map(str::trim).collect::<Vec<_>>();
    if parts.len() > 16 || parts.iter().any(|p| p.starts_with('-') || p.is_empty()) {
        bail!("narrow the context-isolated index scope");
    }
    let reader = RetrievalReader::new(endpoint, auth)?;
    let (status, aliases) = reader.request_json("GET", "/_alias", None)?;
    let aliases = checked_response(status, aliases, "alias isolation")?;
    let mut targets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (index, metadata) in aliases.as_object().context("invalid alias metadata")? {
        if let Some(names) = metadata["aliases"].as_object() {
            for name in names.keys() {
                targets
                    .entry(name.clone())
                    .or_default()
                    .insert(index.clone());
            }
        }
    }
    let rows = if parts
        .iter()
        .any(|part| part.contains(['*', '?']) || *part == "_all")
    {
        let (status, rows) = reader.request_json(
            "GET",
            "/_cat/indices?format=json&h=index&expand_wildcards=open,hidden",
            None,
        )?;
        if !(200..300).contains(&status) {
            bail!("index isolation metadata HTTP {status}");
        }
        rows.as_array()
            .context("invalid index isolation metadata")?
            .clone()
    } else {
        Vec::new()
    };
    let mut names = BTreeSet::new();
    for part in parts {
        if part.contains(['*', '?']) || part == "_all" {
            for row in &rows {
                let index = row["index"]
                    .as_str()
                    .context("index isolation row has no name")?;
                if index != AUTOINDEX_CONTEXT_INDEX
                    && (part == "_all" || index_selector_matches(part, index))
                {
                    names.insert(index.to_owned());
                }
            }
        } else if part != AUTOINDEX_CONTEXT_INDEX {
            names.insert(part.to_owned());
        }
        for (alias, indices) in &targets {
            // Upstream wildcards expand physical indices. Adding an alias
            // would apply a filter the caller never selected.
            if part != alias {
                continue;
            }
            if indices.contains(AUTOINDEX_CONTEXT_INDEX) {
                names.remove(alias);
                if indices.len() > 1 {
                    bail!("alias mixes context and user indices; select a concrete data index");
                }
            } else {
                names.insert(alias.clone());
            }
        }
        if names.len() > 128 {
            bail!("too many indices for bounded context isolation; narrow index scope");
        }
    }
    let resolved = names.into_iter().collect::<Vec<_>>().join(",");
    if resolved.len() > 8192 {
        bail!("context-isolated scope is too large; narrow index scope");
    }
    Ok((!resolved.is_empty()).then_some(resolved))
}

pub fn isolate_cli_scope(endpoint: &str, key: Option<&str>, scope: &str) -> Result<String> {
    let auth = key.map(|key| format!("ApiKey {key}"));
    isolate_scope(endpoint, auth.as_deref(), scope)?
        .context("no user indices remain after context isolation")
}

/// Fail closed if an alias or a concurrent metadata change exposes the
/// companion through a data search. Never include its source in an error.
pub fn ensure_user_hits(response: &Value) -> Result<()> {
    if response
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .is_some_and(|hits| hits.iter().any(|h| h["_index"] == AUTOINDEX_CONTEXT_INDEX))
    {
        bail!("search scope includes context metadata; select a concrete user data index");
    }
    if let Some(responses) = response["responses"].as_array() {
        for response in responses {
            ensure_user_hits(response)?;
        }
    }
    Ok(())
}
