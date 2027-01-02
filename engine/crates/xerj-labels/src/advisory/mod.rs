//! Builds the past-bug part of a pack from published security advisories.
//!
//! An advisory names the commits that fixed a bug. From those commits this module takes every kernel function that
//! changed, before and after the fix, and records what the fix added: a bounds check, a lock, a cleared buffer. The
//! result is two lists of records, one per advisory and one per changed function.
//!
//! - [`build`] makes the records from pinned inputs: the advisories, the patches, a git clone and a [`Lock`].
//! - [`update`] finds newly published advisories, resolves their fixes and adds them to the lock.
//!
//! Advisories, patches and source code are untrusted text. They are matched and compared, never executed, and nothing
//! in them can make a build fail with a panic. The crate does not use the network itself: see [`Upstream`].

mod build;
mod classify;
mod difflib;
mod fetch;
mod format;
mod freebsd;
mod functions;
mod git;
mod guards;
mod lock;
mod patch;
mod pytext;
mod resolve;

use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

pub use build::{build, build_with, missing_blobs, BuildInputs, Built};
pub use classify::{ClassRules, Classification};
pub use fetch::{fetch, update, Upstream};
pub use format::AdvisoryFormat;
pub use freebsd::{id_key, FreeBsd, IdKey};
pub use functions::{compare_file, CAnalyzer, CFunction, FunctionChange};
pub use guards::added_guards;
pub use lock::{Lock, LockBase, LockCommit, LockEntry, LockPatch};
pub use patch::{parse_patch, FilePatch, Hunk, LineCounts};
pub use resolve::{resolve, SvnMap};

/// One parsed advisory.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Advisory {
    pub id: String,
    pub year: i32,
    pub title: String,
    pub category: String,
    pub module: String,
    /// `YYYY-MM-DD`, or empty.
    pub announced: String,
    pub credits: String,
    pub cve: Vec<String>,
    pub affects: String,
    pub background: String,
    pub problem: String,
    pub impact: String,
    /// The revisions that fixed each branch.
    pub corrected: Vec<Correction>,
    pub corrected_dates: Vec<CorrectedDate>,
    pub patch_urls: Vec<String>,
    /// The whole text, without its signature.
    pub text: String,
    pub has_inline_patch: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum RevisionKind {
    #[default]
    Git,
    Svn,
    Cvs,
}

/// One line of the table of corrections. Empty strings stand for what the line does not say.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Correction {
    pub kind: RevisionKind,
    pub branch: String,
    pub hash: String,
    /// CVS revision, `r`-number, or the count git describes a commit with.
    pub rev: String,
    /// CVS only: revisions are counted per file.
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CorrectedDate {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub date: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub release: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
}

/// Replace a file in one step, so that a reader or a crash never sees half of it.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    std::fs::write(&temp, bytes)
        .and_then(|()| std::fs::rename(&temp, path))
        .with_context(|| format!("writing {}", path.display()))
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
