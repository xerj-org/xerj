//! `xerj ask <folder> "<question>"` (#1800): index a local folder with the
//! `xerj autoindex` pipeline, then answer from it with `xerj search`.
//!
//! Composition, not a second pipeline:
//! - the node: an answering `--url` is used as is; a stopped loopback node is
//!   started again ([`xerj_common::localnode::ensure_for_url`]); with none
//!   recorded, a fresh one is booted the way `xerj brain` boots one
//!   ([`crate::brain::boot_server`]).
//! - indexing: the same binary's `autoindex <folder>` as a child process. Its
//!   stdout (plan, summary, `xerj-done`) goes to this command's stderr, so
//!   stdout carries only the answer. A folder whose index is current is not
//!   handed to autoindex at all ([`folder_freshness`]): the re-run resumed
//!   from the journal and indexed nothing, but still walked, resumed and
//!   finalized for 1.9 s (2,244 files) to 2.9 s (7,091 files) per question.
//!   `--no-reindex` skips the check too. The autoindex defaults are kept as they
//!   are: on 2026-11-22 its `--no-graph` route spent minutes sealing source
//!   snapshots at under 10 KB/s on a 6 MB folder the default route indexed
//!   in 162 s on the same machine.
//! - the answer: the same binary's `search` over the folder's own prefix, so
//!   ranking, `file:line` citations and the lexical-embedder note are the
//!   ones `xerj search` prints.
//!
//! A folder the catalog already holds (under `ax`, or any other prefix) is
//! answered from that index. Only a folder with no index gets a new prefix
//! (`ask-<hash>-<name>`), because one prefix is one source folder in
//! autoindex.
//!
//! `xerj ask <folder>` searches `<prefix>-*`. Another folder indexed under a
//! longer prefix (`ax-notes` beside `ax`) is inside that pattern, so the last
//! line names the pattern and every indexed folder it holds
//! ([`answered_from_line`]), and a prefix that holds only this folder is
//! preferred when the folder has two.
//!
//! `xerj "<question>"` and `xerj ask "<question>"` with no folder: when the
//! working directory is inside an indexed folder, [`local_request`] prints
//! that index's passages first and then the hub's answer, each block ending
//! with its own `answered from:` line. The hub is always asked, so a question
//! about a hub corpus still gets the hub answer. `--json` and every hub flag
//! skip the local half, so the JSON shape does not depend on the directory.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use xerj_autoindex::esclient::Es;
use xerj_autoindex::staleness::{self, IndexStamp, WalkLimits};
use xerj_common::localauth;
use xerj_common::localnode;
use xerj_hub::ask::{EXIT_HUB_UNAVAILABLE, EXIT_NEEDS_DECISION, EXIT_NO_ANSWER, EXIT_OK};

pub const USAGE: &str = "usage: xerj ask <folder> \"<question>\" [options]

Indexes the folder (the `xerj autoindex` pipeline), then answers from it with
cited passages (`xerj search`). A folder that is already indexed, under any
prefix, is answered from that index; it is indexed again only when a file in
it is newer than the index or was removed, and then only what changed.
The folder needs a path separator (./notes, ~/docs, /srv/data) unless the
question is a single quoted argument.

options:
  --url <node>        the node to index into (default: XERJ_URL, then the local
                      node; a stopped local node is started, and with none on
                      record a new one is booted)
  --data-dir <dir>    data dir for a node this command boots (default ~/.xerj/ask)
  --api-key <key>     node credential (default: XERJ_API_KEY, then the local
                      node's admin key)
  --prefix <p>        index prefix (default: the prefix the folder is already
                      indexed under, else ask-<hash>-<folder name>)
  -k <n>              passages to return (default 5)
  --json              print the search response as JSON (the source line then
                      goes to stderr)
  --fresh             rebuild the folder's index from scratch
  --no-reindex        answer from what is already indexed, without the
                      changed-file check
  --yes               approve a large folder's indexing plan up front

The last line names what was searched: answered from: local index <prefix>-*
(<folder>), plus any other indexed folder that pattern also holds.

exit codes: those of `xerj search` (0 answered, 1 nothing matched); 2 usage;
4 the folder is large enough that autoindex stopped to ask first (run the
printed `xerj autoindex` command, then ask again); otherwise the failing
step's code.";

/// One `xerj ask <folder>` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderAsk {
    pub root: PathBuf,
    pub question: String,
    pub url: Option<String>,
    pub api_key: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub prefix: Option<String>,
    pub k: Option<usize>,
    pub json: bool,
    pub fresh: bool,
    pub no_reindex: bool,
    pub yes: bool,
}

/// `~` and `~/…` against the home directory; anything else unchanged.
fn expand_home(arg: &str) -> PathBuf {
    if arg == "~" || arg.starts_with("~/") {
        if let Some(home) = xerj_common::home::home_dir() {
            return home.join(arg.trim_start_matches('~').trim_start_matches('/'));
        }
    }
    PathBuf::from(arg)
}

/// True when the argument reads as a path, not a word of a question.
fn looks_like_path(arg: &str) -> bool {
    arg == "."
        || arg == ".."
        || arg.starts_with('~')
        || arg.contains('/')
        || arg.contains(std::path::MAIN_SEPARATOR)
}

/// The folder form of `xerj ask`, if `args` (what follows `ask`) is one.
///
/// `None` hands the arguments to the hub ask unchanged. The first argument
/// must be an existing directory, and it is only taken as the folder when it
/// reads as a path (`./src`, `~/notes`) or the question is one quoted
/// argument (`xerj ask notes "what changed"`). Without either, an unquoted
/// question whose first word happens to name a directory in the working
/// directory stays a hub question.
pub fn folder_request(args: &[String]) -> Option<Result<FolderAsk, String>> {
    let first = args.first()?;
    if first.starts_with('-') {
        return None;
    }
    let root = expand_home(first);
    if !root.is_dir() {
        return None;
    }
    let path_like = looks_like_path(first);
    match parse_rest(root, &args[1..]) {
        Ok((ask, words)) => match words {
            0 if path_like => Some(Err("a question is required".to_string())),
            0 => None,
            1 => Some(Ok(ask)),
            _ if path_like => Some(Ok(ask)),
            _ => None,
        },
        Err(e) if path_like => Some(Err(e)),
        Err(_) => None,
    }
}

/// Parse the options and question words after the folder. Returns the
/// request and how many question words there were.
fn parse_rest(root: PathBuf, args: &[String]) -> Result<(FolderAsk, usize), String> {
    let mut ask = FolderAsk {
        root,
        question: String::new(),
        url: None,
        api_key: None,
        data_dir: None,
        prefix: None,
        k: None,
        json: false,
        fresh: false,
        no_reindex: false,
        yes: false,
    };
    let mut words: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut value = |name: &str| -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match flag {
            "-h" | "--help" => return Err("help".to_string()),
            "--url" => ask.url = Some(value("--url")?),
            "--api-key" => ask.api_key = Some(value("--api-key")?),
            "--data-dir" => ask.data_dir = Some(expand_home(&value("--data-dir")?)),
            "--prefix" => ask.prefix = Some(value("--prefix")?),
            "-k" => {
                let v = value("-k")?;
                match v.parse::<usize>() {
                    Ok(n) if n >= 1 => ask.k = Some(n),
                    _ => return Err(format!("-k must be a positive number, got '{v}'")),
                }
            }
            "--json" => ask.json = true,
            "--fresh" => ask.fresh = true,
            "--no-reindex" => ask.no_reindex = true,
            "--yes" => ask.yes = true,
            xerj_common::feedback::DISABLE_FLAG => {}
            f if f.starts_with('-') => {
                return Err(format!("unknown flag '{f}' for a folder question"))
            }
            word => words.push(word),
        }
        i += 1;
    }
    ask.question = words.join(" ");
    Ok((ask, words.len()))
}

/// `ask-<8 hex of the canonical path>-<folder name>`: one prefix per folder,
/// and no two folders' prefixes start one another (the hash is fixed width and
/// comes first).
pub fn default_prefix(root: &Path) -> String {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let digest = xerj_common::hub_evidence::sha256(canonical.to_string_lossy().as_bytes());
    let mut name = xerj_autoindex::dataset::sanitize_slug(
        &canonical
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    name.truncate(24);
    let name = name.trim_end_matches('-');
    if name.is_empty() {
        format!("ask-{}", &digest[..8])
    } else {
        format!("ask-{}-{name}", &digest[..8])
    }
}

fn default_data_dir() -> PathBuf {
    xerj_common::home::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xerj")
        .join("ask")
}

/// Entry point for what [`folder_request`] matched: run the request, or
/// print usage (exit 0 for `--help`, 2 for a usage error).
pub fn run_cli(req: Result<FolderAsk, String>) -> i32 {
    let req = match req {
        Ok(req) if !req.question.trim().is_empty() => req,
        Ok(_) => {
            eprintln!("xerj ask: a question is required\n\n{USAGE}");
            return 2;
        }
        Err(e) if e == "help" => {
            println!("{USAGE}");
            return 0;
        }
        Err(e) => {
            eprintln!("xerj ask: {e}\n\n{USAGE}");
            return 2;
        }
    };
    match run(req) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("xerj ask: {e:#}");
            1
        }
    }
}

/// The node `run` talks to, and the key it uses.
struct Node {
    url: String,
    api_key: Option<String>,
}

fn resolve_node(req: &FolderAsk) -> Result<Node> {
    let url = req
        .url
        .clone()
        .or_else(|| std::env::var("XERJ_URL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(localnode::default_url)
        .trim_end_matches('/')
        .to_string();
    let mut booted_dir: Option<PathBuf> = None;
    if !localnode::url_serving(&url) {
        if !localauth::url_is_loopback(&url) {
            bail!("no xerj node answers at {url}, and only a local node can be started from here");
        }
        if localnode::autostart_disabled() {
            bail!(
                "no xerj node answers at {url} and {} is set, so none is started",
                localnode::NO_AUTOSTART_ENV
            );
        }
        // An explicit --data-dir means "this node", so the recorded one for the
        // port is not started in its place.
        let restarted = if req.data_dir.is_none() {
            match localnode::ensure_for_url(&url) {
                Ok(Some(started)) => {
                    eprintln!("xerj ask: {}", started.sentence());
                    true
                }
                Ok(None) => localnode::url_serving(&url),
                Err(reason) => {
                    eprintln!("xerj ask: {reason}");
                    false
                }
            }
        } else {
            false
        };
        if !restarted {
            let data_dir = req.data_dir.clone().unwrap_or_else(default_data_dir);
            let port = localauth::xerj_url_port(&url);
            let booted = crate::brain::boot_server(&data_dir, port, "ask")?;
            eprintln!(
                "xerj ask: booted a xerj node (pid {}) on port {port}; data: {}, log: {}",
                booted.pid,
                data_dir.display(),
                booted.log_path.display()
            );
            crate::brain::wait_ready(&Es::new(&url, None)?, &booted)?;
            booted_dir = Some(data_dir);
        }
    }
    let api_key = req
        .api_key
        .clone()
        .or_else(|| std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty()))
        .or_else(|| {
            booted_dir.as_ref().and_then(|dir| {
                std::fs::read_to_string(dir.join("admin.key"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
        })
        .or_else(|| {
            localauth::url_is_loopback(&url)
                .then(|| localauth::discover_local_admin_key_for_url_with_origin(&url))
                .flatten()
                .map(|found| found.key)
        });
    Ok(Node { url, api_key })
}

/// The same binary, with the node's key in its environment rather than on
/// its command line.
fn child(exe: &Path, node: &Node) -> Command {
    let mut command = Command::new(exe);
    command.env_remove("XERJ_URL");
    match &node.api_key {
        Some(key) => command.env("XERJ_API_KEY", key),
        None => command.env_remove("XERJ_API_KEY"),
    };
    command
}

/// Limits for the changed-file check that stands in for an autoindex re-run.
/// No stat cap: the check has to see the whole folder to call it current, so
/// only the wall clock stops it, and a check that ran that long proves
/// nothing ([`Freshness::Unknown`]). No grace either: the stale-index hint
/// allows two seconds so it does not warn about a file saved as the run
/// ended, but here that file would be answered from its old text, and a
/// needless re-run only costs time.
const FRESH_WALK: WalkLimits = WalkLimits {
    stat_cap: u64::MAX,
    wall: Duration::from_secs(3),
    grace: Duration::ZERO,
};

/// Catalog run documents read to find a folder's index.
const RUN_PAGE: usize = 500;

/// The newest `doc_kind: run` documents in the node's autoindex catalog,
/// newest first (run ids sort by time, the order the stale-index hint reads
/// them in). `root` is not a mapped catalog field, so the runs are filtered
/// here, not in the query. A node with no catalog, or a failed read, is no
/// runs.
fn catalog_runs(es: &Es) -> Vec<Value> {
    let mut body = json!({
        "size": RUN_PAGE,
        "sort": [{"_id": "desc"}],
        "_source": [
            "prefix",
            "root",
            "started",
            "summary_generated_at",
            "run_id",
            "doc_kind",
            "records_total"
        ],
        "query": {"bool": {"filter": [{"term": {"doc_kind": "run"}}]}}
    });
    let index = xerj_autoindex::catalog::CATALOG_INDEX;
    let page = es.search_present(index, &body).or_else(|_| {
        // A node that refuses the `_id` sort still answers unsorted.
        if let Some(obj) = body.as_object_mut() {
            obj.remove("sort");
        }
        es.search_present(index, &body)
    });
    page.ok()
        .flatten()
        .and_then(|page| {
            page.pointer("/hits/hits")
                .and_then(Value::as_array)
                .cloned()
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|hit| hit.get("_source").cloned())
        .collect()
}

/// The newest run of every prefix in `runs` that indexed something. A run
/// that recorded zero records is not an index to answer from.
fn latest_stamps(runs: &[Value]) -> Vec<IndexStamp> {
    let indexed: Vec<Value> = runs
        .iter()
        .filter(|run| run.get("records_total").and_then(Value::as_u64) != Some(0))
        .cloned()
        .collect();
    let prefixes: std::collections::BTreeSet<&str> = indexed
        .iter()
        .filter_map(|run| run.get("prefix").and_then(Value::as_str))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    prefixes
        .into_iter()
        .filter_map(|p| staleness::latest_stamp(&indexed, p))
        .map(|stamp| since_run_start(&indexed, stamp))
        .collect()
}

/// Move a stamp from the end of its run back to the start of it.
///
/// [`staleness::latest_stamp`] stamps a run with `summary_generated_at`, its
/// end. A file saved while the run was going, after autoindex had read it,
/// is older than that and would never look changed. Measured from `started`
/// it does, and the re-run it causes starts later, so it is asked for once.
fn since_run_start(runs: &[Value], mut stamp: IndexStamp) -> IndexStamp {
    let text = |run: &Value, key: &str| {
        run.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let started = runs
        .iter()
        .filter(|run| text(run, "prefix") == stamp.prefix && text(run, "run_id") == stamp.run_id)
        .filter(|run| text(run, "summary_generated_at") == stamp.indexed_at_raw)
        .filter_map(|run| staleness::parse_time(&text(run, "started")))
        .min();
    if let Some(started) = started.filter(|at| *at < stamp.indexed_at) {
        stamp.indexed_at = started;
    }
    stamp
}

/// The newer of two stamps; on a tie the default autoindex prefix, then the
/// prefix that sorts first, so the choice does not depend on hit order.
fn newer_stamp(a: IndexStamp, b: IndexStamp) -> IndexStamp {
    let default = xerj_autoindex::search::DEFAULT_SEARCH_PREFIX;
    let key = |s: &IndexStamp| (s.indexed_at, s.prefix == default);
    match key(&a).cmp(&key(&b)) {
        std::cmp::Ordering::Greater => a,
        std::cmp::Ordering::Less => b,
        std::cmp::Ordering::Equal if a.prefix <= b.prefix => a,
        std::cmp::Ordering::Equal => b,
    }
}

/// Every indexed folder `xerj search --prefix <prefix>` reads, as
/// `(prefix, folder)`: `prefix` itself first, then each longer prefix inside
/// `<prefix>-*` (`ax-notes` is inside `ax-*`), by name. Each prefix counts
/// with the folder of its latest run, whatever that run recorded.
pub fn pattern_roots(runs: &[Value], prefix: &str) -> Vec<(String, String)> {
    let nested = format!("{prefix}-");
    let prefixes: std::collections::BTreeSet<&str> = runs
        .iter()
        .filter_map(|run| run.get("prefix").and_then(Value::as_str))
        .map(str::trim)
        .filter(|p| *p == prefix || p.starts_with(&nested))
        .collect();
    let mut roots: Vec<(String, String)> = prefixes
        .into_iter()
        .filter_map(|p| staleness::latest_stamp(runs, p))
        .map(|stamp| (stamp.prefix, stamp.root.trim().to_string()))
        .collect();
    roots.sort_by_key(|(p, _)| (p != prefix, p.clone()));
    roots
}

/// True when `<stamp.prefix>-*` holds no indexed folder but `stamp.root`.
fn holds_only_its_folder(runs: &[Value], stamp: &IndexStamp) -> bool {
    pattern_roots(runs, &stamp.prefix)
        .iter()
        .all(|(_, root)| root == stamp.root.trim())
}

/// Of several indexes of one folder, the newest of those whose pattern holds
/// only that folder; when every one also holds another folder, the newest.
fn pick_index(runs: &[Value], found: Vec<IndexStamp>) -> Option<IndexStamp> {
    let (only, shared): (Vec<IndexStamp>, Vec<IndexStamp>) = found
        .into_iter()
        .partition(|stamp| holds_only_its_folder(runs, stamp));
    only.into_iter()
        .reduce(newer_stamp)
        .or_else(|| shared.into_iter().reduce(newer_stamp))
}

/// The index `root` is already in: among the prefixes whose latest run
/// recorded exactly this folder, the newest that searches only this folder
/// ([`pick_index`]). With `prefix`, only that one.
pub fn index_of_folder(runs: &[Value], root: &Path, prefix: Option<&str>) -> Option<IndexStamp> {
    let found = latest_stamps(runs)
        .into_iter()
        .filter(|stamp| Path::new(stamp.root.trim()) == root)
        .filter(|stamp| prefix.is_none_or(|p| stamp.prefix == p))
        .collect();
    pick_index(runs, found)
}

/// The index that covers `dir`: the deepest indexed folder that is `dir` or
/// one of its parents, chosen among its prefixes as [`index_of_folder`] does.
pub fn index_covering(runs: &[Value], dir: &Path) -> Option<IndexStamp> {
    let depth = |stamp: &IndexStamp| Path::new(stamp.root.trim()).components().count();
    let covering: Vec<IndexStamp> = latest_stamps(runs)
        .into_iter()
        .filter(|stamp| {
            let root = Path::new(stamp.root.trim());
            root.is_absolute() && dir.starts_with(root)
        })
        .collect();
    let deepest = covering.iter().map(depth).max()?;
    let found = covering
        .into_iter()
        .filter(|stamp| depth(stamp) == deepest)
        .collect();
    pick_index(runs, found)
}

/// What the changed-file check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Freshness {
    /// Every admitted file is older than the index and no folder lost one.
    Fresh,
    /// A file is newer than the index, or a folder changed with no newer
    /// file in it (a removal or a rename). The string says which.
    Changed(String),
    /// The check ran out of time before it saw the whole folder.
    Unknown,
}

/// Compare the folder to the run that indexed it, with the ignore rules and
/// the mtime walk `xerj search` uses for its stale-index hint
/// ([`staleness::hint_for_stamp`]), then with [`changed_folder`]. Metadata
/// only: no file is read and nothing is sent to the node.
///
/// A folder whose own mtime is newer than the index is reported as changed
/// without asking the catalog which path is gone: autoindex settles that,
/// and a wrong "changed" costs one re-run while a wrong "fresh" would answer
/// from a removed page.
pub fn folder_freshness(stamp: &IndexStamp, limits: &WalkLimits) -> Freshness {
    let started = Instant::now();
    let Ok(root) = Path::new(stamp.root.trim()).canonicalize() else {
        return Freshness::Unknown;
    };
    if !root.is_dir() {
        return Freshness::Unknown;
    }
    let mut removal = false;
    let hint = staleness::hint_for_stamp(stamp, limits, || {
        removal = true;
        Vec::new()
    });
    if let Some(hint) = hint {
        return Freshness::Changed(format!("`{}` is newer than the index", hint.path));
    }
    if removal {
        return Freshness::Changed("a file was removed or renamed".to_string());
    }
    if started.elapsed() >= limits.wall {
        return Freshness::Unknown;
    }
    match changed_folder(&root, stamp.indexed_at, limits, started) {
        FolderScan::Changed(rel) => Freshness::Changed(format!(
            "folder `{rel}` changed after the index (a file in it was added, removed or renamed)"
        )),
        FolderScan::Same => Freshness::Fresh,
        FolderScan::OutOfTime => Freshness::Unknown,
    }
}

/// What [`changed_folder`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FolderScan {
    /// This admitted folder (root-relative, `.` for the root) is newer.
    Changed(String),
    Same,
    OutOfTime,
}

/// Deepest folder level the scan descends to, as in the stale-index walk.
const MAX_FOLDER_DEPTH: usize = 64;

/// The first admitted folder (the root included) whose mtime is newer than
/// `indexed_at`.
///
/// The stale-index walk does not count a folder as changed when any child of
/// it, a hidden or ignored one included, is newer: that walk only feeds a
/// hint. `git rm notes.md && git commit` changes the folder and `.git` at
/// once, so that walk called the folder current and `xerj ask` answered from
/// the removed file. A folder's mtime moves only when an entry in it is
/// added, removed or renamed, so here any newer admitted folder is a change,
/// whatever its children are. Folders only: the entry type comes from the
/// directory listing and only folders are stat'd.
fn changed_folder(
    root: &Path,
    indexed_at: std::time::SystemTime,
    limits: &WalkLimits,
    started: Instant,
) -> FolderScan {
    use xerj_autoindex::ignore_rules::{IgnoreOptions, IgnoreStack};
    let newer = |dir: &Path| {
        std::fs::symlink_metadata(dir)
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| {
                at.duration_since(indexed_at)
                    .is_ok_and(|age| age > limits.grace)
            })
    };
    let mut stack = IgnoreStack::new(root, IgnoreOptions::default());
    let mut pending: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = pending.pop() {
        if started.elapsed() >= limits.wall {
            return FolderScan::OutOfTime;
        }
        if newer(&dir) {
            let rel = dir
                .strip_prefix(root)
                .ok()
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .filter(|rel| !rel.is_empty())
                .unwrap_or_else(|| ".".to_string());
            return FolderScan::Changed(rel);
        }
        if depth >= MAX_FOLDER_DEPTH {
            continue;
        }
        stack.truncate_to(depth);
        stack.enter_dir(&dir, depth);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // Hidden names are skipped as the walk skips them.
            if entry.file_name().as_encoded_bytes().first() == Some(&b'.') {
                continue;
            }
            // A symlink's type is the link, so a linked folder is not entered.
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path();
            if stack.skip_dir(&path).is_some() {
                continue;
            }
            pending.push((path, depth + 1));
        }
    }
    FolderScan::Same
}

fn run(req: FolderAsk) -> Result<i32> {
    let t0 = Instant::now();
    let root = req
        .root
        .canonicalize()
        .with_context(|| format!("read folder {}", req.root.display()))?;
    if let Some(reason) = req
        .prefix
        .as_deref()
        .and_then(xerj_autoindex::dataset::index_prefix_error)
    {
        bail!("{reason}");
    }
    if req.no_reindex && req.fresh {
        bail!("--no-reindex and --fresh contradict each other");
    }
    let node = resolve_node(&req)?;
    let exe = std::env::current_exe().context("locate the xerj binary")?;
    let t_node = t0.elapsed();
    // One catalog read answers both "which prefix holds this folder" and
    // "when was it indexed". A folder autoindex already put under `ax` is
    // answered from `ax`, not indexed a second time under `ask-<hash>`.
    let es = Es::new(&node.url, node.api_key.clone())?;
    let runs = catalog_runs(&es);
    let known = index_of_folder(&runs, &root, req.prefix.as_deref());
    let prefix = match (&req.prefix, &known) {
        (Some(prefix), _) => prefix.clone(),
        (None, Some(stamp)) => stamp.prefix.clone(),
        (None, None) => default_prefix(&root),
    };
    let search_command = || {
        let mut search = child(&exe, &node);
        search
            .arg("search")
            .args(["--url", &node.url, "--prefix", &prefix]);
        if let Some(k) = req.k {
            search.args(["-k", &k.to_string()]);
        }
        if req.json {
            search.arg("--json");
        }
        search.arg(&req.question);
        search.stdin(Stdio::null());
        search
    };
    let mut answered: Option<std::process::Output> = None;
    let mut t_check = Duration::ZERO;
    let mut t_indexing = Duration::ZERO;
    if !req.no_reindex {
        let reason = match &known {
            _ if req.fresh => Some("--fresh".to_string()),
            None => Some("no index of this folder yet".to_string()),
            Some(stamp) => {
                // The usual case is an unchanged folder, so the search runs
                // beside the changed-file check instead of after it, and its
                // output is held until the check agrees. A changed folder
                // throws that output away and searches again after indexing.
                let early = search_command()
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .ok();
                let fresh = folder_freshness(stamp, &FRESH_WALK);
                t_check = t0.elapsed() - t_node;
                let reason = match fresh {
                    Freshness::Fresh => None,
                    Freshness::Changed(what) => Some(what),
                    Freshness::Unknown => {
                        Some("the changed-file check ran out of time".to_string())
                    }
                };
                match (early, &reason) {
                    (Some(early), None) => answered = early.wait_with_output().ok(),
                    (Some(mut early), Some(_)) => {
                        let _ = early.kill();
                        let _ = early.wait();
                    }
                    (None, _) => {}
                }
                reason
            }
        };
        match reason {
            None => eprintln!(
                "xerj ask: the index of {} (prefix {prefix}) is current; nothing to index",
                root.display()
            ),
            Some(reason) => {
                let began = Instant::now();
                if let Some(code) = index_folder(&exe, &node, &root, &prefix, &req, &reason)? {
                    return Ok(code);
                }
                t_indexing = began.elapsed();
            }
        }
    }
    // A held search ran beside the check, so the check is not added to it.
    let held = answered.is_some();

    let out = match answered {
        Some(out) => out,
        None => search_command()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .context("run xerj search")?,
    };
    let code = out.status.code();
    {
        use std::io::Write;
        let _ = std::io::stderr().write_all(&out.stderr);
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&out.stdout);
        if code == Some(0) {
            // After indexing, the catalog holds this run too.
            let runs = if known.is_some() {
                runs
            } else {
                catalog_runs(&es)
            };
            let line = answered_from_line(&prefix, root.to_string_lossy().as_ref(), &runs);
            if req.json {
                eprintln!("{line}");
            } else {
                if !out.stdout.is_empty() && !out.stdout.ends_with(b"\n") {
                    let _ = stdout.write_all(b"\n");
                }
                let _ = writeln!(stdout, "{line}");
            }
        }
    }
    let total = t0.elapsed();
    eprintln!(
        "xerj ask: time to first answer {:.2}s (node {:.2}s, changed-file check {:.2}s, \
         index {:.2}s, search {:.2}s)",
        total.as_secs_f64(),
        t_node.as_secs_f64(),
        t_check.as_secs_f64(),
        t_indexing.as_secs_f64(),
        (total - t_node)
            .saturating_sub(if held { Duration::ZERO } else { t_check })
            .saturating_sub(t_indexing)
            .as_secs_f64()
    );
    Ok(code.unwrap_or(1))
}

/// A question with no folder and no hub flag: `xerj "<question>"` or
/// `xerj ask "<question>"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAsk {
    pub question: String,
    pub url: Option<String>,
}

/// Passages the local half prints before the hub's answer.
const LOCAL_K: usize = 3;

/// The question, when the arguments allow a local half before the hub.
///
/// `--url` means the same to both halves. `--json` asks the hub alone, so
/// its output keeps the hub Answer shape wherever it runs. Any other flag
/// (`--corpus`, `--def`, `--offline`, `--hub`, ...) names the hub too, and
/// this returns `None`.
pub fn local_request(args: &[String]) -> Option<LocalAsk> {
    let mut ask = LocalAsk {
        question: String::new(),
        url: None,
    };
    let mut words: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--url" => {
                i += 1;
                ask.url = Some(args.get(i)?.clone());
            }
            flag if flag.starts_with('-') => return None,
            word => words.push(word),
        }
        i += 1;
    }
    ask.question = words.join(" ");
    (!ask.question.trim().is_empty()).then_some(ask)
}

/// The source line of a local answer, in the words the hub answer ends with
/// (`answered from: local pack`, `answered from: hosted hub`).
///
/// `xerj search --prefix ax` reads `ax-*`, which also holds a folder indexed
/// under `ax-notes`. The line names the pattern, the folder asked about, and
/// every other indexed folder in that pattern, so it never credits one
/// folder with a passage from another.
pub fn answered_from_line(prefix: &str, root: &str, runs: &[Value]) -> String {
    let others: Vec<String> = pattern_roots(runs, prefix)
        .into_iter()
        .filter(|(p, r)| !(p == prefix && r == root.trim()))
        .map(|(p, r)| format!("{p}: {r}"))
        .collect();
    if others.is_empty() {
        format!("answered from: local index {prefix}-* ({})", root.trim())
    } else {
        format!(
            "answered from: local index {prefix}-* ({}; the same pattern also holds {})",
            root.trim(),
            others.join(", ")
        )
    }
}

/// The local half of a folder-less question, started and not yet read.
struct LocalSearch {
    child: std::process::Child,
    line: String,
    stamp: IndexStamp,
}

/// Start `xerj search` over the index that covers the working directory.
/// `None`: no node is serving (none is started for this), or no index covers
/// the directory.
fn start_local(ask: &LocalAsk) -> Option<LocalSearch> {
    let dir = std::env::current_dir().ok()?.canonicalize().ok()?;
    let url = ask
        .url
        .clone()
        .or_else(|| std::env::var("XERJ_URL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(localnode::default_url)
        .trim_end_matches('/')
        .to_string();
    if !localnode::url_serving(&url) {
        return None;
    }
    let api_key = std::env::var("XERJ_API_KEY")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            localauth::url_is_loopback(&url)
                .then(|| localauth::discover_local_admin_key_for_url_with_origin(&url))
                .flatten()
                .map(|found| found.key)
        });
    let es = Es::new(&url, api_key.clone()).ok()?;
    let runs = catalog_runs(&es);
    let stamp = index_covering(&runs, &dir)?;
    let line = answered_from_line(&stamp.prefix, &stamp.root, &runs);
    let exe = std::env::current_exe().ok()?;
    let node = Node { url, api_key };
    let mut search = child(&exe, &node);
    search
        .arg("search")
        .args(["--url", &node.url, "--prefix", &stamp.prefix])
        .args(["-k", &LOCAL_K.to_string()])
        .arg(&ask.question)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = search.spawn().ok()?;
    Some(LocalSearch { child, line, stamp })
}

/// What the two halves printed, put together: the local passages and their
/// source line, then the hub's answer unchanged. Returns stdout, stderr
/// lines and the exit code.
///
/// - Both answered: both blocks, exit 0; the last line is the hub's.
/// - Only the local half, the hub with no answer (exit 1, 4 or 6): the local
///   block on stdout, the hub's output on stderr, exit 0; the last line is
///   the local source line.
/// - The local half answered, the hub failed (any other exit: 2 usage, 3 a
///   pack failed verification, 5 no hub key): the same output, but the hub's
///   exit code, so a script still sees the failure.
/// - Only the hub, or neither: the hub's output and exit code as they are.
fn compose(
    local_stdout: &[u8],
    local_answered: bool,
    local_line: &str,
    hub: &xerj_hub::ask::AskOutcome,
) -> (String, Vec<String>, i32) {
    let mut out = String::new();
    let mut err: Vec<String> = hub.stderr.clone();
    if !local_answered {
        if !hub.stdout.is_empty() {
            out.push_str(&hub.stdout);
            out.push('\n');
        }
        return (out, err, hub.exit);
    }
    out.push_str(&String::from_utf8_lossy(local_stdout));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(local_line);
    out.push('\n');
    if hub.exit == EXIT_OK {
        if !hub.stdout.is_empty() {
            out.push('\n');
            out.push_str(&hub.stdout);
            out.push('\n');
        }
        return (out, err, EXIT_OK);
    }
    if !hub.stdout.is_empty() {
        err.push(hub.stdout.clone());
    }
    if hub_has_no_answer(hub.exit) {
        err.push(format!(
            "xerj ask: the hub gave no answer (exit {}); the passages above are from the local index only",
            hub.exit
        ));
        return (out, err, EXIT_OK);
    }
    err.push(format!(
        "xerj ask: the hub failed (exit {}); the passages above are from the local index only, \
         and the exit code is the hub's",
        hub.exit
    ));
    (out, err, hub.exit)
}

/// Hub exits that mean "the hub has nothing for this question" and so give
/// way to a local answer: no match (1), several corpora match (4), the hub
/// unreachable (6). Every other exit is a failure a script must still see:
/// usage (2), a pack that failed verification (3), no hub key (5).
fn hub_has_no_answer(exit: i32) -> bool {
    matches!(
        exit,
        EXIT_NO_ANSWER | EXIT_NEEDS_DECISION | EXIT_HUB_UNAVAILABLE
    )
}

/// `xerj ask` with no folder, and the bare `xerj "<question>"`.
///
/// Inside an indexed folder the local index is searched while the hub is
/// asked, and both answers are printed, local first. Before this route
/// existed every such question went to the hub; a local half that answered
/// alone took the hub's answer away (`xerj "how does lz4 frame format work"`
/// in an indexed repo printed a web UI file, 2026-12-09 review), so the hub
/// is still always asked.
pub fn local_then_hub(args: &[String]) -> i32 {
    let Some(mut local) = local_request(args).and_then(|ask| start_local(&ask)) else {
        return xerj_hub::cli::run_ask(args);
    };
    let parsed = match xerj_hub::cli::parse_ask_args(args) {
        Ok(Some(parsed)) => parsed,
        _ => {
            let _ = local.child.kill();
            let _ = local.child.wait();
            return xerj_hub::cli::run_ask(args);
        }
    };
    let hub = xerj_hub::ask::run_ask(&parsed, None);
    let found = local.child.wait_with_output().ok();
    let (local_stdout, local_stderr, local_answered) = match &found {
        Some(found) => (
            found.stdout.as_slice(),
            found.stderr.as_slice(),
            found.status.code() == Some(0) && !found.stdout.is_empty(),
        ),
        None => (&b""[..], &b""[..], false),
    };
    use std::io::Write;
    let _ = std::io::stderr().write_all(local_stderr);
    if local_answered {
        eprintln!(
            "xerj ask: this directory is indexed, so its passages come first, then the hub's \
             answer; for the hub alone: xerj ask --hub \"{}\"",
            parsed.question
        );
    } else {
        eprintln!(
            "xerj ask: no passage for this question in the local index {}-* ({})",
            local.stamp.prefix,
            local.stamp.root.trim()
        );
    }
    let (out, err, code) = compose(local_stdout, local_answered, &local.line, &hub);
    for line in &err {
        eprintln!("{line}");
    }
    let _ = std::io::stdout().write_all(out.as_bytes());
    code
}

/// Run autoindex over the folder. `Some(code)` stops the ask with that exit
/// code; `None` means the index is searchable.
fn index_folder(
    exe: &Path,
    node: &Node,
    root: &Path,
    prefix: &str,
    req: &FolderAsk,
    reason: &str,
) -> Result<Option<i32>> {
    eprintln!(
        "xerj ask: indexing {} into {} (prefix {prefix}): {reason}",
        root.display(),
        node.url
    );
    let mut index = child(exe, node);
    index
        .arg("autoindex")
        .arg(root)
        .args(["--url", &node.url, "--prefix", prefix]);
    if req.fresh {
        index.arg("--fresh");
    }
    if req.yes {
        index.arg("--yes");
    }
    let status = index
        .stdin(Stdio::null())
        .stdout(std::io::stderr())
        .stderr(Stdio::inherit())
        .status()
        .context("run xerj autoindex")?;
    match status.code() {
        // 3 is completed-with-junk and friends: the index is searchable.
        Some(0) | Some(3) => Ok(None),
        Some(4) => {
            eprintln!(
                "xerj ask: autoindex stopped to ask before indexing this folder (see above). \
                 Approve it with --yes on this command, or index it first with: \
                 xerj autoindex {} --url {} --prefix {prefix} --yes",
                root.display(),
                node.url
            );
            Ok(Some(4))
        }
        code => {
            eprintln!("xerj ask: indexing failed ({status}); nothing to answer from.");
            Ok(Some(code.unwrap_or(1)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_path_like_folder_takes_an_unquoted_question() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_string_lossy().to_string();
        let req = folder_request(&s(&[&folder, "how", "does", "it", "work", "-k", "3"]))
            .unwrap()
            .unwrap();
        assert_eq!(req.question, "how does it work");
        assert_eq!(req.k, Some(3));
        assert_eq!(req.root, PathBuf::from(&folder));
    }

    #[test]
    fn a_missing_directory_or_a_flag_first_stays_a_hub_question() {
        assert!(folder_request(&s(&["/no/such/dir/xerj-ask", "q"])).is_none());
        assert!(folder_request(&s(&["--corpus", "lz4", "frame"])).is_none());
        assert!(folder_request(&s(&["how does lz4 work"])).is_none());
    }

    #[test]
    fn a_path_like_folder_with_no_question_is_a_usage_error() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_string_lossy().to_string();
        assert_eq!(
            folder_request(&s(&[&folder])),
            Some(Err("a question is required".to_string()))
        );
        // A hub flag after a folder is refused, not silently ignored.
        let err = folder_request(&s(&[&folder, "q", "--corpus", "x"]))
            .unwrap()
            .unwrap_err();
        assert!(err.contains("--corpus"), "{err}");
    }

    #[test]
    fn default_prefix_is_a_valid_index_prefix_and_differs_per_folder() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let named = a.path().join("My Notes_2026");
        std::fs::create_dir(&named).unwrap();
        let p1 = default_prefix(&named);
        let p2 = default_prefix(b.path());
        assert!(
            p1.starts_with("ask-") && p1.ends_with("-my-notes-2026"),
            "{p1}"
        );
        assert_ne!(p1, p2);
        assert!(!p2.starts_with(&format!("{p1}-")) && !p1.starts_with(&format!("{p2}-")));
        for p in [&p1, &p2] {
            assert_eq!(xerj_autoindex::dataset::index_prefix_error(p), None, "{p}");
            assert_eq!(&xerj_autoindex::dataset::sanitize_prefix(p), p);
        }
    }

    fn run_doc(prefix: &str, root: &str, at: &str, records: u64) -> Value {
        json!({
            "doc_kind": "run",
            "prefix": prefix,
            "root": root,
            "run_id": format!("{at}-{prefix}"),
            "summary_generated_at": at,
            "records_total": records,
        })
    }

    /// L5 2026-12-08: `xerj ask ./qdrant` built `ask-<hash>-qdrant` beside the
    /// `ax` index `xerj autoindex qdrant` had already made of the same folder.
    #[test]
    fn a_folder_indexed_under_ax_is_found_there_and_gets_no_ask_prefix() {
        let runs = vec![
            run_doc("ax", "/src/qdrant", "2026-12-08T10:00:00Z", 31186),
            run_doc("ax", "/src/qdrant", "2026-12-08T09:00:00Z", 31186),
            run_doc("notes", "/home/u/notes", "2026-12-08T11:00:00Z", 12),
        ];
        let found = index_of_folder(&runs, Path::new("/src/qdrant"), None).unwrap();
        assert_eq!(found.prefix, "ax");
        assert_eq!(found.indexed_at_raw, "2026-12-08T10:00:00Z");
        // A subfolder or a parent is another folder: it gets its own index.
        assert_eq!(
            index_of_folder(&runs, Path::new("/src/qdrant/lib"), None),
            None
        );
        assert_eq!(index_of_folder(&runs, Path::new("/src"), None), None);
        // --prefix asks for that index only.
        assert_eq!(
            index_of_folder(&runs, Path::new("/src/qdrant"), Some("notes")),
            None
        );
        assert_eq!(
            index_of_folder(&runs, Path::new("/src/qdrant"), Some("ax"))
                .unwrap()
                .prefix,
            "ax"
        );
    }

    /// A file saved during a run, after autoindex read it, is older than the
    /// end of that run. The check counts from the start of the run.
    #[test]
    fn the_stamp_counts_from_the_start_of_the_run_not_its_end() {
        let mut run = run_doc("ax", "/src/q", "2026-12-08T10:00:20Z", 5);
        run["started"] = json!("2026-12-08T10:00:00Z");
        let stamp = index_of_folder(&[run], Path::new("/src/q"), None).unwrap();
        assert_eq!(
            Some(stamp.indexed_at),
            staleness::parse_time("2026-12-08T10:00:00Z")
        );
        assert_eq!(stamp.indexed_at_raw, "2026-12-08T10:00:20Z");
        // No `started`, or one that does not parse: the end of the run.
        let mut odd = run_doc("ax", "/src/q", "2026-12-08T10:00:20Z", 5);
        odd["started"] = json!("soon");
        for run in [odd, run_doc("ax", "/src/q", "2026-12-08T10:00:20Z", 5)] {
            let stamp = index_of_folder(&[run], Path::new("/src/q"), None).unwrap();
            assert_eq!(
                Some(stamp.indexed_at),
                staleness::parse_time("2026-12-08T10:00:20Z")
            );
        }
    }

    #[test]
    fn two_indexes_of_one_folder_resolve_to_the_newest_then_to_ax() {
        let newer_ask = vec![
            run_doc("ax", "/src/q", "2026-12-08T10:00:00Z", 5),
            run_doc("ask-0a1b2c3d-q", "/src/q", "2026-12-08T12:00:00Z", 5),
        ];
        assert_eq!(
            index_of_folder(&newer_ask, Path::new("/src/q"), None)
                .unwrap()
                .prefix,
            "ask-0a1b2c3d-q"
        );
        let tie = vec![
            run_doc("aa", "/src/q", "2026-12-08T10:00:00Z", 5),
            run_doc("ax", "/src/q", "2026-12-08T10:00:00Z", 5),
        ];
        assert_eq!(
            index_of_folder(&tie, Path::new("/src/q"), None)
                .unwrap()
                .prefix,
            "ax"
        );
        // A prefix whose latest run moved to another folder no longer holds
        // this one, and a run that indexed nothing is not an index.
        let moved = vec![
            run_doc("ax", "/src/q", "2026-12-08T10:00:00Z", 5),
            run_doc("ax", "/src/other", "2026-12-08T11:00:00Z", 5),
            run_doc("empty", "/src/q", "2026-12-08T12:00:00Z", 0),
        ];
        assert_eq!(index_of_folder(&moved, Path::new("/src/q"), None), None);
    }

    #[test]
    fn the_index_covering_a_directory_is_the_deepest_indexed_parent() {
        let runs = vec![
            run_doc("mono", "/src", "2026-12-08T12:00:00Z", 9),
            run_doc("ax", "/src/qdrant", "2026-12-08T10:00:00Z", 9),
            run_doc("rel", "relative/root", "2026-12-08T13:00:00Z", 9),
        ];
        let at = |dir: &str| index_covering(&runs, Path::new(dir)).map(|s| s.prefix);
        assert_eq!(at("/src/qdrant").as_deref(), Some("ax"));
        assert_eq!(at("/src/qdrant/lib/segment").as_deref(), Some("ax"));
        assert_eq!(at("/src/dpdk").as_deref(), Some("mono"));
        // `/src/qdrant-fork` is not inside `/src/qdrant`.
        assert_eq!(at("/src/qdrant-fork").as_deref(), Some("mono"));
        assert_eq!(at("/elsewhere"), None);
    }

    /// L5 2026-12-08: `xerj "<question>"` in an indexed folder went to the
    /// hub only. A plain question gets a local half; a hub flag, and
    /// `--json` (review B2: the JSON shape changed with the directory), are
    /// a hub ask alone.
    #[test]
    fn a_plain_question_is_a_local_request_and_a_hub_flag_or_json_is_not() {
        let ask = local_request(&s(&["how does the wal rotate"])).unwrap();
        assert_eq!(ask.question, "how does the wal rotate");
        assert!(ask.url.is_none());
        let ask = local_request(&s(&["how", "does", "it", "--url", "http://x:1"])).unwrap();
        assert_eq!(ask.question, "how does it");
        assert_eq!(ask.url.as_deref(), Some("http://x:1"));
        for hub in [
            &["--corpus", "lz4", "frame format"][..],
            &["--offline", "frame format"],
            &["--hub", "frame format"],
            &["--def", "LZ4_compress"],
            &["--json", "frame format"],
            &["frame", "--json", "format"],
            &["frame format", "--url"],
            &["--json"],
            &[],
        ] {
            assert_eq!(local_request(&s(hub)), None, "{hub:?}");
        }
    }

    #[test]
    fn the_source_line_names_the_pattern_and_the_folder() {
        let runs = [run_doc("ax", "/src/qdrant", "2026-12-08T10:00:00Z", 1)];
        let stamp = index_of_folder(&runs, Path::new("/src/qdrant"), None).unwrap();
        assert_eq!(
            answered_from_line(&stamp.prefix, &stamp.root, &runs),
            "answered from: local index ax-* (/src/qdrant)"
        );
    }

    /// Review B4 2026-12-09: `--prefix ax` searches `ax-*`, which holds a
    /// folder indexed under `ax-notes` too. In qdrant, "zebra notebook"
    /// returned the notes folder's zebra.md under a line that named qdrant.
    #[test]
    fn a_pattern_that_also_holds_another_folder_says_so() {
        let runs = [
            run_doc("ax", "/src/qdrant", "2026-12-08T10:00:00Z", 9),
            run_doc("ax-notes", "/home/u/notes", "2026-12-08T11:00:00Z", 2),
            run_doc("axe", "/src/axe", "2026-12-08T11:00:00Z", 2),
            run_doc("notes", "/home/u/notes", "2026-12-08T09:00:00Z", 2),
        ];
        assert_eq!(
            pattern_roots(&runs, "ax"),
            vec![
                ("ax".to_string(), "/src/qdrant".to_string()),
                ("ax-notes".to_string(), "/home/u/notes".to_string()),
            ]
        );
        assert_eq!(
            answered_from_line("ax", "/src/qdrant", &runs),
            "answered from: local index ax-* (/src/qdrant; the same pattern also holds \
             ax-notes: /home/u/notes)"
        );
        // `ax-notes-*` holds only the notes folder, and `axe` is not in `ax-*`.
        assert_eq!(
            answered_from_line("ax-notes", "/home/u/notes", &runs),
            "answered from: local index ax-notes-* (/home/u/notes)"
        );
        // The notes folder is in `ax-notes` (newer) and `notes`: both hold
        // only it, so the newer one. Were `ax-notes` shared, `notes` would win.
        let pick = index_of_folder(&runs, Path::new("/home/u/notes"), None).unwrap();
        assert_eq!(pick.prefix, "ax-notes");
        let mut shared = runs.to_vec();
        shared.push(run_doc(
            "ax-notes-old",
            "/home/u/old",
            "2026-12-08T08:00:00Z",
            2,
        ));
        let pick = index_of_folder(&shared, Path::new("/home/u/notes"), None).unwrap();
        assert_eq!(pick.prefix, "notes");
        let inside = index_covering(&shared, Path::new("/home/u/notes/sub")).unwrap();
        assert_eq!(inside.prefix, "notes");
    }

    fn outcome(exit: i32, stdout: &str) -> xerj_hub::ask::AskOutcome {
        xerj_hub::ask::AskOutcome {
            exit,
            stdout: stdout.to_string(),
            stderr: vec!["hub notice".to_string()],
            ..Default::default()
        }
    }

    /// Review B1 2026-12-09: a local hit took the hub's answer away. The hub
    /// is always asked, its answer printed after the local block, unchanged.
    #[test]
    fn both_answers_are_printed_and_the_hub_keeps_its_last_line() {
        let line = "answered from: local index ax-* (/src/qdrant)";
        let hub = outcome(
            0,
            "lz4 frame format: ...\nanswered from: local pack (lz4, licence BSD-2-Clause)",
        );
        let (out, err, code) = compose(b"--- src/a.rs:3\nlocal passage\n", true, line, &hub);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            format!("--- src/a.rs:3\nlocal passage\n{line}\n\n{}\n", hub.stdout)
        );
        assert_eq!(
            out.lines().last(),
            Some("answered from: local pack (lz4, licence BSD-2-Clause)")
        );
        assert_eq!(err, vec!["hub notice".to_string()]);

        // The hub has no answer (exit 4, several corpora): the local block is
        // the answer, the hub's candidates go to stderr, exit 0.
        let hub = outcome(4, "candidates: a, b");
        let (out, err, code) = compose(b"local passage", true, line, &hub);
        assert_eq!(code, 0);
        assert_eq!(out, format!("local passage\n{line}\n"));
        assert!(err.iter().any(|l| l == "candidates: a, b"), "{err:?}");
        assert!(err.iter().any(|l| l.contains("exit 4")), "{err:?}");

        // No local passage: the hub's output and exit code, as before.
        let (out, _, code) = compose(b"", false, line, &hub);
        assert_eq!((out.as_str(), code), ("candidates: a, b\n", 4));
        let hub = outcome(0, "hub answer\nanswered from: hosted hub");
        let (out, _, code) = compose(b"", false, line, &hub);
        assert_eq!(
            (out.as_str(), code),
            ("hub answer\nanswered from: hosted hub\n", 0)
        );
    }

    /// Re-review B5 2026-12-09: only "the hub has no answer" (1, 4, 6) gives
    /// way to a local answer. A pack that failed verification (3), no hub key
    /// (5) or a usage error (2) keeps its exit code, so a script inside an
    /// indexed folder still sees the failure.
    #[test]
    fn only_hub_exits_1_4_6_give_way_to_a_local_answer() {
        let line = "answered from: local index ax-* (/src/qdrant)";
        for exit in [1, 4, 6] {
            let hub = outcome(exit, "");
            let (out, err, code) = compose(b"local passage\n", true, line, &hub);
            assert_eq!(code, 0, "hub exit {exit}");
            assert_eq!(out, format!("local passage\n{line}\n"));
            assert!(
                err.iter().any(|l| l.contains("gave no answer")),
                "{exit}: {err:?}"
            );
        }
        for exit in [2, 3, 5] {
            let hub = outcome(exit, "hub said why");
            let (out, err, code) = compose(b"local passage\n", true, line, &hub);
            assert_eq!(code, exit, "hub exit {exit} must pass through");
            assert_eq!(out, format!("local passage\n{line}\n"));
            assert!(err.iter().any(|l| l == "hub notice"), "{err:?}");
            assert!(err.iter().any(|l| l == "hub said why"), "{err:?}");
            assert!(
                err.iter()
                    .any(|l| l.contains(&format!("the hub failed (exit {exit})"))),
                "{err:?}"
            );
            let (_, _, code) = compose(b"", false, line, &hub);
            assert_eq!(code, exit);
        }
        let (_, _, code) = compose(b"local passage\n", true, line, &outcome(3, ""));
        assert_eq!(code, xerj_hub::ask::EXIT_UNVERIFIED);
        let (_, _, code) = compose(b"local passage\n", true, line, &outcome(5, ""));
        assert_eq!(code, xerj_hub::ask::EXIT_NO_KEY);
    }

    fn set_mtime(path: &Path, when: std::time::SystemTime) {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn stamp_at(root: &Path, when: std::time::SystemTime) -> IndexStamp {
        IndexStamp {
            prefix: "ax".to_string(),
            run_id: "r1".to_string(),
            root: root.to_string_lossy().to_string(),
            indexed_at: when,
            indexed_at_raw: String::new(),
        }
    }

    /// The reindex decision: an unchanged folder is `Fresh` (no autoindex
    /// run), an edited or added file and a removed one are `Changed`.
    #[test]
    fn freshness_is_fresh_until_a_file_is_edited_added_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sub = root.join("src");
        std::fs::create_dir(&sub).unwrap();
        let (a, b) = (sub.join("a.rs"), root.join("b.md"));
        std::fs::write(&a, "fn a() {}\n").unwrap();
        std::fs::write(&b, "# b\n").unwrap();
        let now = std::time::SystemTime::now();
        let hour_ago = now - Duration::from_secs(3600);
        let indexed = now - Duration::from_secs(1800);
        for path in [&a, &b, &sub, &root] {
            set_mtime(path, hour_ago);
        }
        let stamp = stamp_at(&root, indexed);
        assert_eq!(folder_freshness(&stamp, &FRESH_WALK), Freshness::Fresh);

        // Edited after the index.
        set_mtime(&a, now);
        match folder_freshness(&stamp, &FRESH_WALK) {
            Freshness::Changed(what) => assert!(what.contains("a.rs"), "{what}"),
            other => panic!("an edited file must be Changed, got {other:?}"),
        }
        set_mtime(&a, hour_ago);
        assert_eq!(folder_freshness(&stamp, &FRESH_WALK), Freshness::Fresh);

        // Added after the index.
        let c = sub.join("c.rs");
        std::fs::write(&c, "fn c() {}\n").unwrap();
        match folder_freshness(&stamp, &FRESH_WALK) {
            Freshness::Changed(what) => assert!(what.contains("c.rs"), "{what}"),
            other => panic!("an added file must be Changed, got {other:?}"),
        }

        // Removed after the index: only the directory's mtime says so.
        std::fs::remove_file(&c).unwrap();
        assert_eq!(
            folder_freshness(&stamp, &FRESH_WALK),
            Freshness::Changed("a file was removed or renamed".to_string())
        );
        set_mtime(&sub, hour_ago);
        assert_eq!(folder_freshness(&stamp, &FRESH_WALK), Freshness::Fresh);
    }

    /// Review B3 2026-12-09: `git rm garden.md && git commit` changed the
    /// folder and `.git` together. The stale-index walk does not count a
    /// folder whose hidden child is newer, so the ask answered from the
    /// removed file. Any newer admitted folder is a change here.
    #[test]
    fn a_removal_beside_a_newer_hidden_folder_is_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = root.join(".git");
        let docs = root.join("docs");
        let deep = docs.join("old");
        std::fs::create_dir(&git).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        let (garden, keep) = (root.join("garden.md"), deep.join("keep.md"));
        std::fs::write(&garden, "tomatoes\n").unwrap();
        std::fs::write(&keep, "keep\n").unwrap();
        std::fs::write(git.join("HEAD"), "ref\n").unwrap();
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        let now = std::time::SystemTime::now();
        let hour_ago = now - Duration::from_secs(3600);
        let indexed = now - Duration::from_secs(1800);
        let old = [
            &garden,
            &keep,
            &root.join(".gitignore"),
            &deep,
            &docs,
            &git,
            &root,
        ];
        for path in old {
            set_mtime(path, hour_ago);
        }
        let stamp = stamp_at(&root, indexed);
        assert_eq!(folder_freshness(&stamp, &FRESH_WALK), Freshness::Fresh);

        std::fs::remove_file(&garden).unwrap();
        set_mtime(&git, now);
        match folder_freshness(&stamp, &FRESH_WALK) {
            Freshness::Changed(what) => assert!(what.contains("folder `.`"), "{what}"),
            other => panic!("a removal must be Changed, got {other:?}"),
        }

        // Deep in the tree, beside a newer ignored folder.
        set_mtime(&root, hour_ago);
        std::fs::create_dir(deep.join("build")).unwrap();
        std::fs::remove_file(&keep).unwrap();
        match folder_freshness(&stamp, &FRESH_WALK) {
            Freshness::Changed(what) => assert!(what.contains("docs/old"), "{what}"),
            other => panic!("a removal must be Changed, got {other:?}"),
        }

        // A change inside a hidden or an ignored folder alone is not one.
        set_mtime(&deep, hour_ago);
        std::fs::write(git.join("ORIG_HEAD"), "x\n").unwrap();
        std::fs::write(deep.join("build").join("out.o"), "o\n").unwrap();
        assert_eq!(folder_freshness(&stamp, &FRESH_WALK), Freshness::Fresh);
    }

    #[test]
    fn freshness_is_unknown_for_a_missing_folder_or_a_walk_out_of_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.md"), "a\n").unwrap();
        let stamp = stamp_at(
            &root,
            std::time::SystemTime::now() + Duration::from_secs(60),
        );
        assert_eq!(folder_freshness(&stamp, &FRESH_WALK), Freshness::Fresh);
        let no_time = WalkLimits {
            wall: Duration::ZERO,
            ..FRESH_WALK
        };
        assert_eq!(folder_freshness(&stamp, &no_time), Freshness::Unknown);
        let gone = stamp_at(&root.join("gone"), std::time::SystemTime::now());
        assert_eq!(folder_freshness(&gone, &FRESH_WALK), Freshness::Unknown);
    }

    #[test]
    fn help_after_the_folder_prints_usage() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_string_lossy().to_string();
        let req = folder_request(&s(&[&folder, "--help"])).unwrap();
        assert_eq!(req, Err("help".to_string()));
    }
}
