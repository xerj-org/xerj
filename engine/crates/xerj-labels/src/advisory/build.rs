//! From pinned inputs to records.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use serde_json::{json, Map, Value};

use super::classify::ClassRules;
use super::format::AdvisoryFormat;
use super::freebsd::{FreeBsd, IdKey};
use super::functions::{compare, from_hunks, CAnalyzer, FunctionChange, Origin};
use super::git::{Change, Repo};
use super::lock::{Lock, LockEntry};
use super::patch::FilePatch;
use super::resolve::patches_of;
use super::{fetch, sha256, Advisory};

/// At most this many paths are listed for one advisory; vendor imports touch thousands.
const FILES_MAX: usize = 400;

/// Everything a build reads.
#[derive(Clone, Copy)]
pub struct BuildInputs<'a> {
    /// A clone with full history. It may lack blobs; see [`missing_blobs`].
    pub src_git: &'a Path,
    pub advisories_dir: &'a Path,
    pub patches_dir: &'a Path,
    pub lock: &'a Lock,
    /// Bug classification rules.
    pub class_rules: &'a Value,
    /// Rules of the C analysis.
    pub c_rules: &'a Value,
    /// Scratch space that is safe to delete. Only resolving new advisories uses it.
    pub cache_dir: &'a Path,
}

/// The records, ready to be stored as JSON.
pub struct Built {
    /// One per advisory, oldest first.
    pub advisories: Vec<Value>,
    /// One per function a fix changed.
    pub bugs: Vec<Value>,
}

impl Built {
    /// `path:function` of every record of each advisory, as the lock lists them.
    pub(super) fn functions(&self) -> HashMap<String, BTreeSet<String>> {
        let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
        for bug in &self.bugs {
            let text = |k: &str| bug[k].as_str().unwrap_or_default();
            let name = format!("{}:{}", text("path"), text("name"));
            out.entry(text("advisory").to_owned())
                .or_default()
                .insert(name);
        }
        out
    }
}

/// Advisory files in a folder, oldest first.
pub(super) fn advisory_files(
    dir: &Path,
    format: &dyn AdvisoryFormat,
) -> Result<Vec<(IdKey, PathBuf)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let path = entry?.path();
        if let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| format.id_of(n))
        {
            out.push((id, path));
        }
    }
    out.sort();
    Ok(out)
}

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| path.display().to_string())
}

/// Parse every advisory, after checking that the files are exactly those the lock names.
fn read_advisories(inputs: &BuildInputs, format: &dyn AdvisoryFormat) -> Result<Vec<Advisory>> {
    let lock = &inputs.lock.advisories;
    ensure!(!lock.is_empty(), "the advisory lock is empty");
    let files = advisory_files(inputs.advisories_dir, format)?;
    let present: HashSet<&IdKey> = files.iter().map(|(id, _)| id).collect();
    let mut problems: Vec<String> = lock
        .keys()
        .filter(|id| !present.contains(id))
        .map(|id| format!("{}: file is missing", id.id))
        .collect();
    let mut out = Vec::with_capacity(files.len());
    for (id, path) in &files {
        let Some(entry) = lock.get(id) else {
            problems.push(format!("{}: not in the lock", id.id));
            continue;
        };
        let bytes = read(path)?;
        if sha256(&bytes) != entry.sha256 {
            problems.push(format!(
                "{}: the file differs from the lock ({})",
                id.id, entry.url
            ));
        }
        if let Some(patch) = &entry.patch {
            match std::fs::read(
                inputs
                    .patches_dir
                    .join(fetch::patch_file_name(&id.id, &patch.url)),
            ) {
                Ok(b) if sha256(&b) == patch.sha256 => {}
                Ok(_) => problems.push(format!(
                    "{}: the patch differs from the lock ({})",
                    id.id, patch.url
                )),
                Err(e) => problems.push(format!("{}: patch: {e}", id.id)),
            }
        }
        out.push(format.parse(id, &bytes));
    }
    if !problems.is_empty() {
        let shown = problems
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        bail!("{} inputs do not match the lock:\n{shown}", problems.len());
    }
    Ok(out)
}

/// The new version of a file.
enum After {
    Blob(String),
    /// Apply the first of these patches that fits.
    Patched(Vec<FilePatch>),
}

/// One file to compare.
struct Job {
    advisory: String,
    path: String,
    before: String,
    after: After,
    commit: String,
    source: String,
}

/// What the lock says about the fixes, worked out to files and versions but not yet read.
struct Plan {
    /// Every file each advisory's fix touches, in and outside the kernel.
    files: HashMap<String, BTreeSet<String>>,
    jobs: Vec<Job>,
    /// Patches of files that exist in no known version.
    loose: Vec<(String, FilePatch)>,
}

impl Plan {
    fn blob_ids(&self) -> impl Iterator<Item = &String> {
        self.jobs.iter().flat_map(|j| {
            let after = match &j.after {
                After::Blob(id) => Some(id),
                After::Patched(_) => None,
            };
            [&j.before].into_iter().chain(after)
        })
    }
}

/// The files of a commit that belong to this advisory's fix.
pub(super) fn useful<'c>(
    changes: &'c [Change],
    commit: &'c super::LockCommit,
    format: &'c dyn AdvisoryFormat,
) -> impl Iterator<Item = &'c Change> {
    changes
        .iter()
        .filter(move |c| !format.is_noise(&c.path) && commit.covers(&c.path))
}

fn plan(
    inputs: &BuildInputs,
    advisories: &[Advisory],
    repo: &Repo,
    format: &dyn AdvisoryFormat,
) -> Result<Plan> {
    let entry = |a: &Advisory| {
        inputs
            .lock
            .get(&a.id)
            .with_context(|| format!("{}: not in the lock", a.id))
    };
    // Fills the cache in parallel; the loop below then only reads it.
    let mut commits = Vec::new();
    for a in advisories {
        commits.extend(entry(a)?.commits.iter().map(|c| c.hash.as_str()));
    }
    commits
        .par_iter()
        .try_for_each(|c| repo.changes(c).map(drop))?;

    let mut out = Plan {
        files: HashMap::new(),
        jobs: Vec::new(),
        loose: Vec::new(),
    };
    for a in advisories {
        let entry = entry(a)?;
        out.add_commits(a, entry, repo, format)?;
        if !entry.base.is_empty() || entry.method == "patch" {
            out.add_patches(a, entry, inputs, repo, format)?;
        }
        let files = out.files.entry(a.id.clone()).or_default();
        if files.is_empty() && a.category != "ports" {
            let named = a
                .corrected
                .iter()
                .map(|c| &c.path)
                .filter(|p| !p.is_empty() && !format.is_noise(p));
            files.extend(named.cloned());
        }
    }
    Ok(out)
}

impl Plan {
    fn add_commits(
        &mut self,
        a: &Advisory,
        entry: &LockEntry,
        repo: &Repo,
        format: &dyn AdvisoryFormat,
    ) -> Result<()> {
        let files = self.files.entry(a.id.clone()).or_default();
        for commit in &entry.commits {
            let changes = repo.changes(&commit.hash)?;
            let mut any = false;
            for change in useful(&changes, commit, format) {
                any = true;
                files.insert(change.path.clone());
                if change.path.starts_with(format.kernel_prefix()) {
                    self.jobs.push(Job {
                        advisory: a.id.clone(),
                        path: change.path.clone(),
                        before: change.old.clone(),
                        after: After::Blob(change.new.clone()),
                        commit: commit.hash.clone(),
                        source: commit.via.as_ref().unwrap_or(&entry.method).clone(),
                    });
                }
            }
            ensure!(
                any,
                "{}: commit {} is not in {} or changes nothing; is the clone complete?",
                a.id,
                commit.hash,
                repo.path().display()
            );
        }
        Ok(())
    }

    fn add_patches(
        &mut self,
        a: &Advisory,
        entry: &LockEntry,
        inputs: &BuildInputs,
        repo: &Repo,
        format: &dyn AdvisoryFormat,
    ) -> Result<()> {
        let patches = patches_of(a, entry, inputs.patches_dir, repo, format)?;
        self.files
            .entry(a.id.clone())
            .or_default()
            .extend(patches.iter().map(|p| p.path.clone()));
        for base in &entry.base {
            let blob = repo.file_id(&base.commit, &base.path)?;
            self.jobs.push(Job {
                advisory: a.id.clone(),
                path: base.path.clone(),
                before: blob
                    .with_context(|| format!("{}: no {} in {}", a.id, base.path, base.commit))?,
                after: After::Patched(
                    patches
                        .iter()
                        .filter(|p| p.path == base.path)
                        .cloned()
                        .collect(),
                ),
                commit: base.commit.clone(),
                source: "patch-on-base".into(),
            });
        }
        let mut done: HashSet<String> = self
            .jobs
            .iter()
            .filter(|j| j.advisory == a.id)
            .map(|j| j.path.clone())
            .collect();
        for patch in patches {
            if patch.path.starts_with(format.kernel_prefix()) && done.insert(patch.path.clone()) {
                self.loose.push((a.id.clone(), patch));
            }
        }
        Ok(())
    }
}

/// Blobs a build needs that a blobless clone does not have yet. Fetch them with [`fetch`] before building.
pub fn missing_blobs(inputs: &BuildInputs) -> Result<Vec<String>> {
    let repo = Repo::new(inputs.src_git);
    repo.check()?;
    let advisories = read_advisories(inputs, &FreeBsd)?;
    let plan = plan(inputs, &advisories, &repo, &FreeBsd)?;
    repo.missing(plan.blob_ids())
}

/// Read both versions of every file and compare them. Records are grouped by advisory, commits in lock order.
fn changed_functions(
    plan: &Plan,
    repo: &Repo,
    c: &dyn CAnalyzer,
) -> Result<HashMap<String, Vec<FunctionChange>>> {
    let missing = repo.missing(plan.blob_ids())?;
    ensure!(
        missing.is_empty(),
        "{} file versions are not in {}; fetch them first (advisory::fetch)",
        missing.len(),
        repo.path().display()
    );
    let blobs = repo.blobs(plan.blob_ids())?;
    // A file that does not exist on one side counts as empty.
    let text = |id: &String| blobs.get(id).map_or("", String::as_str);
    let compared: Vec<Vec<FunctionChange>> = plan
        .jobs
        .par_iter()
        .map(|job| {
            let before = text(&job.before);
            let patched;
            let after = match &job.after {
                After::Blob(id) => text(id),
                After::Patched(patches) => {
                    patched = patches
                        .iter()
                        .find_map(|p| p.apply(before))
                        .with_context(|| {
                            format!("{}: patch no longer applies to {}", job.advisory, job.path)
                        })?;
                    &patched
                }
            };
            let origin = Origin {
                path: &job.path,
                commit: &job.commit,
                source: &job.source,
            };
            Ok(compare(before, after, origin, c))
        })
        .collect::<Result<_>>()?;
    let mut out: HashMap<String, Vec<FunctionChange>> = HashMap::new();
    for (job, changes) in plan.jobs.iter().zip(compared) {
        out.entry(job.advisory.clone()).or_default().extend(changes);
    }
    for (id, patch) in &plan.loose {
        out.entry(id.clone())
            .or_default()
            .extend(from_hunks(patch, "patch"));
    }
    Ok(out)
}

/// Build the records of FreeBSD's advisories.
pub fn build(inputs: &BuildInputs) -> Result<Built> {
    let c = super::functions::RulesAnalyzer::new(inputs.c_rules)?;
    build_with(inputs, &FreeBsd, &c)
}

/// [`build`] with another advisory format or another C analyzer.
pub fn build_with(
    inputs: &BuildInputs,
    format: &dyn AdvisoryFormat,
    c: &dyn CAnalyzer,
) -> Result<Built> {
    let rules = ClassRules::from_value(inputs.class_rules)?;
    let repo = Repo::new(inputs.src_git);
    repo.check()?;
    let advisories = read_advisories(inputs, format)?;
    let plan = plan(inputs, &advisories, &repo, format)?;
    let mut changes = changed_functions(&plan, &repo, c)?;
    let mut out = Built {
        advisories: Vec::with_capacity(advisories.len()),
        bugs: Vec::new(),
    };
    for a in &advisories {
        let entry = inputs.lock.get(&a.id).context("checked above")?;
        let changes = changes.remove(&a.id).unwrap_or_default();
        let guards = changes
            .iter()
            .flat_map(|c| &c.guard_kinds)
            .map(String::as_str);
        let class = rules.classify(a, guards);
        out.bugs.extend(bug_records(a, &class.class, &changes)?);
        let files = plan.files.get(&a.id).cloned().unwrap_or_default();
        let functions: BTreeSet<&str> = changes
            .iter()
            .map(|c| c.name.as_str())
            .filter(|n| !n.starts_with('('))
            .collect();
        let in_kernel = files.iter().any(|p| p.starts_with(format.kernel_prefix()));
        let fix_code = if changes.iter().any(|c| !c.partial) {
            "full"
        } else if changes.is_empty() {
            "none"
        } else {
            "partial"
        };
        out.advisories.push(json!({
            "_id": a.id,
            "title": a.title,
            "category": a.category,
            "module": a.module,
            "announced": a.announced,
            "year": a.year,
            "credits": a.credits,
            "cve": a.cve,
            "affects": a.affects,
            "background": a.background,
            "problem": a.problem,
            "impact": a.impact,
            "bug_class": class.class,
            "bug_class_why": class.why,
            "bug_class_scores": class.scores,
            "corrected": corrected(a),
            "corrected_dates": a.corrected_dates,
            "patch_urls": a.patch_urls,
            "fix_method": entry.method,
            "fix_branch": entry.branch,
            "fix_commits": entry.commits.iter().map(|c| &c.hash).collect::<Vec<_>>(),
            "fix_notes": entry.note,
            "files": files.iter().take(FILES_MAX).collect::<Vec<_>>(),
            "files_total": files.len(),
            "functions": functions,
            "in_sys": in_kernel,
            "fix_code": fix_code,
            "url": entry.url,
        }));
    }
    Ok(out)
}

fn corrected(a: &Advisory) -> Vec<Value> {
    a.corrected
        .iter()
        .map(|c| {
            let mut out = Map::new();
            out.insert("branch".into(), json!(c.branch));
            out.insert("hash".into(), json!(c.hash));
            for (key, value) in [("revision", &c.rev), ("path", &c.path)] {
                if !value.is_empty() {
                    out.insert(key.into(), json!(value));
                }
            }
            Value::Object(out)
        })
        .collect()
}

fn bug_records(a: &Advisory, class: &str, changes: &[FunctionChange]) -> Result<Vec<Value>> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(changes.len());
    for change in changes {
        // The same function can be fixed by two commits.
        let base = format!("{}:{}:{}", a.id, change.path, change.name);
        let n = seen.entry(base.clone()).or_default();
        *n += 1;
        let id = if *n > 1 { format!("{base}#{n}") } else { base };
        let mut record = json!({
            "_id": id,
            "advisory": a.id,
            "title": a.title,
            "announced": a.announced,
            "bug_class": class,
        });
        if let (Value::Object(record), Value::Object(fields)) =
            (&mut record, serde_json::to_value(change)?)
        {
            record.extend(fields);
        }
        out.push(record);
    }
    Ok(out)
}
