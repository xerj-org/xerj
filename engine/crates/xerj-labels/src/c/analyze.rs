//! A whole source tree: parse every file, connect the functions, write one record per function, call and tree.

use super::extract::{hex_hashes, parse_file, CallSite, FileFacts, FunctionFacts, Parse};
use super::graph::{self, FunctionNode, Reach, Registrations};
use super::rules::{CRules, Check};
use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Longest source text in a function record, in characters.
const CODE_LIMIT: usize = 32_000;

/// Files whose records are built at a time, before they are handed on in order.
const BATCH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    /// Path in the records, with `/`.
    pub rel: String,
    pub abs: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FunctionRecord {
    #[serde(rename = "_id")]
    pub id: String,
    pub path: String,
    pub subsystem: String,
    pub name: String,
    pub line: u32,
    pub end_line: u32,
    pub loc: String,
    pub signature: String,
    pub params: Vec<String>,
    pub code: String,
    pub calls: Vec<String>,
    pub sinks: Vec<String>,
    pub sink_classes: Vec<String>,
    pub features: Vec<String>,
    pub feature_at: Vec<String>,
    pub entry_kind: Vec<String>,
    pub reach: Vec<String>,
    #[serde(rename = "static")]
    pub is_static: bool,
    pub parse: Parse,
    #[serde(with = "hex_hashes")]
    pub shape: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reach_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reach_via: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reach_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SinkRecord {
    #[serde(rename = "_id")]
    pub id: String,
    pub path: String,
    pub subsystem: String,
    pub line: u32,
    pub loc: String,
    pub func: String,
    pub func_id: String,
    pub callee: String,
    pub sink_class: String,
    pub args: Vec<String>,
    pub snippet: String,
    pub features: Vec<String>,
    pub why: String,
    pub cwe: Vec<String>,
    pub entry_kind: Vec<String>,
    pub reach: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safe_alternative: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AstRecord {
    #[serde(rename = "_id")]
    pub id: String,
    pub path: String,
    pub name: String,
    pub line: u32,
    pub ast: String,
}

/// The records of one file.
#[derive(Debug, Clone, Default)]
pub struct FileRecords {
    pub path: String,
    pub functions: Vec<FunctionRecord>,
    pub sinks: Vec<SinkRecord>,
    pub asts: Vec<AstRecord>,
}

/// Totals of a run, and everything it could not read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub files: usize,
    pub functions: usize,
    pub functions_expected_by_layout: usize,
    pub error: usize,
    pub recovered: usize,
    /// `path:line:name` of functions the layout shows that could not be read.
    pub lost: Vec<String>,
    /// `path:line:name` of functions whose checks were cut short.
    pub over_budget: Vec<String>,
    /// Files too large or too broken to parse.
    pub skipped: Vec<String>,
    /// Files that could not be opened, with the reason.
    pub unreadable: Vec<String>,
    pub syscall_table_names_matched: usize,
    pub syscall_tables_missing: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Analysis {
    pub functions: Vec<FunctionRecord>,
    pub sinks: Vec<SinkRecord>,
    pub asts: Vec<AstRecord>,
    pub summary: Summary,
}

/// What stays in memory about a file between the two passes.
struct Parsed {
    nodes: Vec<FunctionNode>,
    registered: Registrations,
    /// The facts the records are made of, compressed: source text and trees of a whole kernel are a gigabyte.
    facts: Vec<u8>,
    summary: Summary,
}

/// Analyse a tree and keep every record in memory.
pub fn analyze(
    files: &[SourceFile],
    root: &Path,
    rules: &CRules,
    want_ast: bool,
) -> Result<Analysis> {
    let mut out = Analysis::default();
    let summary = analyze_with(files, root, rules, want_ast, |mut r| {
        out.functions.append(&mut r.functions);
        out.sinks.append(&mut r.sinks);
        out.asts.append(&mut r.asts);
        Ok(())
    })?;
    out.summary = summary;
    Ok(out)
}

/// Analyse a tree and hand the records of each file to `sink`, in path order. Runs on the current rayon pool.
///
/// How a function is reached depends on every other file, so records are written in a second pass. Between the passes
/// only names and compressed facts are kept.
pub fn analyze_with(
    files: &[SourceFile],
    root: &Path,
    rules: &CRules,
    want_ast: bool,
    mut sink: impl FnMut(FileRecords) -> Result<()>,
) -> Result<Summary> {
    let mut files: Vec<&SourceFile> = files.iter().collect();
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    let parsed: Vec<Parsed> = files
        .par_iter()
        .enumerate()
        .with_max_len(1)
        .map(|(i, f)| parse_one(f, i as u32, rules, want_ast))
        .collect::<Result<_>>()?;

    let mut summary = Summary {
        files: files.len(),
        ..Summary::default()
    };
    let (mut nodes, mut registered, mut facts) = (Vec::new(), Vec::new(), Vec::new());
    let mut first = 0;
    for p in parsed {
        summary.absorb(p.summary);
        let count = p.nodes.len();
        nodes.extend(p.nodes);
        registered.push(p.registered);
        facts.push((p.facts, first..first + count));
        first += count;
    }
    summary.functions = nodes.len();
    summary.lost.sort_unstable();
    let (syscalls, missing) = graph::syscall_names(root, &rules.entry);
    let (reach, matched) = graph::reach(&nodes, &registered, &rules.entry, &syscalls);
    summary.syscall_tables_missing = missing;
    summary.syscall_table_names_matched = matched;
    drop((nodes, registered));

    let mut at = 0;
    while !facts.is_empty() {
        // Taken out of the list, so their memory is free once the batch is written.
        let batch: Vec<_> = facts.drain(..facts.len().min(BATCH)).collect();
        let paths = &files[at..at + batch.len()];
        at += batch.len();
        let records: Vec<FileRecords> = batch
            .into_par_iter()
            .zip(paths)
            .map(|((packed, range), f)| records(&f.rel, unpack(&packed)?, &reach[range], rules))
            .collect::<Result<_>>()?;
        for r in records {
            sink(r)?;
        }
    }
    Ok(summary)
}

fn parse_one(f: &SourceFile, index: u32, rules: &CRules, want_ast: bool) -> Result<Parsed> {
    let mut summary = Summary::default();
    let source = std::fs::read(&f.abs).unwrap_or_else(|e| {
        summary.unreadable.push(format!("{}: {e}", f.rel));
        Vec::new()
    });
    let mut facts = parse_file(&source, &f.rel, rules, want_ast);
    drop(source);
    let (nodes, registered) = graph::summarise(&facts, index, &f.rel, rules);

    let s = &facts.stats;
    let place = |(name, line): &(String, u32)| format!("{}:{line}:{name}", f.rel);
    summary.functions_expected_by_layout = s.expected as usize;
    summary.error = s.error as usize;
    summary.recovered = s.recovered as usize;
    summary.lost = s.lost.iter().map(place).collect();
    summary.over_budget = s.over_budget.iter().map(place).collect();
    if s.skipped {
        summary.skipped.push(f.rel.clone());
    }

    // Only sinks become records, and the graph has seen the rest.
    facts.initialisers.clear();
    for f in &mut facts.functions {
        f.fnptrs.clear();
        f.call_sites.retain(|c| c.sink_class.is_some());
    }
    Ok(Parsed {
        nodes,
        registered,
        facts: pack(&facts)?,
        summary,
    })
}

fn pack(facts: &FileFacts) -> Result<Vec<u8>> {
    if facts.functions.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = zstd::Encoder::new(Vec::new(), 1)?;
    serde_json::to_writer(&mut out, &facts.functions)?;
    let mut packed = out.finish()?;
    // One of these is kept per file until the second pass.
    packed.shrink_to_fit();
    Ok(packed)
}

fn unpack(packed: &[u8]) -> Result<Vec<FunctionFacts>> {
    if packed.is_empty() {
        return Ok(Vec::new());
    }
    let json = zstd::decode_all(packed)?;
    serde_json::from_slice(&json).context("packed facts")
}

impl Summary {
    fn absorb(&mut self, mut o: Summary) {
        self.functions_expected_by_layout += o.functions_expected_by_layout;
        self.error += o.error;
        self.recovered += o.recovered;
        self.lost.append(&mut o.lost);
        self.over_budget.append(&mut o.over_budget);
        self.skipped.append(&mut o.skipped);
        self.unreadable.append(&mut o.unreadable);
    }
}

/// The part of the tree a file belongs to: its first folders below the top one.
fn subsystem(path: &str, rules: &CRules) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    let Some(folders) = parts.get(1..parts.len() - 1).filter(|f| !f.is_empty()) else {
        return parts[0].to_owned();
    };
    let depth = &rules.subsystem_depth;
    let depth = depth
        .get(folders[0])
        .or_else(|| depth.get("default"))
        .copied()
        .unwrap_or(1);
    folders[..depth.min(folders.len())].join("/")
}

fn records(
    path: &str,
    functions: Vec<FunctionFacts>,
    reach: &[Reach],
    rules: &CRules,
) -> Result<FileRecords> {
    let mut out = FileRecords {
        path: path.to_owned(),
        ..FileRecords::default()
    };
    let subsystem = subsystem(path, rules);
    let mut ids = HashSet::new();
    for (mut f, reach) in functions.into_iter().zip(reach) {
        let mut id = format!("{path}:{}:{}", f.line, f.name);
        if ids.contains(&id) {
            id.push_str(&format!("#{}", f.start));
        }
        ids.insert(id.clone());
        let mut seen = HashSet::new();
        for c in std::mem::take(&mut f.call_sites) {
            if let Some(s) = sink_record(path, &subsystem, &f.name, &id, c, reach, rules) {
                // Two calls can start at the same place only when a macro hides one.
                if seen.insert(s.id.clone()) {
                    out.sinks.push(s);
                }
            }
        }
        if let Some(ast) = f.ast.take() {
            let (path, name) = (path.to_owned(), f.name.clone());
            out.asts.push(AstRecord {
                id: id.clone(),
                path,
                name,
                line: f.line,
                ast,
            });
        }
        out.functions
            .push(function_record(path, &subsystem, id, f, reach, rules));
    }
    Ok(out)
}

fn function_record(
    path: &str,
    subsystem: &str,
    id: String,
    mut f: FunctionFacts,
    reach: &Reach,
    rules: &CRules,
) -> FunctionRecord {
    // One file cannot tell whether a caller or callee checks: the graph's answer replaces the local guess.
    if let Some(absent) = rules.feature(Check::CheckAbsent) {
        f.features.retain(|x| x != absent);
        f.feature_at
            .retain(|x| x.strip_prefix(absent).is_none_or(|r| !r.starts_with(':')));
        if reach.check_absent {
            f.features.push(absent.to_owned());
            f.features.sort_unstable();
            f.feature_at.push(format!("{absent}:{}", f.line));
        }
    }
    let cut = f.code.char_indices().nth(CODE_LIMIT).map(|(i, _)| i);
    if let Some(i) = cut {
        f.code.truncate(i);
    }
    let shortest = reach.shortest.as_ref();
    FunctionRecord {
        id,
        path: path.to_owned(),
        subsystem: subsystem.to_owned(),
        loc: format!("{path}:{}", f.line),
        name: f.name,
        line: f.line,
        end_line: f.end_line,
        signature: f.signature,
        params: f.params,
        code: f.code,
        calls: f.calls,
        sinks: f.sinks,
        sink_classes: f.sink_classes,
        features: f.features,
        feature_at: f.feature_at,
        entry_kind: reach.entry_kinds.clone(),
        reach: reach.reach.clone(),
        is_static: f.is_static,
        parse: f.parse,
        shape: f.shape,
        code_truncated: cut.map(|_| true),
        reach_depth: shortest.map(|s| s.0),
        reach_via: shortest.map(|s| s.1.clone()),
        reach_note: shortest.map(|_| {
            format!(
                "name-based call graph, over-approximate, depth <= {}",
                rules.entry.reach_depth
            )
        }),
    }
}

fn sink_record(
    path: &str,
    subsystem: &str,
    func: &str,
    func_id: &str,
    c: CallSite,
    reach: &Reach,
    rules: &CRules,
) -> Option<SinkRecord> {
    let sink_class = c.sink_class?;
    let rule = rules.function(c.callee.as_bytes());
    let cwe = rule.map(|r| &r.cwe).filter(|c| !c.is_empty());
    let cwe = cwe.or_else(|| rules.classes.get(&sink_class).map(|s| &s.cwe));
    Some(SinkRecord {
        id: format!("{path}:{}:{}:{}", c.line, c.col.unwrap_or(0), c.callee),
        path: path.to_owned(),
        subsystem: subsystem.to_owned(),
        line: c.line,
        loc: format!("{path}:{}", c.line),
        func: func.to_owned(),
        func_id: func_id.to_owned(),
        args: c.args,
        snippet: c.snippet.unwrap_or_default(),
        features: c.features.unwrap_or_default(),
        why: c.why.unwrap_or_default(),
        cwe: cwe.cloned().unwrap_or_default(),
        entry_kind: reach.entry_kinds.clone(),
        reach: reach.reach.clone(),
        safe_alternative: rule.and_then(|r| r.safe_alternative.clone()),
        callee: c.callee,
        sink_class,
    })
}
