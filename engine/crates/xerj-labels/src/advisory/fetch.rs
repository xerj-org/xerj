//! Getting the inputs. This crate has no network client: the caller passes an [`Upstream`].

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;

use super::build::{build, missing_blobs, BuildInputs, Built};
use super::format::AdvisoryFormat;
use super::freebsd::{id_key, FreeBsd, IdKey, LIST_URL};
use super::git::Repo;
use super::lock::Lock;
use super::pytext::re;
use super::resolve::{resolve, SvnMap};
use super::{sha256, write_atomic};

/// A decompressed patch may not be larger than this: a small download can expand without limit.
const UNPACKED_MAX: u64 = 64 << 20;

/// The outside world, as the caller chooses to reach it. Calls come from several threads at once; limits on parallel
/// requests, retries and time-outs are up to the implementation.
pub trait Upstream: Sync {
    /// Download a file. `None` when the server says it does not exist.
    fn get(&self, url: &str) -> Result<Option<Vec<u8>>>;

    /// Run `git -C <repo> <args>` with `stdin`: a fetch that adds objects and changes neither checkout nor branches.
    fn git_fetch(&self, repo: &Path, args: &[&str], stdin: &[u8]) -> Result<()>;
}

/// File name of a patch in the patches folder, without the compression suffix: patches are stored unpacked.
pub(super) fn patch_file_name(id: &str, url: &str) -> String {
    let name = url.rsplit('/').next().unwrap_or("");
    let name = re!(r"[^\w.+-]").replace_all(name, "_");
    let name = re!(r"\.(bz2|gz|xz)$").replace(&name, "");
    format!("adv_{}__{name}", id.split('.').next().unwrap_or(""))
}

fn unpack(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let limited = |r: &mut dyn Read| -> Result<Vec<u8>> {
        let mut out = Vec::new();
        r.take(UNPACKED_MAX + 1).read_to_end(&mut out)?;
        ensure!(
            out.len() as u64 <= UNPACKED_MAX,
            "unpacks to more than {UNPACKED_MAX} bytes"
        );
        Ok(out)
    };
    if bytes.starts_with(b"\x1f\x8b") {
        limited(&mut flate2::read::MultiGzDecoder::new(&bytes[..]))
    } else if bytes.starts_with(b"\xfd7zXZ\0") {
        limited(&mut lzma_rust2::XzReader::new(&bytes[..], true))
    } else if bytes.starts_with(b"BZh") {
        bail!("bzip2 is not supported")
    } else {
        Ok(bytes)
    }
}

/// The bytes of a patch, from disk or from upstream. `None` when upstream has no such file.
pub(super) fn patch_bytes(
    id: &str,
    url: &str,
    dir: &Path,
    upstream: &dyn Upstream,
) -> Result<Option<Vec<u8>>> {
    let path = dir.join(patch_file_name(id, url));
    if path.exists() {
        return std::fs::read(&path)
            .map(Some)
            .with_context(|| path.display().to_string());
    }
    let Some(bytes) = download_patch(url, upstream)? else {
        return Ok(None);
    };
    write_atomic(&path, &bytes)?;
    Ok(Some(bytes))
}

fn download_patch(url: &str, upstream: &dyn Upstream) -> Result<Option<Vec<u8>>> {
    let Some(bytes) = upstream.get(url)? else {
        return Ok(None);
    };
    // Some servers answer with an HTML page instead of a 404.
    match bytes.trim_ascii_start().first() {
        None | Some(b'<') => Ok(None),
        Some(_) => unpack(bytes).with_context(|| url.to_owned()).map(Some),
    }
}

/// Add objects to a blobless clone, many per request instead of git's one.
pub(super) fn fetch_blobs(repo: &Repo, ids: &[String], upstream: &dyn Upstream) -> Result<()> {
    let args = [
        "-c",
        "fetch.negotiationAlgorithm=noop",
        "fetch",
        "origin",
        "--no-tags",
        "--no-write-fetch-head",
        "--recurse-submodules=no",
        "--filter=blob:none",
        "--stdin",
    ];
    for some in repo.missing(ids)?.chunks(2000) {
        upstream.git_fetch(repo.path(), &args, (some.join("\n") + "\n").as_bytes())?;
    }
    Ok(())
}

/// Download everything the lock lists that is not on disk yet. A download that differs from the lock is an error and
/// is not stored.
pub fn fetch(inputs: &BuildInputs, upstream: &dyn Upstream) -> Result<()> {
    for dir in [inputs.advisories_dir, inputs.patches_dir] {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    }
    let entries: Vec<_> = inputs.lock.advisories.iter().collect();
    entries.par_iter().try_for_each(|(id, entry)| {
        let path = inputs.advisories_dir.join(FreeBsd.file_name(&id.id));
        if !path.exists() {
            let bytes = upstream
                .get(&entry.url)?
                .with_context(|| format!("{}: gone", entry.url))?;
            store(&path, &bytes, &entry.sha256, &entry.url)?;
        }
        if let Some(patch) = &entry.patch {
            let path = inputs.patches_dir.join(patch_file_name(&id.id, &patch.url));
            if !path.exists() {
                let bytes = download_patch(&patch.url, upstream)?
                    .with_context(|| format!("{}: gone", patch.url))?;
                store(&path, &bytes, &patch.sha256, &patch.url)?;
            }
        }
        anyhow::Ok(())
    })?;
    let blobs = missing_blobs(inputs)?;
    fetch_blobs(&Repo::new(inputs.src_git), &blobs, upstream)
}

fn store(path: &Path, bytes: &[u8], expected: &str, url: &str) -> Result<()> {
    ensure!(sha256(bytes) == expected, "{url} differs from the lock");
    write_atomic(path, bytes)
}

/// Ids on the live list of advisories.
fn live_ids(upstream: &dyn Upstream) -> Result<Vec<IdKey>> {
    let page = upstream
        .get(LIST_URL)?
        .with_context(|| format!("{LIST_URL}: gone"))?;
    let page = String::from_utf8_lossy(&page);
    let ids: HashSet<IdKey> = re!(r"FreeBSD-(SA-\d\d:\d+[\w.+-]*?)\.asc")
        .captures_iter(&page)
        .filter_map(|m| id_key(&m[1]))
        .collect();
    ensure!(
        !ids.is_empty(),
        "{LIST_URL} lists no advisories; has the page changed?"
    );
    let mut ids: Vec<IdKey> = ids.into_iter().collect();
    ids.sort();
    Ok(ids)
}

/// Find advisories that are not in the lock, resolve their fixes and build. Existing entries keep their commits; only
/// their function lists follow the current analysis. Returns the new lock, which the caller may save, and the records.
pub fn update(inputs: &BuildInputs, upstream: &dyn Upstream) -> Result<(Lock, Built)> {
    for dir in [inputs.advisories_dir, inputs.patches_dir, inputs.cache_dir] {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    }
    let mut new: BTreeMap<IdKey, ()> = BTreeMap::new();
    let live = live_ids(upstream)?;
    let wanted = live
        .iter()
        .filter(|id| !inputs.lock.advisories.contains_key(id))
        .collect::<Vec<_>>();
    wanted.par_iter().try_for_each(|id| {
        let path = inputs.advisories_dir.join(FreeBsd.file_name(&id.id));
        if path.exists() {
            return Ok(());
        }
        let url = advisory_url(&id.id);
        write_atomic(
            &path,
            &upstream
                .get(&url)?
                .with_context(|| format!("{url}: listed but gone"))?,
        )
    })?;
    // Files put there by hand count too: the live list may have dropped them.
    for (id, _) in super::build::advisory_files(inputs.advisories_dir, &FreeBsd)? {
        if !inputs.lock.advisories.contains_key(&id) {
            new.insert(id, ());
        }
    }

    let mut lock = inputs.lock.clone();
    if !new.is_empty() {
        let svn = SvnMap::load(inputs, upstream)?;
        let ids: Vec<IdKey> = new.into_keys().collect();
        lock.advisories
            .extend(resolve(inputs, &ids, &svn, upstream)?);
    }
    let inputs = BuildInputs {
        lock: &lock,
        ..*inputs
    };
    fetch(&inputs, upstream)?;
    let built = build(&inputs)?;
    let mut functions = built.functions();
    let mut lock = lock.clone();
    for (id, entry) in &mut lock.advisories {
        entry.functions = functions
            .remove(&id.id)
            .unwrap_or_default()
            .into_iter()
            .collect();
    }
    Ok((lock, built))
}

pub(super) fn advisory_url(id: &str) -> String {
    format!("{LIST_URL}{}", FreeBsd.file_name(id))
}
