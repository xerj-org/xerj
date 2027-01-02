//! `xerj hub labels`: the packs `xerj autoindex --label-pack` labels code with
//! (`docs/LABEL_PACKS.md`).

use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use xerj_labels::advisory::{self, BuildInputs, Lock, Upstream};
use xerj_labels::c::{self, CRules, SourceFile};
use xerj_labels::pack::{sha256_hex, MAX_FILE};
use xerj_labels::resemble::{self, Bug, Candidate};
use xerj_labels::{builtin, registry, Labels, Layer, Pack, Stack};

const USAGE: &str = "usage: xerj hub labels <command>

  list [--json]
        The label packs this version knows, and which can be downloaded.
  pull <slug>
        Download a pack now, for a machine that will index without a network.
  show <slug|file>
        The complete rules of a pack, all its layers merged, as JSON.
  check <file>...
        Check layer files (.json) and packs (.xlp). Exits 1 when one is wrong.
  pack <layer.json> --version <v> --out <dir>
        Make a pack of a layer and everything it extends, without past bugs.
  build freebsd-kernel --version <v> --out <dir> --src <git clone> --work <dir>
        [--sources <dir>] [--update]
        Make the FreeBSD kernel pack: the rules plus every function a security
        fix changed. --src needs the full history. --work keeps downloads.
        --sources holds advisories.lock.json and bug-classes.json (default
        engine/crates/xerj-labels/sources/freebsd-kernel); --update looks for
        new advisories and saves them in the lock.
  analyze <folder> --pack <slug|file> --out <dir> [--prefix <name>]
        Write what the C analysis finds as NDJSON files: functions, dangerous
        calls, syntax trees and resemblances to past bugs.

Use a pack with `xerj autoindex <folder> --label-pack auto`.";

pub fn run(args: &[String]) -> i32 {
    let Some(command) = args.first() else {
        eprintln!("{USAGE}");
        return 2;
    };
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
    {
        println!("{USAGE}");
        return 0;
    }
    let done = match command.as_str() {
        "list" => Args::read(&args[1..], &[], &["--json"]).map(|a| list(&a)),
        "pull" => Args::read(&args[1..], &[], &[]).map(|a| pull(&a)),
        "show" => Args::read(&args[1..], &[], &[]).map(|a| show(&a)),
        "check" => Args::read(&args[1..], &[], &[]).map(|a| check(&a)),
        "pack" => Args::read(&args[1..], &["--version", "--out"], &[]).map(|a| make(&a)),
        "build" => Args::read(
            &args[1..],
            &["--version", "--out", "--src", "--work", "--sources"],
            &["--update"],
        )
        .map(|a| build(&a)),
        "analyze" => {
            Args::read(&args[1..], &["--pack", "--out", "--prefix"], &[]).map(|a| analyze(&a))
        }
        other => Err(format!("unknown command {other:?}")),
    };
    match done {
        Err(usage) => {
            eprintln!("xerj hub labels: {usage}\n\n{USAGE}");
            2
        }
        Ok(Err(error)) => {
            eprintln!("error: {error:#}");
            1
        }
        Ok(Ok(())) => 0,
    }
}

struct Args {
    plain: Vec<String>,
    values: Vec<(String, String)>,
}

impl Args {
    fn read(args: &[String], valued: &[&str], switches: &[&str]) -> Result<Args, String> {
        let (mut plain, mut values) = (Vec::new(), Vec::new());
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if valued.contains(&a.as_str()) {
                let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
                values.push((a.clone(), v.clone()));
            } else if switches.contains(&a.as_str()) {
                values.push((a.clone(), String::new()));
            } else if a.starts_with('-') {
                return Err(format!("unknown flag {a:?}"));
            } else {
                plain.push(a.clone());
            }
        }
        Ok(Args { plain, values })
    }

    fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    fn get(&self, name: &str) -> Option<&str> {
        let found = self.values.iter().find(|(n, _)| n == name);
        found.map(|(_, v)| v.as_str())
    }

    fn need(&self, name: &str) -> Result<&str> {
        self.get(name).with_context(|| format!("{name} is missing"))
    }

    fn one(&self, what: &str) -> Result<&str> {
        ensure!(self.plain.len() == 1, "give exactly one {what}");
        Ok(&self.plain[0])
    }
}

fn list(args: &Args) -> Result<()> {
    let mut rows = Vec::new();
    for slug in builtin::slugs() {
        let layer = builtin::layer(slug).with_context(|| format!("no layer {slug}"))?;
        let stack = builtin::stack(slug)?;
        rows.push(json!({
            "slug": slug,
            "title": layer.title,
            "layers": stack.layers,
            "download": registry::entry(slug).map(|e| json!({ "version": e.version, "bytes": e.bytes, "url": e.url })),
        }));
    }
    if args.has("--json") {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for row in &rows {
        let layers: Vec<&str> = row["layers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let more = match row["download"]["bytes"].as_u64() {
            Some(bytes) => format!(
                "  [download {}, {:.1} MB, adds past bugs]",
                row["download"]["version"].as_str().unwrap_or_default(),
                bytes as f64 / 1e6
            ),
            None => String::new(),
        };
        println!(
            "{:<16} {}  ({}){more}",
            row["slug"].as_str().unwrap_or_default(),
            row["title"].as_str().unwrap_or_default(),
            layers.join(" + "),
        );
    }
    Ok(())
}

fn pull(args: &Args) -> Result<()> {
    let slug = args.one("pack name")?;
    let Some(entry) = registry::entry(slug) else {
        match builtin::layer(slug) {
            Some(_) => bail!("{slug} is part of this program; there is nothing to download"),
            None => bail!("no pack {slug:?}; see `xerj hub labels list`"),
        }
    };
    let bytes = xerj_autoindex::label_pack::cached(entry, &|m| eprintln!("{m}"))?;
    println!("{slug}@{} is ready ({} bytes)", entry.version, bytes.len());
    Ok(())
}

/// Rules and past bugs of a name or a file.
fn open(name: &str) -> Result<(Stack, Vec<Value>)> {
    if name.ends_with(".xlp") {
        let size = std::fs::metadata(name).with_context(|| name.to_string())?;
        ensure!(size.len() <= MAX_FILE, "{name}: the file is too large");
        let pack = Pack::decode(&std::fs::read(name)?).with_context(|| name.to_string())?;
        return Ok((pack.stack()?, pack.bugs));
    }
    if name.ends_with(".json") {
        let layers = layers_of(Path::new(name)).with_context(|| name.to_string())?;
        return Ok((resolve(&layers)?, Vec::new()));
    }
    if let Some(entry) = registry::entry(name) {
        let bytes = xerj_autoindex::label_pack::cached(entry, &|m| eprintln!("{m}"))?;
        let pack = Pack::decode(&bytes)?;
        return Ok((pack.stack()?, pack.bugs));
    }
    ensure!(
        builtin::layer(name).is_some(),
        "no pack {name:?}; see `xerj hub labels list`"
    );
    Ok((builtin::stack(name)?, Vec::new()))
}

/// A layer file and every layer it extends, parents first. A parent may be a
/// file beside it or a built-in layer.
fn layers_of(path: &Path) -> Result<Vec<Layer>> {
    let own = Layer::parse(&std::fs::read(path)?)?;
    let mut wanted = own.extends.clone();
    let mut layers = vec![own];
    while let Some(parent) = wanted.pop() {
        // Reached twice, or a cycle, which `Stack::resolve` reports.
        if layers.iter().any(|l| l.slug == parent) {
            continue;
        }
        let beside = path.with_file_name(format!("{parent}.json"));
        let layer = match std::fs::read(&beside) {
            Ok(bytes) => Layer::parse(&bytes).with_context(|| beside.display().to_string())?,
            Err(_) => builtin::layer(&parent)
                .with_context(|| format!("there is no layer {parent:?} to extend"))?,
        };
        wanted.extend(layer.extends.iter().cloned());
        layers.insert(0, layer);
    }
    Ok(layers)
}

fn resolve(layers: &[Layer]) -> Result<Stack> {
    let own = layers.last().context("no layers")?;
    Stack::resolve(&own.slug, &|slug| {
        layers.iter().find(|l| l.slug == slug).cloned()
    })
}

fn show(args: &Args) -> Result<()> {
    let (stack, _) = open(args.one("pack")?)?;
    println!("{}", serde_json::to_string_pretty(&stack.c_rules())?);
    Ok(())
}

fn check(args: &Args) -> Result<()> {
    ensure!(!args.plain.is_empty(), "give at least one file");
    let mut wrong = 0;
    for name in &args.plain {
        let result = open(name).and_then(|(stack, bugs)| {
            CRules::from_value(&stack.c_rules())?;
            for bug in &bugs {
                Bug::deserialize_from(bug)?;
            }
            Ok((stack, bugs.len()))
        });
        match result {
            Ok((stack, bugs)) => println!(
                "ok     {name}: {} ({}), {bugs} past bugs",
                stack.slug,
                stack.layers.join(" + ")
            ),
            Err(error) => {
                wrong += 1;
                println!("WRONG  {name}: {error:#}");
            }
        }
    }
    ensure!(
        wrong == 0,
        "{wrong} of {} files are wrong",
        args.plain.len()
    );
    Ok(())
}

fn write_pack(pack: &Pack, out: &Path) -> Result<()> {
    let bytes = pack.encode()?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE,
        "the pack is {} bytes, more than XERJ accepts",
        bytes.len()
    );
    // What was written must be what a reader gets.
    Pack::decode(&bytes)?;
    std::fs::create_dir_all(out)?;
    let name = format!("{}-{}.xlp", pack.slug, pack.version);
    std::fs::write(out.join(&name), &bytes)?;
    let entry = json!({
        "slug": pack.slug,
        "version": pack.version,
        "url": format!("https://labels.xerj.org/{name}"),
        "sha256": sha256_hex(&bytes),
        "bytes": bytes.len(),
    });
    println!(
        "wrote {}: {} layers, {} past bugs, {} advisories",
        out.join(&name).display(),
        pack.layers.len(),
        pack.bugs.len(),
        pack.advisories.len()
    );
    println!(
        "entry for packs/registry.json:\n{}",
        serde_json::to_string_pretty(&entry)?
    );
    Ok(())
}

fn version(args: &Args) -> Result<String> {
    let v = args.need("--version")?;
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
    ensure!(
        !v.is_empty() && !v.starts_with('.') && v.chars().all(plain),
        "--version may hold letters, digits, dots and hyphens"
    );
    Ok(v.to_string())
}

fn make(args: &Args) -> Result<()> {
    let path = PathBuf::from(args.one("layer file")?);
    let layers = layers_of(&path)?;
    let pack = Pack {
        format: xerj_labels::layer::LAYER_FORMAT.into(),
        slug: layers.last().context("no layers")?.slug.clone(),
        version: version(args)?,
        layers,
        bugs: Vec::new(),
        advisories: Vec::new(),
        provenance: Map::new(),
    };
    write_pack(&pack, Path::new(args.need("--out")?))
}

/// freebsd.org and the source repository, politely: few requests at a time,
/// each repeated when it fails.
struct Internet {
    client: reqwest::blocking::Client,
    free: Mutex<usize>,
    freed: Condvar,
}

const PARALLEL: usize = 6;
const MAX_DOWNLOAD: u64 = 64 << 20;

impl Internet {
    fn new() -> Result<Internet> {
        Ok(Internet {
            client: reqwest::blocking::Client::builder()
                .user_agent("xerj-label-pack-builder")
                .timeout(Duration::from_secs(60))
                .build()?,
            free: Mutex::new(PARALLEL),
            freed: Condvar::new(),
        })
    }

    fn try_get(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let response = self.client.get(url).send()?;
        if matches!(response.status().as_u16(), 404 | 410) {
            return Ok(None);
        }
        let mut body = Vec::new();
        response
            .error_for_status()?
            .take(MAX_DOWNLOAD + 1)
            .read_to_end(&mut body)?;
        ensure!(body.len() as u64 <= MAX_DOWNLOAD, "the file is too large");
        Ok(Some(body))
    }
}

impl Upstream for Internet {
    fn get(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let lock = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let wait = self.freed.wait_while(lock, |free| *free == 0);
        *wait.unwrap_or_else(|e| e.into_inner()) -= 1;
        let mut result = self.try_get(url);
        for pause in [2, 4, 8, 16] {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_secs(pause));
            result = self.try_get(url);
        }
        *self.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.freed.notify_one();
        result.with_context(|| format!("GET {url}"))
    }

    fn git_fetch(&self, repo: &Path, args: &[&str], stdin: &[u8]) -> Result<()> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .context("git")?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(stdin)?;
        }
        ensure!(child.wait()?.success(), "git {} failed", args.join(" "));
        Ok(())
    }
}

fn build(args: &Args) -> Result<()> {
    let slug = args.one("pack name")?;
    ensure!(
        slug == "freebsd-kernel",
        "only freebsd-kernel has a reader for its advisories; use `pack` for rules alone"
    );
    let version = version(args)?;
    let default = "engine/crates/xerj-labels/sources/freebsd-kernel";
    let sources = PathBuf::from(args.get("--sources").unwrap_or(default));
    let (src, work) = (args.need("--src")?, PathBuf::from(args.need("--work")?));
    let out = PathBuf::from(args.need("--out")?);
    let lock_path = sources.join("advisories.lock.json");
    let lock = Lock::load(&lock_path)?;
    let classes: Value = {
        let path = sources.join("bug-classes.json");
        let text = std::fs::read(&path).with_context(|| path.display().to_string())?;
        serde_json::from_slice(&text).with_context(|| path.display().to_string())?
    };
    let stack = builtin::stack(slug)?;
    let rules = stack.c_rules();
    let folders = ["advisories", "patches", "cache"].map(|f| work.join(f));
    for f in &folders {
        std::fs::create_dir_all(f)?;
    }
    let inputs = BuildInputs {
        src_git: Path::new(src),
        advisories_dir: &folders[0],
        patches_dir: &folders[1],
        lock: &lock,
        class_rules: &classes,
        c_rules: &rules,
        cache_dir: &folders[2],
    };
    let internet = Internet::new()?;
    let built = if args.has("--update") {
        let (new, built) = advisory::update(&inputs, &internet)?;
        println!(
            "{} advisories, {} of them new",
            new.advisories.len(),
            new.advisories.len() - lock.advisories.len()
        );
        new.save(&lock_path)?;
        built
    } else {
        ensure!(
            !lock.advisories.is_empty(),
            "{} lists no advisories",
            lock_path.display()
        );
        advisory::fetch(&inputs, &internet)?;
        advisory::build(&inputs)?
    };
    let mut provenance = Map::new();
    for (key, text) in [
        ("source", "https://github.com/freebsd/freebsd-src"),
        ("advisories", "https://www.freebsd.org/security/advisories/"),
        ("licence", "Rules: Apache-2.0. Code in past bugs belongs to its authors under the licence in the header of each file it comes from. Not affiliated with the FreeBSD Project."),
    ] {
        provenance.insert(key.into(), text.into());
    }
    let layers = stack
        .layers
        .iter()
        .map(|l| builtin::layer(l).with_context(|| format!("no layer {l}")))
        .collect::<Result<_>>()?;
    let pack = Pack {
        format: xerj_labels::layer::LAYER_FORMAT.into(),
        slug: slug.into(),
        version,
        layers,
        // Labelling compares functions; it has no use for the whole old text.
        bugs: built.bugs.iter().map(slim_bug).collect(),
        advisories: built.advisories.iter().map(slim_advisory).collect(),
        provenance,
    };
    write_pack(&pack, &out)?;
    write_lines(&out.join("advisory.ndjson"), &built.advisories)?;
    write_lines(&out.join("vuln.ndjson"), &built.bugs)
}

fn keep(record: &Value, fields: &[&str]) -> Value {
    fields
        .iter()
        .filter_map(|f| Some((f.to_string(), record.get(*f)?.clone())))
        .collect::<Map<_, _>>()
        .into()
}

fn slim_bug(bug: &Value) -> Value {
    keep(
        bug,
        &[
            "_id",
            "advisory",
            "bug_class",
            "path",
            "name",
            "calls_before",
            "calls_after",
            "shape_before",
            "features_before",
            "added_guards",
            "diff",
        ],
    )
}

fn slim_advisory(advisory: &Value) -> Value {
    keep(
        advisory,
        &["_id", "title", "url", "cve", "announced", "bug_class"],
    )
}

fn write_lines<T: Serialize>(path: &Path, records: &[T]) -> Result<()> {
    let mut file = BufWriter::new(std::fs::File::create(path)?);
    for r in records {
        // Through `Value`, so that keys come sorted or in a fixed order.
        serde_json::to_writer(&mut file, r)?;
        file.write_all(b"\n")?;
    }
    Ok(file.flush()?)
}

/// Files below a folder, in path order. Links are not followed.
fn files_below(top: &Path) -> Result<Vec<SourceFile>> {
    let mut files = Vec::new();
    let mut folders = vec![top.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).with_context(|| folder.display().to_string())? {
            let entry = entry?;
            let (kind, abs) = (entry.file_type()?, entry.path());
            if kind.is_dir() && entry.file_name() != ".git" {
                folders.push(abs);
            } else if kind.is_file() {
                let rel = abs.strip_prefix(top)?.to_string_lossy().replace('\\', "/");
                files.push(SourceFile { rel, abs });
            }
        }
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(files)
}

fn analyze(args: &Args) -> Result<()> {
    let top = PathBuf::from(args.one("folder")?);
    let (stack, bugs) = open(args.need("--pack")?)?;
    let out = PathBuf::from(args.need("--out")?);
    let stack = Arc::new(stack);
    let prefix = args.get("--prefix").unwrap_or(&stack.slug);
    ensure!(
        !prefix.contains(['/', '\\']),
        "--prefix is part of a file name"
    );
    ensure!(
        stack.covers("c") && stack.analysis.contains_key("engine"),
        "{} has no rules for the C analysis",
        stack.slug
    );
    let rules = CRules::from_value(&stack.c_rules())?;
    let mut files = files_below(&top)?;
    let paths: Vec<String> = files.iter().map(|f| f.rel.clone()).collect();
    // The product's own folder when it is found, else everything.
    let mounts = Labels::place(&[(Arc::clone(&stack), true)], &paths);
    let root = mounts.iter().next().map(|m| m.root.clone());
    let within = |path: &str, folder: &str| {
        folder.is_empty()
            || path
                .strip_prefix(folder)
                .is_some_and(|r| r.starts_with('/'))
    };
    files.retain(|f| {
        (f.rel.ends_with(".c") || f.rel.ends_with(".h"))
            && root.as_deref().is_none_or(|root| within(&f.rel, root))
    });
    ensure!(
        !files.is_empty(),
        "no C files for {} in {}",
        stack.slug,
        top.display()
    );
    std::fs::create_dir_all(&out)?;
    let create = |name: &str| -> Result<BufWriter<std::fs::File>> {
        let path = out.join(format!("{prefix}-{name}.ndjson"));
        Ok(BufWriter::with_capacity(
            1 << 20,
            std::fs::File::create(path)?,
        ))
    };
    let (mut funcs, mut sinks, mut asts) = (create("func")?, create("sink")?, create("ast")?);
    let mut candidates = Vec::new();
    let mut about = Vec::new();
    let mut calls = 0;
    let summary = c::analyze_with(&files, &top, &rules, true, |file| {
        for f in file.functions {
            line(&mut funcs, &f)?;
            if !bugs.is_empty() {
                about.push((f.id, f.line, f.loc, f.subsystem, f.entry_kind));
                candidates.push(Candidate {
                    path: f.path,
                    name: f.name,
                    calls: f.calls,
                    shape: f.shape,
                    features: f.features,
                });
            }
        }
        calls += file.sinks.len();
        file.sinks.iter().try_for_each(|s| line(&mut sinks, s))?;
        file.asts.iter().try_for_each(|a| line(&mut asts, a))
    })?;
    funcs.flush()?;
    sinks.flush()?;
    asts.flush()?;

    let known: Vec<Bug> = bugs
        .iter()
        .map(Bug::deserialize_from)
        .collect::<Result<_>>()?;
    let mut alike: Vec<Value> = Vec::new();
    for r in resemble::find(&candidates, &known, 0) {
        let (f, bug) = (&candidates[r.function], &known[r.bug]);
        if stack.exclude.iter().any(|skip| within(&f.path, skip)) {
            continue;
        }
        let (id, at, loc, subsystem, entry) = &about[r.function];
        let mut record = json!({
            "_id": format!("{id}|{}", bug.id), "path": f.path, "name": f.name, "line": at, "loc": loc,
            "subsystem": subsystem, "entry_kind": entry, "advisory": bug.advisory,
            "bug_class": bug.bug_class, "added_guards": bug.added_guards, "vuln_path": bug.path, "vuln_func": bug.name,
        });
        if let (Value::Object(all), Value::Object(more)) = (&mut record, serde_json::to_value(&r)?)
        {
            all.extend(more);
        }
        alike.push(record);
    }
    alike.sort_by(|a, b| a["_id"].as_str().cmp(&b["_id"].as_str()));
    write_lines(&out.join(format!("{prefix}-lookalike.ndjson")), &alike)?;
    println!(
        "{} files, {} functions, {calls} dangerous calls, {} resemblances to past bugs",
        summary.files,
        summary.functions,
        alike.len()
    );
    let left_out = summary.lost.len() + summary.skipped.len() + summary.over_budget.len();
    if left_out > 0 {
        println!("{left_out} functions or files could not be read fully");
    }
    for u in &summary.unreadable {
        eprintln!("could not read {u}");
    }
    Ok(())
}

fn line(file: &mut impl Write, record: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *file, record)?;
    Ok(file.write_all(b"\n")?)
}
