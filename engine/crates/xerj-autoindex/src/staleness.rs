//! Hint when a searched autoindex is older than the folder it came from.
//!
//! `xerj code` refuses a ledger older than 30 days
//! (`xerj_common::xccode::state::check_fresh`). This path does not: a search
//! still returns its passages, and says when a file under the recorded root
//! is newer than the last run or an indexed path is gone (#2345). An agent
//! that sees zero hits can then tell "not in the corpus" from "not in the
//! index yet".
//!
//! # Cost
//!
//! [`check`] answers within [`HINT_DEADLINE`] or not at all: the work runs
//! on its own thread and a late answer is dropped, so a slow catalog, a slow
//! disk, or CPU spent inside one ignore decision cannot hold the printed
//! result. `xerj search` / `xerj def` start it with [`spawn_check`] beside
//! the query and collect it with [`PendingHint::finish`].
//!
//! One catalog search (2s timeout, no retry) loads the newest run for the
//! prefix. The freshness stamp is `summary_generated_at` when that parses,
//! otherwise `started`. `started` is the beginning of a run, so a file saved
//! while a long generation was in flight can look newer than a stamp that
//! has no summary time; the hint names a reindex, which is safe.
//!
//! The walk then stats at most [`STAT_CAP`] entries and stops after
//! [`WALK_WALL`], or at what is left of [`HINT_DEADLINE`] when that is
//! sooner. Children of a directory are stat'd, then admitted
//! subdirectories are entered newest-mtime first, so a new page is visited
//! before an old sibling tree spends the cap. Hidden names, symlinks,
//! `.gitignore` / `.xerjignore`, the built-in ignore defaults, and
//! marker-gated generated directories are skipped the same way `xerj
//! autoindex` skips them — a `target/` or `.git` rewrite is not a stale
//! corpus. A root that is not a directory on this machine (a remote node,
//! an object-store source) produces no hint.
//!
//! A directory mtime newer than the stamp, with no newer child, is a
//! removal. That case confirms against catalog `indexed` / `duplicate`
//! paths, and only those, so deleting `target/` does not warn. The
//! confirmation shares the same stat cap and wall clock. A check that hits
//! either cap without a proven change stays silent.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use crate::catalog::CORPUS_SCOPE_FIELD;
use crate::ignore_rules::{is_hidden_name, IgnoreOptions, IgnoreStack};
use crate::walk::marker_generated_dir;
use serde_json::{json, Value};

/// Metadata reads for one check: the root, each listed child, and catalog
/// paths confirmed for deletion.
pub const STAT_CAP: u64 = 4096;
/// A slow disk stops here instead of turning search into a tree walk.
pub const WALK_WALL: Duration = Duration::from_millis(100);
/// The whole check (client, catalog reads, walk) gets this long from the
/// moment it starts. After that the caller prints without the hint. The
/// check took ~350 ms of CPU on every `xerj search` from rc.100 to rc.105
/// and the result waited for all of it.
pub const HINT_DEADLINE: Duration = Duration::from_millis(50);
/// mtime must be newer than the index stamp by more than this. Covers
/// one-second filesystem resolution around the moment the run finished.
pub const MTIME_GRACE: Duration = Duration::from_secs(2);
/// Catalog read cap. The search has already talked to the node; a stuck
/// catalog must not hold the answer.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(2);
const RUN_PAGE: usize = 20;
const FILE_PAGE: usize = 4096;
const MAX_DEPTH: usize = 64;
const HINT_CODE: &str = "index_stale";

/// What `xerj search` prints, and what MCP appends under `_xerj.hints`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalenessHint {
    pub code: &'static str,
    pub reason: String,
    pub indexed_at: String,
    pub root: String,
    pub run_id: String,
    pub prefix: String,
    pub path: String,
    /// `newer` (added or changed) or `deleted`.
    pub change: &'static str,
}

impl StalenessHint {
    /// The line `xerj search` prints before its passages.
    pub fn cli_line(&self) -> String {
        self.cli_line_for("search")
    }

    /// The same line for another subcommand, e.g. `xerj def` (#2426).
    pub fn cli_line_for(&self, command: &str) -> String {
        format!("xerj {command}: {}", self.reason)
    }
}

/// One indexed path from the catalog, used only to confirm a deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogFile {
    pub path: String,
    pub status: Option<String>,
}

/// Caps for one walk. Tests shrink them; search uses [`WalkLimits::default`].
#[derive(Debug, Clone, Copy)]
pub struct WalkLimits {
    pub stat_cap: u64,
    pub wall: Duration,
    pub grace: Duration,
}

impl Default for WalkLimits {
    fn default() -> Self {
        Self {
            stat_cap: STAT_CAP,
            wall: WALK_WALL,
            grace: MTIME_GRACE,
        }
    }
}

/// The run this check compares the folder to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStamp {
    pub prefix: String,
    pub run_id: String,
    pub root: String,
    pub indexed_at: SystemTime,
    pub indexed_at_raw: String,
}

/// Look up `prefix` in the catalog and, when the recorded root is a local
/// directory, compare it to the files there.
///
/// `None` on every failure: a catalog the node does not have, a transport
/// error, an unreadable folder. Also `None` when the answer is not ready
/// [`HINT_DEADLINE`] after the call. The caller prints the search either way.
pub fn check(url: &str, api_key: Option<&str>, prefix: &str) -> Option<StalenessHint> {
    spawn_check(url, api_key, prefix).finish()
}

/// A staleness check running on its own thread.
#[derive(Debug)]
pub struct PendingHint {
    answer: Option<mpsc::Receiver<Option<StalenessHint>>>,
    deadline: Instant,
}

impl PendingHint {
    /// The hint, if the check has one by its deadline. A check that is still
    /// running is left behind; its walk stops at the same deadline.
    pub fn finish(self) -> Option<StalenessHint> {
        let answer = self.answer?;
        let left = self.deadline.saturating_duration_since(Instant::now());
        answer.recv_timeout(left).ok().flatten()
    }
}

/// Start [`check`] without waiting for it, so it overlaps the caller's own
/// query. The deadline counts from here. If no thread can be started there
/// is no hint (#1122: the CLI does not abort, and does not run the walk on
/// the thread that prints).
pub fn spawn_check(url: &str, api_key: Option<&str>, prefix: &str) -> PendingHint {
    spawn_check_within(url, api_key, prefix, HINT_DEADLINE)
}

fn spawn_check_within(
    url: &str,
    api_key: Option<&str>,
    prefix: &str,
    budget: Duration,
) -> PendingHint {
    let deadline = Instant::now() + budget;
    let (url, api_key, prefix) = (
        url.to_string(),
        api_key.map(str::to_string),
        prefix.to_string(),
    );
    let (tx, rx) = mpsc::channel();
    let started = xerj_common::thread_spawn::spawn_detached("xerj-stale-check", None, move || {
        let _ = tx.send(check_by(&url, api_key.as_deref(), &prefix, deadline));
    });
    PendingHint {
        answer: started.is_ok().then_some(rx),
        deadline,
    }
}

/// The check itself, on the calling thread. The walk's wall clock is cut to
/// what is left before `deadline`, so time spent on the catalog counts.
fn check_by(
    url: &str,
    api_key: Option<&str>,
    prefix: &str,
    deadline: Instant,
) -> Option<StalenessHint> {
    let prefix = prefix.trim();
    let url = url.trim().trim_end_matches('/');
    if prefix.is_empty() || url.is_empty() {
        return None;
    }
    let client = CatalogClient::new(url, api_key)?;
    let runs = fetch_runs(&client, prefix)?;
    let stamp = latest_stamp(&runs, prefix)?;
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return None;
    }
    let limits = WalkLimits {
        wall: WALK_WALL.min(left),
        ..WalkLimits::default()
    };
    hint_for_stamp(&stamp, &limits, || {
        fetch_files(&client, prefix).unwrap_or_default()
    })
}

/// Decide from an already-loaded stamp. `files` runs only when a directory
/// mtime says something was removed and the walk did not already find a
/// newer admitted file.
pub fn hint_for_stamp(
    stamp: &IndexStamp,
    limits: &WalkLimits,
    files: impl FnOnce() -> Vec<CatalogFile>,
) -> Option<StalenessHint> {
    let root = Path::new(stamp.root.trim());
    if !root.is_dir() {
        return None;
    }
    let root = root.canonicalize().ok()?;
    if !root.is_dir() {
        return None;
    }
    let walked = walk_tree(&root, stamp.indexed_at, limits);
    let (change, rel) = match walked.kind {
        WalkKind::Newer(rel) => ("newer", rel),
        WalkKind::Suspect => {
            if walked.stats >= limits.stat_cap || walked.started.elapsed() >= limits.wall {
                return None;
            }
            let rel = find_deleted(&root, &files(), limits, walked.stats, walked.started)?;
            ("deleted", rel)
        }
        WalkKind::Fresh => return None,
    };
    Some(compose(stamp, &root, &rel, change))
}

/// Append `hint` to `_xerj.hints`, leaving an existing hint list in place.
/// A response that is not a JSON object is left alone.
pub fn attach(resp: &mut Value, hint: &StalenessHint) {
    let Some(obj) = resp.as_object_mut() else {
        return;
    };
    let xerj = obj.entry("_xerj").or_insert_with(|| json!({}));
    let Some(xerj) = xerj.as_object_mut() else {
        return;
    };
    let hints = xerj.entry("hints").or_insert_with(|| json!([]));
    let Some(hints) = hints.as_array_mut() else {
        return;
    };
    if hints
        .iter()
        .any(|h| h.get("code").and_then(Value::as_str) == Some(hint.code))
    {
        return;
    }
    hints.push(json!({
        "code": hint.code,
        "reason": hint.reason,
        "indexed_at": hint.indexed_at,
        "root": hint.root,
        "run_id": hint.run_id,
        "prefix": hint.prefix,
        "path": hint.path,
        "change": hint.change,
    }));
}

/// Merge `hint` into a search JSON body. Non-JSON text is returned unchanged
/// so a truncated budget response is not rewritten into something else.
pub fn merge_response_json(text: &str, hint: &StalenessHint) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    attach(&mut value, hint);
    serde_json::to_string(&value).unwrap_or_else(|_| text.to_string())
}

/// Newest run for `prefix`, by the freshness stamp.
///
/// Run documents are filtered here as well as in the query: a `prefix`
/// inferred as `text` can make a `match_phrase` hit a neighbor, and `term`
/// on that field misses. `summary_generated_at` is the end of the run.
/// `started` is the fallback the generation catalog writes.
pub fn latest_stamp(runs: &[Value], prefix: &str) -> Option<IndexStamp> {
    let mut best: Option<IndexStamp> = None;
    for run in runs {
        if run.get("doc_kind").and_then(Value::as_str) != Some("run") {
            continue;
        }
        if !scope_matches(run, prefix) {
            continue;
        }
        let root = run.get("root").and_then(Value::as_str)?.trim();
        if root.is_empty() {
            continue;
        }
        let (raw, when) = freshness(run)?;
        let run_id = run
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let stamp = IndexStamp {
            prefix: prefix.to_string(),
            run_id,
            root: root.to_string(),
            indexed_at: when,
            indexed_at_raw: raw,
        };
        let replace = match &best {
            None => true,
            Some(prev) => {
                stamp.indexed_at > prev.indexed_at
                    || (stamp.indexed_at == prev.indexed_at && stamp.run_id > prev.run_id)
            }
        };
        if replace {
            best = Some(stamp);
        }
    }
    best
}

fn freshness(run: &Value) -> Option<(String, SystemTime)> {
    if let Some(raw) = field_str(run, "summary_generated_at") {
        if let Some(when) = parse_time(raw) {
            return Some((raw.to_string(), when));
        }
    }
    let raw = field_str(run, "started")?;
    Some((raw.to_string(), parse_time(raw)?))
}

fn field_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn parse_time(raw: &str) -> Option<SystemTime> {
    let dt = chrono::DateTime::parse_from_rfc3339(raw).ok()?;
    let secs = dt.timestamp();
    if secs < 0 {
        return None;
    }
    Some(SystemTime::UNIX_EPOCH + Duration::new(secs as u64, dt.timestamp_subsec_nanos()))
}

/// The root of the latest run of `prefix` and of every longer `prefix-...`
/// catalog prefix, keyed by catalog prefix (#2644).
pub fn folder_roots(runs: &[Value], prefix: &str) -> std::collections::BTreeMap<String, String> {
    let sibling = format!("{prefix}-");
    let names: std::collections::BTreeSet<&str> = runs
        .iter()
        .filter_map(|run| field_str(run, "prefix"))
        .filter(|p| *p == prefix || p.starts_with(&sibling))
        .collect();
    names
        .into_iter()
        .filter_map(|p| latest_stamp(runs, p).map(|stamp| (p.to_string(), stamp.root)))
        .collect()
}

/// [`folder_roots`] read from the catalog on `url`. `None` on any failure;
/// the caller then prints paths as it always did.
pub fn fetch_folder_roots(
    url: &str,
    api_key: Option<&str>,
    prefix: &str,
) -> Option<std::collections::BTreeMap<String, String>> {
    let prefix = prefix.trim();
    let url = url.trim().trim_end_matches('/');
    if prefix.is_empty() || url.is_empty() {
        return None;
    }
    let client = CatalogClient::new(url, api_key)?;
    let source = json!([
        "prefix",
        "root",
        "started",
        "summary_generated_at",
        "run_id",
        "doc_kind"
    ]);
    let query = folder_roots_query(prefix);
    let body = json!({"size": 200, "sort": [{"_id": "desc"}], "_source": source, "query": query});
    let runs = match client.search(&body) {
        Ok(found) => hit_sources(&found),
        Err(CatalogErr::BadRequest) => {
            let unsorted = json!({"size": 200, "_source": source, "query": query});
            hit_sources(&client.search(&unsorted).ok()?)
        }
        Err(CatalogErr::Failed) => return None,
    };
    Some(folder_roots(&runs, prefix))
}

/// The catalog runs [`folder_roots`] reads: `prefix` and every `prefix-...`.
pub fn folder_roots_query(prefix: &str) -> Value {
    json!({"bool": {
        "must": [{"term": {"doc_kind": "run"}}],
        "should": [
            {"term": {"prefix": prefix}},
            {"prefix": {"prefix": format!("{prefix}-")}},
            // An older catalog maps `prefix` as text (see scope_clause).
            {"match_phrase": {"prefix": prefix}}
        ],
        "minimum_should_match": 1
    }})
}

/// The folder an index was built from: the root of the longest catalog
/// prefix `p` in `roots` whose `p-` starts the index name.
pub fn root_of_index<'a>(
    roots: &'a std::collections::BTreeMap<String, String>,
    index: &str,
) -> Option<&'a str> {
    roots
        .iter()
        .filter(|(p, _)| {
            index
                .strip_prefix(p.as_str())
                .is_some_and(|rest| rest.starts_with('-'))
        })
        .max_by_key(|(p, _)| p.len())
        .map(|(_, root)| root.as_str())
}

fn scope_matches(doc: &Value, prefix: &str) -> bool {
    field_str(doc, "prefix") == Some(prefix) || field_str(doc, CORPUS_SCOPE_FIELD) == Some(prefix)
}

fn compose(stamp: &IndexStamp, root: &Path, rel: &str, change: &str) -> StalenessHint {
    let rel_shown = sanitize_display(rel);
    let root_shown = sanitize_display(&root.display().to_string());
    let run = if stamp.run_id.is_empty() {
        String::new()
    } else {
        format!(" (run {})", sanitize_display(&stamp.run_id))
    };
    let what = if change == "deleted" {
        format!(
            "`{rel_shown}` was indexed and is no longer in that folder, so these results can name a page that was removed"
        )
    } else {
        format!(
            "`{rel_shown}` is newer than that index, so a page on disk can be missing from these results"
        )
    };
    let reason = format!(
        "The index for prefix `{}` was last built at {}{run}. {what}. Reindex with: xerj autoindex {} --prefix {}",
        sanitize_display(&stamp.prefix),
        sanitize_display(&stamp.indexed_at_raw),
        shell_quote(&root_shown),
        shell_quote(&stamp.prefix),
    );
    StalenessHint {
        code: HINT_CODE,
        reason,
        indexed_at: stamp.indexed_at_raw.clone(),
        root: root_shown,
        run_id: stamp.run_id.clone(),
        prefix: stamp.prefix.clone(),
        path: rel_shown,
        change: if change == "deleted" {
            "deleted"
        } else {
            "newer"
        },
    }
}

/// Build a [`StalenessHint`] from a local disk verification finding (#3818),
/// e.g. when a file was edited or deleted within [`MTIME_GRACE`] so the mtime
/// walk did not trigger.
pub fn hint_from_disk_drift(
    prefix: &str,
    root: &str,
    rel_path: &str,
    change: &'static str,
) -> StalenessHint {
    let prefix_shown = sanitize_display(prefix);
    let rel_shown = sanitize_display(rel_path);
    let root_shown = sanitize_display(root);
    let what = if change == "deleted" {
        format!("`{rel_shown}` is no longer on disk")
    } else {
        format!("`{rel_shown}` changed on disk and no longer contains the indexed definition")
    };
    let reindex = if !root_shown.is_empty() && !prefix_shown.is_empty() {
        format!(
            " Reindex with: xerj autoindex {} --prefix {}",
            shell_quote(&root_shown),
            shell_quote(&prefix_shown),
        )
    } else {
        String::new()
    };
    let reason = format!("The index for prefix `{prefix_shown}` is stale: {what}.{reindex}");
    StalenessHint {
        code: HINT_CODE,
        reason,
        indexed_at: String::new(),
        root: root_shown,
        run_id: String::new(),
        prefix: prefix.to_string(),
        path: rel_shown,
        change: if change == "deleted" {
            "deleted"
        } else {
            "newer"
        },
    }
}

fn sanitize_display(value: &str) -> String {
    value
        .chars()
        .take(240)
        .map(|ch| {
            if ch.is_control() || ch == '`' {
                '?'
            } else {
                ch
            }
        })
        .collect()
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '\\'))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

enum WalkKind {
    Newer(String),
    Suspect,
    Fresh,
}

struct Walked {
    kind: WalkKind,
    stats: u64,
    started: Instant,
}

fn walk_tree(root: &Path, indexed_at: SystemTime, limits: &WalkLimits) -> Walked {
    let started = Instant::now();
    let mut walker = Walker {
        root: root.to_path_buf(),
        indexed_at,
        limits: *limits,
        started,
        stats: 0,
        suspect: false,
        stack: IgnoreStack::new(root, IgnoreOptions::default()),
    };
    if started.elapsed() >= limits.wall || !walker.charge() {
        return Walked {
            kind: WalkKind::Fresh,
            stats: walker.stats,
            started,
        };
    }
    let mtime = fs::symlink_metadata(root)
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let kind = match walker.visit(root, 0, mtime) {
        WalkControl::Newer(rel) => WalkKind::Newer(rel),
        WalkControl::Stop if walker.suspect => WalkKind::Suspect,
        WalkControl::Stop => WalkKind::Fresh,
        WalkControl::Continue if walker.suspect => WalkKind::Suspect,
        WalkControl::Continue => WalkKind::Fresh,
    };
    Walked {
        kind,
        stats: walker.stats,
        started,
    }
}

enum WalkControl {
    Newer(String),
    Stop,
    Continue,
}

struct Walker {
    root: PathBuf,
    indexed_at: SystemTime,
    limits: WalkLimits,
    started: Instant,
    stats: u64,
    suspect: bool,
    stack: IgnoreStack,
}

impl Walker {
    fn charge(&mut self) -> bool {
        if self.stats >= self.limits.stat_cap || self.expired() {
            return false;
        }
        self.stats += 1;
        true
    }

    /// The wall clock, read after work that is CPU and not a stat: loading
    /// a directory's ignore files, matching one path against them.
    fn expired(&self) -> bool {
        self.started.elapsed() >= self.limits.wall
    }

    fn newer(&self, mtime: SystemTime) -> bool {
        match mtime.duration_since(self.indexed_at) {
            Ok(age) => age > self.limits.grace,
            Err(_) => false,
        }
    }

    fn visit(&mut self, dir: &Path, depth: usize, dir_mtime: SystemTime) -> WalkControl {
        if depth >= MAX_DEPTH {
            return WalkControl::Continue;
        }
        self.stack.truncate_to(depth);
        self.stack.enter_dir(dir, depth);
        if self.expired() {
            return WalkControl::Stop;
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return WalkControl::Continue,
        };
        let mut complete = true;
        let mut child_newer = false;
        let mut subdirs: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                complete = false;
                break;
            };
            if !self.charge() {
                complete = false;
                break;
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if self.newer(mtime) {
                child_newer = true;
            }
            let name = match path.file_name() {
                Some(name) => name,
                None => continue,
            };
            if is_hidden_name(name) {
                continue;
            }
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if self.stack.skip_dir(&path).is_some() || marker_generated_dir(&path).is_some() {
                    continue;
                }
                subdirs.push((mtime, path));
                continue;
            }
            if !file_type.is_file() || self.stack.skip_file(&path).is_some() {
                continue;
            }
            if self.newer(mtime) && !init_file_only(&path, meta.len()) {
                return WalkControl::Newer(rel_of(&self.root, &path));
            }
        }
        if complete && self.expired() {
            return WalkControl::Stop;
        }
        if complete && self.newer(dir_mtime) && !child_newer {
            self.suspect = true;
        }
        if !complete {
            return WalkControl::Stop;
        }
        subdirs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (mtime, path) in subdirs {
            match self.visit(&path, depth + 1, mtime) {
                WalkControl::Continue => {}
                other => return other,
            }
        }
        WalkControl::Continue
    }
}

/// A CLAUDE.md, AGENTS.md or opencode.json that `xerj init` created after the
/// index: only what init writes, no page of the user's. Not a stale corpus.
fn init_file_only(path: &Path, len: u64) -> bool {
    let only: fn(&str) -> bool = match path.file_name().and_then(|n| n.to_str()) {
        Some("CLAUDE.md" | "AGENTS.md") => crate::init::holds_only_init_notes,
        Some("opencode.json") => crate::init::holds_only_opencode_mcp,
        _ => return false,
    };
    len <= 16 * 1024 && fs::read_to_string(path).is_ok_and(|t| only(&t))
}

fn rel_of(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn find_deleted(
    root: &Path,
    files: &[CatalogFile],
    limits: &WalkLimits,
    mut stats: u64,
    started: Instant,
) -> Option<String> {
    for file in files {
        if !counts_as_indexed(file.status.as_deref()) {
            continue;
        }
        let Some(rel) = safe_rel(&file.path) else {
            continue;
        };
        if stats >= limits.stat_cap || started.elapsed() >= limits.wall {
            return None;
        }
        stats += 1;
        let path = root.join(rel);
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Some(rel.to_string()),
            _ => {}
        }
    }
    None
}

fn counts_as_indexed(status: Option<&str>) -> bool {
    match status {
        None | Some("indexed" | "duplicate") => true,
        Some(_) => false,
    }
}

/// A catalog path that stays inside the root. Absolute paths and `..` are
/// ignored so a catalog row cannot point the stat at another directory.
pub(crate) fn safe_rel(rel: &str) -> Option<&str> {
    if rel.is_empty() || rel.len() > 1024 || rel.starts_with('/') || rel.starts_with('\\') {
        return None;
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return None;
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(rel)
}

struct CatalogClient {
    http: reqwest::blocking::Client,
    base: String,
    api_key: Option<String>,
}

enum CatalogErr {
    BadRequest,
    Failed,
}

impl CatalogClient {
    fn new(url: &str, api_key: Option<&str>) -> Option<Self> {
        // No flag reaches these side reads, so `XERJ_CA_CERT` is their
        // escape hatch; a bad file degrades to `None` like any failure here.
        let ca_cert = crate::esclient::env_ca_cert()
            .map(|path| crate::esclient::load_ca_cert(&path))
            .transpose()
            .ok()?;
        let http = crate::esclient::with_node_tls_policy(
            reqwest::blocking::Client::builder()
                .timeout(CATALOG_TIMEOUT)
                .connect_timeout(Duration::from_secs(1)),
            url,
            ca_cert.as_ref(),
        )
        .ok()?
        .build()
        .ok()?;
        let api_key = api_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string);
        Some(Self {
            http,
            base: url.to_string(),
            api_key,
        })
    }

    fn search(&self, body: &Value) -> Result<Value, CatalogErr> {
        let url = format!("{}/autoindex-catalog/_search", self.base);
        let mut req = self.http.post(url).json(body);
        if let Some(key) = &self.api_key {
            req = req.header("Authorization", format!("ApiKey {key}"));
        }
        let resp = req.send().map_err(|_| CatalogErr::Failed)?;
        let status = resp.status();
        if status.as_u16() == 400 {
            return Err(CatalogErr::BadRequest);
        }
        if !status.is_success() {
            return Err(CatalogErr::Failed);
        }
        resp.json().map_err(|_| CatalogErr::Failed)
    }
}

fn scope_clause(prefix: &str) -> Value {
    json!({
        "bool": {
            "should": [
                {"term": {"prefix": prefix}},
                {"match_phrase": {"prefix": prefix}},
                {"term": {CORPUS_SCOPE_FIELD: prefix}}
            ],
            "minimum_should_match": 1
        }
    })
}

fn fetch_runs(client: &CatalogClient, prefix: &str) -> Option<Vec<Value>> {
    let source = json!([
        "prefix",
        CORPUS_SCOPE_FIELD,
        "root",
        "started",
        "summary_generated_at",
        "run_id",
        "doc_kind"
    ]);
    let query = json!({"bool": {"must": [
        {"term": {"doc_kind": "run"}},
        scope_clause(prefix)
    ]}});
    let sorted = json!({
        "size": RUN_PAGE,
        "sort": [{"_id": "desc"}],
        "_source": source,
        "query": query,
    });
    match client.search(&sorted) {
        Ok(body) => Some(hit_sources(&body)),
        Err(CatalogErr::BadRequest) => {
            let unsorted = json!({
                "size": 200,
                "_source": source,
                "query": query,
            });
            client.search(&unsorted).ok().map(|body| hit_sources(&body))
        }
        Err(CatalogErr::Failed) => None,
    }
}

fn fetch_files(client: &CatalogClient, prefix: &str) -> Option<Vec<CatalogFile>> {
    let body = json!({
        "size": FILE_PAGE,
        "_source": ["path", "status", "prefix", CORPUS_SCOPE_FIELD, "doc_kind"],
        "query": {"bool": {"must": [
            {"term": {"doc_kind": "file"}},
            scope_clause(prefix)
        ]}}
    });
    let sources = hit_sources(&client.search(&body).ok()?);
    let mut files = Vec::new();
    for source in sources {
        if source.get("doc_kind").and_then(Value::as_str) != Some("file") {
            continue;
        }
        if !scope_matches(&source, prefix) {
            continue;
        }
        let Some(path) = field_str(&source, "path") else {
            continue;
        };
        files.push(CatalogFile {
            path: path.to_string(),
            status: field_str(&source, "status").map(str::to_string),
        });
    }
    Some(files)
}

/// The newest run recorded for `prefix` on `url`, or `None` when the node
/// has no catalog, no run for it, or did not answer within the catalog
/// timeout. `xerj status` (#3268) reads the same stamp the hint does.
pub fn load_stamp(url: &str, api_key: Option<&str>, prefix: &str) -> Option<IndexStamp> {
    let prefix = prefix.trim();
    let url = url.trim().trim_end_matches('/');
    if prefix.is_empty() || url.is_empty() {
        return None;
    }
    let client = CatalogClient::new(url, api_key)?;
    let runs = fetch_runs(&client, prefix)?;
    latest_stamp(&runs, prefix)
}

/// Files under a root whose mtime is newer than the index stamp (#3268).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChangedScan {
    /// Root-relative, `/`-separated paths, newest directory first, then in
    /// directory-listing order sorted by name.
    pub files: Vec<String>,
    /// False when the stat cap, the wall clock, or `max_files` stopped the
    /// scan before it saw every admitted file.
    pub complete: bool,
    /// Entries stat'd.
    pub stats: u64,
}

/// Every admitted file under `root` (same ignore rules as [`check`]) whose
/// mtime is newer than `indexed_at` plus the grace. Stops at `max_files`,
/// the stat cap, or the wall clock, and says so in `complete`. Read-only:
/// metadata only, no file contents.
pub fn changed_files(
    root: &Path,
    indexed_at: SystemTime,
    limits: &WalkLimits,
    max_files: usize,
) -> ChangedScan {
    let started = Instant::now();
    let mut scan = ChangedScan {
        complete: true,
        ..ChangedScan::default()
    };
    let Ok(root) = root.canonicalize() else {
        scan.complete = false;
        return scan;
    };
    if !root.is_dir() {
        scan.complete = false;
        return scan;
    }
    let mut stack = IgnoreStack::new(&root, IgnoreOptions::default());
    let newer = |mtime: SystemTime| {
        mtime
            .duration_since(indexed_at)
            .is_ok_and(|age| age > limits.grace)
    };
    // Depth-first, an explicit stack so a deep tree cannot overflow.
    let mut pending: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
    while let Some((dir, depth)) = pending.pop() {
        if depth >= MAX_DEPTH {
            continue;
        }
        stack.truncate_to(depth);
        stack.enter_dir(&dir, depth);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        names.sort();
        let mut subdirs: Vec<(SystemTime, PathBuf)> = Vec::new();
        for path in names {
            if scan.stats >= limits.stat_cap || started.elapsed() >= limits.wall {
                scan.complete = false;
                return scan;
            }
            scan.stats += 1;
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let Some(name) = path.file_name() else {
                continue;
            };
            if is_hidden_name(name) {
                continue;
            }
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if file_type.is_dir() {
                if stack.skip_dir(&path).is_some() || marker_generated_dir(&path).is_some() {
                    continue;
                }
                subdirs.push((mtime, path));
                continue;
            }
            if !file_type.is_file() || stack.skip_file(&path).is_some() {
                continue;
            }
            if newer(mtime) {
                if scan.files.len() >= max_files {
                    scan.complete = false;
                    return scan;
                }
                scan.files.push(rel_of(&root, &path));
            }
        }
        // Newest directory is popped first.
        subdirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        for (_, path) in subdirs {
            pending.push((path, depth + 1));
        }
    }
    scan
}

fn hit_sources(body: &Value) -> Vec<Value> {
    body.pointer("/hits/hits")
        .and_then(Value::as_array)
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| hit.get("_source").cloned())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn run_doc(prefix: &str, root: &str, started: &str) -> Value {
        json!({"doc_kind": "run", "prefix": prefix, "root": root, "started": started})
    }

    /// #3268: the changed-file scan lists only admitted files newer than the
    /// stamp, skips ignored and hidden paths, and reports a cap it hit.
    #[test]
    fn changed_files_lists_newer_admitted_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::create_dir_all(root.join("node_modules/x")).unwrap();
        fs::write(root.join("old.c"), "int a;\n").unwrap();
        let stamp = SystemTime::now();
        let later = stamp + Duration::from_secs(60);
        for rel in [
            "src/new.c",
            "src/deep/edit.s",
            "node_modules/x/i.js",
            ".hidden.c",
        ] {
            let path = root.join(rel);
            fs::write(&path, "x\n").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(later)
                .unwrap();
        }
        let limits = WalkLimits {
            stat_cap: 1000,
            wall: Duration::from_secs(5),
            grace: Duration::from_secs(2),
        };
        let scan = changed_files(root, stamp, &limits, 100);
        let mut files = scan.files.clone();
        files.sort();
        assert_eq!(files, vec!["src/deep/edit.s", "src/new.c"]);
        assert!(scan.complete);
        let capped = changed_files(root, stamp, &limits, 1);
        assert_eq!(capped.files.len(), 1);
        assert!(!capped.complete);
    }

    /// #2644: `--prefix skills` searches `skills-*`, which spans one folder
    /// per `skills-<label>` prefix. Each keeps the root of its latest run;
    /// a prefix that only shares the letters (`skillsx`) is not one of them.
    #[test]
    fn folder_roots_keeps_the_latest_root_of_each_sibling_prefix() {
        let runs = vec![
            run_doc("skills-codex", "/old/.codex/skills", "2026-10-01T00:00:00Z"),
            run_doc("skills-claude", "/h/.claude/skills", "2026-10-30T00:00:00Z"),
            run_doc("skills-codex", "/h/.codex/skills", "2026-10-30T00:00:00Z"),
            run_doc("skillsx", "/x", "2026-10-30T00:00:00Z"),
            run_doc("other", "/o", "2026-10-30T00:00:00Z"),
        ];
        let roots = folder_roots(&runs, "skills");
        let got: Vec<(&str, &str)> = roots
            .iter()
            .map(|(p, r)| (p.as_str(), r.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("skills-claude", "/h/.claude/skills"),
                ("skills-codex", "/h/.codex/skills"),
            ]
        );
        assert_eq!(
            root_of_index(&roots, "skills-codex-docs"),
            Some("/h/.codex/skills")
        );
        assert_eq!(
            root_of_index(&roots, "skills-claude-cowork-docx"),
            Some("/h/.claude/skills")
        );
        assert_eq!(root_of_index(&roots, "skills-docs"), None);
    }

    /// An older catalog maps `prefix` as text, where neither `term` nor
    /// `prefix` matches a whole `skills-claude`; `match_phrase` does, as in
    /// [`scope_clause`]. [`folder_roots`] then keeps only real siblings.
    #[test]
    fn the_folder_lookup_also_reads_a_text_mapped_prefix() {
        let q = folder_roots_query("skills");
        let should = q.pointer("/bool/should").and_then(Value::as_array).unwrap();
        assert!(
            should.contains(&json!({"match_phrase": {"prefix": "skills"}})),
            "{q}"
        );
    }

    /// The longest prefix wins, so `rp-2-docs` belongs to `rp-2`, not `rp`.
    #[test]
    fn root_of_index_takes_the_longest_prefix() {
        let runs = vec![
            run_doc("rp", "/a", "2026-10-30T00:00:00Z"),
            run_doc("rp-2", "/b", "2026-10-30T00:00:00Z"),
        ];
        let roots = folder_roots(&runs, "rp");
        assert_eq!(root_of_index(&roots, "rp-docs"), Some("/a"));
        assert_eq!(root_of_index(&roots, "rp-2-docs"), Some("/b"));
    }

    fn limits(stat_cap: u64) -> WalkLimits {
        WalkLimits {
            stat_cap,
            wall: Duration::from_secs(5),
            grace: MTIME_GRACE,
        }
    }

    fn touch(path: &Path, when: SystemTime) {
        let file = fs::OpenOptions::new()
            .read(true)
            .open(path)
            .unwrap_or_else(|err| panic!("open {}: {err}", path.display()));
        file.set_modified(when)
            .unwrap_or_else(|err| panic!("mtime {}: {err}", path.display()));
    }

    fn stamp(root: &Path, indexed_at: SystemTime) -> IndexStamp {
        IndexStamp {
            prefix: "ok-knowledge".into(),
            run_id: "run-20261023T234652Z-2c98-0000".into(),
            root: root.display().to_string(),
            indexed_at,
            indexed_at_raw: "2026-10-23T23:46:52Z".into(),
        }
    }

    fn hint(
        root: &Path,
        indexed_at: SystemTime,
        cap: u64,
        files: &[CatalogFile],
    ) -> Option<StalenessHint> {
        hint_for_stamp(&stamp(root, indexed_at), &limits(cap), || files.to_vec())
    }

    #[test]
    fn a_page_added_after_the_index_is_named_and_the_search_is_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let indexed_at = SystemTime::now() - Duration::from_secs(24 * 3600);
        let old = indexed_at - Duration::from_secs(24 * 3600);
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/old.md"), "yesterday\n").unwrap();
        touch(&root.join("docs/old.md"), old);
        touch(&root.join("docs"), old);
        touch(root, old);
        fs::write(root.join("docs/page.md"), "created the next day\n").unwrap();

        let found = hint(root, indexed_at, STAT_CAP, &[]).expect("newer page");
        let line = found.cli_line();
        assert_eq!(found.change, "newer");
        assert_eq!(found.code, "index_stale");
        assert!(line.starts_with("xerj search: "), "{line}");
        // #2426: `xerj def` prints the same warning under its own name.
        let def_line = found.cli_line_for("def");
        assert_eq!(
            def_line.strip_prefix("xerj def: "),
            line.strip_prefix("xerj search: ")
        );
        assert!(line.contains("docs/page.md"), "{line}");
        assert!(line.contains("2026-10-23T23:46:52Z"), "{line}");
        assert!(line.contains("run-20261023T234652Z-2c98-0000"), "{line}");
        assert!(
            line.contains("xerj autoindex ") && line.contains("--prefix ok-knowledge"),
            "{line}"
        );
        assert!(
            !line.to_ascii_lowercase().contains("refus"),
            "a stale index is a hint, not a refusal: {line}"
        );
    }

    #[test]
    fn newest_directory_is_visited_before_the_cap_is_spent_on_old_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let indexed_at = SystemTime::now() - Duration::from_secs(24 * 3600);
        let old = indexed_at - Duration::from_secs(24 * 3600);
        fs::create_dir_all(root.join("old")).unwrap();
        for i in 0..30 {
            let path = root.join(format!("old/f{i}.txt"));
            fs::write(&path, "old\n").unwrap();
            touch(&path, old);
        }
        touch(&root.join("old"), old);
        fs::create_dir_all(root.join("fresh")).unwrap();
        fs::write(root.join("fresh/page.md"), "new\n").unwrap();

        let found = hint(root, indexed_at, 4, &[]).expect("cap 4 reaches fresh/page.md");
        assert_eq!(found.path, "fresh/page.md", "{found:?}");
        assert!(
            hint(root, indexed_at, 3, &[]).is_none(),
            "three stats cover the root and its two children and stop before the new page"
        );
    }

    #[test]
    fn an_unchanged_tree_and_ignored_or_hidden_writes_stay_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let indexed_at = SystemTime::now() - Duration::from_secs(24 * 3600);
        let old = indexed_at - Duration::from_secs(24 * 3600);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        touch(&root.join("src/lib.rs"), old);
        touch(&root.join(".gitignore"), old);
        touch(&root.join("src"), old);
        touch(root, old);

        assert!(hint(root, indexed_at, STAT_CAP, &[]).is_none());

        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target/foo.rs"), "build output\n").unwrap();
        fs::write(root.join("debug.log"), "noise\n").unwrap();
        assert!(
            hint(root, indexed_at, STAT_CAP, &[]).is_none(),
            "hidden, default-ignored, and gitignored writes are not the corpus"
        );
    }

    #[test]
    fn a_marker_generated_directory_is_not_a_stale_page() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let indexed_at = SystemTime::now() - Duration::from_secs(24 * 3600);
        let old = indexed_at - Duration::from_secs(24 * 3600);
        fs::create_dir_all(root.join("ProjectSettings")).unwrap();
        fs::write(
            root.join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 1\n",
        )
        .unwrap();
        fs::write(root.join("README.md"), "notes\n").unwrap();
        touch(&root.join("ProjectSettings/ProjectVersion.txt"), old);
        touch(&root.join("README.md"), old);
        touch(&root.join("ProjectSettings"), old);
        touch(root, old);
        fs::create_dir_all(root.join("Library")).unwrap();
        fs::write(root.join("Library/cache.bin"), "generated\n").unwrap();
        assert!(hint(root, indexed_at, STAT_CAP, &[]).is_none());
    }

    #[test]
    fn a_removed_indexed_file_is_a_hint_and_a_removed_ignored_tree_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let indexed_at = SystemTime::now() - Duration::from_secs(24 * 3600);
        let old = indexed_at - Duration::from_secs(24 * 3600);
        let fresh = SystemTime::now();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/keep.md"), "stay\n").unwrap();
        touch(&root.join("docs/keep.md"), old);
        touch(&root.join("docs"), fresh);
        touch(root, old);
        let files = vec![
            CatalogFile {
                path: "docs/gone.md".into(),
                status: Some("indexed".into()),
            },
            CatalogFile {
                path: "docs/keep.md".into(),
                status: Some("indexed".into()),
            },
            CatalogFile {
                path: "target/foo.rs".into(),
                status: Some("junk".into()),
            },
            CatalogFile {
                path: "../outside.txt".into(),
                status: Some("indexed".into()),
            },
        ];
        let found = hint(root, indexed_at, STAT_CAP, &files).expect("deleted page");
        assert_eq!(found.change, "deleted");
        assert_eq!(found.path, "docs/gone.md");
        let line = found.cli_line();
        assert!(line.contains("no longer in that folder"), "{line}");
        assert!(line.contains("Reindex with:"), "{line}");
        assert!(!line.to_ascii_lowercase().contains("refus"), "{line}");

        // The directory change is explained by a newer ignored child, so a
        // missing junk path is not reported.
        let explained = tempfile::tempdir().unwrap();
        let root = explained.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "fn a() {}\n").unwrap();
        touch(&root.join("src/lib.rs"), old);
        touch(&root.join("src"), old);
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target/out.rlib"), "bin\n").unwrap();
        assert!(hint(root, indexed_at, STAT_CAP, &files).is_none());
    }

    #[test]
    fn a_mtime_inside_the_grace_window_is_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let indexed_at = SystemTime::now() - Duration::from_secs(60);
        fs::write(root.join("page.md"), "same second\n").unwrap();
        touch(&root.join("page.md"), indexed_at + Duration::from_secs(1));
        touch(root, indexed_at);
        assert!(hint(root, indexed_at, STAT_CAP, &[]).is_none());
    }

    #[test]
    fn a_missing_root_produces_no_hint() {
        let stamp = IndexStamp {
            prefix: "ok-knowledge".into(),
            run_id: "run".into(),
            root: "/no/such/xerj-staleness-root-2345".into(),
            indexed_at: SystemTime::now() - Duration::from_secs(3600),
            indexed_at_raw: "2026-10-23T23:46:52Z".into(),
        };
        assert!(hint_for_stamp(&stamp, &limits(8), Vec::new).is_none());
    }

    #[test]
    fn latest_stamp_prefers_the_summary_time_and_this_prefix() {
        let runs = vec![
            json!({
                "doc_kind": "run",
                "prefix": "ok-knowledge",
                "root": "/old",
                "started": "2026-10-22T00:00:00Z",
                "run_id": "run-old"
            }),
            json!({
                "doc_kind": "run",
                "prefix": "other",
                "root": "/other",
                "started": "2026-10-25T00:00:00Z",
                "run_id": "run-other"
            }),
            json!({
                "doc_kind": "run",
                "prefix": "ok-knowledge",
                "root": "/corpus",
                "started": "2026-10-23T23:00:00Z",
                "summary_generated_at": "2026-10-23T23:46:52Z",
                "run_id": "run-20261023T234652Z-2c98-0000"
            }),
            json!({
                "doc_kind": "run",
                "prefix": "ok-knowledge",
                "root": "",
                "started": "2026-10-24T00:00:00Z",
                "run_id": "run-blank-root"
            }),
        ];
        let stamp = latest_stamp(&runs, "ok-knowledge").unwrap();
        assert_eq!(stamp.root, "/corpus");
        assert_eq!(stamp.indexed_at_raw, "2026-10-23T23:46:52Z");
        assert_eq!(stamp.run_id, "run-20261023T234652Z-2c98-0000");
        assert!(latest_stamp(&runs, "missing").is_none());
    }

    #[test]
    fn attach_appends_to_existing_hints_and_leaves_hits_in_place() {
        let hint = StalenessHint {
            code: HINT_CODE,
            reason: "reindex please".into(),
            indexed_at: "2026-10-23T23:46:52Z".into(),
            root: "/corpus".into(),
            run_id: "run-1".into(),
            prefix: "ok-knowledge".into(),
            path: "docs/page.md".into(),
            change: "newer",
        };
        let mut resp = json!({
            "_xerj": {"hints": [{"code": "lexical_on_semantic_text", "reason": "lexical"}]},
            "hits": {"hits": [{"_id": "1"}]}
        });
        attach(&mut resp, &hint);
        attach(&mut resp, &hint);
        let hints = resp
            .pointer("/_xerj/hints")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[1]["code"], "index_stale");
        assert_eq!(hints[1]["path"], "docs/page.md");
        assert_eq!(
            resp.pointer("/hits/hits/0/_id").and_then(Value::as_str),
            Some("1")
        );

        let merged = merge_response_json(r#"{"hits":{"hits":[]}}"#, &hint);
        let parsed: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(
            parsed
                .pointer("/_xerj/hints/0/change")
                .and_then(Value::as_str),
            Some("newer")
        );
        assert_eq!(merge_response_json("not-json", &hint), "not-json");
    }

    #[test]
    fn a_closed_catalog_port_is_silence() {
        assert!(check("http://127.0.0.1:1", None, "ok-knowledge").is_none());
    }

    /// One catalog answer on `listener`, sent `delay` after the request.
    fn serve_runs(
        listener: std::net::TcpListener,
        delay: Duration,
        runs: Value,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{Read, Write};
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf);
            std::thread::sleep(delay);
            let body = json!({"hits": {"hits": runs}}).to_string();
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        })
    }

    fn tree_with_a_page_newer_than_its_run() -> (tempfile::TempDir, Value) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("docs")).unwrap();
        fs::write(dir.path().join("docs/page.md"), "created after the run\n").unwrap();
        let run = run_doc(
            "ok-knowledge",
            &dir.path().display().to_string(),
            "2026-10-23T23:46:52Z",
        );
        (dir, json!([{"_source": run}]))
    }

    /// The deadline drops a late answer, not every answer: a catalog that
    /// replies at once still names the newer page.
    #[test]
    fn a_prompt_catalog_yields_the_hint_inside_the_deadline() {
        let (_dir, runs) = tree_with_a_page_newer_than_its_run();
        let listener = crate::test_loopback::bind();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = serve_runs(listener, Duration::ZERO, runs);
        // A loaded test machine gets more than HINT_DEADLINE; the path is
        // the same.
        let found = spawn_check_within(&url, None, "ok-knowledge", Duration::from_secs(10))
            .finish()
            .expect("newer page");
        assert_eq!(found.change, "newer");
        assert!(found.cli_line().contains("docs/page.md"));
        server.join().unwrap();
    }

    /// The same tree and catalog, answered after the deadline: no hint, and
    /// the caller is released at the deadline, not at the answer.
    #[test]
    fn a_late_catalog_is_dropped_at_the_deadline() {
        let (_dir, runs) = tree_with_a_page_newer_than_its_run();
        let listener = crate::test_loopback::bind();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = serve_runs(listener, Duration::from_millis(600), runs);
        let started = Instant::now();
        let pending = spawn_check_within(&url, None, "ok-knowledge", HINT_DEADLINE);
        assert!(pending.finish().is_none());
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "the caller waited {:?}",
            started.elapsed()
        );
        server.join().unwrap();
    }

    /// A walk that starts with no time left reports nothing, even with a
    /// newer page in the first directory.
    #[test]
    fn a_spent_wall_clock_is_quiet() {
        let (dir, _) = tree_with_a_page_newer_than_its_run();
        let indexed_at = SystemTime::now() - Duration::from_secs(24 * 3600);
        let spent = WalkLimits {
            wall: Duration::ZERO,
            ..limits(STAT_CAP)
        };
        assert!(hint_for_stamp(&stamp(dir.path(), indexed_at), &spent, Vec::new).is_none());
        let found = hint(dir.path(), indexed_at, STAT_CAP, &[]).expect("newer page");
        assert_eq!(found.change, "newer");
    }
}
