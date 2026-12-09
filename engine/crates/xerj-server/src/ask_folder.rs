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
//! `xerj "<question>"` and `xerj ask "<question>"` with no folder: when the
//! working directory is inside an indexed folder, [`local_request`] answers
//! from that index first. Only a question with no local hit, or one that
//! carries a hub flag, goes on to the hub.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use xerj_autoindex::esclient::Es;
use xerj_autoindex::staleness::{self, IndexStamp, WalkLimits};
use xerj_common::localauth;
use xerj_common::localnode;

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
  --json              print the search response as JSON
  --fresh             rebuild the folder's index from scratch
  --no-reindex        answer from what is already indexed, without the
                      changed-file check
  --yes               approve a large folder's indexing plan up front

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

/// The index `root` is already in: the newest run among the prefixes whose
/// latest run recorded exactly this folder. With `prefix`, only that one.
pub fn index_of_folder(runs: &[Value], root: &Path, prefix: Option<&str>) -> Option<IndexStamp> {
    latest_stamps(runs)
        .into_iter()
        .filter(|stamp| Path::new(stamp.root.trim()) == root)
        .filter(|stamp| prefix.is_none_or(|p| stamp.prefix == p))
        .reduce(newer_stamp)
}

/// The index that covers `dir`: the deepest indexed folder that is `dir` or
/// one of its parents, and the newest run when two prefixes hold that folder.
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
    covering
        .into_iter()
        .filter(|stamp| depth(stamp) == deepest)
        .reduce(newer_stamp)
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
/// ([`staleness::hint_for_stamp`]). Metadata only: no file is read and
/// nothing is sent to the node.
///
/// A folder whose own mtime is newer than the index, with no newer file in
/// it, is reported as changed without asking the catalog which path is gone:
/// autoindex settles that, and a wrong "changed" costs one re-run while a
/// wrong "fresh" would answer from a removed page.
pub fn folder_freshness(stamp: &IndexStamp, limits: &WalkLimits) -> Freshness {
    let started = Instant::now();
    if !Path::new(stamp.root.trim()).is_dir() {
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
    Freshness::Fresh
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
    let known = index_of_folder(&catalog_runs(&es), &root, req.prefix.as_deref());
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

    let code = match answered {
        Some(out) => {
            use std::io::Write;
            let _ = std::io::stderr().write_all(&out.stderr);
            let _ = std::io::stdout().write_all(&out.stdout);
            out.status.code()
        }
        None => search_command().status().context("run xerj search")?.code(),
    };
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
    pub json: bool,
}

/// The question, when the arguments ask nothing only the hub can answer.
///
/// `--json` and `--url` mean the same to both routes. Any other flag
/// (`--corpus`, `--def`, `--offline`, `--hub`, ...) names the hub, so the
/// arguments go there unchanged and this returns `None`.
pub fn local_request(args: &[String]) -> Option<LocalAsk> {
    let mut ask = LocalAsk {
        question: String::new(),
        url: None,
        json: false,
    };
    let mut words: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => ask.json = true,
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

/// The last stdout line of a local answer, in the words the hub answer ends
/// with (`answered from: local pack`, `answered from: hosted hub`).
pub fn answered_from_line(stamp: &IndexStamp) -> String {
    format!(
        "answered from: local index {} ({})",
        stamp.prefix,
        stamp.root.trim()
    )
}

/// Answer a folder-less question from the index that covers the working
/// directory. `None` hands the question to the hub: no node is serving (none
/// is started for this), no index covers the directory, or the index has no
/// passage for the question.
pub fn run_local(ask: &LocalAsk) -> Option<i32> {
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
    let stamp = index_covering(&catalog_runs(&es), &dir)?;
    let exe = std::env::current_exe().ok()?;
    let node = Node { url, api_key };
    let mut search = child(&exe, &node);
    search
        .arg("search")
        .args(["--url", &node.url, "--prefix", &stamp.prefix]);
    if ask.json {
        search.arg("--json");
    }
    search.arg(&ask.question);
    let found = search
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .ok()?;
    let answered = found.status.code() == Some(0)
        && !found.stdout.is_empty()
        && (!ask.json || json_has_hits(&found.stdout));
    if !answered {
        eprintln!(
            "xerj ask: no passage for this question in the local index {} ({}); asking the hub",
            stamp.prefix,
            stamp.root.trim()
        );
        return None;
    }
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(&found.stdout);
    if !found.stdout.ends_with(b"\n") {
        let _ = out.write_all(b"\n");
    }
    // `--json` keeps stdout one JSON document.
    if ask.json {
        eprintln!("{}", answered_from_line(&stamp));
    } else {
        let _ = writeln!(out, "{}", answered_from_line(&stamp));
    }
    eprintln!(
        "xerj ask: this directory is indexed, so the answer is from its index; \
         for a hub corpus instead: xerj ask --hub \"{}\"",
        ask.question
    );
    Some(0)
}

/// `xerj search --json` prints the response with or without hits and exits 0.
fn json_has_hits(stdout: &[u8]) -> bool {
    serde_json::from_slice::<Value>(stdout)
        .ok()
        .and_then(|resp| {
            resp.pointer("/hits/hits")
                .and_then(Value::as_array)
                .map(|hits| !hits.is_empty())
        })
        .unwrap_or(false)
}

/// `xerj ask` with no folder, and the bare `xerj "<question>"`: the index
/// that covers the working directory first, then the hub.
pub fn local_then_hub(args: &[String]) -> i32 {
    match local_request(args).and_then(|ask| run_local(&ask)) {
        Some(code) => code,
        None => xerj_hub::cli::run_ask(args),
    }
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
    /// hub only. A plain question is local first; a hub flag stays a hub ask.
    #[test]
    fn a_plain_question_is_a_local_request_and_a_hub_flag_is_not() {
        let ask = local_request(&s(&["how does the wal rotate"])).unwrap();
        assert_eq!(ask.question, "how does the wal rotate");
        assert!(!ask.json && ask.url.is_none());
        let ask =
            local_request(&s(&["how", "does", "--json", "it", "--url", "http://x:1"])).unwrap();
        assert_eq!(ask.question, "how does it");
        assert!(ask.json);
        assert_eq!(ask.url.as_deref(), Some("http://x:1"));
        for hub in [
            &["--corpus", "lz4", "frame format"][..],
            &["--offline", "frame format"],
            &["--hub", "frame format"],
            &["--def", "LZ4_compress"],
            &["frame format", "--url"],
            &["--json"],
            &[],
        ] {
            assert_eq!(local_request(&s(hub)), None, "{hub:?}");
        }
    }

    #[test]
    fn the_last_line_of_a_local_answer_names_the_index_and_the_folder() {
        let stamp = index_of_folder(
            &[run_doc("ax", "/src/qdrant", "2026-12-08T10:00:00Z", 1)],
            Path::new("/src/qdrant"),
            None,
        )
        .unwrap();
        assert_eq!(
            answered_from_line(&stamp),
            "answered from: local index ax (/src/qdrant)"
        );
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
