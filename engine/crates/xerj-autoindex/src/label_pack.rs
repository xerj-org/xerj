//! `--label-pack`: find, download and apply label packs (`docs/LABEL_PACKS.md`).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use xerj_labels::c::SourceFile;
use xerj_labels::pack::{sha256_hex, MAX_FILE};
use xerj_labels::registry::{self, Entry};
use xerj_labels::{builtin, Labels, Layer, Loaded, Pack, Stack};

use crate::content::Inventory;
use crate::progress::Progress;

/// Refuse a name nothing answers to while arguments are parsed, not after the
/// tree was read.
pub fn check_name(name: &str) -> Result<(), String> {
    if matches!(name, "auto" | "builtin") || is_file(name) || builtin::layer(name).is_some() {
        return Ok(());
    }
    Err(format!(
        "--label-pack {name:?}: no such pack. Use `auto`, a file (.xlp, .json), or one of: {}",
        builtin::slugs().collect::<Vec<_>>().join(", ")
    ))
}

fn is_file(name: &str) -> bool {
    name.ends_with(".xlp") || name.ends_with(".json")
}

/// What decides the labels of a run. A run with other labels must write every
/// record again.
pub fn identity(names: &[String]) -> String {
    let mut parts = Vec::new();
    for name in names {
        parts.push(name.clone().into_bytes());
        if is_file(name) {
            parts.push(std::fs::read(name).unwrap_or_default());
        }
    }
    for slug in builtin::slugs() {
        // The layers of this build, whichever of them end up being used.
        let layer = builtin::layer(slug).and_then(|l| serde_json::to_vec(&l).ok());
        parts.push(layer.unwrap_or_default());
    }
    parts.extend(
        registry::entries()
            .iter()
            .map(|e| e.sha256.clone().into_bytes()),
    );
    parts.push(xerj_labels::ANALYSIS_VERSION.to_string().into_bytes());
    let sums: String = parts.iter().map(|p| sha256_hex(p)).collect();
    sha256_hex(sums.as_bytes())
}

/// Read the packs that apply to this tree and analyse it.
pub fn prepare(
    names: &[String],
    root: &Path,
    inventory: &Inventory,
    pr: &Progress,
) -> Result<Labels> {
    let files: Vec<SourceFile> = inventory
        .files
        .iter()
        .map(|f| SourceFile {
            rel: f.rel.clone(),
            abs: f.path.clone(),
        })
        .chain(inventory.duplicates.iter().map(|d| SourceFile {
            rel: d.rel.clone(),
            abs: root.join(&d.rel),
        }))
        .collect();
    let paths: Vec<String> = files.iter().map(|f| f.rel.clone()).collect();
    let mut packs: Vec<(Loaded, bool)> = Vec::new();
    let add = |packs: &mut Vec<(Loaded, bool)>, pack: Loaded, named| {
        if !packs.iter().any(|(p, _)| p.stack.slug == pack.stack.slug) {
            packs.push((pack, named));
        }
    };
    for name in names.iter().filter(|n| *n != "auto" && *n != "builtin") {
        add(&mut packs, load(name, pr)?, true);
    }
    let online = names.iter().any(|n| n == "auto");
    if online || names.iter().any(|n| n == "builtin") {
        for slug in builtin::slugs() {
            let stack = Arc::new(builtin::stack(slug)?);
            // Languages apply anywhere; a product only where it is found.
            // `c-kernel` and the like are only there to be extended.
            let found = Labels::place(&[(Arc::clone(&stack), false)], &paths)
                .iter()
                .next()
                .is_some();
            let abstract_layer = stack.detect.is_empty() && stack.layers.len() > 1 && slug != "cpp";
            if found && !abstract_layer {
                let pack = if online {
                    load(slug, pr)?
                } else {
                    Loaded::builtin(slug)?
                };
                add(&mut packs, pack, false);
            }
        }
    }
    pr.note("autoindex: --label-pack: reading the code for labels");
    let (labels, applied) = Labels::build(&packs, &files)?;
    // A language layer with nothing to analyse is reported once it labels something.
    for a in applied {
        let product = builtin::layer(&a.slug).is_none_or(|l| !l.detect.is_empty());
        if a.functions == 0 && !product {
            continue;
        }
        let place = if a.folder.is_empty() {
            "the whole folder".to_string()
        } else {
            format!("{}/", a.folder)
        };
        let mut line = format!("autoindex: label pack {}@{} on {place}", a.slug, a.version);
        if a.functions > 0 {
            line += &format!(
                ": {} functions read, {} resemblances to past bugs",
                a.functions, a.resemblances
            );
        }
        if a.skipped > 0 {
            line += &format!(", {} functions or files could not be read fully", a.skipped);
        }
        pr.note(&line);
    }
    Ok(labels)
}

fn load(name: &str, pr: &Progress) -> Result<Loaded> {
    if name.ends_with(".xlp") {
        let size = std::fs::metadata(name)
            .with_context(|| format!("--label-pack {name}"))?
            .len();
        ensure!(
            size <= MAX_FILE,
            "--label-pack {name}: the file is too large"
        );
        return Loaded::pack(Pack::decode(&std::fs::read(name)?)?)
            .with_context(|| format!("--label-pack {name}"));
    }
    if name.ends_with(".json") {
        return layer_file(Path::new(name)).with_context(|| format!("--label-pack {name}"));
    }
    match registry::entry(name) {
        Some(entry) => {
            let bytes = cached(entry, &|m| pr.note(m))?;
            Loaded::pack(Pack::decode(&bytes)?)
        }
        None => Loaded::builtin(name),
    }
}

/// A layer the user wrote. It may extend a built-in layer or a file beside it.
fn layer_file(path: &Path) -> Result<Loaded> {
    let own = Layer::parse(&std::fs::read(path)?)?;
    let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let find = |slug: &str| {
        if slug == own.slug {
            return Some(own.clone());
        }
        let beside = std::fs::read(folder.join(format!("{slug}.json"))).ok();
        beside
            .and_then(|b| Layer::parse(&b).ok())
            .or_else(|| builtin::layer(slug))
    };
    Loaded::layers(Stack::resolve(&own.slug, &find)?)
}

fn cache_dir() -> PathBuf {
    xerj_common::hub::hub_root_from(&|key| std::env::var_os(key))
        .unwrap_or_else(|| PathBuf::from(".xerj/hub"))
        .join("labels")
}

/// The pack's bytes, from the cache or from the hub, always checked against the
/// hash this build was made with.
pub fn cached(entry: &Entry, note: &dyn Fn(&str)) -> Result<Vec<u8>> {
    let dir = cache_dir();
    let path = dir.join(format!("{}-{}.xlp", entry.slug, entry.version));
    if let Ok(bytes) = std::fs::read(&path) {
        if sha256_hex(&bytes) == entry.sha256 {
            return Ok(bytes);
        }
    }
    note(&format!(
        "autoindex: downloading label pack {}@{} ({:.1} MB) from {}",
        entry.slug,
        entry.version,
        entry.bytes as f64 / 1e6,
        entry.url
    ));
    let bytes = download(entry).with_context(|| {
        format!(
            "label pack {}: could not get {}. Without a network, `--label-pack builtin` uses \
             the layers in this binary, which have no past bugs",
            entry.slug, entry.url
        )
    })?;
    std::fs::create_dir_all(&dir)?;
    // Two runs may write at once; a rename keeps either result whole.
    let part = dir.join(format!("{}.{}.part", entry.slug, std::process::id()));
    std::fs::write(&part, &bytes)?;
    std::fs::rename(&part, &path)?;
    Ok(bytes)
}

fn download(entry: &Entry) -> Result<Vec<u8>> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("xerj/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
    let response = client.get(&entry.url).send()?;
    if !response.status().is_success() {
        bail!("HTTP {}", response.status());
    }
    let mut bytes = Vec::new();
    response.take(entry.bytes + 1).read_to_end(&mut bytes)?;
    ensure!(
        sha256_hex(&bytes) == entry.sha256,
        "what arrived is not the pack this version of XERJ expects; nothing was used"
    );
    Ok(bytes)
}
