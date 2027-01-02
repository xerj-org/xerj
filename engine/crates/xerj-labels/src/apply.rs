//! Puts labels on the function records of a tree while it is indexed.
//!
//! Whether a function can be reached from outside, or resembles a past bug,
//! depends on the whole tree. So the C part is analysed once before the first
//! record is written, and each record then looks its facts up. Other languages
//! need nothing but the record itself.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use crate::c::{self, CRules, SourceFile};
use crate::layer::{with_ancestors, Stack};
use crate::mount::{Mount, Mounts};
use crate::pack::Pack;
use crate::resemble::{self, Bug, Candidate};

/// Below this many functions, how rare a call is says little.
const MIN_TREE: usize = 2_000;
const MAX_CALLS: usize = 512;

/// A pack ready to use.
pub struct Loaded {
    pub stack: Arc<Stack>,
    pub version: String,
    bugs: Vec<Bug>,
    /// Advisory id → (title, address).
    advisories: HashMap<String, (String, String)>,
}

impl Loaded {
    /// A layer from the binary: no past bugs.
    pub fn builtin(slug: &str) -> Result<Loaded> {
        Ok(Loaded {
            version: "builtin".into(),
            ..Loaded::layers(crate::builtin::stack(slug)?)?
        })
    }

    /// Layers from files.
    pub fn layers(stack: Stack) -> Result<Loaded> {
        // Bad rules should fail before anything is indexed.
        CRules::from_value(&stack.c_rules())?;
        Ok(Loaded {
            stack: Arc::new(stack),
            version: "local".into(),
            bugs: Vec::new(),
            advisories: HashMap::new(),
        })
    }

    pub fn pack(pack: Pack) -> Result<Loaded> {
        let stack = Arc::new(pack.stack()?);
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        Ok(Loaded {
            stack,
            version: pack.version,
            bugs: pack
                .bugs
                .into_iter()
                .map(|b| serde_json::from_value(b).context("a bug record is malformed"))
                .collect::<Result<_>>()?,
            advisories: pack
                .advisories
                .iter()
                .map(|a| (text(&a["_id"]), (text(&a["title"]), text(&a["url"]))))
                .collect(),
        })
    }
}

/// What the C analysis found out about one function.
struct Facts {
    name: String,
    line: u32,
    end: u32,
    /// (line, callee, class)
    calls: Vec<(u32, String, String)>,
    patterns: Vec<String>,
    entry: Vec<String>,
    reach: Vec<String>,
    via: Option<String>,
    resembles: Vec<Value>,
}

pub struct Labels {
    mounts: Mounts,
    versions: HashMap<String, String>,
    facts: HashMap<String, Vec<Facts>>,
    /// Labelled records so far, by pack.
    stamped: Mutex<BTreeMap<String, u64>>,
}

/// The type of every field `Labels::stamp` writes. Without them an index would
/// treat labels as prose, and an exact filter would read every record.
pub fn field_types() -> Map<String, Value> {
    let keyword = json!({ "type": "keyword" });
    let text = json!({ "type": "text" });
    let long = json!({ "type": "long" });
    let types = json!({
        "labels": keyword,
        "risk_calls": { "properties": {
            "line": long, "callee": keyword, "class": keyword, "label": keyword, "layer": keyword, "safer": text
        } },
        "risk_why": text,
        "risk_patterns": keyword,
        "risk_pattern_at": keyword,
        "entry": keyword,
        "reach": keyword,
        "reach_via": keyword,
        "resembles": { "properties": {
            "advisory": keyword, "advisory_title": text, "url": keyword, "bug_class": keyword, "function": keyword,
            "path": keyword, "score": { "type": "double" }, "missing_guards": keyword,
            "diff": { "type": "text", "index": false }
        } },
        "label_pack": keyword,
    });
    match types {
        Value::Object(types) => types,
        _ => Map::new(),
    }
}

/// One line per applied pack, for the person watching.
pub struct Applied {
    pub slug: String,
    pub version: String,
    pub folder: String,
    pub functions: usize,
    pub resemblances: usize,
    /// Functions or files the analysis had to leave out.
    pub skipped: usize,
}

impl Labels {
    /// Which of `packs` apply to a tree. The flag marks packs named by the
    /// user, which apply even without their marker files.
    pub fn place(packs: &[(Arc<Stack>, bool)], files: &[String]) -> Mounts {
        Mounts::place(packs, files)
    }

    pub fn build(packs: &[(Loaded, bool)], files: &[SourceFile]) -> Result<(Labels, Vec<Applied>)> {
        let stacks: Vec<_> = packs
            .iter()
            .map(|(p, forced)| (Arc::clone(&p.stack), *forced))
            .collect();
        let paths: Vec<String> = files.iter().map(|f| f.rel.clone()).collect();
        let mut labels = Labels {
            mounts: Mounts::place(&stacks, &paths),
            versions: packs
                .iter()
                .map(|(p, _)| (p.stack.slug.clone(), p.version.clone()))
                .collect(),
            facts: HashMap::new(),
            stamped: Mutex::default(),
        };
        let mut applied = Vec::new();
        for mount in labels.mounts.iter() {
            let pack = packs.iter().find(|(p, _)| p.stack.slug == mount.stack.slug);
            let Some((pack, _)) = pack else { continue };
            let mut note = Applied {
                slug: mount.stack.slug.clone(),
                version: pack.version.clone(),
                folder: mount.root.clone(),
                functions: 0,
                resemblances: 0,
                skipped: 0,
            };
            if mount.stack.covers("c") && mount.stack.analysis.contains_key("engine") {
                let mine = |f: &&SourceFile| {
                    let c = f.rel.ends_with(".c") || f.rel.ends_with(".h");
                    let owner = labels.mounts.of(&f.rel, "c");
                    c && owner.is_some_and(|m| std::ptr::eq(m, mount))
                };
                let sources: Vec<SourceFile> = files.iter().filter(mine).cloned().collect();
                analyse(mount, pack, &sources, files, &mut labels.facts, &mut note)
                    .with_context(|| format!("label pack {:?}", mount.stack.slug))?;
            }
            applied.push(note);
        }
        Ok((labels, applied))
    }

    /// Function records that got a label so far, by pack.
    pub fn stamped(&self) -> BTreeMap<String, u64> {
        self.stamped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Add labels to a function record. `source` is the file it came from.
    pub fn stamp(&self, rel: &str, source: &Path, record: &mut Map<String, Value>) {
        let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
        let (language, name, kind) = (text("language"), text("name"), text("kind"));
        // Rust constants and structs have a name too, but nothing to label.
        if name.is_empty() || !matches!(kind, "function" | "method" | "const") {
            return;
        }
        let Some(mount) = self.mounts.of(rel, language) else {
            return;
        };
        let line = record.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
        // The record gives the line of the name, the analysis the line where
        // the definition starts.
        let facts = self.facts.get(rel).and_then(|all| {
            all.iter()
                .filter(|f| f.name == name && f.line <= line && line <= f.end)
                .max_by_key(|f| f.line)
        });
        let new = match facts {
            Some(facts) => from_facts(&mount.stack, facts),
            None => from_record(&mount.stack, language, source, record),
        };
        if new.is_empty() {
            return;
        }
        let version = self.versions.get(&mount.stack.slug);
        let pack = format!(
            "{}@{}",
            mount.stack.slug,
            version.map_or("", |v| v.as_str())
        );
        record.extend(new);
        record.insert("label_pack".into(), json!(pack));
        let mut stamped = self.stamped.lock().unwrap_or_else(|e| e.into_inner());
        *stamped.entry(pack).or_default() += 1;
    }
}

fn analyse(
    mount: &Mount,
    pack: &Loaded,
    sources: &[SourceFile],
    all: &[SourceFile],
    facts: &mut HashMap<String, Vec<Facts>>,
    note: &mut Applied,
) -> Result<()> {
    if sources.is_empty() {
        return Ok(());
    }
    let rules = CRules::from_value(&mount.stack.c_rules())?;
    // The rules name paths from the product's top folder.
    let below = |rel: &str| match mount.base.as_str() {
        "" => rel.to_string(),
        base => rel[base.len() + 1..].to_string(),
    };
    let files: Vec<SourceFile> = sources
        .iter()
        .map(|f| SourceFile {
            rel: below(&f.rel),
            abs: f.abs.clone(),
        })
        .collect();
    let top = top_folder(mount, all);
    let mut functions: Vec<Candidate> = Vec::new();
    let mut place: Vec<(String, usize)> = Vec::new();
    let summary = c::analyze_with(&files, &top, &rules, false, |file| {
        let rel = match mount.base.as_str() {
            "" => file.path.clone(),
            base => format!("{base}/{}", file.path),
        };
        let mut calls: HashMap<String, Vec<(u32, String, String)>> = HashMap::new();
        for s in file.sinks {
            calls
                .entry(s.func_id)
                .or_default()
                .push((s.line, s.callee, s.sink_class));
        }
        let here = facts.entry(rel.clone()).or_default();
        for f in file.functions {
            place.push((rel.clone(), here.len()));
            here.push(Facts {
                calls: calls.remove(&f.id).unwrap_or_default(),
                name: f.name.clone(),
                line: f.line,
                end: f.end_line,
                patterns: f.feature_at,
                entry: f.entry_kind,
                reach: f.reach,
                via: f.reach_via,
                resembles: Vec::new(),
            });
            // Kept only when there are bugs to compare with.
            if !pack.bugs.is_empty() {
                functions.push(Candidate {
                    path: f.path,
                    name: f.name,
                    calls: f.calls,
                    shape: f.shape,
                    features: f.features,
                });
            }
        }
        Ok(())
    })?;
    note.functions = summary.functions;
    note.skipped = summary.lost.len() + summary.skipped.len() + summary.over_budget.len();
    let mut found = resemble::find(&functions, &pack.bugs, MIN_TREE);
    note.resemblances = found.len();
    found.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.bug.cmp(&b.bug)));
    for r in found {
        let (rel, i) = &place[r.function];
        let bug = &pack.bugs[r.bug];
        let (title, url) = pack
            .advisories
            .get(&bug.advisory)
            .cloned()
            .unwrap_or_default();
        let Some(function) = facts.get_mut(rel).and_then(|all| all.get_mut(*i)) else {
            continue;
        };
        // The record is read whole; a dozen fixes on it help nobody.
        if function.resembles.len() >= 5 {
            continue;
        }
        function.resembles.push(json!({
            "advisory": bug.advisory,
            "advisory_title": title,
            "url": url,
            "bug_class": bug.bug_class,
            "function": bug.name,
            "path": bug.path,
            "score": r.score,
            "missing_guards": r.missing_guards,
            // Enough to compare with, without a second index.
            "diff": bug.diff.chars().take(8_000).collect::<String>(),
        }));
    }
    Ok(())
}

/// The mount's top folder on disk, found from any file below it.
fn top_folder(mount: &Mount, all: &[SourceFile]) -> PathBuf {
    all.iter()
        .find_map(|f| {
            let depth = f.rel.split('/').count();
            let base = mount.base.split('/').filter(|s| !s.is_empty()).count();
            let inside = mount.base.is_empty() || f.rel.starts_with(&format!("{}/", mount.base));
            let up = f.abs.ancestors().nth(depth - base)?;
            inside.then(|| up.to_path_buf())
        })
        .unwrap_or_default()
}

/// Collects the calls of one function into record fields.
#[derive(Default)]
struct Out<'a> {
    labels: BTreeSet<&'a str>,
    why: BTreeMap<&'a str, &'a str>,
    calls: Vec<Value>,
}

impl<'a> Out<'a> {
    fn call(&mut self, line: u32, callee: &str, hit: &crate::layer::Hit<'a>) {
        self.labels.extend(with_ancestors(hit.label));
        self.why.entry(hit.class).or_insert(hit.why);
        if self.calls.len() < MAX_CALLS {
            let mut call = json!({
                "line": line, "callee": callee, "class": hit.class, "label": hit.label,
                "layer": hit.layer,
            });
            if let Some(safer) = hit.safer {
                call["safer"] = json!(safer);
            }
            self.calls.push(call);
        }
    }

    fn fields(self) -> Map<String, Value> {
        let mut m = Map::new();
        if !self.calls.is_empty() {
            m.insert("labels".into(), json!(self.labels));
            m.insert("risk_calls".into(), json!(self.calls));
            let why = self
                .why
                .iter()
                .map(|(class, why)| format!("{class}: {why}"));
            m.insert("risk_why".into(), why.collect::<Vec<_>>().into());
        }
        m
    }
}

fn from_facts(stack: &Stack, facts: &Facts) -> Map<String, Value> {
    let mut out = Out::default();
    for (line, callee, class) in &facts.calls {
        let (Some(rule), Some(class_of)) = (stack.rule(callee), stack.classes.get_key_value(class))
        else {
            continue;
        };
        let hit = crate::layer::Hit {
            class: class_of.0,
            label: &class_of.1.label,
            why: rule.call.why.as_deref().unwrap_or(&class_of.1.why),
            safer: rule.call.safe_alternative.as_deref(),
            layer: &rule.layer,
        };
        out.call(*line, callee, &hit);
    }
    let mut m = out.fields();
    let mut put = |key: &str, list: &[String]| {
        if !list.is_empty() {
            m.insert(key.into(), json!(list));
        }
    };
    let names: BTreeSet<&str> = facts
        .patterns
        .iter()
        .filter_map(|p| p.rsplit_once(':').map(|(name, _)| name))
        .collect();
    let names: Vec<String> = names.into_iter().map(String::from).collect();
    put("risk_patterns", &names);
    put("risk_pattern_at", &facts.patterns);
    put("entry", &facts.entry);
    put("reach", &facts.reach);
    if let Some(via) = &facts.via {
        m.insert("reach_via".into(), json!(via));
    }
    if !facts.resembles.is_empty() {
        m.insert("resembles".into(), json!(facts.resembles));
    }
    m
}

fn from_record(
    stack: &Stack,
    language: &str,
    source: &Path,
    record: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = Out::default();
    let sites = record.get("call_sites").and_then(Value::as_array);
    for site in sites.into_iter().flatten() {
        let callee = site["callee"].as_str().unwrap_or_default();
        let line = site["line"].as_u64().unwrap_or(0) as u32;
        let text = stack
            .needs_line(callee)
            .then(|| source_line(source, line))
            .flatten();
        if let Some(hit) = stack.call(language, callee, text.as_deref()) {
            out.call(line, callee, &hit);
        }
    }
    out.fields()
}

/// A line of the file, 1-based. Records of one file come together, so the last
/// file read is kept per thread.
fn source_line(path: &Path, line: u32) -> Option<String> {
    thread_local! {
        static LAST: RefCell<Option<(PathBuf, Vec<u8>)>> = const { RefCell::new(None) };
    }
    LAST.with_borrow_mut(|last| {
        if last.as_ref().is_none_or(|(p, _)| p != path) {
            *last = Some((path.to_path_buf(), std::fs::read(path).ok()?));
        }
        let (_, text) = last.as_ref()?;
        let line = text
            .split(|&b| b == b'\n')
            .nth(line.checked_sub(1)? as usize)?;
        // One line of a minified file can be the whole file.
        Some(String::from_utf8_lossy(&line[..line.len().min(4096)]).into_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, Vec<SourceFile>) {
        let dir = tempfile::tempdir().unwrap();
        let files = files
            .iter()
            .map(|(rel, text)| {
                let abs = dir.path().join(rel);
                std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
                std::fs::write(&abs, text).unwrap();
                SourceFile {
                    rel: (*rel).into(),
                    abs,
                }
            })
            .collect();
        (dir, files)
    }

    fn record(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn a_kernel_function_gets_its_calls_entry_and_labels() {
        let (_dir, files) = tree(&[
            ("src/sys/sys/param.h", ""),
            ("src/sys/sys/capsicum.h", ""),
            (
                "src/sys/kern/kern_exec.c",
                "int\nsys_foo(struct thread *td, struct foo_args *uap)\n{\n\tchar buf[8];\n\n\
                 \treturn (copyin(uap->p, buf, uap->len));\n}\n",
            ),
            (
                "tools/gen.py",
                "import subprocess\n\ndef go(c):\n    subprocess.run(c)\n",
            ),
        ]);
        let packs: Vec<_> = crate::builtin::slugs()
            .map(|s| (Loaded::builtin(s).unwrap(), false))
            .collect();
        let (labels, applied) = Labels::build(&packs, &files).unwrap();
        let kernel = applied.iter().find(|a| a.slug == "freebsd-kernel").unwrap();
        assert_eq!((kernel.folder.as_str(), kernel.functions), ("src/sys", 1));

        let mut r = record(
            json!({"language": "c", "kind": "function", "name": "sys_foo",
            "line": 2, "call_sites": [{"callee": "copyin", "line": 6}]}),
        );
        labels.stamp(&files[2].rel, &files[2].abs, &mut r);
        assert_eq!(r["label_pack"], "freebsd-kernel@builtin");
        assert_eq!(
            r["labels"],
            json!(["memory", "memory.copy", "memory.copy.from-user"])
        );
        assert_eq!(r["risk_calls"][0]["line"], 6);
        assert_eq!(r["entry"], json!(["syscall"]), "{r:?}");
        assert_eq!(
            r["risk_patterns"],
            json!(["copyin_len_unchecked", "no_priv_check"])
        );

        let mut r = record(
            json!({"language": "python", "kind": "function", "name": "go",
            "line": 3, "call_sites": [{"callee": "run", "line": 4}]}),
        );
        labels.stamp(&files[3].rel, &files[3].abs, &mut r);
        assert_eq!(r["label_pack"], "python@builtin");
        assert_eq!(r["labels"], json!(["injection", "injection.command"]));
        assert_eq!(labels.stamped().values().sum::<u64>(), 2);

        let before = record(json!({"language": "c", "kind": "struct", "name": "foo", "line": 1}));
        let mut r = before.clone();
        labels.stamp(&files[2].rel, &files[2].abs, &mut r);
        assert_eq!(r, before, "only functions are labelled");
    }
}
