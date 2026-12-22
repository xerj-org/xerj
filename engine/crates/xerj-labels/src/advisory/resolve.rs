//! Finds the commits that fixed an advisory, on one branch, and says how they were found (`LockEntry::method`):
//!
//! | method | evidence |
//! |---|---|
//! | `git` | the advisory prints the hash |
//! | `svn` | it prints an `r`-number, which `refs/notes/commits` maps to a commit |
//! | `cvs-date` | CVS era: branch, file names and the "Corrected" time match a converted commit |
//! | `patch-match` | no usable revision: the commit changes the same lines as the published patch |
//! | `patch-on-base` | no such commit: the patch fits the version of the file from just before the correction |
//! | `patch` | only the patch's hunks are known |
//! | `manual-subject` | found by hand, by date and subject |
//! | `none`, `ports` | nothing found; third-party software, whose fix is not in this repository |

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime};
use fancy_regex::Regex;
use rayon::prelude::*;

use super::build::{advisory_files, useful, BuildInputs};
use super::fetch::{advisory_url, fetch_blobs, patch_bytes, patch_file_name, Upstream};
use super::format::AdvisoryFormat;
use super::freebsd::{FreeBsd, IdKey, PATCH_URL};
use super::git::Repo;
use super::lock::{LockBase, LockCommit, LockEntry, LockPatch};
use super::patch::{common, normalize_line, parse_patch, total, FilePatch, LineCounts};
use super::pytext::{decode_text_file, re, round, strip};
use super::{sha256, Advisory, RevisionKind};

const KERNEL: &str = "sys/";
const DAY: i64 = 86_400;
/// A commit that touches more files than this is a vendor import; another branch may have the bare fix.
const IMPORT_FILES: usize = 40;
/// Share of a patch's changed lines a commit must have to count as the same change.
const SAME_CHANGE: f64 = 0.6;

/// Branches of the years when advisories did not name revisions, in the order they are searched.
const OLD_BRANCHES: [&str; 5] = ["main", "stable/4", "stable/3", "stable/2.2", "stable/2.1"];
/// Branches whose trees tell where a file named in a patch lives.
const PATH_BRANCHES: [&str; 9] = [
    "main",
    "stable/4",
    "stable/3",
    "stable/2.2",
    "stable/2.1",
    "stable/5",
    "stable/6",
    "stable/7",
    "stable/8",
];

/// Fixes found by hand. The `r`-numbers issued after the switch from Subversion to git (December 2020) have no note;
/// for SA-01:39 the patch files are gone from the server.
const BY_HAND: [(&str, &str, &[&str]); 5] = [
    (
        "SA-01:39.tcp-isn",
        "stable/4",
        &["7c60d0c16fe3847b1439874b056bbd53132354c7"],
    ),
    (
        "SA-21:01.fsdisclosure",
        "releng/12.2",
        &[
            "6bddcd7682b1ac90f01134c7ffa3f9ed023b1338",
            "fdf069c1689b5d958540b34519e65a4cceb42545",
        ],
    ),
    (
        "SA-21:02.xenoom",
        "releng/12.2",
        &[
            "4e71c6a2e1671b563f36bbcfff5ff9981631dc2b",
            "0b9b9a15c24142efcd675b454843991856af1c97",
        ],
    ),
    ("SA-21:17.openssl", "releng/12.2", &["895e0245469"]),
    ("SA-23:05.openssh", "releng/12.4", &["e374f1ec937"]),
];

/// Subversion revision -> commits, each with the branch it is on.
pub struct SvnMap(HashMap<String, Vec<(String, String)>>);

impl SvnMap {
    /// Read the map from `refs/notes/commits`, fetching it once into its own repository under the cache folder.
    pub fn load(inputs: &BuildInputs, upstream: &dyn Upstream) -> Result<SvnMap> {
        const NOTES: &str = "refs/notes/commits";
        let dir = inputs.cache_dir.join("adv_notes.git");
        std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        let notes = Repo::new(&dir);
        if notes.commit(NOTES)?.is_none() {
            let url = Repo::new(inputs.src_git).text(&["config", "remote.origin.url"])?;
            notes.text(&["init", "-q", "--bare"])?;
            let refs = format!("{NOTES}:{NOTES}");
            upstream.git_fetch(
                &dir,
                &["fetch", "-q", "--depth", "1", strip(&url), &refs],
                b"",
            )?;
            ensure!(notes.commit(NOTES)?.is_some(), "cannot fetch {NOTES}");
        }
        // Each note is a file named after its commit, split into folders.
        let tree = notes.text(&["ls-tree", "-r", NOTES])?;
        let entries: Vec<(String, String)> = tree
            .lines()
            .filter_map(|l| {
                let (meta, path) = l.split_once('\t')?;
                Some((meta.split(' ').nth(2)?.to_owned(), path.replace('/', "")))
            })
            .collect();
        let bodies = notes.objects(entries.iter().map(|(blob, _)| blob))?;
        let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (blob, commit) in &entries {
            let body = bodies
                .get(blob)
                .map(|b| String::from_utf8_lossy(b))
                .unwrap_or_default();
            if let Some(m) = re!(r"svn path=(\S+); revision=(\d+)").captures(&body) {
                let place = m[1].trim_matches('/').to_owned();
                map.entry(m[2].to_owned())
                    .or_default()
                    .push((commit.clone(), place));
            }
        }
        Ok(SvnMap(map))
    }
}

/// Seconds since 1970 of `YYYY-MM-DD[ HH:MM[:SS]]`.
fn seconds(date: &str) -> Option<i64> {
    let full = match date.len() {
        10 => format!("{date} 00:00:00"),
        16 => format!("{date}:00"),
        _ => date.to_owned(),
    };
    Some(
        NaiveDateTime::parse_from_str(&full, "%Y-%m-%d %H:%M:%S")
            .ok()?
            .and_utc()
            .timestamp(),
    )
}

/// Search order: newest stable branch, then main, then the newest release branch.
fn branch_order(branch: &str) -> (u8, Reverse<u32>, Reverse<u32>) {
    match re!(r"^(stable|releng)/(\d+)(?:\.(\d+))?").captures(branch) {
        Some(m) => {
            let number = |i| m.get(i).and_then(|x| x.as_str().parse().ok()).unwrap_or(0);
            (
                if &m[1] == "stable" { 0 } else { 2 },
                Reverse(number(2)),
                Reverse(number(3)),
            )
        }
        None => (if branch == "main" { 1 } else { 3 }, Reverse(0), Reverse(0)),
    }
}

/// Group items by branch, in search order.
fn by_branch<T>(items: impl Iterator<Item = (String, T)>) -> Vec<(String, Vec<T>)> {
    let mut out: Vec<(String, Vec<T>)> = Vec::new();
    for (branch, item) in items {
        match out.iter_mut().find(|(b, _)| *b == branch) {
            Some((_, list)) => list.push(item),
            None => out.push((branch, vec![item])),
        }
    }
    out.sort_by_key(|(b, _)| branch_order(b));
    out
}

fn unique<T: Clone + Eq + std::hash::Hash>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|x| seen.insert(x.clone()))
        .collect()
}

fn commit(hash: String) -> LockCommit {
    LockCommit {
        hash,
        ..LockCommit::default()
    }
}

/// The files a patch changes, with their paths in the repository. Files that change with every advisory are left out.
pub(super) fn patches_of(
    a: &Advisory,
    entry: &LockEntry,
    patches_dir: &Path,
    repo: &Repo,
    format: &dyn AdvisoryFormat,
) -> Result<Vec<FilePatch>> {
    let text = match &entry.patch {
        Some(p) => {
            let path = patches_dir.join(patch_file_name(&a.id, &p.url));
            decode_text_file(&std::fs::read(&path).with_context(|| path.display().to_string())?)
        }
        None if a.has_inline_patch => a.text.clone(),
        None => return Ok(Vec::new()),
    };
    let mut out = parse_patch(&text);
    out.retain(|p| !format.is_noise(&p.raw_path));
    for p in &mut out {
        p.path = repository_path(&p.raw_path, &a.text, repo)?;
    }
    Ok(out)
}

/// Map a path written in a patch to a repository path. Patches were made in CVS trees, in `/usr/src` or in the folder
/// the advisory tells the reader to change to.
fn repository_path(raw: &str, advisory: &str, repo: &Repo) -> Result<String> {
    let path = raw.replace("/Attic/", "/");
    let path =
        re!(r"^.*?/?(?:CVS/src|FreeBSD-CVS/src|freebsd/src|ncvs/src|usr/src)/").replace(&path, "");
    let path = path.trim_start_matches('/');
    let path = path
        .strip_prefix("./")
        .or_else(|| path.strip_prefix("src/"))
        .unwrap_or(path);
    for branch in PATH_BRANCHES {
        if repo.tree(branch)?.contains(path) {
            return Ok(path.to_owned());
        }
    }
    let folders = re!(r"cd /usr/src/(\S+)")
        .captures_iter(advisory)
        .map(|m| m[1].trim_matches('/').to_owned());
    for folder in folders.chain(["sys".to_owned()]) {
        let candidate = format!("{folder}/{path}");
        for branch in OLD_BRANCHES {
            if repo.tree(branch)?.contains(&candidate) {
                return Ok(candidate);
            }
        }
    }
    // A bare file name is good enough when only one file has it.
    let suffix = format!("/{path}");
    for branch in &OLD_BRANCHES[1..] {
        let tree = repo.tree(branch)?;
        let mut hits = tree.iter().filter(|p| p.ends_with(&suffix));
        if let (Some(hit), None) = (hits.next(), hits.next()) {
            return Ok(hit.clone());
        }
    }
    Ok(path.to_owned())
}

/// The published patches of an advisory, the one for `branch` first.
fn patch_choices(a: &Advisory, branch: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for url in &a.patch_urls {
        let Some((_, rest)) = url.split_once("/patches/") else {
            continue;
        };
        let name = rest.rsplit('/').next().unwrap_or("");
        let is_patch = name.contains("patch") || name.contains("diff");
        if is_patch && !re!(r"\.t[gb]z|\.tar").is_match(name) {
            urls.push(format!("{PATCH_URL}{rest}"));
        }
    }
    let major = re!(r"/(\d+)")
        .captures(branch)
        .map_or(String::new(), |m| m[1].to_owned());
    let mut urls = unique(urls);
    urls.sort_by_key(|url| {
        let name = url.rsplit('/').next().unwrap_or("");
        let name = re!(r"\.(patch|diff).*").replace(name, "");
        let versions = versions_in(&name, major.parse().is_ok_and(|m: u32| m < 10));
        if versions.contains(&major) {
            0
        } else if versions.is_empty() {
            1
        } else {
            2
        }
    });
    urls
}

/// Major versions a patch file name may stand for: `foo-11.2` -> 11, and for old branches also `foo-42` -> 4.
fn versions_in(name: &str, single_digit: bool) -> Vec<String> {
    // These need look-around: a version may not start or stop in the middle of a number.
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?<![\d.])(\d{1,2})(?:[._-]?(?:\d+|x|stable))?(?!\d)")
            .expect("built-in pattern")
    });
    static GLUED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?<!\d)(\d)\d{1,2}(?!\d)").expect("built-in pattern"));
    let find = |re: &Regex| -> Vec<String> {
        re.captures_iter(name)
            .map_while(Result::ok)
            .filter_map(|m| Some(m.get(1)?.as_str().to_owned()))
            .collect()
    };
    let mut out = find(&VERSION);
    if single_digit {
        out.extend(find(&GLUED));
    }
    out
}

/// Commits that may hold the change of one file on one branch, with their times.
struct Candidates {
    path: String,
    branch: String,
    commits: Vec<(String, i64)>,
}

/// Files of a patch that no known commit covers, and where to look for them.
struct Search<'a> {
    advisory: &'a Advisory,
    patches: Vec<&'a FilePatch>,
    candidates: Vec<Candidates>,
}

impl Search<'_> {
    fn paths(&self) -> BTreeSet<&str> {
        self.patches.iter().map(|p| p.path.as_str()).collect()
    }
}

struct Resolver<'a> {
    repo: Repo,
    inputs: &'a BuildInputs<'a>,
    svn: &'a SvnMap,
    upstream: &'a dyn Upstream,
    /// (branch, year) -> tip of the branch at the end of that year
    tips: Mutex<HashMap<(String, i32), String>>,
}

impl Resolver<'_> {
    fn has_branch(&self, branch: &str) -> Result<bool> {
        Ok(self.repo.branch_ref(branch)?.is_some())
    }

    fn log(
        &self,
        format: &str,
        since: i64,
        until: i64,
        tip: &str,
        paths: &[String],
    ) -> Result<Vec<(String, String)>> {
        let (format, since, until) = (
            format!("--format=%H {format}"),
            format!("--since={since}"),
            format!("--until={until}"),
        );
        let mut args = vec!["log", &format, &since, &until, tip, "--"];
        args.extend(paths.iter().map(String::as_str));
        let out = self.repo.text(&args)?;
        Ok(out
            .split('\n')
            .filter_map(|l| l.split_once(' '))
            .map(|(h, x)| (h.to_owned(), x.to_owned()))
            .collect())
    }

    /// Commits on `branch` that touch `paths`, newest first.
    fn history(
        &self,
        branch: &str,
        since: i64,
        until: i64,
        paths: &[String],
    ) -> Result<Vec<(String, i64)>> {
        let tip = self.tip_after(branch, until)?;
        let log = self.log("%ct", since, until, &tip, paths)?;
        Ok(log
            .into_iter()
            .filter_map(|(h, t)| Some((h, t.parse().ok()?)))
            .collect())
    }

    /// The branch's tip at the end of the year after `time`. Starting there saves git from walking 25 years of history
    /// for every query.
    fn tip_after(&self, branch: &str, time: i64) -> Result<String> {
        let whole = self
            .repo
            .branch_ref(branch)?
            .with_context(|| format!("no branch {branch}"))?;
        let year =
            DateTime::from_timestamp(time, 0).map_or(i32::MAX, |d| d.year().saturating_add(1));
        if year > 2024 {
            return Ok(whole);
        }
        let key = (branch.to_owned(), year);
        if let Some(tip) = self.tips.lock().expect("no panics while locked").get(&key) {
            return Ok(tip.clone());
        }
        let end = NaiveDate::from_ymd_opt(year, 12, 31)
            .context("year out of range")?
            .and_time(Default::default());
        let tip = self
            .last_before(&whole, end.and_utc().timestamp())?
            .unwrap_or(whole);
        self.tips
            .lock()
            .expect("no panics while locked")
            .insert(key, tip.clone());
        Ok(tip)
    }

    fn last_before(&self, tip: &str, time: i64) -> Result<Option<String>> {
        let out = self
            .repo
            .text(&["rev-list", "-1", &format!("--until={time}"), tip])?;
        Ok(Some(strip(&out).to_owned()).filter(|h| !h.is_empty()))
    }

    fn commit_time(&self, hash: &str) -> Result<i64> {
        let out = self
            .repo
            .text(&["log", "-1", "--no-walk", "--format=%ct", hash])?;
        strip(&out)
            .parse()
            .with_context(|| format!("no commit time for {hash}"))
    }

    fn useful_files(&self, commits: &[LockCommit]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for c in commits {
            out.extend(useful(&self.repo.changes(&c.hash)?, c, &FreeBsd).map(|x| x.path.clone()));
        }
        Ok(out)
    }

    /// The commit an advisory lists may only bump the version file. The fix is then its neighbour with the same subject.
    fn siblings(&self, hash: &str, branch: &str) -> Result<Vec<String>> {
        let Some(tip) = self.repo.branch_ref(branch)? else {
            return Ok(Vec::new());
        };
        let subject = self
            .repo
            .text(&["log", "-1", "--no-walk", "--format=%s", hash])?;
        let time = self.commit_time(hash)?;
        let mut out = Vec::new();
        for (h, s) in self.log("%s", time - 7200, time + 7200, &tip, &[])? {
            if s == strip(&subject)
                && h != hash
                && !self.useful_files(&[commit(h.clone())])?.is_empty()
            {
                out.push(h);
            }
        }
        Ok(out)
    }

    /// The commits of one row of the table of corrections.
    fn listed_commit(&self, c: &super::Correction) -> Result<Option<String>> {
        if c.kind == RevisionKind::Git {
            return self.repo.commit(&c.hash);
        }
        let place = if c.branch == "main" {
            "head"
        } else {
            &c.branch
        };
        for (hash, at) in self.svn.0.get(&c.rev[1..]).into_iter().flatten() {
            let on_branch = at
                .strip_prefix(place)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            if on_branch && self.repo.commit(hash)?.is_some() {
                return Ok(Some(hash.clone()));
            }
        }
        Ok(None)
    }

    /// Use the git hashes and Subversion revisions the advisory prints.
    fn resolve_by_table(&self, a: &Advisory) -> Result<LockEntry> {
        if let Some((_, branch, hashes)) = BY_HAND.iter().find(|(id, ..)| *id == a.id) {
            let found: Option<Vec<String>> = hashes
                .iter()
                .map(|h| self.repo.commit(h))
                .collect::<Result<_>>()?;
            if let Some(found) = found {
                return Ok(LockEntry {
                    method: "manual-subject".into(),
                    branch: branch.to_string(),
                    commits: found.into_iter().map(commit).collect(),
                    ..LockEntry::default()
                });
            }
        }
        let rows = a
            .corrected
            .iter()
            .filter(|c| c.kind != RevisionKind::Cvs && !c.branch.is_empty());
        let mut notes = Vec::new();
        // Vendor imports: (number of files, had notes, entry). Kept in case every branch only has the import.
        let mut imports: Vec<(usize, bool, LockEntry)> = Vec::new();
        for (branch, rows) in by_branch(rows.map(|c| (c.branch.clone(), c))) {
            let mut listed = Vec::new();
            for c in &rows {
                match self.listed_commit(c)? {
                    Some(hash) => listed.push(hash),
                    None => {
                        let name = if c.hash.is_empty() { &c.rev } else { &c.hash };
                        notes.push(format!("{branch} {name}: not in clone"));
                    }
                }
            }
            let listed = unique(listed);
            let mut fix = Vec::new();
            for hash in &listed {
                if !self.useful_files(&[commit(hash.clone())])?.is_empty() {
                    fix.push(hash.clone());
                }
            }
            if fix.is_empty() {
                for hash in &listed {
                    fix.extend(self.siblings(hash, &branch)?);
                }
            }
            let fix: Vec<LockCommit> = fix.into_iter().map(commit).collect();
            let files = self.useful_files(&fix)?;
            if fix.is_empty() {
                continue;
            }
            if files.iter().all(|p| p.starts_with("tests/")) {
                notes.push(format!("{branch}: the listed commit only adds tests"));
                continue;
            }
            let method = if rows[0].kind == RevisionKind::Git {
                "git"
            } else {
                "svn"
            };
            let entry = LockEntry {
                method: method.into(),
                branch,
                commits: fix,
                ..LockEntry::default()
            };
            if files.len() <= IMPORT_FILES {
                return Ok(LockEntry {
                    note: notes,
                    ..entry
                });
            }
            imports.push((files.len(), !notes.is_empty(), entry));
        }
        // Notes made after an import was seen belong to it as well, but only if it had some already.
        Ok(match imports.into_iter().min_by_key(|(n, ..)| *n) {
            Some((_, true, entry)) => LockEntry {
                note: notes,
                ..entry
            },
            Some((_, false, entry)) => entry,
            None => LockEntry {
                note: notes,
                ..LockEntry::default()
            },
        })
    }

    /// CVS era: the advisory lists files and dates. Take, for each file, the commit nearest to the date.
    fn resolve_by_cvs(&self, a: &Advisory) -> Result<LockEntry> {
        let rows = a.corrected.iter().filter(|c| {
            c.kind == RevisionKind::Cvs
                && !c.branch.is_empty()
                && !FreeBsd.is_noise(&c.path)
                && !c.path.starts_with("ports/")
        });
        for (branch, paths) in by_branch(rows.map(|c| (c.branch.clone(), c.path.clone()))) {
            if !self.has_branch(&branch)? {
                continue;
            }
            let paths = unique(paths);
            let all: Vec<_> = a
                .corrected_dates
                .iter()
                .filter_map(|d| Some((&d.branch, seconds(&d.date)?)))
                .collect();
            let mut dates: Vec<i64> = all
                .iter()
                .filter(|(b, _)| **b == branch)
                .map(|(_, t)| *t)
                .collect();
            if dates.is_empty() {
                dates = all.iter().map(|(_, t)| *t).collect();
            }
            if dates.is_empty() {
                dates.extend(seconds(&a.announced));
            }
            let (Some(&first), Some(&last)) = (dates.iter().min(), dates.iter().max()) else {
                continue;
            };
            let some = &paths[..paths.len().min(400)];
            let mut best: BTreeMap<String, (i64, String)> = BTreeMap::new();
            for (hash, time) in self.history(&branch, first - 3 * DAY, last + 3 * DAY, some)? {
                let distance = dates.iter().map(|d| (time - d).abs()).min().unwrap_or(0);
                for change in self
                    .repo
                    .changes(&hash)?
                    .iter()
                    .filter(|c| paths.contains(&c.path))
                {
                    if best.get(&change.path).is_none_or(|(d, _)| distance < *d) {
                        best.insert(change.path.clone(), (distance, hash.clone()));
                    }
                }
            }
            if best.is_empty() {
                continue;
            }
            let lost = paths.iter().filter(|p| !best.contains_key(*p)).take(5);
            let note = lost
                .map(|p| format!("{branch}: {p} is listed but no commit within 3 days changes it"))
                .collect();
            let mut files: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (path, (_, hash)) in best {
                files.entry(hash).or_default().push(path);
            }
            let mut commits = Vec::new();
            for (hash, paths) in files {
                commits.push((
                    self.commit_time(&hash)?,
                    LockCommit {
                        hash,
                        paths: Some(paths),
                        via: None,
                    },
                ));
            }
            commits.sort_by_key(|(time, _)| *time);
            let commits = commits.into_iter().map(|(_, c)| c).collect();
            return Ok(LockEntry {
                method: "cvs-date".into(),
                branch,
                commits,
                note,
                ..LockEntry::default()
            });
        }
        Ok(LockEntry::default())
    }

    fn resolve_by_revisions(&self, a: &Advisory) -> Result<LockEntry> {
        let table = self.resolve_by_table(a)?;
        if !table.commits.is_empty() {
            return Ok(table);
        }
        let mut cvs = self.resolve_by_cvs(a)?;
        cvs.note.splice(..0, table.note);
        Ok(cvs)
    }

    /// Download the published patch of a kernel advisory, to check the commit against it, and of every advisory that
    /// has no commit yet.
    fn add_patch(&self, a: &Advisory, entry: &mut LockEntry) -> Result<()> {
        let files = self.useful_files(&entry.commits)?;
        if !files.is_empty() && !files.iter().any(|p| p.starts_with(KERNEL)) {
            return Ok(());
        }
        for url in patch_choices(a, &entry.branch) {
            if let Some(bytes) = patch_bytes(&a.id, &url, self.inputs.patches_dir, self.upstream)? {
                entry.patch = Some(LockPatch {
                    url,
                    sha256: sha256(&bytes),
                });
                return Ok(());
            }
        }
        if !a.patch_urls.is_empty() {
            entry
                .note
                .push("no published patch file could be downloaded".into());
        }
        Ok(())
    }

    /// One commit can fix several advisories. Keep only the files that belong to this one: those its patch names, or
    /// without a patch those no other advisory's patch names.
    fn restrict(&self, a: &Advisory, entry: &mut LockEntry, shared: &Shared) -> Result<()> {
        let patched = shared.patched(&a.id);
        let kernel_patch = patched.iter().any(|p| p.starts_with(KERNEL));
        for c in &mut entry.commits {
            let changes = self.repo.changes(&c.hash)?;
            let current: Vec<String> = useful(&changes, c, &FreeBsd)
                .map(|x| x.path.clone())
                .collect();
            let outside_kernel = || {
                current
                    .iter()
                    .filter(|p| !p.starts_with(KERNEL))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let mut keep = if patched.is_empty() || kernel_patch {
                current.clone()
            } else {
                outside_kernel()
            };
            let owners = &shared.owners[&c.hash];
            if owners.len() > 1 {
                if patched.is_empty() {
                    let others: HashSet<&str> = owners
                        .iter()
                        .filter(|o| **o != a.id)
                        .flat_map(|o| shared.patched(o))
                        .collect();
                    keep.retain(|p| !others.contains(p.as_str()));
                } else {
                    keep.retain(|p| patched.contains(p.as_str()));
                }
            }
            if keep.is_empty() {
                entry.note.push(format!(
                    "{} has no file of the published patch",
                    &c.hash[..12]
                ));
                keep = if kernel_patch {
                    current.clone()
                } else {
                    outside_kernel()
                };
            }
            if keep.len() < current.len() {
                keep.sort();
                c.paths = Some(keep);
            }
        }
        entry
            .commits
            .retain(|c| c.paths.as_ref().is_none_or(|p| !p.is_empty()));
        Ok(())
    }

    /// Changed lines of one file in one commit.
    fn commit_lines(&self, hash: &str, path: &str) -> Result<LineCounts> {
        let parent = format!("{hash}^");
        let diff = self.repo.text(&[
            "diff-tree",
            "-p",
            "-U0",
            "--no-renames",
            &parent,
            hash,
            "--",
            path,
        ])?;
        let mut out = LineCounts::new();
        for line in diff
            .split('\n')
            .filter(|l| !l.starts_with("+++") && !l.starts_with("---"))
        {
            if let Some(sign) = line.chars().next().filter(|c| matches!(c, '+' | '-')) {
                let text = normalize_line(&line[1..]);
                if !text.is_empty() {
                    *out.entry(format!("{sign}{text}")).or_default() += 1;
                }
            }
        }
        Ok(out)
    }

    /// Kernel files the commits do touch, but with too few of the patch's lines: the fix was split over commits.
    fn half_fixed(&self, entry: &LockEntry, patches: &[FilePatch]) -> Result<HashSet<String>> {
        let have: HashSet<String> = self.useful_files(&entry.commits)?.into_iter().collect();
        let mut out = HashSet::new();
        let paths: BTreeSet<&String> = patches
            .iter()
            .map(|p| &p.path)
            .filter(|p| p.starts_with(KERNEL))
            .collect();
        for path in paths.into_iter().filter(|p| have.contains(*p)) {
            let mut done = LineCounts::new();
            for c in &entry.commits {
                for (line, n) in self.commit_lines(&c.hash, path)? {
                    *done.entry(line).or_default() += n;
                }
            }
            let share = |p: &FilePatch| {
                let lines = p.changed_lines();
                match total(&lines) {
                    0 => 0.0,
                    n => common(&lines, &done) as f64 / n as f64,
                }
            };
            if !patches
                .iter()
                .filter(|p| p.path == *path)
                .any(|p| share(p) >= SAME_CHANGE)
            {
                out.insert(path.clone());
            }
        }
        Ok(out)
    }

    /// The period in which the fix must have been committed.
    fn window(&self, a: &Advisory) -> Result<(i64, i64)> {
        let announced = seconds(&a.announced).with_context(|| format!("{}: no date", a.id))?;
        let dates = a.corrected_dates.iter().filter_map(|d| seconds(&d.date));
        let first = dates
            .clone()
            .min()
            .map_or(announced - 240 * DAY, |t| t - 45 * DAY);
        Ok((
            first,
            dates.chain([announced]).max().unwrap_or(announced) + 45 * DAY,
        ))
    }

    fn search<'a>(
        &self,
        a: &'a Advisory,
        entry: &LockEntry,
        patches: &'a [FilePatch],
    ) -> Result<Option<Search<'a>>> {
        let split = self.half_fixed(entry, patches)?;
        let have: HashSet<String> = self.useful_files(&entry.commits)?.into_iter().collect();
        let open = |p: &&FilePatch| {
            p.path.starts_with(KERNEL) && (!have.contains(&p.path) || split.contains(&p.path))
        };
        let mut out = Search {
            advisory: a,
            patches: patches.iter().filter(open).collect(),
            candidates: Vec::new(),
        };
        if out.patches.is_empty() {
            return Ok(None);
        }
        let (branches, (since, until)) = if !entry.commits.is_empty() {
            let dates = a
                .corrected_dates
                .iter()
                .filter(|d| d.branch == entry.branch);
            let mut dates: Vec<i64> = dates.filter_map(|d| seconds(&d.date)).collect();
            if dates.is_empty() {
                dates.extend(seconds(&a.announced));
            }
            let first = dates
                .iter()
                .min()
                .with_context(|| format!("{}: no date", a.id))?;
            let last = dates.iter().max().unwrap_or(first);
            (
                vec![entry.branch.clone()],
                (first - 90 * DAY, last + 90 * DAY),
            )
        } else if a.year < 2002 {
            (OLD_BRANCHES.map(str::to_owned).to_vec(), self.window(a)?)
        } else {
            let named = a
                .corrected_dates
                .iter()
                .map(|d| d.branch.clone())
                .filter(|b| !b.is_empty());
            (unique(named), self.window(a)?)
        };
        let paths: Vec<String> = out.paths().into_iter().map(str::to_owned).collect();
        for path in &paths {
            for branch in &branches {
                if self.has_branch(branch)? {
                    let commits = self.history(branch, since, until, std::slice::from_ref(path))?;
                    out.candidates.push(Candidates {
                        path: path.clone(),
                        branch: branch.clone(),
                        commits,
                    });
                }
            }
        }
        Ok(Some(out))
    }

    /// Blobs needed to compare a search's candidates with the patch.
    fn search_blobs(&self, search: &Search, entry: &LockEntry) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let end = self.window(search.advisory)?.1;
        for c in &search.candidates {
            for (hash, _) in &c.commits {
                let changes = self.repo.changes(hash)?;
                out.extend(
                    changes
                        .iter()
                        .filter(|x| x.path == c.path)
                        .flat_map(|x| [x.old.clone(), x.new.clone()]),
                );
            }
            if search.advisory.year < 2002 && entry.commits.is_empty() {
                let tip = self.tip_after(&c.branch, end)?;
                if let Some(base) = self.last_before(&tip, end)? {
                    out.extend(self.repo.file_id(&base, &c.path)?);
                }
            }
        }
        Ok(out)
    }

    /// Commits whose changed lines are those of the patch, for each file. One commit when it has most of the patch;
    /// several when each is a part of it.
    fn matching_commits(
        &self,
        search: &Search,
        entry: &LockEntry,
    ) -> Result<Vec<(String, Vec<Found>)>> {
        let end = self.window(search.advisory)?.1;
        let mut out = Vec::new();
        for path in search.paths() {
            let patches: Vec<LineCounts> = search
                .patches
                .iter()
                .filter(|p| p.path == path)
                .map(|p| p.changed_lines())
                .collect();
            let mut best: Option<((f64, i64, i64, String), Found)> = None;
            let mut parts: BTreeMap<String, Found> = BTreeMap::new();
            for c in search.candidates.iter().filter(|c| c.path == path) {
                let rank = OLD_BRANCHES
                    .iter()
                    .position(|b| *b == c.branch)
                    .map_or(-9, |i| -(i as i64));
                for (hash, time) in &c.commits {
                    if entry.commits.iter().any(|known| known.hash == *hash) {
                        continue;
                    }
                    let found = Found {
                        hash: hash.clone(),
                        branch: c.branch.clone(),
                    };
                    let lines = self.commit_lines(hash, path)?;
                    for patch in &patches {
                        let same = common(patch, &lines) as f64;
                        let share = if patch.is_empty() {
                            0.0
                        } else {
                            same / total(patch) as f64
                        };
                        if total(&lines) >= 3 && same / total(&lines) as f64 >= 0.8 {
                            parts.insert(hash.clone(), found.clone());
                        }
                        let key = (round(share, 3), rank, -(time - end).abs(), hash.clone());
                        if share >= SAME_CHANGE && best.as_ref().is_none_or(|(b, _)| key > *b) {
                            best = Some((key, found.clone()));
                        }
                    }
                }
            }
            let found = best.map_or_else(|| parts.into_values().collect(), |(_, f)| vec![f]);
            out.push((path.to_owned(), found));
        }
        Ok(out)
    }

    /// A version of the file from the time of the fix that the patch fits.
    fn base_version(&self, search: &Search, path: &str) -> Result<Option<LockBase>> {
        let end = self.window(search.advisory)?.1;
        for branch in OLD_BRANCHES {
            if !self.has_branch(branch)? {
                continue;
            }
            let mut versions =
                Vec::from_iter(self.last_before(&self.tip_after(branch, end)?, end)?);
            let known = search
                .candidates
                .iter()
                .filter(|c| c.path == path && c.branch == branch);
            versions
                .extend(known.flat_map(|c| c.commits.iter().map(|(hash, _)| format!("{hash}^"))));
            for version in versions {
                let Some(id) = self.repo.file_id(&version, path)? else {
                    continue;
                };
                let blobs = self.repo.blobs([&id])?;
                let Some(text) = blobs.get(&id) else { continue };
                if search
                    .patches
                    .iter()
                    .any(|p| p.path == path && p.apply(text).is_some())
                {
                    let commit = self
                        .repo
                        .commit(&version)?
                        .context("the commit was just read")?;
                    return Ok(Some(LockBase {
                        path: path.to_owned(),
                        commit,
                        branch: branch.to_owned(),
                    }));
                }
            }
        }
        Ok(None)
    }

    fn add_matches(
        &self,
        search: &Search,
        entry: &mut LockEntry,
        found: Vec<(String, Vec<Found>)>,
    ) -> Result<()> {
        let mut files: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        let mut rest = Vec::new();
        for (path, commits) in found {
            if commits.is_empty() {
                rest.push(path);
                continue;
            }
            for c in commits {
                files
                    .entry((c.branch, c.hash))
                    .or_default()
                    .push(path.clone());
            }
        }
        if !files.is_empty() && entry.commits.is_empty() {
            entry.method = "patch-match".into();
            let mut branches: Vec<&str> = unique(files.keys().map(|(b, _)| b.as_str()));
            branches.sort_by_key(|b| branch_order(b));
            entry.branch = branches.join(",");
        }
        let mut commits = Vec::new();
        for ((_, hash), paths) in files {
            let via = Some("patch-match".to_owned());
            commits.push((
                self.commit_time(&hash)?,
                LockCommit {
                    hash,
                    paths: Some(paths),
                    via,
                },
            ));
        }
        commits.sort_by_key(|(time, _)| *time);
        entry.commits.extend(commits.into_iter().map(|(_, c)| c));
        if !rest.is_empty() && !entry.commits.is_empty() {
            let shown = rest.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
            entry.note.push(format!(
                "patch also has changes that no nearby commit on the branch has, in: {shown}"
            ));
        }
        if search.advisory.year < 2002 {
            for path in &rest {
                entry.base.extend(self.base_version(search, path)?);
            }
        }
        if entry.commits.is_empty() {
            entry.method = if entry.base.is_empty() {
                "patch"
            } else {
                "patch-on-base"
            }
            .into();
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Found {
    hash: String,
    branch: String,
}

/// What the advisories of one run have in common.
struct Shared<'a> {
    /// Commit -> the advisories it fixes, also those already in the lock.
    owners: HashMap<String, BTreeSet<String>>,
    patches: &'a HashMap<String, Vec<FilePatch>>,
}

impl<'a> Shared<'a> {
    fn new(
        inputs: &BuildInputs,
        entries: &[(&Advisory, LockEntry)],
        patches: &'a HashMap<String, Vec<FilePatch>>,
    ) -> Self {
        let mut owners: HashMap<String, BTreeSet<String>> = HashMap::new();
        let fresh: HashSet<&str> = entries.iter().map(|(a, _)| a.id.as_str()).collect();
        let known = inputs
            .lock
            .advisories
            .iter()
            .map(|(k, e)| (k.id.as_str(), e));
        let known = known.filter(|(id, _)| !fresh.contains(id));
        for (id, entry) in known.chain(entries.iter().map(|(a, e)| (a.id.as_str(), e))) {
            for c in &entry.commits {
                owners
                    .entry(c.hash.clone())
                    .or_default()
                    .insert(id.to_owned());
            }
        }
        Shared { owners, patches }
    }

    fn patched(&self, id: &str) -> HashSet<&'a str> {
        self.patches
            .get(id)
            .into_iter()
            .flatten()
            .map(|p| p.path.as_str())
            .collect()
    }
}

/// Resolve the fixes of `ids`, whose files must be in the advisories folder. The lock in `inputs` tells which commits
/// are already known to fix other advisories; its entries are not changed.
pub fn resolve(
    inputs: &BuildInputs,
    ids: &[IdKey],
    svn: &SvnMap,
    upstream: &dyn Upstream,
) -> Result<BTreeMap<IdKey, LockEntry>> {
    let repo = Repo::new(inputs.src_git);
    repo.check()?;
    let r = Resolver {
        repo,
        inputs,
        svn,
        upstream,
        tips: Mutex::default(),
    };
    let wanted: HashSet<&IdKey> = ids.iter().collect();
    let mut out = BTreeMap::new();
    let mut advisories = Vec::new();
    for (id, path) in advisory_files(inputs.advisories_dir, &FreeBsd)? {
        if wanted.contains(&id) {
            let bytes = std::fs::read(&path).with_context(|| path.display().to_string())?;
            let entry = LockEntry {
                url: advisory_url(&id.id),
                sha256: sha256(&bytes),
                ..LockEntry::default()
            };
            advisories.push(FreeBsd.parse(&id, &bytes));
            out.insert(id, entry);
        }
    }
    ensure!(
        out.len() == wanted.len(),
        "{} advisory files are missing",
        wanted.len() - out.len()
    );

    // Third-party software: the fix is not in this repository.
    let base: Vec<&Advisory> = advisories
        .iter()
        .filter(|a| a.category != "ports")
        .collect();
    let mut entries: Vec<(&Advisory, LockEntry)> = base
        .par_iter()
        .map(|a| {
            let mut entry = r.resolve_by_revisions(a)?;
            r.add_patch(a, &mut entry)?;
            Ok((*a, entry))
        })
        .collect::<Result<_>>()?;
    let patches: HashMap<String, Vec<FilePatch>> = entries
        .par_iter()
        .map(|(a, e)| {
            Ok((
                a.id.clone(),
                patches_of(a, e, inputs.patches_dir, &r.repo, &FreeBsd)?,
            ))
        })
        .collect::<Result<_>>()?;

    let shared = Shared::new(inputs, &entries, &patches);
    entries
        .par_iter_mut()
        .try_for_each(|(a, entry)| r.restrict(a, entry, &shared))?;

    let mut needed = Vec::new();
    for (a, entry) in &entries {
        let patched = shared.patched(&a.id);
        for c in &entry.commits {
            let changes = r.repo.changes(&c.hash)?;
            let ours = changes.iter().filter(|x| patched.contains(x.path.as_str()));
            needed.extend(ours.flat_map(|x| [x.old.clone(), x.new.clone()]));
        }
    }
    fetch_blobs(&r.repo, &needed, upstream)?;

    let searches: Vec<Option<Search>> = entries
        .par_iter()
        .map(|(a, entry)| r.search(a, entry, &patches[&a.id]))
        .collect::<Result<_>>()?;
    let needed: Vec<Vec<String>> = entries
        .par_iter()
        .zip(&searches)
        .filter_map(|((_, entry), s)| Some((entry, s.as_ref()?)))
        .map(|(entry, s)| r.search_blobs(s, entry))
        .collect::<Result<_>>()?;
    fetch_blobs(&r.repo, &needed.concat(), upstream)?;

    entries
        .par_iter_mut()
        .zip(&searches)
        .try_for_each(|((_, entry), search)| match search {
            Some(s) => {
                let found = r.matching_commits(s, entry)?;
                r.add_matches(s, entry, found)
            }
            None => anyhow::Ok(()),
        })?;

    for (a, mut entry) in entries {
        if entry.commits.is_empty() && entry.method.is_empty() && !patches[&a.id].is_empty() {
            entry.method = "patch".into();
        }
        entry.inline =
            matches!(entry.method.as_str(), "patch" | "patch-on-base") && entry.patch.is_none();
        if entry.method.is_empty() {
            entry.method = "none".into();
        }
        let id = super::id_key(&a.id).context("parsed from a valid id")?;
        if let Some(slot) = out.get_mut(&id) {
            (entry.url, entry.sha256) = (slot.url.clone(), slot.sha256.clone());
            *slot = entry;
        }
    }
    for entry in out.values_mut().filter(|e| e.method.is_empty()) {
        entry.method = "ports".into();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_in_patch_names() {
        for (name, plain, glued) in [
            ("foo-11.2", &["11"][..], &["1"][..]),
            ("foo-42", &["42"], &["4"]),
            ("4x5", &["4", "5"], &[]),
            ("1.2.3", &["1"], &[]),
            ("9-stable-10", &["9", "10"], &["1"]),
            ("a.4.11", &[], &["1"]),
            ("12345", &["12"], &[]),
        ] {
            assert_eq!(versions_in(name, false), plain, "{name}");
            assert_eq!(versions_in(name, true), [plain, glued].concat(), "{name}");
        }
    }

    #[test]
    fn patch_for_the_branch_comes_first() {
        let url = |n: &str| format!("ftp://ftp.example.org/pub/patches/SA-19:01/{n}");
        let a = Advisory {
            patch_urls: [
                "x-11.2.patch",
                "x.patch",
                "x-12.patch",
                "x-12.patch",
                "x.tar.patch.gz",
                "README",
            ]
            .map(url)
            .into(),
            ..Advisory::default()
        };
        let want =
            ["x-12.patch", "x.patch", "x-11.2.patch"].map(|n| format!("{PATCH_URL}SA-19:01/{n}"));
        assert_eq!(patch_choices(&a, "releng/12.0"), want);
    }

    #[test]
    fn branches_in_search_order() {
        let mut b = [
            "releng/12.1",
            "main",
            "stable/9",
            "x",
            "releng/12.10",
            "stable/12",
        ];
        b.sort_by_key(|b| branch_order(b));
        assert_eq!(
            b,
            [
                "stable/12",
                "stable/9",
                "main",
                "releng/12.10",
                "releng/12.1",
                "x"
            ]
        );
    }

    #[test]
    fn dates() {
        assert_eq!(seconds("1970-01-02"), Some(DAY));
        assert_eq!(seconds("1970-01-01 01:00"), Some(3600));
        assert_eq!(seconds("1970-01-01 00:00:09"), Some(9));
        assert_eq!(seconds("2019-13-01"), None);
        assert_eq!(seconds("é2345678"), None);
    }
}
