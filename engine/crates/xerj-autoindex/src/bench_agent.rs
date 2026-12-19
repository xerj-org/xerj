//! `xerj bench agent` — built-in AgentQuery-Bench A/B harness (#1787).
//!
//! Runs the exact same repo-grounded task set twice against any local
//! repository, with zero external paid API keys required:
//!
//! - **Arm A (XERJ):** queries a local/configured XERJ node via the same
//!   `xerj def` / `xerj search` query + compact LEANE-passage rendering path
//!   used by coding agents (auto-indexing `<repo>` into a temporary prefix if
//!   not already indexed).
//! - **Arm B (`rg` / `grep`):** runs `rg` (or `grep -rn` fallback when `rg` is
//!   not on `PATH`) over `<repo>` for the same tasks.
//!
//! Both arms are scored identically on payload bytes, estimated tokens
//! (`bytes / 4`), command calls / turns, wall-clock latency (p50 / p95), and
//! hit accuracy (expected `file` / `file:line` found, or zero false positives
//! on negative queries). Losses are reported verbatim alongside wins and ties.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::def::{definition_query, finalize_definition_response};
use crate::esclient::Es;
use crate::extract::code::{definitions as extract_code_definitions, language_for_path};
use crate::search::{
    cjk_bigram_indices, mapped_property_names, numeric_property_names, rank_plain_search_hits,
    resolve_prefix, search_fetch_size,
};
use xerj_common::xccode::render::{one_hit_per_file, render_answer, AnswerFormat, AnswerOpts};

const DEFAULT_OUT_DIR: &str = "benchmarks/agentquery-bench/local-run";
const DEFAULT_K: usize = 5;
const DEFAULT_MAX_TASKS: usize = 16;
const MAX_SCAN_FILES: usize = 1_500;
const MAX_SCAN_FILE_BYTES: u64 = 512 * 1024;
/// Line tolerance for `file:line` accuracy (covers doc comments / attributes
/// immediately preceding a tree-sitter declaration node).
const LOCATION_LINE_TOLERANCE: u64 = 3;

const USAGE: &str = "\
xerj bench agent — side-by-side AgentQuery-Bench (XERJ vs rg/grep) on any local repo (#1787)

USAGE:
    xerj bench agent <repo> [OPTIONS]

OPTIONS:
    --tasks <FILE>      Task file (JSON, JSONL, or TOML). When omitted, a deterministic
                        repo-grounded task set is auto-generated from <repo>.
    --out <DIR>         Output directory for results.json and SUMMARY.md
                        (default: benchmarks/agentquery-bench/local-run)
    --url <URL>         XERJ node endpoint (default: $XERJ_URL or local node)
    --prefix <PREFIX>   Index prefix to query (auto-indexes into a temp prefix if absent)
    --api-key <KEY>     Authorization key (or $XERJ_API_KEY / loopback admin.key)
    -k, --k <N>         Top-k hits per XERJ query (default: 5)
    --max-tasks <N>     Max auto-generated tasks when --tasks is omitted (default: 16)
    --json              Print results JSON to stdout instead of the Markdown summary
    -h, --help          Show this help text

EXAMPLE:
    xerj bench agent . --out benchmarks/agentquery-bench/local-run
    xerj bench agent ./engine/crates --tasks benchmarks/agentquery-bench/harness/tasks.json
";

/// Category of a benchmark query task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Definition,
    Reference,
    Search,
    Negative,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Definition => "definition",
            TaskKind::Reference => "reference",
            TaskKind::Search => "search",
            TaskKind::Negative => "negative",
        }
    }
}

/// One repo-grounded agent retrieval task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchTask {
    pub id: String,
    pub kind: TaskKind,
    pub query: String,
    /// Optional explicit pattern for Arm B (`rg`/`grep`). When omitted, Arm B
    /// searches for `query` (splitting multi-term search queries on miss).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grep_pattern: Option<String>,
    /// Expected repository-relative file paths (forward slashes). Empty for `negative`.
    #[serde(default)]
    pub expected_files: Vec<String>,
    /// Optional expected `path:line` locations.
    #[serde(default)]
    pub expected_locations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBenchArgs {
    pub repo: PathBuf,
    pub tasks: Option<PathBuf>,
    pub out: PathBuf,
    pub url: String,
    pub prefix: Option<String>,
    pub api_key: Option<String>,
    pub k: usize,
    pub max_tasks: usize,
    pub as_json: bool,
}

/// Per-task measurement for a single arm.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArmTaskResult {
    pub arm: String,
    pub tool: String,
    pub calls: usize,
    pub payload_bytes: usize,
    pub est_tokens: usize,
    pub wall_ms: f64,
    pub hit_count: usize,
    pub matched_files: Vec<String>,
    pub matched_locations: Vec<String>,
    pub file_hit: bool,
    pub location_hit: bool,
    pub expected_file_recall: f64,
    pub hit_accurate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Side-by-side result for one task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskComparison {
    pub task: BenchTask,
    pub xerj: ArmTaskResult,
    pub grep: ArmTaskResult,
    /// `"xerj"`, `"grep"`, or `"tie"` on estimated tokens (only meaningful when
    /// comparing payload cost; losses are never hidden).
    pub token_winner: String,
    /// `"xerj"`, `"grep"`, or `"tie"` on accuracy.
    pub accuracy_winner: String,
    /// `"xerj"`, `"grep"`, or `"tie"` on wall latency.
    pub latency_winner: String,
}

/// Aggregate metrics for one arm across a set of tasks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArmAggregate {
    pub arm: String,
    pub tool: String,
    pub tasks_total: usize,
    pub tasks_accurate: usize,
    pub accuracy_pct: f64,
    pub file_hits: usize,
    pub location_hits: usize,
    pub total_calls: usize,
    pub mean_calls: f64,
    pub total_payload_bytes: usize,
    pub mean_payload_bytes: f64,
    pub total_est_tokens: usize,
    pub mean_est_tokens: f64,
    pub wall_ms_total: f64,
    pub wall_ms_mean: f64,
    pub wall_ms_p50: f64,
    pub wall_ms_p95: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeadToHeadCounts {
    pub xerj_wins: usize,
    pub grep_wins: usize,
    pub ties: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KindBreakdown {
    pub kind: TaskKind,
    pub tasks: usize,
    pub xerj_accurate: usize,
    pub grep_accurate: usize,
    pub xerj_tokens: usize,
    pub grep_tokens: usize,
    pub xerj_wall_ms_p50: f64,
    pub grep_wall_ms_p50: f64,
}

/// Only reference tasks with a non-empty expected file list contribute.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferenceCoverage {
    pub tasks: usize,
    pub xerj: ArmReferenceCoverage,
    pub grep: ArmReferenceCoverage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArmReferenceCoverage {
    pub fully_covered: usize,
    pub full_coverage_pct: f64,
    pub mean_file_recall_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub schema_version: String,
    pub xerj_version: String,
    pub generated_at_utc: String,
    pub repo: String,
    pub prefix: String,
    pub autoindexed: bool,
    pub index_wall_ms: f64,
    pub task_source: String,
    pub k: usize,
    pub token_estimator: String,
    pub grep_tool: String,
    pub xerj: ArmAggregate,
    pub grep: ArmAggregate,
    pub token_savings_pct: f64,
    pub token_head_to_head: HeadToHeadCounts,
    pub accuracy_head_to_head: HeadToHeadCounts,
    pub latency_head_to_head: HeadToHeadCounts,
    pub by_kind: Vec<KindBreakdown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_coverage: Option<ReferenceCoverage>,
    pub tasks: Vec<TaskComparison>,
}

/// Entry point called from `xerj-server/src/main.rs` for `xerj bench ...`.
pub fn run_cli(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => {
            print!("{USAGE}");
            return 0;
        }
        Err(msg) => {
            eprintln!("xerj bench: {msg}\n\n{USAGE}");
            return 2;
        }
    };

    match run_bench_agent(&parsed) {
        Ok(report) => {
            if parsed.as_json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(e) => {
                        eprintln!("xerj bench agent: failed to serialize report: {e}");
                        return 1;
                    }
                }
            } else {
                print!("{}", render_summary_md(&report));
            }
            0
        }
        Err(err) => {
            eprintln!("xerj bench agent: {err:#}");
            1
        }
    }
}

/// Parse CLI arguments following the top-level `bench` subcommand.
/// Returns `Ok(None)` when `--help` / `-h` is requested.
pub fn parse_args(args: &[String]) -> Result<Option<ParsedBenchArgs>, String> {
    if args.is_empty() {
        return Err("missing subcommand; expected `xerj bench agent <repo>`".into());
    }
    if matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return Ok(None);
    }
    if args[0] != "agent" {
        return Err(format!(
            "unknown bench subcommand '{}'; expected `agent`",
            args[0]
        ));
    }

    let mut i = 1usize;
    let mut repo: Option<PathBuf> = None;
    let mut tasks: Option<PathBuf> = None;
    let mut out = PathBuf::from(DEFAULT_OUT_DIR);
    let mut url = std::env::var("XERJ_URL").unwrap_or_default();
    let mut prefix: Option<String> = None;
    let mut api_key = std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty());
    let mut k = DEFAULT_K;
    let mut max_tasks = DEFAULT_MAX_TASKS;
    let mut as_json = false;

    let need_val = |flag: &str, idx: usize| -> Result<String, String> {
        args.get(idx)
            .cloned()
            .ok_or_else(|| format!("{flag} requires a value"))
    };

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(None),
            "--tasks" => {
                i += 1;
                tasks = Some(PathBuf::from(need_val("--tasks", i)?));
            }
            "--out" => {
                i += 1;
                out = PathBuf::from(need_val("--out", i)?);
            }
            "--url" => {
                i += 1;
                url = need_val("--url", i)?;
            }
            "--prefix" => {
                i += 1;
                prefix = Some(need_val("--prefix", i)?);
            }
            "--api-key" => {
                i += 1;
                api_key = Some(need_val("--api-key", i)?);
            }
            "-k" | "--k" => {
                i += 1;
                let v = need_val("-k", i)?;
                k = v
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| format!("-k must be a positive integer, got '{v}'"))?;
            }
            "--max-tasks" => {
                i += 1;
                let v = need_val("--max-tasks", i)?;
                max_tasks =
                    v.parse::<usize>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        format!("--max-tasks must be a positive integer, got '{v}'")
                    })?;
            }
            "--json" => {
                as_json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag '{other}'"));
            }
            positional => {
                if repo.is_some() {
                    return Err(format!(
                        "unexpected extra positional argument '{positional}'"
                    ));
                }
                repo = Some(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    let repo = repo.ok_or_else(|| "missing <repo> directory argument".to_string())?;
    Ok(Some(ParsedBenchArgs {
        repo,
        tasks,
        out,
        url,
        prefix,
        api_key,
        k,
        max_tasks,
        as_json,
    }))
}

#[derive(Debug, Deserialize)]
struct TaskFileEnvelope {
    tasks: Vec<BenchTask>,
}

/// Load tasks from a JSON (`[...]` or `{"tasks":[...]}`), JSONL, or TOML (`[[tasks]]`) file.
pub fn load_tasks_from_file(path: &Path) -> Result<Vec<BenchTask>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read tasks file {}", path.display()))?;
    parse_tasks_str(&raw, path.extension().and_then(|s| s.to_str()))
}

pub fn parse_tasks_str(raw: &str, ext_hint: Option<&str>) -> Result<Vec<BenchTask>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("tasks file is empty"));
    }
    let ext = ext_hint.map(|s| s.to_ascii_lowercase());
    let tasks = match ext.as_deref() {
        Some("toml") => {
            let env: TaskFileEnvelope =
                toml::from_str(trimmed).context("failed to parse TOML tasks file")?;
            env.tasks
        }
        Some("jsonl") | Some("ndjson") => parse_jsonl_tasks(trimmed)?,
        _ => {
            if trimmed.starts_with('[') {
                serde_json::from_str::<Vec<BenchTask>>(trimmed)
                    .context("failed to parse JSON task array")?
            } else if trimmed.starts_with('{') {
                if let Ok(env) = serde_json::from_str::<TaskFileEnvelope>(trimmed) {
                    env.tasks
                } else {
                    parse_jsonl_tasks(trimmed)?
                }
            } else {
                let env: TaskFileEnvelope =
                    toml::from_str(trimmed).context("failed to parse tasks file as TOML")?;
                env.tasks
            }
        }
    };
    if tasks.is_empty() {
        return Err(anyhow!("tasks file contained zero tasks"));
    }
    Ok(tasks)
}

fn parse_jsonl_tasks(text: &str) -> Result<Vec<BenchTask>> {
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let task: BenchTask = serde_json::from_str(l)
            .with_context(|| format!("invalid JSONL task at line {}", idx + 1))?;
        out.push(task);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct ScannedFile {
    rel_path: String,
    text: String,
    lang: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct CandidateSymbol {
    name: String,
    kind: String,
    file: String,
    line: u64,
    is_test_file: bool,
}

/// Deterministically generate a balanced set of repo-grounded tasks from any
/// local repository using XERJ's built-in tree-sitter symbol extractor.
pub fn generate_repo_tasks(repo: &Path, max_tasks: usize) -> Result<Vec<BenchTask>> {
    if !repo.is_dir() {
        return Err(anyhow!("repo path '{}' is not a directory", repo.display()));
    }
    let files = scan_repo_files(repo)?;
    if files.is_empty() {
        return Err(anyhow!(
            "no readable source files found under '{}'",
            repo.display()
        ));
    }

    let mut symbols: Vec<CandidateSymbol> = Vec::new();
    let mut def_file_counts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for f in &files {
        let Some(lang) = f.lang else {
            continue;
        };
        let defs = extract_code_definitions(&f.rel_path, lang, &f.text);
        let is_test = looks_like_test_path(&f.rel_path);
        for d in defs {
            if !is_good_bench_identifier(&d.symbol) {
                continue;
            }
            def_file_counts
                .entry(d.symbol.clone())
                .or_default()
                .insert(f.rel_path.clone());
            symbols.push(CandidateSymbol {
                name: d.symbol,
                kind: d.kind,
                file: f.rel_path.clone(),
                line: d.line as u64,
                is_test_file: is_test,
            });
        }
    }

    // Sort deterministically: non-test files first, longer distinctive names first,
    // then path and line.
    symbols.sort_by(|a, b| {
        a.is_test_file
            .cmp(&b.is_test_file)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.name.cmp(&b.name))
    });

    // Allocate slots proportionally across the 4 task kinds.
    let neg_target = if max_tasks >= 4 {
        (max_tasks / 8).max(2).min(4)
    } else {
        usize::from(max_tasks >= 2)
    };
    let rem = max_tasks.saturating_sub(neg_target);
    let def_target = (rem + 2) / 3;
    let ref_target = rem / 3;
    let search_target = rem.saturating_sub(def_target + ref_target);

    let mut tasks: Vec<BenchTask> = Vec::new();
    let mut used_queries: BTreeSet<String> = BTreeSet::new();

    // 1. Symbol definition tasks (unique defining file, spread across files).
    let mut used_def_files: BTreeSet<String> = BTreeSet::new();
    let mut def_candidates: Vec<&CandidateSymbol> = symbols
        .iter()
        .filter(|s| {
            def_file_counts
                .get(&s.name)
                .is_some_and(|set| set.len() == 1)
                && matches!(
                    s.kind.as_str(),
                    "struct"
                        | "enum"
                        | "trait"
                        | "class"
                        | "function"
                        | "method"
                        | "interface"
                        | "const"
                )
        })
        .collect();
    if def_candidates.is_empty() {
        def_candidates = symbols.iter().collect();
    }
    let step = (def_candidates.len() / def_target.max(1)).max(1);
    for pass in 0..2 {
        for sym in def_candidates
            .iter()
            .step_by(if pass == 0 { step } else { 1 })
        {
            if tasks.len() >= def_target {
                break;
            }
            if pass == 0 && used_def_files.contains(&sym.file) {
                continue;
            }
            if !used_queries.insert(sym.name.clone()) {
                continue;
            }
            used_def_files.insert(sym.file.clone());
            tasks.push(BenchTask {
                id: format!("auto-def-{:02}", tasks.len() + 1),
                kind: TaskKind::Definition,
                query: sym.name.clone(),
                grep_pattern: Some(sym.name.clone()),
                expected_files: vec![sym.file.clone()],
                expected_locations: vec![format!("{}:{}", sym.file, sym.line)],
                description: Some(format!(
                    "Locate {} `{}` in {}",
                    sym.kind, sym.name, sym.file
                )),
            });
        }
    }

    // 2. Cross-file reference tasks (symbols appearing in >= 2 files).
    // Prefer symbols not already chosen for a definition task, then fall back
    // to already-used symbols on small repos so reference tasks are still emitted.
    let mut ref_added = 0usize;
    let mut used_ref_queries: BTreeSet<String> = BTreeSet::new();
    for allow_def_overlap in [false, true] {
        let ref_pool: Vec<&CandidateSymbol> = symbols
            .iter()
            .filter(|s| {
                !s.is_test_file
                    && !used_ref_queries.contains(&s.name)
                    && (allow_def_overlap || !used_queries.contains(&s.name))
            })
            .take(250)
            .collect();
        for sym in ref_pool {
            if ref_added >= ref_target {
                break;
            }
            let matching_files: Vec<String> = files
                .iter()
                .filter(|f| contains_whole_identifier(&f.text, &sym.name))
                .map(|f| f.rel_path.clone())
                .collect();
            if matching_files.len() >= 2 && matching_files.len() <= 25 {
                if !used_ref_queries.insert(sym.name.clone()) {
                    continue;
                }
                used_queries.insert(sym.name.clone());
                ref_added += 1;
                tasks.push(BenchTask {
                    id: format!("auto-ref-{ref_added:02}"),
                    kind: TaskKind::Reference,
                    query: sym.name.clone(),
                    grep_pattern: Some(sym.name.clone()),
                    expected_files: matching_files,
                    expected_locations: vec![format!("{}:{}", sym.file, sym.line)],
                    description: Some(format!("Find cross-file references to `{}`", sym.name)),
                });
            }
        }
    }

    // 3. Multi-term search tasks (error strings, config keys, split identifier phrases).
    let mut search_added = 0usize;
    let string_candidates = collect_distinctive_string_queries(&files);
    for (phrase, file, line) in string_candidates {
        if search_added >= search_target {
            break;
        }
        if !used_queries.insert(phrase.clone()) {
            continue;
        }
        search_added += 1;
        tasks.push(BenchTask {
            id: format!("auto-search-{search_added:02}"),
            kind: TaskKind::Search,
            query: phrase.clone(),
            grep_pattern: None,
            expected_files: vec![file.clone()],
            expected_locations: vec![format!("{file}:{line}")],
            description: Some(format!("Locate code/config matching \"{phrase}\"")),
        });
    }
    // Fill remaining search slots with humanized multi-word identifier queries.
    for sym in &symbols {
        if search_added >= search_target {
            break;
        }
        let words = split_identifier_words(&sym.name);
        if words.len() < 3 {
            continue;
        }
        let phrase = words.join(" ");
        if !used_queries.insert(phrase.clone()) {
            continue;
        }
        search_added += 1;
        tasks.push(BenchTask {
            id: format!("auto-search-{search_added:02}"),
            kind: TaskKind::Search,
            query: phrase.clone(),
            grep_pattern: None,
            expected_files: vec![sym.file.clone()],
            expected_locations: vec![format!("{}:{}", sym.file, sym.line)],
            description: Some(format!(
                "Multi-term concept lookup for `{}` ({})",
                sym.name, sym.file
            )),
        });
    }

    // 4. Negative / absent queries verified not to occur anywhere in scanned files.
    let negative_seeds = [
        "XerjAbsentBenchSymbolAlpha9173",
        "nonexistent_config_key_quantum_4821",
        "ZetaGhostHandlerUnreachable6042",
        "phantom_storage_codec_v99_missing",
    ];
    let mut neg_added = 0usize;
    for seed in negative_seeds {
        if neg_added >= neg_target {
            break;
        }
        if files.iter().any(|f| f.text.contains(seed)) {
            continue;
        }
        neg_added += 1;
        tasks.push(BenchTask {
            id: format!("auto-neg-{neg_added:02}"),
            kind: TaskKind::Negative,
            query: seed.to_string(),
            grep_pattern: Some(seed.to_string()),
            expected_files: Vec::new(),
            expected_locations: Vec::new(),
            description: Some("Negative control: absent symbol must return zero hits".into()),
        });
    }

    if tasks.is_empty() {
        return Err(anyhow!(
            "could not derive any benchmark tasks from '{}'",
            repo.display()
        ));
    }
    Ok(tasks)
}

fn scan_repo_files(repo: &Path) -> Result<Vec<ScannedFile>> {
    let mut rel_paths: Vec<(String, PathBuf)> = Vec::new();
    let walker = ignore::WalkBuilder::new(repo)
        .hidden(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git" | "target" | "node_modules" | "dist" | ".xerj-state" | "vendor"
            )
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_SCAN_FILE_BYTES {
            continue;
        }
        let Ok(rel) = path.strip_prefix(repo) else {
            continue;
        };
        let rel_str = normalize_rel_path(&rel.to_string_lossy());
        rel_paths.push((rel_str, path));
    }
    rel_paths.sort_by(|a, b| a.0.cmp(&b.0));
    rel_paths.truncate(MAX_SCAN_FILES);

    let mut out = Vec::with_capacity(rel_paths.len());
    for (rel_path, abs_path) in rel_paths {
        let Ok(bytes) = fs::read(&abs_path) else {
            continue;
        };
        if bytes.iter().take(1024).any(|&b| b == 0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let lang = language_for_path(&abs_path, &text);
        out.push(ScannedFile {
            rel_path,
            text,
            lang,
        });
    }
    Ok(out)
}

fn looks_like_test_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.contains("/test/")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_tests.rs")
        || lower.ends_with("_test.go")
        || lower.contains("test_")
}

fn is_good_bench_identifier(name: &str) -> bool {
    if name.len() < 8 || name.len() > 48 {
        return false;
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("test_") || lower.ends_with("_test") {
        return false;
    }
    !matches!(
        lower.as_str(),
        "default" | "serialize" | "deserialize" | "from_str" | "display" | "to_string"
    )
}

fn contains_whole_identifier(text: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let needle = ident.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = text[start..].find(ident) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right = abs + needle.len();
        let right_ok = right >= bytes.len() || !is_ident_byte(bytes[right]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn split_identifier_words(ident: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = ident.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '_' || ch == '-' {
            if !cur.is_empty() {
                words.push(cur.to_ascii_lowercase());
                cur.clear();
            }
            continue;
        }
        let prev_lower = idx > 0 && chars[idx - 1].is_ascii_lowercase();
        if ch.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            words.push(cur.to_ascii_lowercase());
            cur.clear();
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        words.push(cur.to_ascii_lowercase());
    }
    words.into_iter().filter(|w| w.len() >= 3).collect()
}

/// Extract distinctive multi-word diagnostic/error string literals appearing in
/// exactly one file so search queries test realistic natural-language/error lookup.
fn collect_distinctive_string_queries(files: &[ScannedFile]) -> Vec<(String, String, u64)> {
    let mut hits: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    for f in files {
        if looks_like_test_path(&f.rel_path) {
            continue;
        }
        for (line_idx, line) in f.text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || trimmed.starts_with('#') {
                continue;
            }
            // Extract simple double-quoted string literals without format braces or escapes.
            let mut rest = trimmed;
            while let Some(open) = rest.find('"') {
                let after = &rest[open + 1..];
                let Some(close) = after.find('"') else {
                    break;
                };
                let lit = &after[..close];
                rest = &after[close + 1..];
                if lit.len() < 18
                    || lit.len() > 64
                    || lit.contains('{')
                    || lit.contains('}')
                    || lit.contains('\\')
                    || lit.contains('%')
                    || lit.contains('/')
                    || lit.contains("://")
                {
                    continue;
                }
                let words: Vec<&str> = lit.split_whitespace().collect();
                if words.len() < 3 || words.len() > 6 {
                    continue;
                }
                if !words.iter().all(|w| {
                    w.chars()
                        .all(|c| c.is_ascii_alphabetic() || c == '-' || c == '_')
                }) {
                    continue;
                }
                hits.entry(lit.to_string())
                    .or_default()
                    .push((f.rel_path.clone(), (line_idx + 1) as u64));
            }
        }
    }

    let mut out = Vec::new();
    let mut used_files = BTreeSet::new();
    for (phrase, locs) in hits {
        if locs.len() == 1 {
            let (file, line) = &locs[0];
            if used_files.insert(file.clone()) {
                out.push((phrase, file.clone(), *line));
            }
        }
    }
    out
}

/// Execute the full A/B benchmark and write `results.json` + `SUMMARY.md`.
pub fn run_bench_agent(cfg: &ParsedBenchArgs) -> Result<BenchReport> {
    let repo = fs::canonicalize(&cfg.repo)
        .with_context(|| format!("cannot resolve repo directory '{}'", cfg.repo.display()))?;
    if !repo.is_dir() {
        return Err(anyhow!("'{}' is not a directory", repo.display()));
    }

    let (tasks, task_source) = match &cfg.tasks {
        Some(path) => (
            load_tasks_from_file(path)?,
            format!("file:{}", path.display()),
        ),
        None => (
            generate_repo_tasks(&repo, cfg.max_tasks)?,
            format!("auto-generated(max={})", cfg.max_tasks),
        ),
    };

    let url = if cfg.url.is_empty() {
        xerj_common::localnode::default_url()
    } else {
        cfg.url.clone()
    };
    let mut api_key = cfg.api_key.clone();
    if api_key.is_none() && xerj_common::localauth::url_is_loopback(&url) {
        api_key = xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&url)
            .map(|found| found.key);
    }

    let es = Es::new(&url, api_key.clone())
        .with_context(|| format!("could not build XERJ HTTP client for {url}"))?;
    es.ping()
        .with_context(|| format!("no XERJ node reachable at {url}"))?;

    let raw_prefix = cfg
        .prefix
        .clone()
        .unwrap_or_else(|| deterministic_temp_prefix(&repo));
    let resolved =
        resolve_prefix(&raw_prefix).map_err(|e| anyhow!("invalid --prefix '{raw_prefix}': {e}"))?;
    let prefix = resolved.prefix.clone();
    let pattern = resolved.pattern.clone();

    // Auto-index the repo into the prefix if no indices currently exist under it.
    let mut autoindexed = false;
    let mut index_wall_ms = 0.0;
    if !prefix_has_indices(&es, &pattern) {
        let idx_start = Instant::now();
        run_autoindex_subprocess(&repo, &url, &prefix, api_key.as_deref())?;
        index_wall_ms = round2(idx_start.elapsed().as_secs_f64() * 1000.0);
        autoindexed = true;
    }

    let raw_mapping = es.get_json(&format!("/{pattern}/_mapping")).ok();
    let mapped = raw_mapping.as_ref().and_then(mapped_property_names);
    let numeric = mapped
        .as_ref()
        .and(raw_mapping.as_ref().map(numeric_property_names));
    let code_corpus = xerj_common::code_query::is_code_corpus(mapped.as_ref());
    let cjk_bigrams = cjk_bigram_indices(&es, &pattern);

    let grep_tool = detect_grep_tool();

    let mut comparisons = Vec::with_capacity(tasks.len());
    for task in tasks {
        let xerj_res = run_xerj_task(
            &es,
            &pattern,
            &task,
            cfg.k,
            raw_mapping.as_ref(),
            mapped.as_ref(),
            numeric.as_ref(),
            code_corpus,
            cjk_bigrams,
        );
        let grep_res = run_grep_task(&repo, grep_tool, &task);
        let token_winner =
            compare_lower_better(xerj_res.est_tokens as f64, grep_res.est_tokens as f64);
        let accuracy_winner = compare_bool(xerj_res.hit_accurate, grep_res.hit_accurate);
        let latency_winner = compare_lower_better(xerj_res.wall_ms, grep_res.wall_ms);

        comparisons.push(TaskComparison {
            task,
            xerj: xerj_res,
            grep: grep_res,
            token_winner,
            accuracy_winner,
            latency_winner,
        });
    }

    let report = build_report(
        &repo,
        &prefix,
        autoindexed,
        index_wall_ms,
        task_source,
        cfg.k,
        grep_tool.as_str(),
        comparisons,
    );

    fs::create_dir_all(&cfg.out)
        .with_context(|| format!("failed to create output directory '{}'", cfg.out.display()))?;
    let json_path = cfg.out.join("results.json");
    let md_path = cfg.out.join("SUMMARY.md");
    fs::write(&json_path, serde_json::to_string_pretty(&report)?)
        .with_context(|| format!("failed to write {}", json_path.display()))?;
    fs::write(&md_path, render_summary_md(&report))
        .with_context(|| format!("failed to write {}", md_path.display()))?;

    Ok(report)
}

fn deterministic_temp_prefix(repo: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(repo.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("bench-{hex}")
}

fn prefix_has_indices(es: &Es, pattern: &str) -> bool {
    match es.get_json(&format!("/{pattern}/_mapping")) {
        Ok(Value::Object(map)) => !map.is_empty() && !map.contains_key("error"),
        _ => false,
    }
}

fn run_autoindex_subprocess(
    repo: &Path,
    url: &str,
    prefix: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let exe = std::env::current_exe().context("cannot determine current xerj executable path")?;
    let state_dir = tempfile::tempdir().context("cannot create temporary autoindex state dir")?;
    let mut cmd = Command::new(exe);
    cmd.arg("autoindex")
        .arg(repo)
        .arg("--url")
        .arg(url)
        .arg("--prefix")
        .arg(prefix)
        .arg("--state-dir")
        .arg(state_dir.path())
        .arg("--no-graph")
        .arg("--yes")
        .arg("--progress")
        .arg("none");
    if let Some(key) = api_key {
        cmd.arg("--api-key").arg(key);
    }
    let output = cmd
        .output()
        .context("failed to invoke `xerj autoindex` to index benchmark repo")?;
    let code = output.status.code().unwrap_or(1);
    // Exit 0 = complete, exit 3 = completed-with-junk (documented success).
    if code != 0 && code != 3 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(anyhow!(
            "`xerj autoindex` failed (exit {code}) for prefix '{prefix}': {} {}",
            stderr.trim(),
            stdout.trim()
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_xerj_task(
    es: &Es,
    pattern: &str,
    task: &BenchTask,
    k: usize,
    raw_mapping: Option<&Value>,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    code_corpus: bool,
    cjk_bigrams: bool,
) -> ArmTaskResult {
    let started = Instant::now();
    let empty_roots = BTreeMap::new();

    let result: Result<(String, Vec<String>, Vec<String>, usize)> = match task.kind {
        TaskKind::Definition => {
            let body = definition_query(&task.query, None, None, k, raw_mapping);
            es.search_without_savings(pattern, &body).map(|mut resp| {
                let hits = finalize_definition_response(&mut resp, &task.query, k);
                let answer = crate::def::answer_hits(&hits);
                let rendered = render_answer(
                    &answer,
                    &AnswerOpts {
                        format: AnswerFormat::LeanePassage,
                        snippet_chars: 600,
                        show_score: false,
                        more_hint: None,
                        max_lines: Some(6),
                    },
                );
                let (files, locs) = extract_answer_locations(&answer);
                (rendered, files, locs, answer.len())
            })
        }
        TaskKind::Reference => {
            let ref_k = k.max(20);
            let mut body = xerj_common::code_query::search_query_body_for_code_mapping(
                &task.query,
                ref_k,
                mapped,
                numeric,
                raw_mapping,
            );
            if cjk_bigrams {
                xerj_common::code_query::drop_cjk_run_phrases(&mut body, &task.query);
            }
            if code_corpus {
                body["size"] = json!(search_fetch_size(ref_k));
            }
            es.search_without_savings(pattern, &body).map(|mut resp| {
                if let Some(hits) = resp.pointer_mut("/hits/hits").and_then(Value::as_array_mut) {
                    rank_plain_search_hits(hits, code_corpus, ref_k, &task.query);
                }
                xerj_common::xccode::passage::annotate_search_match_lines(&mut resp, &task.query);
                let hits = resp
                    .pointer("/hits/hits")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let answer = crate::search::answer_hits(&hits, &empty_roots);
                let shown = one_hit_per_file(answer, ref_k);
                let rendered = render_answer(
                    &shown,
                    &AnswerOpts {
                        format: AnswerFormat::Leane,
                        snippet_chars: 0,
                        show_score: false,
                        more_hint: None,
                        max_lines: None,
                    },
                );
                let (files, locs) = extract_answer_locations(&shown);
                (rendered, files, locs, shown.len())
            })
        }
        TaskKind::Search | TaskKind::Negative => {
            let mut body = xerj_common::code_query::search_query_body_for_code_mapping(
                &task.query,
                k,
                mapped,
                numeric,
                raw_mapping,
            );
            if cjk_bigrams {
                xerj_common::code_query::drop_cjk_run_phrases(&mut body, &task.query);
            }
            if code_corpus {
                body["size"] = json!(search_fetch_size(k));
            }
            es.search_without_savings(pattern, &body).map(|mut resp| {
                if let Some(hits) = resp.pointer_mut("/hits/hits").and_then(Value::as_array_mut) {
                    rank_plain_search_hits(hits, code_corpus, k, &task.query);
                }
                xerj_common::xccode::passage::annotate_search_match_lines(&mut resp, &task.query);
                let hits = resp
                    .pointer("/hits/hits")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let answer = crate::search::answer_hits(&hits, &empty_roots);
                let shown = one_hit_per_file(answer, k);
                let rendered = render_answer(
                    &shown,
                    &AnswerOpts {
                        format: AnswerFormat::LeanePassage,
                        snippet_chars: 600,
                        show_score: false,
                        more_hint: None,
                        max_lines: Some(6),
                    },
                );
                let (files, locs) = extract_answer_locations(&shown);
                (rendered, files, locs, shown.len())
            })
        }
    };

    let wall_ms = round2(started.elapsed().as_secs_f64() * 1000.0);
    let tool = match task.kind {
        TaskKind::Definition => "xerj def",
        TaskKind::Reference => "xerj search (refs)",
        TaskKind::Search | TaskKind::Negative => "xerj search",
    };

    match result {
        Ok((rendered, matched_files, matched_locations, hit_count)) => {
            let payload_bytes = rendered.len();
            let est_tokens = bytes_to_tokens(payload_bytes);
            let eval = evaluate_accuracy(task, &matched_files, &matched_locations);
            ArmTaskResult {
                arm: "xerj".into(),
                tool: tool.into(),
                calls: 1,
                payload_bytes,
                est_tokens,
                wall_ms,
                hit_count,
                matched_files,
                matched_locations,
                file_hit: eval.file_hit,
                location_hit: eval.location_hit,
                expected_file_recall: eval.expected_file_recall,
                hit_accurate: eval.hit_accurate,
                error: None,
            }
        }
        Err(err) => ArmTaskResult {
            arm: "xerj".into(),
            tool: tool.into(),
            calls: 1,
            payload_bytes: 0,
            est_tokens: 0,
            wall_ms,
            hit_count: 0,
            matched_files: Vec::new(),
            matched_locations: Vec::new(),
            file_hit: false,
            location_hit: false,
            expected_file_recall: 0.0,
            hit_accurate: false,
            error: Some(format!("{err:#}")),
        },
    }
}

fn extract_answer_locations(
    hits: &[xerj_common::xccode::render::AnswerHit],
) -> (Vec<String>, Vec<String>) {
    let mut files = BTreeSet::new();
    let mut locs = Vec::new();
    for h in hits {
        let p = normalize_rel_path(&h.path);
        if !p.is_empty() {
            files.insert(p);
        }
        let loc = normalize_rel_path(&h.loc);
        if !loc.is_empty() && !locs.contains(&loc) {
            locs.push(loc);
        }
    }
    (files.into_iter().collect(), locs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrepTool {
    Rg,
    Grep,
}

impl GrepTool {
    pub fn as_str(self) -> &'static str {
        match self {
            GrepTool::Rg => "rg",
            GrepTool::Grep => "grep",
        }
    }
}

pub fn detect_grep_tool() -> GrepTool {
    if Command::new("rg")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        GrepTool::Rg
    } else {
        GrepTool::Grep
    }
}

/// Run Arm B (`rg` or `grep -rn` fallback) on `<repo>` for a single task.
pub fn run_grep_task(repo: &Path, tool: GrepTool, task: &BenchTask) -> ArmTaskResult {
    let started = Instant::now();
    let mut calls = 0usize;
    let mut total_bytes = 0usize;
    let mut files = BTreeSet::new();
    let mut locs = Vec::new();
    let mut hit_count = 0usize;
    let mut error = None;

    let primary_pattern = task
        .grep_pattern
        .as_deref()
        .unwrap_or(&task.query)
        .to_string();

    calls += 1;
    match invoke_grep_cmd(repo, tool, &primary_pattern) {
        Ok(stdout) => {
            total_bytes += stdout.len();
            let (f, l, n) = parse_grep_output(&stdout);
            files.extend(f);
            locs.extend(l);
            hit_count += n;
        }
        Err(e) => {
            error = Some(format!("{e:#}"));
        }
    }

    // For multi-term search tasks where exact-phrase grep returned zero hits,
    // simulate a second turn picking the most distinctive term (longest >= 4 chars),
    // which is what grep-based agents do in practice.
    if error.is_none()
        && hit_count == 0
        && task.kind == TaskKind::Search
        && task.grep_pattern.is_none()
    {
        if let Some(fallback_term) = pick_distinctive_term(&task.query) {
            if fallback_term != primary_pattern {
                calls += 1;
                match invoke_grep_cmd(repo, tool, &fallback_term) {
                    Ok(stdout) => {
                        total_bytes += stdout.len();
                        let (f, l, n) = parse_grep_output(&stdout);
                        files.extend(f);
                        locs.extend(l);
                        hit_count += n;
                    }
                    Err(e) => {
                        error = Some(format!("{e:#}"));
                    }
                }
            }
        }
    }

    let wall_ms = round2(started.elapsed().as_secs_f64() * 1000.0);
    let matched_files: Vec<String> = files.into_iter().collect();
    // Deduplicate locations while preserving order.
    let mut seen_locs = BTreeSet::new();
    let matched_locations: Vec<String> = locs
        .into_iter()
        .filter(|l| seen_locs.insert(l.clone()))
        .take(500)
        .collect();

    let eval = if error.is_some() {
        AccuracyEval::miss()
    } else {
        evaluate_accuracy(task, &matched_files, &matched_locations)
    };

    ArmTaskResult {
        arm: "grep".into(),
        tool: tool.as_str().into(),
        calls,
        payload_bytes: total_bytes,
        est_tokens: bytes_to_tokens(total_bytes),
        wall_ms,
        hit_count,
        matched_files,
        matched_locations,
        file_hit: eval.file_hit,
        location_hit: eval.location_hit,
        expected_file_recall: eval.expected_file_recall,
        hit_accurate: eval.hit_accurate,
        error,
    }
}

fn invoke_grep_cmd(repo: &Path, tool: GrepTool, pattern: &str) -> Result<Vec<u8>> {
    let mut cmd = match tool {
        GrepTool::Rg => {
            let mut c = Command::new("rg");
            c.args([
                "-n",
                "--no-heading",
                "--color=never",
                "-F",
                "--",
                pattern,
                ".",
            ]);
            c
        }
        GrepTool::Grep => {
            let mut c = Command::new("grep");
            c.args([
                "-rnFI",
                "--exclude-dir=.git",
                "--exclude-dir=target",
                "--exclude-dir=node_modules",
                "--exclude-dir=.xerj-state",
                "--exclude-dir=dist",
                "--",
                pattern,
                ".",
            ]);
            c
        }
    };
    cmd.current_dir(repo);
    let output = cmd
        .output()
        .with_context(|| format!("failed to execute `{}`", tool.as_str()))?;
    // Both rg and grep return exit 0 (matches) or exit 1 (no matches).
    let code = output.status.code().unwrap_or(2);
    if code != 0 && code != 1 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "`{}` exited with status {code}: {}",
            tool.as_str(),
            stderr.trim()
        ));
    }
    Ok(output.stdout)
}

/// Parse `path:line:content` lines from `rg -n` / `grep -rn` output.
pub fn parse_grep_output(stdout: &[u8]) -> (BTreeSet<String>, Vec<String>, usize) {
    let text = String::from_utf8_lossy(stdout);
    let mut files = BTreeSet::new();
    let mut locs = Vec::new();
    let mut count = 0usize;
    for line in text.lines() {
        let Some((raw_path, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((line_no, _content)) = rest.split_once(':') else {
            continue;
        };
        if line_no.is_empty() || !line_no.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = normalize_rel_path(raw_path);
        if path.is_empty() {
            continue;
        }
        count += 1;
        files.insert(path.clone());
        locs.push(format!("{path}:{line_no}"));
    }
    (files, locs, count)
}

fn pick_distinctive_term(query: &str) -> Option<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "from", "that", "this", "into", "when", "where", "how",
        "what", "does", "not", "are", "was", "have", "has", "been",
    ];
    query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|w| w.len() >= 4 && !STOP.contains(&w.to_ascii_lowercase().as_str()))
        .max_by_key(|w| w.len())
        .map(str::to_string)
}

#[derive(Debug, Clone, Copy)]
pub struct AccuracyEval {
    pub file_hit: bool,
    pub location_hit: bool,
    pub expected_file_recall: f64,
    pub hit_accurate: bool,
}

impl AccuracyEval {
    fn miss() -> Self {
        Self {
            file_hit: false,
            location_hit: false,
            expected_file_recall: 0.0,
            hit_accurate: false,
        }
    }
}

/// Evaluate an arm's returned files & `file:line` locations against a task's ground truth.
pub fn evaluate_accuracy(
    task: &BenchTask,
    matched_files: &[String],
    matched_locations: &[String],
) -> AccuracyEval {
    if task.kind == TaskKind::Negative {
        let clean = matched_files.is_empty() && matched_locations.is_empty();
        return AccuracyEval {
            file_hit: clean,
            location_hit: clean,
            expected_file_recall: if clean { 1.0 } else { 0.0 },
            hit_accurate: clean,
        };
    }

    let matched_expected_files = matched_expected_count(task, matched_files);
    let file_hit = if task.expected_files.is_empty() {
        !matched_files.is_empty()
    } else {
        matched_expected_files > 0
    };
    let expected_file_recall = if task.expected_files.is_empty() {
        if file_hit {
            1.0
        } else {
            0.0
        }
    } else {
        round4(matched_expected_files as f64 / task.expected_files.len() as f64)
    };

    let location_hit = if task.expected_locations.is_empty() {
        file_hit
    } else {
        task.expected_locations.iter().any(|exp| {
            let Some((exp_path, exp_line)) = split_path_line(exp) else {
                return false;
            };
            matched_locations.iter().any(|got| {
                let Some((got_path, got_line)) = split_path_line(got) else {
                    return false;
                };
                paths_match(&exp_path, &got_path)
                    && exp_line.abs_diff(got_line) <= LOCATION_LINE_TOLERANCE
            })
        })
    };

    let hit_accurate = match task.kind {
        TaskKind::Definition => location_hit,
        TaskKind::Reference => file_hit,
        TaskKind::Search => file_hit,
        TaskKind::Negative => unreachable!(),
    };

    AccuracyEval {
        file_hit,
        location_hit,
        expected_file_recall,
        hit_accurate,
    }
}

fn matched_expected_count(task: &BenchTask, matched_files: &[String]) -> usize {
    task.expected_files
        .iter()
        .map(|exp| normalize_rel_path(exp))
        .filter(|exp| matched_files.iter().any(|got| paths_match(exp, got)))
        .count()
}

fn split_path_line(loc: &str) -> Option<(String, u64)> {
    let (path, line) = loc.rsplit_once(':')?;
    let n = line.parse::<u64>().ok()?;
    Some((normalize_rel_path(path), n))
}

fn paths_match(expected: &str, got: &str) -> bool {
    let e = normalize_rel_path(expected);
    let g = normalize_rel_path(got);
    if e == g {
        return true;
    }
    // Allow matching when one side includes a leading subdirectory prefix.
    g.ends_with(&format!("/{e}")) || e.ends_with(&format!("/{g}"))
}

pub fn normalize_rel_path(raw: &str) -> String {
    let s = raw.replace('\\', "/");
    let mut s = s.trim().to_string();
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

pub fn bytes_to_tokens(bytes: usize) -> usize {
    bytes / 4
}

fn compare_lower_better(xerj: f64, grep: f64) -> String {
    if (xerj - grep).abs() < 1e-9 {
        "tie".into()
    } else if xerj < grep {
        "xerj".into()
    } else {
        "grep".into()
    }
}

fn compare_bool(xerj: bool, grep: bool) -> String {
    match (xerj, grep) {
        (true, false) => "xerj".into(),
        (false, true) => "grep".into(),
        _ => "tie".into(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_report(
    repo: &Path,
    prefix: &str,
    autoindexed: bool,
    index_wall_ms: f64,
    task_source: String,
    k: usize,
    grep_tool: &str,
    tasks: Vec<TaskComparison>,
) -> BenchReport {
    let xerj_items: Vec<&ArmTaskResult> = tasks.iter().map(|t| &t.xerj).collect();
    let grep_items: Vec<&ArmTaskResult> = tasks.iter().map(|t| &t.grep).collect();

    let xerj_agg = aggregate_arm("xerj", "xerj def/search", &xerj_items);
    let grep_agg = aggregate_arm("grep", grep_tool, &grep_items);

    let token_savings_pct = if grep_agg.total_est_tokens > 0 {
        round2(
            (grep_agg.total_est_tokens as f64 - xerj_agg.total_est_tokens as f64)
                / grep_agg.total_est_tokens as f64
                * 100.0,
        )
    } else {
        0.0
    };

    let token_head_to_head = count_h2h(tasks.iter().map(|t| t.token_winner.as_str()));
    let accuracy_head_to_head = count_h2h(tasks.iter().map(|t| t.accuracy_winner.as_str()));
    let latency_head_to_head = count_h2h(tasks.iter().map(|t| t.latency_winner.as_str()));

    let mut by_kind = Vec::new();
    for kind in [
        TaskKind::Definition,
        TaskKind::Reference,
        TaskKind::Search,
        TaskKind::Negative,
    ] {
        let group: Vec<&TaskComparison> = tasks.iter().filter(|t| t.task.kind == kind).collect();
        if group.is_empty() {
            continue;
        }
        let x_walls: Vec<f64> = group.iter().map(|t| t.xerj.wall_ms).collect();
        let g_walls: Vec<f64> = group.iter().map(|t| t.grep.wall_ms).collect();
        by_kind.push(KindBreakdown {
            kind,
            tasks: group.len(),
            xerj_accurate: group.iter().filter(|t| t.xerj.hit_accurate).count(),
            grep_accurate: group.iter().filter(|t| t.grep.hit_accurate).count(),
            xerj_tokens: group.iter().map(|t| t.xerj.est_tokens).sum(),
            grep_tokens: group.iter().map(|t| t.grep.est_tokens).sum(),
            xerj_wall_ms_p50: round2(percentile(&x_walls, 0.50)),
            grep_wall_ms_p50: round2(percentile(&g_walls, 0.50)),
        });
    }

    BenchReport {
        schema_version: "agentquery-bench-v1".into(),
        xerj_version: format!("xerj v{}", env!("CARGO_PKG_VERSION")),
        generated_at_utc: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        repo: repo.to_string_lossy().to_string(),
        prefix: prefix.to_string(),
        autoindexed,
        index_wall_ms,
        task_source,
        k,
        token_estimator: "bytes / 4".into(),
        grep_tool: grep_tool.to_string(),
        xerj: xerj_agg,
        grep: grep_agg,
        token_savings_pct,
        token_head_to_head,
        accuracy_head_to_head,
        latency_head_to_head,
        by_kind,
        reference_coverage: reference_coverage(&tasks),
        tasks,
    }
}

fn reference_coverage(tasks: &[TaskComparison]) -> Option<ReferenceCoverage> {
    let refs: Vec<_> = tasks
        .iter()
        .filter(|t| t.task.kind == TaskKind::Reference && !t.task.expected_files.is_empty())
        .collect();
    let n = refs.len();
    if n == 0 {
        return None;
    }

    let summarize = |arm: fn(&TaskComparison) -> &ArmTaskResult| {
        let mut fully_covered = 0;
        let mut recall_sum = 0.0;
        for t in &refs {
            let result = arm(t);
            if result.error.is_some() {
                continue; // Still in the denominator, with zero recall.
            }
            // The per-task score is rounded to four decimals. Use exact counts
            // so a near-complete result cannot round up to a full hit.
            let expected = t.task.expected_files.len();
            let matched = matched_expected_count(&t.task, &result.matched_files);
            fully_covered += usize::from(matched == expected);
            recall_sum += matched as f64 / expected as f64;
        }
        ArmReferenceCoverage {
            fully_covered,
            full_coverage_pct: round2(fully_covered as f64 / n as f64 * 100.0),
            mean_file_recall_pct: round2(recall_sum / n as f64 * 100.0),
        }
    };
    Some(ReferenceCoverage {
        tasks: n,
        xerj: summarize(|t| &t.xerj),
        grep: summarize(|t| &t.grep),
    })
}

fn aggregate_arm(arm: &str, tool: &str, items: &[&ArmTaskResult]) -> ArmAggregate {
    let n = items.len();
    let tasks_accurate = items.iter().filter(|r| r.hit_accurate).count();
    let file_hits = items.iter().filter(|r| r.file_hit).count();
    let location_hits = items.iter().filter(|r| r.location_hit).count();
    let total_calls: usize = items.iter().map(|r| r.calls).sum();
    let total_payload_bytes: usize = items.iter().map(|r| r.payload_bytes).sum();
    let total_est_tokens: usize = items.iter().map(|r| r.est_tokens).sum();
    let walls: Vec<f64> = items.iter().map(|r| r.wall_ms).collect();
    let wall_ms_total: f64 = walls.iter().sum();

    let denom = n.max(1) as f64;
    ArmAggregate {
        arm: arm.into(),
        tool: tool.into(),
        tasks_total: n,
        tasks_accurate,
        accuracy_pct: if n == 0 {
            0.0
        } else {
            round2(tasks_accurate as f64 / denom * 100.0)
        },
        file_hits,
        location_hits,
        total_calls,
        mean_calls: round2(total_calls as f64 / denom),
        total_payload_bytes,
        mean_payload_bytes: round2(total_payload_bytes as f64 / denom),
        total_est_tokens,
        mean_est_tokens: round2(total_est_tokens as f64 / denom),
        wall_ms_total: round2(wall_ms_total),
        wall_ms_mean: round2(wall_ms_total / denom),
        wall_ms_p50: round2(percentile(&walls, 0.50)),
        wall_ms_p95: round2(percentile(&walls, 0.95)),
    }
}

fn count_h2h<'a>(iter: impl Iterator<Item = &'a str>) -> HeadToHeadCounts {
    let mut xerj_wins = 0;
    let mut grep_wins = 0;
    let mut ties = 0;
    for w in iter {
        match w {
            "xerj" => xerj_wins += 1,
            "grep" => grep_wins += 1,
            _ => ties += 1,
        }
    }
    HeadToHeadCounts {
        xerj_wins,
        grep_wins,
        ties,
    }
}

pub fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Render a concise, honest Markdown summary (`SUMMARY.md`).
pub fn render_summary_md(r: &BenchReport) -> String {
    let mut md = String::new();
    md.push_str("# AgentQuery-Bench Summary\n\n");
    md.push_str(&format!(
        "- **Binary:** `{}`\n\
         - **Repo:** `{}`\n\
         - **Prefix:** `{}` (autoindexed: {}, index wall: {:.2} ms)\n\
         - **Task source:** `{}` ({} tasks, k={})\n\
         - **Token estimator:** `{}`\n\
         - **Baseline tool:** `{}`\n\
         - **Generated (UTC):** `{}`\n\n",
        r.xerj_version,
        r.repo,
        r.prefix,
        r.autoindexed,
        r.index_wall_ms,
        r.task_source,
        r.xerj.tasks_total,
        r.k,
        r.token_estimator,
        r.grep_tool,
        r.generated_at_utc
    ));

    md.push_str("## Arm comparison\n\n");
    md.push_str("| Metric | Arm A (XERJ) | Arm B (grep/rg) | Delta / Notes |\n");
    md.push_str("|---|---:|---:|---|\n");
    md.push_str(&format!(
        "| Hit accuracy | {}/{} ({:.1}%) | {}/{} ({:.1}%) | XERJ {}W / {}T / {}L |\n",
        r.xerj.tasks_accurate,
        r.xerj.tasks_total,
        r.xerj.accuracy_pct,
        r.grep.tasks_accurate,
        r.grep.tasks_total,
        r.grep.accuracy_pct,
        r.accuracy_head_to_head.xerj_wins,
        r.accuracy_head_to_head.ties,
        r.accuracy_head_to_head.grep_wins
    ));
    if let Some(c) = &r.reference_coverage {
        md.push_str(&format!(
            "| Full reference coverage | {}/{} ({:.2}%) | {}/{} ({:.2}%) | All expected files found |\n",
            c.xerj.fully_covered, c.tasks, c.xerj.full_coverage_pct,
            c.grep.fully_covered, c.tasks, c.grep.full_coverage_pct
        ));
        md.push_str(&format!(
            "| Mean reference file recall | {:.2}% | {:.2}% | Equal weight per labelled reference task |\n",
            c.xerj.mean_file_recall_pct, c.grep.mean_file_recall_pct
        ));
    }
    md.push_str(&format!(
        "| Payload bytes (total) | {} | {} | mean {:.1} vs {:.1} |\n",
        r.xerj.total_payload_bytes,
        r.grep.total_payload_bytes,
        r.xerj.mean_payload_bytes,
        r.grep.mean_payload_bytes
    ));
    md.push_str(&format!(
        "| Estimated tokens (`bytes / 4`) | {} | {} | {:+.1}% saved (XERJ {}W / {}T / {}L) |\n",
        r.xerj.total_est_tokens,
        r.grep.total_est_tokens,
        r.token_savings_pct,
        r.token_head_to_head.xerj_wins,
        r.token_head_to_head.ties,
        r.token_head_to_head.grep_wins
    ));
    md.push_str(&format!(
        "| Command calls / turns | {} (mean {:.2}) | {} (mean {:.2}) | — |\n",
        r.xerj.total_calls, r.xerj.mean_calls, r.grep.total_calls, r.grep.mean_calls
    ));
    md.push_str(&format!(
        "| Wall latency p50 / p95 (ms) | {:.2} / {:.2} | {:.2} / {:.2} | XERJ {}W / {}T / {}L |\n\n",
        r.xerj.wall_ms_p50,
        r.xerj.wall_ms_p95,
        r.grep.wall_ms_p50,
        r.grep.wall_ms_p95,
        r.latency_head_to_head.xerj_wins,
        r.latency_head_to_head.ties,
        r.latency_head_to_head.grep_wins
    ));

    if !r.by_kind.is_empty() {
        md.push_str("## Breakdown by task kind\n\n");
        md.push_str(
            "| Kind | Tasks | XERJ acc | grep/rg acc | XERJ tokens | grep/rg tokens | XERJ p50 ms | grep/rg p50 ms |\n",
        );
        md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|\n");
        for row in &r.by_kind {
            md.push_str(&format!(
                "| `{}` | {} | {}/{} | {}/{} | {} | {} | {:.2} | {:.2} |\n",
                row.kind.as_str(),
                row.tasks,
                row.xerj_accurate,
                row.tasks,
                row.grep_accurate,
                row.tasks,
                row.xerj_tokens,
                row.grep_tokens,
                row.xerj_wall_ms_p50,
                row.grep_wall_ms_p50
            ));
        }
        md.push('\n');
    }

    md.push_str("## Per-task results (losses preserved)\n\n");
    md.push_str(
        "| Task | Kind | XERJ acc | grep acc | XERJ tok | grep tok | XERJ ms | grep ms | Calls (X/G) | Winner (acc / tok / ms) |\n",
    );
    md.push_str("|---|---|:-:|:-:|---:|---:|---:|---:|:-:|---|\n");
    for t in &r.tasks {
        let xa = if t.xerj.hit_accurate { "PASS" } else { "MISS" };
        let ga = if t.grep.hit_accurate { "PASS" } else { "MISS" };
        md.push_str(&format!(
            "| `{}` | `{}` | {} | {} | {} | {} | {:.2} | {:.2} | {}/{} | {} / {} / {} |\n",
            t.task.id,
            t.task.kind.as_str(),
            xa,
            ga,
            t.xerj.est_tokens,
            t.grep.est_tokens,
            t.xerj.wall_ms,
            t.grep.wall_ms,
            t.xerj.calls,
            t.grep.calls,
            t.accuracy_winner,
            t.token_winner,
            t.latency_winner
        ));
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn parse_args_accepts_full_flag_set() {
        let parsed = parse_args(&s(&[
            "agent",
            "/tmp/my-repo",
            "--tasks",
            "tasks.json",
            "--out",
            "/tmp/out",
            "--url",
            "http://127.0.0.1:9200",
            "--prefix",
            "mybench",
            "--k",
            "8",
            "--max-tasks",
            "12",
            "--json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.repo, PathBuf::from("/tmp/my-repo"));
        assert_eq!(parsed.tasks, Some(PathBuf::from("tasks.json")));
        assert_eq!(parsed.out, PathBuf::from("/tmp/out"));
        assert_eq!(parsed.url, "http://127.0.0.1:9200");
        assert_eq!(parsed.prefix.as_deref(), Some("mybench"));
        assert_eq!(parsed.k, 8);
        assert_eq!(parsed.max_tasks, 12);
        assert!(parsed.as_json);
    }

    #[test]
    fn parse_args_rejects_missing_repo_or_unknown_subcommand() {
        assert!(parse_args(&s(&[])).is_err());
        assert!(parse_args(&s(&["other", "."])).is_err());
        assert!(parse_args(&s(&["agent"])).is_err());
        assert!(parse_args(&s(&["agent", ".", "--bogus"])).is_err());
        assert!(parse_args(&s(&["--help"])).unwrap().is_none());
        assert!(parse_args(&s(&["agent", "--help"])).unwrap().is_none());
    }

    #[test]
    fn parse_tasks_supports_json_jsonl_and_toml() {
        let json_arr = r#"[{"id":"t1","kind":"definition","query":"AlphaStruct","expected_files":["src/lib.rs"],"expected_locations":["src/lib.rs:10"]}]"#;
        let t = parse_tasks_str(json_arr, Some("json")).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].kind, TaskKind::Definition);

        let json_env = r#"{"tasks":[{"id":"t2","kind":"negative","query":"MissingSym"}]}"#;
        let t = parse_tasks_str(json_env, Some("json")).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].kind, TaskKind::Negative);

        let jsonl = "{\"id\":\"t3\",\"kind\":\"search\",\"query\":\"rotate wal\"}\n{\"id\":\"t4\",\"kind\":\"reference\",\"query\":\"WalSegment\"}\n";
        let t = parse_tasks_str(jsonl, Some("jsonl")).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].kind, TaskKind::Reference);

        let toml_src = r#"
[[tasks]]
id = "t5"
kind = "definition"
query = "BetaConfig"
expected_files = ["src/config.rs"]
expected_locations = ["src/config.rs:42"]
"#;
        let t = parse_tasks_str(toml_src, Some("toml")).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].id, "t5");
    }

    #[test]
    fn generate_repo_tasks_is_deterministic_and_covers_all_kinds() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/storage_engine.rs"),
            r#"
pub struct StorageSegmentWriter {
    pub max_bytes: usize,
}

impl StorageSegmentWriter {
    pub fn flush_wal_segment_header(&mut self) -> Result<(), &'static str> {
        if self.max_bytes == 0 {
            return Err("segment header checksum verification failed");
        }
        Ok(())
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/query_planner.rs"),
            r#"
use crate::storage_engine::StorageSegmentWriter;

pub struct QueryExecutionPlanner {
    pub writer: StorageSegmentWriter,
}

pub fn compile_filter_predicate(limit: usize) -> Result<usize, &'static str> {
    if limit == 0 {
        return Err("query predicate limit must be positive");
    }
    Ok(limit)
}
"#,
        )
        .unwrap();

        let tasks_a = generate_repo_tasks(dir.path(), 10).unwrap();
        let tasks_b = generate_repo_tasks(dir.path(), 10).unwrap();
        assert_eq!(tasks_a, tasks_b, "task generation must be deterministic");

        let kinds: BTreeSet<TaskKind> = tasks_a.iter().map(|t| t.kind).collect();
        assert!(
            kinds.contains(&TaskKind::Definition),
            "missing definition task: {tasks_a:?}"
        );
        assert!(
            kinds.contains(&TaskKind::Reference),
            "missing reference task: {tasks_a:?}"
        );
        assert!(
            kinds.contains(&TaskKind::Search),
            "missing search task: {tasks_a:?}"
        );
        assert!(
            kinds.contains(&TaskKind::Negative),
            "missing negative task: {tasks_a:?}"
        );
    }

    #[test]
    fn evaluate_accuracy_scores_positive_negative_and_line_tolerance() {
        let def_task = BenchTask {
            id: "d1".into(),
            kind: TaskKind::Definition,
            query: "MyStruct".into(),
            grep_pattern: None,
            expected_files: vec!["src/lib.rs".into()],
            expected_locations: vec!["src/lib.rs:20".into()],
            description: None,
        };
        let ok = evaluate_accuracy(&def_task, &s(&["src/lib.rs"]), &s(&["src/lib.rs:22"]));
        assert!(ok.hit_accurate);
        assert!(ok.location_hit);

        let wrong_line = evaluate_accuracy(&def_task, &s(&["src/lib.rs"]), &s(&["src/lib.rs:95"]));
        assert!(wrong_line.file_hit);
        assert!(!wrong_line.location_hit);
        assert!(!wrong_line.hit_accurate);

        let neg_task = BenchTask {
            id: "n1".into(),
            kind: TaskKind::Negative,
            query: "AbsentSym".into(),
            grep_pattern: None,
            expected_files: vec![],
            expected_locations: vec![],
            description: None,
        };
        assert!(evaluate_accuracy(&neg_task, &[], &[]).hit_accurate);
        assert!(
            !evaluate_accuracy(&neg_task, &s(&["src/lib.rs"]), &s(&["src/lib.rs:1"])).hit_accurate
        );
    }

    #[test]
    fn run_grep_task_finds_real_matches_and_preserves_counts() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/alpha.rs"),
            "pub struct AlphaRecord {\n    pub id: u64,\n}\n",
        )
        .unwrap();

        let tool = detect_grep_tool();
        let task = BenchTask {
            id: "g1".into(),
            kind: TaskKind::Definition,
            query: "AlphaRecord".into(),
            grep_pattern: Some("AlphaRecord".into()),
            expected_files: vec!["src/alpha.rs".into()],
            expected_locations: vec!["src/alpha.rs:1".into()],
            description: None,
        };
        let res = run_grep_task(dir.path(), tool, &task);
        assert!(res.error.is_none(), "{:?}", res.error);
        assert!(res.hit_accurate, "{res:?}");
        assert!(res.location_hit);
        assert_eq!(res.calls, 1);
        assert!(res.payload_bytes > 0);
        assert_eq!(res.est_tokens, res.payload_bytes / 4);
    }

    fn reference_case(id: &str, expected: &[&str], found: &[&str]) -> TaskComparison {
        let task = BenchTask {
            id: id.into(),
            kind: TaskKind::Reference,
            query: "MyStruct".into(),
            grep_pattern: None,
            expected_files: s(expected),
            expected_locations: vec![],
            description: None,
        };
        let arm = |name: &str, files: &[&str]| {
            let matched_files = s(files);
            let score = evaluate_accuracy(&task, &matched_files, &[]);
            ArmTaskResult {
                arm: name.into(),
                tool: name.into(),
                calls: 1,
                payload_bytes: 40,
                est_tokens: 10,
                wall_ms: 1.0,
                hit_count: matched_files.len(),
                matched_files,
                matched_locations: vec![],
                file_hit: score.file_hit,
                location_hit: score.location_hit,
                expected_file_recall: score.expected_file_recall,
                hit_accurate: score.hit_accurate,
                error: None,
            }
        };
        let xerj = arm("xerj", found);
        let grep = arm("grep", expected);
        TaskComparison {
            accuracy_winner: compare_bool(xerj.hit_accurate, grep.hit_accurate),
            token_winner: "tie".into(),
            latency_winner: "tie".into(),
            task,
            xerj,
            grep,
        }
    }

    #[test]
    fn partial_reference_hits_keep_accuracy_but_reduce_coverage_and_mean_recall() {
        let partial = reference_case(
            "partial",
            &["src/a.rs", "b.rs"],
            &[r".\src\a.rs", "other.rs"],
        );
        let files = ["c.rs", "d.rs", "e.rs"];
        let full = reference_case("full", &files, &files);
        assert!(partial.xerj.hit_accurate);
        assert_eq!(partial.xerj.expected_file_recall, 0.5);
        let report = build_report(
            Path::new("."),
            "test",
            false,
            0.0,
            "test".into(),
            5,
            "grep",
            vec![partial, full],
        );
        assert_eq!(report.xerj.tasks_accurate, 2);
        assert_eq!(report.accuracy_head_to_head.ties, 2);
        let json = serde_json::to_value(&report).unwrap();
        // Each task has equal weight: (1/2 + 3/3) / 2 = 75%, not 4/5.
        assert_eq!(
            json["reference_coverage"],
            json!({
                "tasks": 2,
                "xerj": {"fully_covered": 1, "full_coverage_pct": 50.0, "mean_file_recall_pct": 75.0},
                "grep": {"fully_covered": 2, "full_coverage_pct": 100.0, "mean_file_recall_pct": 100.0}
            })
        );
        let md = render_summary_md(&report);
        assert!(md.contains("| Full reference coverage | 1/2 (50.00%) | 2/2 (100.00%) |"));
        assert!(md.contains("| Mean reference file recall | 75.00% | 100.00% |"));
    }

    #[test]
    fn reference_coverage_counts_misses_and_errors_but_skips_unlabelled_tasks() {
        let mut failed = reference_case("failed", &["a.rs"], &[]);
        failed.xerj.error = Some("request failed".into());
        // Even if a failed request retained some output, it earns no credit.
        failed.xerj.matched_files.push("a.rs".into());
        let missed = reference_case("miss", &["b.rs"], &["other.rs"]);
        let unlabelled = reference_case("unlabelled", &[], &["c.rs"]);
        let report = build_report(
            Path::new("."),
            "test",
            false,
            0.0,
            "test".into(),
            5,
            "grep",
            vec![failed, missed, unlabelled],
        );
        let json = serde_json::to_value(&report).unwrap();
        let coverage = &json["reference_coverage"];
        assert_eq!(coverage["tasks"], 2);
        assert_eq!(coverage["xerj"]["fully_covered"], 0);
        assert_eq!(coverage["xerj"]["mean_file_recall_pct"], 0.0);
        assert_eq!(coverage["grep"]["fully_covered"], 2);
    }

    #[test]
    fn report_preserves_losses_honestly() {
        let task = BenchTask {
            id: "loss-case".into(),
            kind: TaskKind::Search,
            query: "exact literal".into(),
            grep_pattern: None,
            expected_files: vec!["src/a.rs".into()],
            expected_locations: vec!["src/a.rs:5".into()],
            description: None,
        };
        let xerj = ArmTaskResult {
            arm: "xerj".into(),
            tool: "xerj search".into(),
            calls: 1,
            payload_bytes: 400,
            est_tokens: 100,
            wall_ms: 12.0,
            hit_count: 1,
            matched_files: vec!["src/other.rs".into()],
            matched_locations: vec!["src/other.rs:1".into()],
            file_hit: false,
            location_hit: false,
            expected_file_recall: 0.0,
            hit_accurate: false,
            error: None,
        };
        let grep = ArmTaskResult {
            arm: "grep".into(),
            tool: "grep".into(),
            calls: 1,
            payload_bytes: 120,
            est_tokens: 30,
            wall_ms: 4.0,
            hit_count: 1,
            matched_files: vec!["src/a.rs".into()],
            matched_locations: vec!["src/a.rs:5".into()],
            file_hit: true,
            location_hit: true,
            expected_file_recall: 1.0,
            hit_accurate: true,
            error: None,
        };
        let report = build_report(
            Path::new("/tmp/repo"),
            "bench-test",
            false,
            0.0,
            "test".into(),
            5,
            "grep",
            vec![TaskComparison {
                task,
                xerj,
                grep,
                token_winner: "grep".into(),
                accuracy_winner: "grep".into(),
                latency_winner: "grep".into(),
            }],
        );
        assert_eq!(report.accuracy_head_to_head.grep_wins, 1);
        assert_eq!(report.token_head_to_head.grep_wins, 1);
        assert!(report.token_savings_pct < 0.0);
        let legacy = serde_json::to_value(&report).unwrap();
        assert!(legacy.get("reference_coverage").is_none());
        let report: BenchReport = serde_json::from_value(legacy).unwrap();
        let md = render_summary_md(&report);
        assert!(!md.contains("Full reference coverage"));
        assert!(md.contains("loss-case"));
        assert!(md.contains("MISS"));
    }
}
