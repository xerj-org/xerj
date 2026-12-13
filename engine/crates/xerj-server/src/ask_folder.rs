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

use serde::Serialize;
use serde_json::{json, Value};
use xerj_autoindex::esclient::Es;
use xerj_autoindex::staleness::{self, IndexStamp, WalkLimits};
use xerj_common::hub_evidence::{calibrated_retrieval_confidence, sha256, DEFAULT_P_MIN};
use xerj_common::localauth;
use xerj_common::localnode;
use xerj_hub::ask::{EXIT_HUB_UNAVAILABLE, EXIT_NEEDS_DECISION, EXIT_NO_ANSWER, EXIT_OK};

pub const USAGE: &str = "usage: xerj ask <source> \"<question>\" [options]

Indexes a local folder, single .jsonl/.csv file (including GitHub issue exports),
git repo URL, or web URL / urls.txt list using `xerj autoindex`, then answers
with cited passages (`xerj search`) and calibrated abstention by default.
A folder that is already indexed, under any prefix, is answered from that index;
it is indexed again only when a file in it is newer than the index or was
removed, and then only what changed.

options:
  --url <node>        the node to index into (default: XERJ_URL, then the local
                      node; a stopped local node is started, and with none on
                      record a new one is booted)
  --data-dir <dir>    data dir for a node this command boots (default ~/.xerj/ask)
  --api-key <key>     node credential (default: XERJ_API_KEY, then the local
                      node's admin key)
  --prefix <p>        index prefix (default: the prefix the folder is already
                      indexed under, else ask-<hash>-<name>)
  -k <n>              passages to return (default 5)
  --json              print the search response as JSON (the source line then
                      goes to stderr)
  --fresh             rebuild the source's index from scratch
  --no-reindex        answer from what is already indexed, without the
                      changed-file check
  --fast-first        emit a fast partial-index first answer (partial: true)
                      before finishing full indexing of a large directory
  --p-min <prob>      calibrated confidence threshold for abstention (default 0.8)
  --yes               approve a large folder's indexing plan up front

The last line names what was searched: answered from: local index <prefix>-*
(<source>), plus any other indexed folder that pattern also holds.

exit codes: those of `xerj search` (0 answered, 1 nothing matched); 2 usage;
4 the folder is large enough that autoindex stopped to ask first (run the
printed `xerj autoindex` command, then ask again); otherwise the failing
step's code.";

/// Supported zero-setup sources for `xerj ask <source> "<question>"` (#1800).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskSource {
    /// A local directory (including a `.github`/issues directory or git checkout).
    Directory(PathBuf),
    /// A single structured data file (`.jsonl`, `.ndjson`, `.csv`, `.tsv`,
    /// including GitHub/repo issue JSONL exports).
    SingleFile(PathBuf),
    /// A git repository URL (`https://...git`, `git@...`, `ssh://...`, or
    /// `file://` git repository).
    GitUrl(String),
    /// A single HTTP(S) web URL.
    WebUrl(String),
    /// A local file containing a list of HTTP(S) URLs (e.g. `urls.txt`).
    UrlListFile(PathBuf),
}

/// One `xerj ask <source>` request.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderAsk {
    pub root: PathBuf,
    pub source: AskSource,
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
    pub fast_first: bool,
    pub p_min: f64,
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

/// True when the argument reads as a git repository URL.
pub fn looks_like_git_url(arg: &str) -> bool {
    if arg.starts_with("git@") || arg.starts_with("ssh://") {
        return true;
    }
    if let Some(local) = arg.strip_prefix("file://") {
        let p = Path::new(local);
        return arg.ends_with(".git") || p.join(".git").exists() || p.join("HEAD").is_file();
    }
    if !(arg.starts_with("https://") || arg.starts_with("http://")) {
        return false;
    }
    if arg.ends_with(".git") {
        return true;
    }
    let rest = arg
        .strip_prefix("https://")
        .or_else(|| arg.strip_prefix("http://"))
        .unwrap_or("");
    let rest = rest
        .split(['?', '#'])
        .next()
        .unwrap_or(rest)
        .trim_end_matches('/');
    let mut parts = rest.split('/');
    let Some(host) = parts.next() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    let known_host = matches!(
        host_lower.as_str(),
        "github.com" | "gitlab.com" | "bitbucket.org" | "codeberg.org"
    );
    known_host && parts.clone().count() == 2 && parts.all(|p| !p.is_empty())
}

/// True when the argument reads as a non-git HTTP(S) web URL.
pub fn looks_like_web_url(arg: &str) -> bool {
    (arg.starts_with("https://") || arg.starts_with("http://")) && !looks_like_git_url(arg)
}

/// True when a local file is a supported structured data file (`.jsonl`,
/// `.ndjson`, `.csv`, `.tsv`, including GitHub/repo issue JSONL exports).
pub fn is_single_data_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(ext.as_deref(), Some("jsonl" | "ndjson" | "csv" | "tsv"))
}

/// True when a local file is a web URL list (`urls.txt`, `*.urls`, or a `.txt`
/// file whose first non-empty non-comment line is an HTTP(S) URL).
pub fn is_url_list_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if name == "urls.txt" || name.ends_with(".urls") {
        return true;
    }
    if name.ends_with(".txt") {
        if let Ok(text) = std::fs::read_to_string(path) {
            return text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('#'))
                .is_some_and(|l| l.starts_with("http://") || l.starts_with("https://"));
        }
    }
    false
}

/// The source form of `xerj ask`, if `args` (what follows `ask`) names one
/// (#1800: local directory, single `.jsonl`/`.csv` file, git repo URL, web URL,
/// or URL list file).
///
/// `None` hands the arguments to the hub ask unchanged.
pub fn folder_request(args: &[String]) -> Option<Result<FolderAsk, String>> {
    let first = args.first()?;
    if first.starts_with('-') {
        return None;
    }
    let (source, root, path_like) = if looks_like_git_url(first) {
        (AskSource::GitUrl(first.clone()), PathBuf::from(first), true)
    } else if looks_like_web_url(first) {
        (AskSource::WebUrl(first.clone()), PathBuf::from(first), true)
    } else {
        let candidate = expand_home(first);
        if candidate.is_dir() {
            (
                AskSource::Directory(candidate.clone()),
                candidate,
                looks_like_path(first),
            )
        } else if candidate.is_file() && is_single_data_file(&candidate) {
            (AskSource::SingleFile(candidate.clone()), candidate, true)
        } else if candidate.is_file() && is_url_list_file(&candidate) {
            (AskSource::UrlListFile(candidate.clone()), candidate, true)
        } else {
            return None;
        }
    };
    match parse_rest(root, source, &args[1..]) {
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

/// Parse the options and question words after the source. Returns the
/// request and how many question words there were.
fn parse_rest(
    root: PathBuf,
    source: AskSource,
    args: &[String],
) -> Result<(FolderAsk, usize), String> {
    let mut ask = FolderAsk {
        root,
        source,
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
        fast_first: false,
        p_min: DEFAULT_P_MIN,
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
            "--p-min" => {
                let v = value("--p-min")?;
                match v.parse::<f64>() {
                    Ok(p) if p.is_finite() && (0.0..=1.0).contains(&p) => ask.p_min = p,
                    _ => return Err(format!("--p-min must be in 0..=1, got '{v}'")),
                }
            }
            "--json" => ask.json = true,
            "--fresh" => ask.fresh = true,
            "--no-reindex" => ask.no_reindex = true,
            "--yes" => ask.yes = true,
            "--fast-first" => ask.fast_first = true,
            xerj_common::feedback::DISABLE_FLAG => {}
            f if f.starts_with('-') => {
                return Err(format!("unknown flag '{f}' for a source question"))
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

/// Maximum number of shallow-cloned git repositories retained in
/// `<state_dir>/ask-repos` before oldest entries are evicted.
const MAX_CACHED_REPOS: usize = 8;
/// Maximum number of URLs read from a URL list file (`urls.txt`).
const MAX_URL_LIST_ENTRIES: usize = 64;
/// Default file-count threshold above which an unindexed local directory uses
/// progressive fast-first partial indexing (#1800).
const DEFAULT_FAST_FIRST_THRESHOLD: usize = 200;
/// Maximum files staged into the fast partial slice for a quick first answer.
const FAST_FIRST_SLICE_FILES: usize = 64;

/// Directory where `xerj ask` caches staged single files, shallow git clones,
/// downloaded URL pages, and partial first-answer slices.
pub fn ask_state_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("XERJ_ASK_STATE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    xerj_common::home::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xerj")
        .join("ask-state")
}

/// Prepared local directory ready to hand to `xerj autoindex`, plus provenance
/// metadata carried into the answer output.
#[derive(Debug, Clone)]
pub struct PreparedSource {
    pub root: PathBuf,
    pub display_label: String,
    pub source_kind: &'static str,
    pub pin_sha: Option<String>,
    pub allow_fast_first: bool,
}

/// Detect whether a `.jsonl` / `.ndjson` file looks like a GitHub/repo issue
/// export (records carrying `title` plus `number`/`state`/`labels`).
pub fn looks_like_issue_jsonl(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    for line in text.lines().take(5) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            let has_title = obj.get("title").is_some_and(Value::is_string);
            let has_issue_field = obj.contains_key("number")
                || obj.contains_key("issue_number")
                || obj.contains_key("state")
                || obj.contains_key("labels");
            if has_title && has_issue_field {
                return true;
            }
        }
    }
    false
}

/// Stage a single `.jsonl`/`.ndjson`/`.csv`/`.tsv` file into a deterministic
/// directory under `<state_dir>/ask-files/<hash>/` so `xerj autoindex` can
/// ingest it directly without a wrapper directory (#1800).
pub fn stage_single_file(file: &Path, state_dir: &Path) -> Result<PreparedSource> {
    let canonical = file
        .canonicalize()
        .with_context(|| format!("read file {}", file.display()))?;
    let fname = canonical
        .file_name()
        .context("source file has no file name")?;
    let digest = sha256(canonical.to_string_lossy().as_bytes());
    let stage_dir = state_dir.join("ask-files").join(&digest[..12]);
    std::fs::create_dir_all(&stage_dir)
        .with_context(|| format!("create staging dir {}", stage_dir.display()))?;
    let dest = stage_dir.join(fname);
    let src_meta = std::fs::metadata(&canonical)?;
    let needs_copy = match std::fs::metadata(&dest) {
        Ok(dst_meta) => {
            dst_meta.len() != src_meta.len()
                || src_meta
                    .modified()
                    .ok()
                    .zip(dst_meta.modified().ok())
                    .is_some_and(|(s, d)| s > d)
        }
        Err(_) => true,
    };
    if needs_copy {
        std::fs::copy(&canonical, &dest)
            .with_context(|| format!("stage {} into {}", canonical.display(), dest.display()))?;
    }
    let is_issues = looks_like_issue_jsonl(&canonical);
    let source_kind = if is_issues {
        "github-issues-jsonl"
    } else if canonical
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv") || e.eq_ignore_ascii_case("tsv"))
    {
        "single-csv"
    } else {
        "single-jsonl"
    };
    Ok(PreparedSource {
        root: stage_dir.canonicalize().unwrap_or(stage_dir),
        display_label: canonical.to_string_lossy().into_owned(),
        source_kind,
        pin_sha: None,
        allow_fast_first: false,
    })
}

/// Evict oldest cached git clones when `<state_dir>/ask-repos` exceeds
/// `max_repos`, never deleting `keep`.
fn enforce_repo_cache_bound(repos_dir: &Path, keep: &Path, max_repos: usize) {
    let Ok(entries) = std::fs::read_dir(repos_dir) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() || p == keep {
                return None;
            }
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((mtime, p))
        })
        .collect();
    if dirs.len() < max_repos {
        return;
    }
    dirs.sort_by_key(|(t, _)| *t);
    let to_remove = dirs.len().saturating_sub(max_repos.saturating_sub(1));
    for (_, old) in dirs.into_iter().take(to_remove) {
        let _ = std::fs::remove_dir_all(old);
    }
}

/// Shallow-clone a git repository URL (`--depth 1`) into a bounded cache under
/// `<state_dir>/ask-repos/<hash>` and resolve its exact `pin_sha` (#1800).
pub fn stage_git_repo(url: &str, state_dir: &Path, fresh: bool) -> Result<PreparedSource> {
    let repos_dir = state_dir.join("ask-repos");
    std::fs::create_dir_all(&repos_dir)
        .with_context(|| format!("create repo cache {}", repos_dir.display()))?;
    let digest = sha256(url.as_bytes());
    let dest = repos_dir.join(&digest[..12]);
    enforce_repo_cache_bound(&repos_dir, &dest, MAX_CACHED_REPOS);
    if fresh && dest.exists() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    if !dest.join(".git").exists() {
        if dest.exists() {
            let _ = std::fs::remove_dir_all(&dest);
        }
        eprintln!("xerj ask: shallow-cloning {url} into {}", dest.display());
        let out = Command::new("git")
            .args(["clone", "--depth", "1", "--single-branch", url])
            .arg(&dest)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("run git clone for {url}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "git clone --depth 1 failed for {url}: {}",
                stderr.lines().next().unwrap_or("unknown git error").trim()
            );
        }
    }
    let root = dest.canonicalize().unwrap_or(dest);
    let pin_sha = xerj_autoindex::gitref::head_now(&root);
    Ok(PreparedSource {
        root,
        display_label: url.to_string(),
        source_kind: "git-repo",
        pin_sha,
        allow_fast_first: true,
    })
}

/// Parse a URL list file (`urls.txt`), skipping blank lines and `#` comments.
pub fn parse_url_list_file(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read URL list {}", path.display()))?;
    let mut urls = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !(line.starts_with("http://") || line.starts_with("https://")) {
            bail!(
                "{}:{}: expected an http:// or https:// URL, got '{line}'",
                path.display(),
                idx + 1
            );
        }
        urls.push(line.to_string());
        if urls.len() >= MAX_URL_LIST_ENTRIES {
            break;
        }
    }
    if urls.is_empty() {
        bail!("{} contains no http(s) URLs", path.display());
    }
    Ok(urls)
}

fn web_page_extension(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".md") || lower.ends_with(".markdown") {
        "md"
    } else if lower.ends_with(".txt") {
        "txt"
    } else if lower.ends_with(".json") {
        "json"
    } else if lower.ends_with(".jsonl") {
        "jsonl"
    } else if lower.ends_with(".csv") {
        "csv"
    } else {
        "html"
    }
}

/// Fetch one or more web URLs into `<state_dir>/ask-web/<hash>/` using the
/// existing registered `xerj_autoindex::harvest::httpget::download` helper
/// (#1800, no unregistered HTTP client).
pub fn stage_web_urls(
    urls: &[String],
    seed: &str,
    state_dir: &Path,
    fresh: bool,
) -> Result<PreparedSource> {
    let digest = sha256(seed.as_bytes());
    let dest = state_dir.join("ask-web").join(&digest[..12]);
    if fresh && dest.exists() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    std::fs::create_dir_all(&dest)
        .with_context(|| format!("create web cache dir {}", dest.display()))?;
    let mut manifest = Vec::new();
    for (idx, url) in urls.iter().enumerate() {
        let ext = web_page_extension(url);
        let name = format!("page-{idx:03}.{ext}");
        let file_path = dest.join(&name);
        if fresh || !file_path.is_file() {
            xerj_autoindex::harvest::httpget::download(url, &file_path)
                .with_context(|| format!("fetch {url}"))?;
        }
        manifest.push(json!({ "file": name, "url": url }));
    }
    let manifest_path = dest.join("manifest.json");
    if fresh || !manifest_path.is_file() {
        let _ = std::fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&json!({ "sources": manifest })).unwrap_or_default(),
        );
    }
    let root = dest.canonicalize().unwrap_or(dest);
    Ok(PreparedSource {
        root,
        display_label: seed.to_string(),
        source_kind: if urls.len() == 1 {
            "web-url"
        } else {
            "web-url-list"
        },
        pin_sha: None,
        allow_fast_first: false,
    })
}

fn prepare_source(req: &FolderAsk, state_dir: &Path) -> Result<PreparedSource> {
    match &req.source {
        AskSource::Directory(dir) => {
            let root = dir
                .canonicalize()
                .with_context(|| format!("read folder {}", dir.display()))?;
            let pin_sha = xerj_autoindex::gitref::head_now(&root);
            let is_github_dir = root.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
                n.eq_ignore_ascii_case(".github") || n.eq_ignore_ascii_case("issues")
            });
            Ok(PreparedSource {
                display_label: root.to_string_lossy().into_owned(),
                root,
                source_kind: if is_github_dir {
                    "github-issues-dir"
                } else {
                    "local-directory"
                },
                pin_sha,
                allow_fast_first: true,
            })
        }
        AskSource::SingleFile(path) => stage_single_file(path, state_dir),
        AskSource::GitUrl(url) => stage_git_repo(url, state_dir, req.fresh),
        AskSource::WebUrl(url) => {
            stage_web_urls(std::slice::from_ref(url), url, state_dir, req.fresh)
        }
        AskSource::UrlListFile(path) => {
            let urls = parse_url_list_file(path)?;
            let label = path
                .canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned();
            stage_web_urls(&urls, &label, state_dir, req.fresh)
        }
    }
}

fn fast_first_threshold() -> usize {
    std::env::var("XERJ_ASK_FAST_FIRST_THRESHOLD")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_FAST_FIRST_THRESHOLD)
}

/// Collect eligible files under `root` (respecting `.gitignore` and hidden
/// directories), returning `(total_count, priority_slice)` for fast partial
/// first-answer staging (#1800).
pub fn select_fast_first_slice(
    root: &Path,
    question: &str,
    max_slice: usize,
) -> (usize, Vec<PathBuf>) {
    use xerj_autoindex::ignore_rules::{IgnoreOptions, IgnoreStack};
    let terms: Vec<String> = question
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| w.len() >= 3)
        .map(|w| w.to_ascii_lowercase())
        .collect();
    let mut stack = IgnoreStack::new(root, IgnoreOptions::default());
    let mut pending: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut total = 0usize;
    let mut scored: Vec<(u8, usize, PathBuf)> = Vec::new();
    while let Some((dir, depth)) = pending.pop() {
        if depth >= MAX_FOLDER_DEPTH {
            continue;
        }
        stack.truncate_to(depth);
        stack.enter_dir(&dir, depth);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name().as_encoded_bytes().first() == Some(&b'.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() {
                if stack.skip_dir(&path).is_none() {
                    pending.push((path, depth + 1));
                }
            } else if ft.is_file() {
                total += 1;
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .to_ascii_lowercase();
                let priority = if terms.iter().any(|t| rel.contains(t)) {
                    0
                } else if rel.contains("readme") || depth == 0 {
                    1
                } else if rel.ends_with(".md") || rel.ends_with(".rs") || rel.ends_with(".py") {
                    2
                } else {
                    3
                };
                if scored.len() < max_slice * 8 {
                    scored.push((priority, depth, path));
                }
            }
        }
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let slice = scored
        .into_iter()
        .take(max_slice)
        .map(|(_, _, p)| p)
        .collect();
    (total, slice)
}

/// Stage a fast partial slice of `root` into `<state_dir>/ask-partial/<hash>/`.
fn stage_partial_slice(root: &Path, files: &[PathBuf], state_dir: &Path) -> Result<PathBuf> {
    let digest = sha256(root.to_string_lossy().as_bytes());
    let dir = state_dir.join("ask-partial").join(&digest[..12]);
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir)?;
    for file in files {
        let Ok(rel) = file.strip_prefix(root) else {
            continue;
        };
        let target = dir.join(rel);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::hard_link(file, &target).is_err() {
            let _ = std::fs::copy(file, &target);
        }
    }
    Ok(dir)
}

/// Calibrated abstention assessment for `xerj ask <source>` (#1800, #1786).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AskAbstention {
    pub abstain: bool,
    pub escalate: bool,
    pub p_min: f64,
    pub p_raw: f64,
    pub p_cal: f64,
    pub ece: f64,
    pub domain: String,
    pub hits: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstain_reason: Option<String>,
}

/// Evaluate calibrated confidence and default abstention from an ES search
/// response JSON (`hits.hits[]._score`) at threshold `p_min`.
pub fn assess_abstention(search_json: &Value, p_min: f64) -> AskAbstention {
    let hits_arr = search_json.pointer("/hits/hits").and_then(Value::as_array);
    let scores: Vec<f64> = hits_arr
        .into_iter()
        .flatten()
        .filter_map(|h| h.get("_score").and_then(Value::as_f64))
        .collect();
    let hit_count = hits_arr.map_or(0, Vec::len);
    let conf = calibrated_retrieval_confidence(&scores);
    let (abstain, abstain_reason) = if hit_count == 0 {
        (
            true,
            Some("no matching evidence found in indexed source".to_string()),
        )
    } else if conf.p_cal < p_min {
        (
            true,
            Some(format!(
                "calibrated confidence {:.3} below threshold {:.2} (raw {:.3}, ece {:.4})",
                conf.p_cal, p_min, conf.p_raw, conf.ece
            )),
        )
    } else {
        (false, None)
    };
    AskAbstention {
        abstain,
        escalate: abstain,
        p_min,
        p_raw: conf.p_raw,
        p_cal: conf.p_cal,
        ece: conf.ece,
        domain: conf.domain,
        hits: hit_count,
        abstain_reason,
    }
}

fn enrich_json_output(
    raw_stdout: &[u8],
    abstention: &AskAbstention,
    prepared: &PreparedSource,
    partial: bool,
) -> Option<String> {
    let mut val: Value = serde_json::from_slice(raw_stdout).ok()?;
    let obj = val.as_object_mut()?;
    obj.insert("abstain".into(), json!(abstention.abstain));
    obj.insert("escalate".into(), json!(abstention.escalate));
    if let Some(reason) = &abstention.abstain_reason {
        obj.insert("abstain_reason".into(), json!(reason));
    }
    obj.insert(
        "confidence".into(),
        json!({
            "p_raw": abstention.p_raw,
            "p_cal": abstention.p_cal,
            "ece": abstention.ece,
            "p_min": abstention.p_min,
            "domain": abstention.domain,
        }),
    );
    obj.insert("source_kind".into(), json!(prepared.source_kind));
    if let Some(pin) = &prepared.pin_sha {
        obj.insert("pin_sha".into(), json!(pin));
    }
    if partial {
        obj.insert("partial".into(), json!(true));
    }
    serde_json::to_string_pretty(&val).ok()
}

fn run(req: FolderAsk) -> Result<i32> {
    let t0 = Instant::now();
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
    let state_dir = ask_state_dir();
    let prepared = prepare_source(&req, &state_dir)?;
    let root = prepared.root.clone();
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
    let search_command_for = |target_prefix: &str, force_json: bool| {
        let mut search = child(&exe, &node);
        search
            .arg("search")
            .args(["--url", &node.url, "--prefix", target_prefix]);
        if let Some(k) = req.k {
            search.args(["-k", &k.to_string()]);
        }
        if req.json || force_json {
            search.arg("--json");
        }
        search.arg(&req.question);
        search.stdin(Stdio::null());
        search
    };
    let mut answered: Option<std::process::Output> = None;
    let mut t_check = Duration::ZERO;
    let mut t_indexing = Duration::ZERO;
    let mut emitted_partial = false;
    if !req.no_reindex {
        let reason = match &known {
            _ if req.fresh => Some("--fresh".to_string()),
            None => Some("no index of this source yet".to_string()),
            Some(stamp) => {
                // The usual case is an unchanged folder, so the search runs
                // beside the changed-file check instead of after it, and its
                // output is held until the check agrees. A changed folder
                // throws that output away and searches again after indexing.
                let early = search_command_for(&prefix, false)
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
                prepared.display_label
            ),
            Some(reason) => {
                // Progressive fast-first partial indexing for large unindexed
                // directories (#1800): emit a fast partial answer flagged
                // `partial: true` before completing the full index.
                if prepared.allow_fast_first && (req.fast_first || known.is_none()) {
                    let threshold = fast_first_threshold();
                    let (total_files, slice) =
                        select_fast_first_slice(&root, &req.question, FAST_FIRST_SLICE_FILES);
                    if (req.fast_first || total_files > threshold)
                        && !slice.is_empty()
                        && slice.len() < total_files
                    {
                        if let Ok(partial_dir) = stage_partial_slice(&root, &slice, &state_dir) {
                            let partial_prefix = format!("{prefix}-p");
                            eprintln!(
                                "xerj ask: fast-first partial index ({}/{} files, prefix {partial_prefix})",
                                slice.len(),
                                total_files
                            );
                            if index_folder(
                                &exe,
                                &node,
                                &partial_dir,
                                &partial_prefix,
                                &req,
                                "fast-first partial slice",
                            )?
                            .is_none()
                            {
                                if let Ok(p_out) = search_command_for(&partial_prefix, req.json)
                                    .stdout(Stdio::piped())
                                    .stderr(Stdio::piped())
                                    .output()
                                {
                                    use std::io::Write;
                                    let mut stdout = std::io::stdout().lock();
                                    if req.json {
                                        let p_json: Value = serde_json::from_slice(&p_out.stdout)
                                            .unwrap_or_else(|_| json!({"hits": {"hits": []}}));
                                        let abs = assess_abstention(&p_json, req.p_min);
                                        if let Some(enriched) =
                                            enrich_json_output(&p_out.stdout, &abs, &prepared, true)
                                        {
                                            let _ = writeln!(stdout, "{enriched}");
                                        }
                                    } else {
                                        let _ = writeln!(
                                            stdout,
                                            "[partial: true — fast first answer from {}/{} files; finishing full index...]",
                                            slice.len(),
                                            total_files
                                        );
                                        let _ = stdout.write_all(&p_out.stdout);
                                        if !p_out.stdout.is_empty()
                                            && !p_out.stdout.ends_with(b"\n")
                                        {
                                            let _ = stdout.write_all(b"\n");
                                        }
                                    }
                                    let _ = stdout.flush();
                                    emitted_partial = true;
                                    eprintln!(
                                        "xerj ask: partial time to first answer {:.2}s",
                                        t0.elapsed().as_secs_f64()
                                    );
                                }
                            }
                        }
                    }
                }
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
        None => search_command_for(&prefix, false)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .context("run xerj search")?,
    };
    let code = out.status.code();
    // Compute calibrated abstention assessment (#1800, #1786).
    let abstention = if req.json {
        let parsed: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| json!({"hits": {"hits": []}}));
        assess_abstention(&parsed, req.p_min)
    } else if code == Some(0) {
        let score_probe = es
            .search_present(
                &format!("{prefix}-*"),
                &json!({
                    "size": req.k.unwrap_or(5),
                    "_source": false,
                    "query": { "simple_query_string": { "query": req.question } }
                }),
            )
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({"hits": {"hits": []}}));
        assess_abstention(&score_probe, req.p_min)
    } else {
        assess_abstention(&json!({"hits": {"hits": []}}), req.p_min)
    };
    {
        use std::io::Write;
        let _ = std::io::stderr().write_all(&out.stderr);
        let mut stdout = std::io::stdout().lock();
        if req.json {
            if let Some(enriched) = enrich_json_output(&out.stdout, &abstention, &prepared, false) {
                let _ = writeln!(stdout, "{enriched}");
            } else {
                let fallback = json!({
                    "hits": {"total": {"value": 0}, "hits": []},
                    "abstain": abstention.abstain,
                    "escalate": abstention.escalate,
                    "abstain_reason": abstention.abstain_reason,
                    "confidence": {
                        "p_raw": abstention.p_raw,
                        "p_cal": abstention.p_cal,
                        "ece": abstention.ece,
                        "p_min": abstention.p_min,
                        "domain": abstention.domain,
                    },
                    "source_kind": prepared.source_kind,
                    "pin_sha": prepared.pin_sha,
                });
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(&fallback).unwrap_or_default()
                );
            }
        } else {
            let _ = stdout.write_all(&out.stdout);
            if !out.stdout.is_empty() && !out.stdout.ends_with(b"\n") {
                let _ = stdout.write_all(b"\n");
            }
            if abstention.abstain {
                let reason = abstention
                    .abstain_reason
                    .as_deref()
                    .unwrap_or("insufficient calibrated evidence");
                let _ = writeln!(stdout, "abstain: true — {reason} (escalate: true)");
            }
        }
        if code == Some(0) {
            // After indexing, the catalog holds this run too.
            let runs = if known.is_some() {
                runs
            } else {
                catalog_runs(&es)
            };
            let mut line = answered_from_line(&prefix, &prepared.display_label, &runs);
            if let Some(pin) = &prepared.pin_sha {
                line.push_str(&format!(" [pin {}]", &pin[..pin.len().min(12)]));
            }
            if req.json {
                eprintln!("{line}");
            } else {
                let _ = writeln!(stdout, "{line}");
            }
        }
    }
    let total = t0.elapsed();
    eprintln!(
        "xerj ask: time to first answer {:.2}s (source {}, partial_emitted {}, node {:.2}s, \
         changed-file check {:.2}s, index {:.2}s, search {:.2}s)",
        total.as_secs_f64(),
        prepared.source_kind,
        emitted_partial,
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

    #[test]
    fn parses_all_zero_setup_source_types() {
        let dir = tempfile::tempdir().unwrap();
        // Single JSONL file (GitHub issues export)
        let issues = dir.path().join("issues.jsonl");
        std::fs::write(
            &issues,
            "{\"number\":1786,\"title\":\"Calibrate MCP confidence\",\"state\":\"open\"}\n",
        )
        .unwrap();
        let req = folder_request(&s(&[issues.to_str().unwrap(), "calibration"]))
            .unwrap()
            .unwrap();
        assert_eq!(req.source, AskSource::SingleFile(issues.clone()));
        assert!(looks_like_issue_jsonl(&issues));

        // Single CSV file
        let csv = dir.path().join("metrics.csv");
        std::fs::write(&csv, "name,latency_ms\nsearch,12\n").unwrap();
        let req = folder_request(&s(&[csv.to_str().unwrap(), "what is search latency"]))
            .unwrap()
            .unwrap();
        assert_eq!(req.source, AskSource::SingleFile(csv));

        // URL list file
        let urls = dir.path().join("urls.txt");
        std::fs::write(&urls, "# docs\nhttps://example.com/a.md\n").unwrap();
        let req = folder_request(&s(&[urls.to_str().unwrap(), "what does a say"]))
            .unwrap()
            .unwrap();
        assert_eq!(req.source, AskSource::UrlListFile(urls.clone()));
        assert_eq!(
            parse_url_list_file(&urls).unwrap(),
            vec!["https://example.com/a.md".to_string()]
        );

        // Git repo URLs
        for git_url in [
            "https://github.com/xerj-org/xerj.git",
            "https://github.com/xerj-org/xerj",
            "git@github.com:xerj-org/xerj.git",
        ] {
            let req = folder_request(&s(&[git_url, "how does WAL work", "--fast-first"]))
                .unwrap()
                .unwrap();
            assert_eq!(req.source, AskSource::GitUrl(git_url.to_string()));
            assert!(req.fast_first);
        }

        // Plain web URL
        let req = folder_request(&s(&["https://example.com/docs/guide.html", "install"]))
            .unwrap()
            .unwrap();
        assert_eq!(
            req.source,
            AskSource::WebUrl("https://example.com/docs/guide.html".to_string())
        );
    }

    #[test]
    fn stages_single_files_and_local_git_repos_with_pin_sha() {
        let state = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();

        // Single JSONL file staging
        let issues = work.path().join("gh-issues.jsonl");
        std::fs::write(
            &issues,
            "{\"number\":1800,\"title\":\"Zero-setup xerj ask\",\"state\":\"open\",\"body\":\"support csv and git\"}\n",
        )
        .unwrap();
        let staged = stage_single_file(&issues, state.path()).unwrap();
        assert_eq!(staged.source_kind, "github-issues-jsonl");
        assert!(staged.root.join("gh-issues.jsonl").is_file());

        // Shallow clone of a local git repo via file:// URL
        let repo = work.path().join("sample-repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("README.md"), "# Sample Repo\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "init",
        ]);
        let expected_sha = git(&["rev-parse", "HEAD"]).trim().to_string();
        let file_url = format!("file://{}", repo.display());
        assert!(looks_like_git_url(&file_url));
        let cloned = stage_git_repo(&file_url, state.path(), false).unwrap();
        assert_eq!(cloned.source_kind, "git-repo");
        assert_eq!(cloned.pin_sha.as_deref(), Some(expected_sha.as_str()));
        assert!(cloned.root.join("README.md").is_file());
    }

    #[test]
    fn fast_first_slice_prioritizes_query_matching_files_and_abstention_fires_on_missing_evidence()
    {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(dir.path().join(format!("other_{i}.txt")), "noise\n").unwrap();
        }
        std::fs::write(dir.path().join("README.md"), "# Overview\n").unwrap();
        std::fs::write(dir.path().join("wal_rotation.rs"), "fn rotate() {}\n").unwrap();

        let (total, slice) = select_fast_first_slice(dir.path(), "wal rotation", 3);
        assert_eq!(total, 12);
        assert_eq!(slice.len(), 3);
        assert!(
            slice[0].ends_with("wal_rotation.rs"),
            "query-matching file ranked first: {slice:?}"
        );

        // Missing evidence abstains explicitly.
        let empty = assess_abstention(&json!({"hits": {"hits": []}}), DEFAULT_P_MIN);
        assert!(empty.abstain && empty.escalate);
        assert!(empty
            .abstain_reason
            .as_deref()
            .unwrap()
            .contains("no matching evidence"));

        // Weak/below-threshold calibrated score abstains explicitly.
        let weak = assess_abstention(&json!({"hits": {"hits": [{"_score": 5.0}]}}), DEFAULT_P_MIN);
        assert!(weak.abstain && weak.escalate);
        assert!(weak.p_cal < DEFAULT_P_MIN);
        assert!(weak
            .abstain_reason
            .as_deref()
            .unwrap()
            .contains("calibrated confidence"));

        // Lowering p_min below calibrated confidence allows non-abstaining answer.
        let strong_low_bar = assess_abstention(
            &json!({"hits": {"hits": [{"_score": 100.0}, {"_score": 5.0}]}}),
            0.10,
        );
        assert!(!strong_low_bar.abstain && !strong_low_bar.escalate);
        assert!(strong_low_bar.abstain_reason.is_none());
    }
}
