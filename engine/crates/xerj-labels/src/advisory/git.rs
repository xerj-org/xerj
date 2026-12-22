//! Read access to a git repository through the `git` program. Objects are read by hash; the checkout, the index and the
//! refs are never touched.

use std::collections::{HashMap, HashSet};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, Context, Result};

use super::pytext::{decode_blob, re};

/// Git's name for "no such file" in a diff.
const NO_OBJECT: &str = "0000000000000000000000000000000000000000";

/// One file changed by a commit.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Change {
    pub path: String,
    /// Object ids of the two versions; all zeros where the file does not exist.
    pub old: String,
    pub new: String,
}

pub(super) struct Repo {
    path: PathBuf,
    changes: Mutex<HashMap<String, Arc<Vec<Change>>>>,
    refs: OnceLock<HashSet<String>>,
    trees: Mutex<HashMap<String, Arc<HashSet<String>>>>,
}

impl Repo {
    pub fn new(path: &Path) -> Repo {
        Repo {
            path: path.to_owned(),
            changes: Mutex::default(),
            refs: OnceLock::new(),
            trees: Mutex::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run git. A non-zero exit is not an error here: "no such object" is an answer.
    fn run(&self, args: &[&str], input: &[u8]) -> Result<Output> {
        // Git answers while it reads. Input from a file cannot block on that, and needs no second thread.
        let stdin = if input.is_empty() {
            Stdio::null()
        } else {
            let mut file = tempfile::tempfile().context("temporary file for git")?;
            file.write_all(input)?;
            file.rewind()?;
            Stdio::from(file)
        };
        Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(args)
            .env("LC_ALL", "C")
            // A blobless clone would otherwise download each missing object by itself.
            .env("GIT_NO_LAZY_FETCH", "1")
            .stdin(stdin)
            .output()
            .context("cannot run git")
    }

    /// Standard output as text; empty when git found nothing.
    pub fn text(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.run(args, b"")?.stdout).into_owned())
    }

    /// Fail early, with git's own words, when the path is not a repository.
    pub fn check(&self) -> Result<()> {
        let out = self.run(&["rev-parse", "--git-dir"], b"")?;
        if !out.status.success() {
            bail!(
                "{}: {}",
                self.path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// The full hash of a commit, if the repository has it.
    pub fn commit(&self, name: &str) -> Result<Option<String>> {
        let out = self.text(&[
            "rev-parse",
            "-q",
            "--verify",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ])?;
        Ok(Some(out.trim().to_owned()).filter(|h| !h.is_empty()))
    }

    /// The remote-tracking ref of a branch, if there is one.
    pub fn branch_ref(&self, branch: &str) -> Result<Option<String>> {
        let refs = match self.refs.get() {
            Some(refs) => refs,
            None => {
                let refs = self.text(&["for-each-ref", "--format=%(refname)"])?;
                self.refs
                    .get_or_init(|| refs.lines().map(str::to_owned).collect())
            }
        };
        Ok(Some(format!("refs/remotes/origin/{branch}")).filter(|r| refs.contains(r)))
    }

    /// Files a commit changes against its first parent. Reads trees only, so it works in a blobless clone.
    pub fn changes(&self, commit: &str) -> Result<Arc<Vec<Change>>> {
        if let Some(found) = self
            .changes
            .lock()
            .expect("no panics while locked")
            .get(commit)
        {
            return Ok(found.clone());
        }
        let line = self.text(&["rev-list", "--no-walk", "--parents", commit])?;
        let flags = ["diff-tree", "-r", "--no-renames", "--raw", "--abbrev=40"];
        let out = match line.split_whitespace().nth(1) {
            Some(parent) => self.text(&[&flags[..], &[parent, commit]].concat())?,
            None => self.text(&[&flags[..], &["--root", "--no-commit-id", commit]].concat())?,
        };
        let changes = out
            .split('\n')
            .filter_map(|l| {
                let m = re!(r"^:\d+ \d+ (\w+) (\w+) \w\t(.*)$").captures(l)?;
                Some(Change {
                    path: m[3].to_owned(),
                    old: m[1].to_owned(),
                    new: m[2].to_owned(),
                })
            })
            .collect();
        let changes = Arc::new(changes);
        self.changes
            .lock()
            .expect("no panics while locked")
            .insert(commit.to_owned(), Arc::clone(&changes));
        Ok(changes)
    }

    /// Every path of a branch.
    pub fn tree(&self, branch: &str) -> Result<Arc<HashSet<String>>> {
        if let Some(found) = self
            .trees
            .lock()
            .expect("no panics while locked")
            .get(branch)
        {
            return Ok(found.clone());
        }
        let tree: HashSet<String> = match self.branch_ref(branch)? {
            Some(r) => self
                .text(&["ls-tree", "-r", "--name-only", &r])?
                .lines()
                .map(str::to_owned)
                .collect(),
            None => HashSet::new(),
        };
        let tree = Arc::new(tree);
        self.trees
            .lock()
            .expect("no panics while locked")
            .insert(branch.to_owned(), Arc::clone(&tree));
        Ok(tree)
    }

    /// Object id of one file in a commit.
    pub fn file_id(&self, commit: &str, path: &str) -> Result<Option<String>> {
        let out = self.text(&["ls-tree", "--end-of-options", commit, path])?;
        Ok(re!(r"\b[0-9a-f]{40}\b")
            .find(&out)
            .map(|m| m.as_str().to_owned()))
    }

    fn existing<'a>(ids: impl IntoIterator<Item = &'a String>) -> Vec<&'a str> {
        let mut seen = HashSet::new();
        ids.into_iter()
            .map(String::as_str)
            .filter(|id| *id != NO_OBJECT && seen.insert(*id))
            .collect()
    }

    /// Which of these objects are not in the repository?
    pub fn missing<'a>(&self, ids: impl IntoIterator<Item = &'a String>) -> Result<Vec<String>> {
        let ids = Self::existing(ids);
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let out = self.run(&["cat-file", "--batch-check"], ids.join("\n").as_bytes())?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.strip_suffix(" missing"))
            .map(str::to_owned)
            .collect())
    }

    /// Raw contents of objects, by id. Missing ones are left out.
    pub fn objects<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a String>,
    ) -> Result<HashMap<String, Vec<u8>>> {
        let ids = Self::existing(ids);
        let mut found = HashMap::with_capacity(ids.len());
        if ids.is_empty() {
            return Ok(found);
        }
        let out = self
            .run(&["cat-file", "--batch"], ids.join("\n").as_bytes())?
            .stdout;
        let mut rest = &out[..];
        for id in ids {
            // "<id> <type> <size>\n<contents>\n" or "<id> missing\n"
            let end = rest
                .iter()
                .position(|&b| b == b'\n')
                .context("git cat-file stopped early")?;
            let head = String::from_utf8_lossy(&rest[..end]).into_owned();
            rest = &rest[end + 1..];
            if head.ends_with(" missing") {
                continue;
            }
            let size: usize = head
                .rsplit(' ')
                .next()
                .and_then(|n| n.parse().ok())
                .with_context(|| format!("git: {head:?}"))?;
            let body = rest.get(..size).context("git cat-file stopped early")?;
            found.insert(id.to_owned(), body.to_owned());
            rest = rest.get(size + 1..).unwrap_or_default();
        }
        Ok(found)
    }

    /// Text of blobs, by id. Missing ones are left out.
    pub fn blobs<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a String>,
    ) -> Result<HashMap<String, String>> {
        Ok(self
            .objects(ids)?
            .into_iter()
            .map(|(id, b)| (id, decode_blob(&b)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn reads_changes_and_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let commit = |msg| {
            git(
                dir.path(),
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-qam",
                    msg,
                ],
            )
        };
        git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a.c"), "one\n").unwrap();
        git(dir.path(), &["add", "a.c"]);
        commit("first");
        std::fs::write(dir.path().join("a.c"), b"caf\xe9\n").unwrap();
        commit("second");
        git(
            dir.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );

        let repo = Repo::new(dir.path());
        repo.check().unwrap();
        let head = repo.commit("HEAD").unwrap().unwrap();
        let changes = repo.changes(&head).unwrap();
        assert_eq!(changes.len(), 1);
        let root = repo
            .changes(&repo.commit("HEAD^").unwrap().unwrap())
            .unwrap();
        assert_eq!(
            (root[0].old.as_str(), &root[0].new),
            (NO_OBJECT, &changes[0].old)
        );
        assert_eq!(
            repo.file_id(&head, "a.c").unwrap().as_ref(),
            Some(&changes[0].new)
        );
        assert_eq!(repo.file_id(&head, "--help").unwrap(), None);
        assert!(repo.tree("main").unwrap().contains("a.c"));
        assert_eq!(repo.branch_ref("other").unwrap(), None);

        let unknown = "1".repeat(40);
        let ids = [
            changes[0].old.clone(),
            unknown.clone(),
            changes[0].new.clone(),
        ];
        assert_eq!(repo.missing(&ids).unwrap(), [unknown]);
        let blobs = repo.blobs(&ids).unwrap();
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[&changes[0].new], "café\n");
    }
}
