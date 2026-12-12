//! `xerj pack "<question>"` — write one AI-ready context file with only the
//! code that answers a question (#3861).
//!
//! People working in web chat UIs (ChatGPT, Claude, Gemini) or with agents
//! that cannot run an MCP server often paste a whole repository with tools
//! like Repomix. That spends tens of thousands of tokens on files unrelated to
//! the question. `xerj pack` runs the same ranked retrieval as `xerj search`,
//! collects the matching snippets and their file tree, trims the bundle to
//! `--max-tokens` (at 4 characters per token, the same scale `xerj ask
//! --max-tokens` uses), and writes either Markdown (`--format md`) or a
//! Repomix-shaped XML bundle (`--format xml`), printing the final token count.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::esclient::Es;
use crate::search::{
    cjk_bigram_indices, collapse_file_bodies_into_symbols, corpus_snapshot, empty_lookup_report,
    hit_display_text, hit_location, hit_locations, hit_path, mapped_property_names,
    numeric_property_names, passage_line, prefix_rewrite_note, query_failure_message,
    rank_plain_search_hits, resolve_prefix, search_fetch_size, suggests_def, DEFAULT_SEARCH_PREFIX,
};
use crate::staleness;

/// Default token budget when `--max-tokens` is not given (~32 KB of context).
pub const DEFAULT_MAX_TOKENS: usize = 8_000;

/// Number of ranked hits requested before deduplication and token-budget
/// trimming.
const PACK_FETCH_PAGE: usize = 60;

const USAGE: &str = "\
xerj pack — write one AI-ready context file with only the code that answers a question

USAGE:
    xerj pack [OPTIONS] \"<question>\"

OPTIONS:
    --url <U>          node endpoint (default $XERJ_URL or http://localhost:9200)
    --prefix <P>       one index prefix to search (default \"ax\" — what `xerj autoindex` writes);
                       no comma lists
    --api-key <K>      Authorization (or $XERJ_API_KEY; --insecure nodes need none)
    --max-tokens <N>   token budget for the output bundle (default 8000, ~4 chars/token)
    --format <md|xml>  output layout: md (Markdown, default) or xml (Repomix-style XML)
    -o, --output <F>   write the bundle to <F> instead of stdout

EXAMPLE:
    xerj --insecure -d ./.xerj-data &
    xerj autoindex .
    xerj pack \"how does WAL segment rotation work\" -o context.md
    xerj pack \"how does WAL segment rotation work\" --format xml --max-tokens 4000 -o context.xml

EXIT CODES:
    0 bundle written (and token count printed)
    1 nothing matched, no index under --prefix, or the query failed
    2 usage error, or no node answered
";

/// Output format for `xerj pack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackFormat {
    Markdown,
    Xml,
}

impl PackFormat {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "md" | "markdown" => Ok(Self::Markdown),
            "xml" => Ok(Self::Xml),
            _ => Err(format!("--format must be 'md' or 'xml', got '{raw}'")),
        }
    }
}

/// One matched code or document snippet included in a context pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSnippet {
    /// Display path for the file (relative to the indexed root, or prefixed
    /// with the folder when hits span multiple indexed folders).
    pub path: String,
    /// Optional 1-based inclusive `(start_line, end_line)` range.
    pub lines: Option<(u64, u64)>,
    /// Optional language tag for Markdown fenced blocks.
    pub language: String,
    /// Snippet text (without trailing newline).
    pub text: String,
}

impl PackSnippet {
    /// Header label: `path:start-end`, `path:line`, or `path`.
    pub fn citation(&self) -> String {
        match self.lines {
            Some((start, end)) if start == end => format!("{}:{start}", self.path),
            Some((start, end)) => format!("{}:{start}-{end}", self.path),
            None => self.path.clone(),
        }
    }

    /// Line range attribute for XML (`"start-end"` or `"line"`).
    pub fn line_range_str(&self) -> Option<String> {
        self.lines.map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
    }
}

/// Metadata and selected snippets for a rendered pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackBundle {
    pub question: String,
    pub index_pattern: String,
    pub date: String,
    pub max_tokens: usize,
    pub truncated: bool,
    pub snippets: Vec<PackSnippet>,
}

/// Estimate token count using the standard 4-characters-per-token rule.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

#[derive(Default)]
struct TreeNode {
    children: BTreeMap<String, TreeNode>,
}

impl TreeNode {
    fn insert(&mut self, parts: &[&str]) {
        let Some((first, rest)) = parts.split_first() else {
            return;
        };
        let child = self.children.entry((*first).to_string()).or_default();
        if !rest.is_empty() {
            child.insert(rest);
        }
    }

    fn render_into(&self, depth: usize, out: &mut String) {
        let indent = "  ".repeat(depth);
        for (name, child) in &self.children {
            if child.children.is_empty() {
                out.push_str(&format!("{indent}{name}\n"));
            } else {
                out.push_str(&format!("{indent}{name}/\n"));
                child.render_into(depth + 1, out);
            }
        }
    }
}

/// Render a deterministic indented directory tree from the matched file paths.
pub fn render_file_tree<'a>(paths: impl IntoIterator<Item = &'a str>) -> String {
    let mut root = TreeNode::default();
    for raw in paths {
        let normalized = raw.trim().replace('\\', "/");
        let parts: Vec<&str> = normalized
            .split('/')
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect();
        if !parts.is_empty() {
            root.insert(&parts);
        }
    }
    let mut out = String::new();
    root.render_into(0, &mut out);
    out.trim_end().to_string()
}

/// Distinct file count across `snippets`.
pub fn distinct_file_count(snippets: &[PackSnippet]) -> usize {
    let set: BTreeSet<&str> = snippets.iter().map(|s| s.path.as_str()).collect();
    set.len()
}

/// Render `bundle` in the requested format (`md` or `xml`).
pub fn render_pack(bundle: &PackBundle, format: PackFormat) -> String {
    match format {
        PackFormat::Markdown => render_pack_markdown(bundle),
        PackFormat::Xml => render_pack_xml(bundle),
    }
}

fn fence_for(text: &str) -> String {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

fn render_pack_markdown(bundle: &PackBundle) -> String {
    let tree_paths: Vec<&str> = bundle.snippets.iter().map(|s| s.path.as_str()).collect();
    let tree = render_file_tree(tree_paths);
    let mut body = String::new();
    body.push_str("# Context Pack — made with xerj\n\n");
    body.push_str(&format!("- Question: {}\n", bundle.question));
    body.push_str(&format!("- Index: {}\n", bundle.index_pattern));
    body.push_str(&format!("- Date: {}\n\n", bundle.date));
    body.push_str("## File Tree\n\n```text\n");
    if !tree.is_empty() {
        body.push_str(&tree);
        body.push('\n');
    }
    body.push_str("```\n\n## Matched Code\n");
    for snippet in &bundle.snippets {
        let fence = fence_for(&snippet.text);
        body.push_str(&format!("\n### {}\n", snippet.citation()));
        body.push_str(&format!("{fence}{}\n", snippet.language));
        body.push_str(&snippet.text);
        if !snippet.text.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&format!("{fence}\n"));
    }
    body
}

fn xml_escape_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_escape_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_pack_xml(bundle: &PackBundle) -> String {
    let tree_paths: Vec<&str> = bundle.snippets.iter().map(|s| s.path.as_str()).collect();
    let tree = render_file_tree(tree_paths);
    let mut out = String::new();
    out.push_str("<file_summary>\n");
    out.push_str("made with xerj (xerj pack)\n");
    out.push_str(&format!(
        "question: {}\n",
        xml_escape_text(&bundle.question)
    ));
    out.push_str(&format!(
        "index: {}\n",
        xml_escape_text(&bundle.index_pattern)
    ));
    out.push_str(&format!("date: {}\n", xml_escape_text(&bundle.date)));
    out.push_str("</file_summary>\n\n");
    out.push_str("<directory_structure>\n");
    if !tree.is_empty() {
        out.push_str(&xml_escape_text(&tree));
        out.push('\n');
    }
    out.push_str("</directory_structure>\n\n");
    out.push_str("<files>\n");
    for snippet in &bundle.snippets {
        let path_attr = xml_escape_attr(&snippet.path);
        match snippet.line_range_str() {
            Some(lines) => {
                out.push_str(&format!(
                    "<file path=\"{path_attr}\" lines=\"{}\">\n",
                    xml_escape_attr(&lines)
                ));
            }
            None => {
                out.push_str(&format!("<file path=\"{path_attr}\">\n"));
            }
        }
        out.push_str(&xml_escape_text(&snippet.text));
        if !snippet.text.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("</file>\n");
    }
    out.push_str("</files>\n");
    out
}

/// Trim `bundle.snippets` so the rendered output in `format` fits within
/// `bundle.max_tokens` (at 4 characters per token).
///
/// Follows the same two-step contract as `xerj_hub::ask::cap_tokens`:
/// 1. Drop trailing snippets while more than one snippet remains and the
///    rendered output exceeds the character budget.
/// 2. If the single top snippet still exceeds the budget, shorten its text and
///    update its `end_line` to match the surviving lines.
pub fn fit_to_token_budget(bundle: &mut PackBundle, format: PackFormat) {
    let char_budget = bundle.max_tokens.saturating_mul(4);
    let rendered_chars = |b: &PackBundle| render_pack(b, format).chars().count();

    while rendered_chars(bundle) > char_budget && bundle.snippets.len() > 1 {
        bundle.snippets.pop();
        bundle.truncated = true;
    }

    let over = rendered_chars(bundle).saturating_sub(char_budget);
    if over > 0 {
        if let Some(first) = bundle.snippets.first_mut() {
            let cur_len = first.text.chars().count();
            let keep = cur_len.saturating_sub(over + 1);
            let mut shortened: String = first.text.chars().take(keep).collect();
            shortened.push('…');
            if let Some((start, _)) = first.lines {
                let kept_lines = shortened.lines().count().max(1) as u64;
                first.lines = Some((start, start + kept_lines - 1));
            }
            first.text = shortened;
            bundle.truncated = true;
        }
    }
}

fn infer_language(hit: &Value, path: &str) -> String {
    if let Some(lang) = hit
        .pointer("/_source/language")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return lang.to_ascii_lowercase();
    }
    let ext = path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "js",
        "ts" | "mts" | "cts" => "ts",
        "tsx" => "tsx",
        "jsx" => "jsx",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "rb" => "ruby",
        "php" => "php",
        "cs" => "csharp",
        "swift" => "swift",
        "sh" | "bash" | "zsh" => "sh",
        "toml" => "toml",
        "json" | "jsonl" => "json",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "sql" => "sql",
        "html" | "htm" => "html",
        "css" => "css",
        "xml" => "xml",
        _ => "",
    }
    .to_string()
}

fn snippet_start_line(hit: &Value) -> Option<u64> {
    let src = hit.get("_source").unwrap_or(&Value::Null);
    let base_start = src
        .get("start_line")
        .or_else(|| src.get("line"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);

    if let Some(first) = hit.pointer("/fields/_passage/0").and_then(Value::as_object) {
        let field = first.get("field").and_then(Value::as_str);
        let synthetic = matches!(field, Some("defs" | "defs_expanded" | "title" | "name"));
        if !synthetic {
            if let Some(ord) = first.get("ordinal").and_then(Value::as_u64) {
                if let Some(base) = base_start {
                    return Some(base + ord);
                }
                return Some(ord + 1);
            }
        }
    }
    base_start.or_else(|| passage_line(hit))
}

fn ranges_overlap(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

/// Convert ranked ES search hits into deduplicated [`PackSnippet`]s.
///
/// Overlapping line ranges (such as a symbol record followed by the same
/// file's body passage covering the same lines) and identical text blocks on
/// the same path are collapsed so the context bundle does not repeat code.
pub fn extract_snippets(hits: &[Value], roots: &BTreeMap<String, String>) -> Vec<PackSnippet> {
    let locations = hit_locations(hits, roots);
    let mut out: Vec<PackSnippet> = Vec::new();

    for (hit, loc) in hits.iter().zip(locations) {
        let Some(raw_text) = hit_display_text(hit) else {
            continue;
        };
        let text = raw_text.trim_end_matches(['\r', '\n']).to_string();
        if text.trim().is_empty() {
            continue;
        }
        let bare = hit_location(hit);
        let raw_path = hit_path(hit);
        let path = if raw_path.is_empty() {
            bare
        } else {
            match loc.strip_suffix(bare.as_str()) {
                Some(folder) => format!("{folder}{raw_path}"),
                None => raw_path,
            }
        };
        if path.is_empty() {
            continue;
        }
        let lines = snippet_start_line(hit).map(|start| {
            let count = text.lines().count().max(1) as u64;
            (start, start + count - 1)
        });

        let duplicate = out.iter().any(|existing| {
            if existing.path != path {
                return false;
            }
            if existing.text.trim() == text.trim() {
                return true;
            }
            match (existing.lines, lines) {
                (Some(r1), Some(r2)) => ranges_overlap(r1, r2),
                _ => false,
            }
        });
        if duplicate {
            continue;
        }

        let language = infer_language(hit, &path);
        out.push(PackSnippet {
            path,
            lines,
            language,
            text,
        });
    }
    out
}

/// Summary line printed after packing.
pub fn summary_line(
    tokens: usize,
    max_tokens: usize,
    snippets: usize,
    files: usize,
    output: Option<&std::path::Path>,
) -> String {
    match output {
        Some(path) => format!(
            "xerj pack: wrote {tokens} tokens ({snippets} snippet(s) across {files} file(s), budget {max_tokens}) to {}",
            path.display()
        ),
        None => format!(
            "xerj pack: {tokens} tokens ({snippets} snippet(s) across {files} file(s), budget {max_tokens})"
        ),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedPack {
    pub url: String,
    pub api_key: Option<String>,
    pub prefix: String,
    pub max_tokens: usize,
    pub format: PackFormat,
    pub output: Option<PathBuf>,
    pub question: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PackCli {
    Help,
    Refuse,
    Run(ParsedPack),
}

pub(crate) fn unknown_flag_refusal(flag: &str) -> String {
    let name = flag.split_once('=').map_or(flag, |(name, _)| name);
    let hint = match name {
        "--index" | "--indices" | "-i" => {
            " Use --prefix <P> to choose the indices: it searches <P>-* (default \"ax\")."
        }
        "--tokens" | "--budget" | "--token-budget" => {
            " Use --max-tokens <N> for the token budget (default 8000)."
        }
        "--out" | "--file" | "-f" => {
            " Use -o <FILE> (or --output <FILE>) to write the bundle to a file."
        }
        _ => "",
    };
    format!("xerj pack: unknown flag '{name}'.{hint} Run `xerj pack --help` for every option.")
}

fn parse_positive_usize(flag: &str, next: Option<String>) -> Result<usize, String> {
    match next {
        Some(v) => match v.parse::<usize>() {
            Ok(n) if n >= 1 => Ok(n),
            _ => Err(format!("{flag} must be a positive whole number, got '{v}'")),
        },
        None => Err(format!("{flag} needs a number")),
    }
}

fn parse_string_arg(flag: &str, next: Option<String>) -> Result<String, String> {
    match next {
        Some(v) if !v.is_empty() && !v.starts_with("--") => Ok(v),
        Some(v) => Err(format!("{flag} needs a value, got '{v}'")),
        None => Err(format!("{flag} needs a value")),
    }
}

pub(crate) fn parse_pack_cli(
    args: impl Iterator<Item = String>,
    mut url: String,
    mut api_key: Option<String>,
) -> Result<PackCli, String> {
    let mut prefix = DEFAULT_SEARCH_PREFIX.to_string();
    let mut max_tokens = DEFAULT_MAX_TOKENS;
    let mut format = PackFormat::Markdown;
    let mut output: Option<PathBuf> = None;
    let mut question: Option<String> = None;

    let mut it = args;
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(PackCli::Help),
            "--url" => url = parse_string_arg("--url", it.next())?,
            "--prefix" => prefix = parse_string_arg("--prefix", it.next())?,
            "--api-key" => api_key = Some(parse_string_arg("--api-key", it.next())?),
            "--max-tokens" => max_tokens = parse_positive_usize("--max-tokens", it.next())?,
            "--format" => {
                let raw = parse_string_arg("--format", it.next())?;
                format = PackFormat::parse(&raw)?;
            }
            "-o" | "--output" => {
                let raw = parse_string_arg(&a, it.next())?;
                output = Some(PathBuf::from(raw));
            }
            "--disable-feedback" => {}
            other if !other.starts_with('-') && question.is_none() => {
                question = Some(other.to_string());
            }
            other if other.starts_with('-') => {
                eprintln!("{}", unknown_flag_refusal(other));
                return Ok(PackCli::Refuse);
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }

    Ok(PackCli::Run(ParsedPack {
        url,
        api_key,
        prefix,
        max_tokens,
        format,
        output,
        question,
    }))
}

fn today_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Entry point for the `pack` subcommand. Returns a process exit code.
pub fn run_pack_cli() -> i32 {
    let url = std::env::var("XERJ_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let api_key = std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty());
    run_pack_with_args(
        xerj_common::argv::args_after_subcommand().into_iter(),
        url,
        api_key,
    )
}

pub(crate) fn run_pack_with_args<I>(args: I, url: String, api_key: Option<String>) -> i32
where
    I: Iterator<Item = String>,
{
    let parsed = match parse_pack_cli(args, url, api_key) {
        Ok(PackCli::Help) => {
            print!("{USAGE}");
            return 0;
        }
        Ok(PackCli::Refuse) => return 2,
        Ok(PackCli::Run(parsed)) => parsed,
        Err(e) => {
            eprintln!("xerj pack: {e}\n\n{USAGE}");
            return 2;
        }
    };

    let ParsedPack {
        mut url,
        mut api_key,
        prefix,
        max_tokens,
        format,
        output,
        question,
    } = parsed;

    let question = match question {
        Some(q) if !q.trim().is_empty() => q,
        _ => {
            eprintln!("xerj pack: a question is required.\n\n{USAGE}");
            return 2;
        }
    };

    let resolved = match resolve_prefix(&prefix) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("xerj pack: {e}\n\n{USAGE}");
            return 2;
        }
    };
    if let Some(note) = prefix_rewrite_note(&prefix, &resolved) {
        eprintln!("xerj pack: {note}");
    }
    let prefix = resolved.prefix;
    let pattern = resolved.pattern;

    if url.is_empty() {
        url = xerj_common::localnode::default_url();
    }
    xerj_common::localnode::ensure_for_cli("xerj pack", &url);
    if api_key.is_none() && xerj_common::localauth::url_is_loopback(&url) {
        if let Some(found) =
            xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&url)
        {
            eprintln!(
                "xerj pack: no --api-key/XERJ_API_KEY given; using the admin key at {} ({})",
                found.path.display(),
                found.provenance()
            );
            if let Some(warning) = found.foreign_warning("--api-key or XERJ_API_KEY") {
                eprintln!("xerj pack: warning: {warning}");
            }
            api_key = Some(found.key);
        }
    }

    let es = match Es::new(&url, api_key.clone()) {
        Ok(es) => es,
        Err(e) => {
            eprintln!("xerj pack: could not build client for {url}: {e}");
            return 2;
        }
    };

    if let Err(e) = es.ping() {
        if Es::ping_failure_is_auth(&e) {
            eprintln!("xerj pack: the node at {url} answered, but authentication failed.\n{e:#}");
            return 2;
        }
        eprintln!(
            "xerj pack: no XERJ node reachable at {url} ({e}).\n\n\
             Start one, then index a repo:\n  \
             xerj --insecure -d ./.xerj-data &\n  \
             xerj autoindex <folder>\n\n\
             (or point at an existing node with --url / $XERJ_URL)"
        );
        return 2;
    }

    let raw_mapping = es.get_json(&format!("/{pattern}/_mapping")).ok();
    let mapped = raw_mapping.as_ref().and_then(mapped_property_names);
    let numeric = mapped
        .as_ref()
        .and(raw_mapping.as_ref().map(numeric_property_names));
    let code_corpus = !xerj_common::code_query::code_symbol_fields_absent(mapped.as_ref());
    let code_text = raw_mapping
        .as_ref()
        .is_some_and(xerj_common::code_query::mapping_holds_code_text);

    let page = PACK_FETCH_PAGE;
    let mut body = xerj_common::code_query::search_query_body_for_code_mapping(
        &question,
        page,
        mapped.as_ref(),
        numeric.as_ref(),
        raw_mapping.as_ref(),
    );
    if !xerj_common::code_query::cjk_runs(&question).is_empty() && cjk_bigram_indices(&es, &pattern)
    {
        xerj_common::code_query::drop_cjk_run_phrases(&mut body, &question);
    }
    let is_question = code_corpus
        && code_text
        && xerj_common::code_query::question_content_terms(&question).is_some()
        && mapped.as_ref().is_some_and(|set| !set.is_empty());
    if code_corpus {
        body["size"] = json!(search_fetch_size(page));
    }

    let folders = {
        let (url, api_key, prefix) = (url.to_string(), api_key.clone(), prefix.to_string());
        xerj_common::thread_spawn::try_spawn_or_defer("xerj-pack-roots", move || {
            staleness::fetch_folder_roots(&url, api_key.as_deref(), &prefix)
        })
    };

    let mut resp = match es.search_without_savings(&pattern, &body) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}", query_failure_message("pack", &url, &pattern, e));
            return 1;
        }
    };

    let reranked = resp
        .pointer_mut("/hits/hits")
        .and_then(Value::as_array_mut)
        .is_some_and(|hits| rank_plain_search_hits(hits, code_corpus, page, &question));
    if reranked {
        xerj_common::code_rank::sync_max_score(&mut resp);
    }

    let symbols_mapped = mapped
        .as_ref()
        .is_some_and(|set| set.contains("impl") && set.contains("name"));
    if code_corpus && symbols_mapped && !is_question {
        if let Some(hits) = resp.pointer_mut("/hits/hits").and_then(Value::as_array_mut) {
            collapse_file_bodies_into_symbols(&es, &pattern, &body, hits, &question, page);
        }
    }
    xerj_common::xccode::passage::annotate_search_match_lines(&mut resp, &question);

    let hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let folders = folders.join().ok().flatten().unwrap_or_default();
    let snippets = extract_snippets(&hits, &folders);

    if snippets.is_empty() {
        let snap = corpus_snapshot(&es, &prefix);
        let (lines, exit) =
            empty_lookup_report("pack", &prefix, &question, suggests_def(&question), &snap);
        for line in lines {
            eprintln!("{line}");
        }
        return exit;
    }

    let mut bundle = PackBundle {
        question,
        index_pattern: pattern,
        date: today_utc(),
        max_tokens,
        truncated: false,
        snippets,
    };
    fit_to_token_budget(&mut bundle, format);

    let rendered = render_pack(&bundle, format);
    let tokens = estimate_tokens(&rendered);
    let files = distinct_file_count(&bundle.snippets);
    let summary = summary_line(
        tokens,
        max_tokens,
        bundle.snippets.len(),
        files,
        output.as_deref(),
    );

    if let Some(path) = &output {
        if let Err(e) = std::fs::write(path, &rendered) {
            eprintln!("xerj pack: could not write {}: {e}", path.display());
            return 2;
        }
        println!("{summary}");
    } else {
        print!("{rendered}");
        eprintln!("{summary}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn cli_parses_question_format_budget_and_output() {
        let parsed = parse_pack_cli(
            words(&[
                "how does WAL rotation work",
                "--prefix",
                "my-repo",
                "--max-tokens",
                "4000",
                "--format",
                "xml",
                "-o",
                "context.xml",
            ])
            .into_iter(),
            String::new(),
            None,
        )
        .unwrap();
        assert_eq!(
            parsed,
            PackCli::Run(ParsedPack {
                url: String::new(),
                api_key: None,
                prefix: "my-repo".to_string(),
                max_tokens: 4000,
                format: PackFormat::Xml,
                output: Some(PathBuf::from("context.xml")),
                question: Some("how does WAL rotation work".to_string()),
            })
        );
    }

    #[test]
    fn cli_rejects_bad_format_and_non_positive_max_tokens() {
        let err = parse_pack_cli(
            words(&["question", "--format", "yaml"]).into_iter(),
            String::new(),
            None,
        )
        .unwrap_err();
        assert!(err.contains("--format must be 'md' or 'xml'"), "{err}");

        let zero = parse_pack_cli(
            words(&["question", "--max-tokens", "0"]).into_iter(),
            String::new(),
            None,
        )
        .unwrap_err();
        assert!(
            zero.contains("--max-tokens must be a positive whole number"),
            "{zero}"
        );

        let unknown = parse_pack_cli(
            words(&["question", "--tokens", "500"]).into_iter(),
            String::new(),
            None,
        )
        .unwrap();
        assert_eq!(unknown, PackCli::Refuse);
        assert!(unknown_flag_refusal("--tokens").contains("--max-tokens <N>"));
    }

    #[test]
    fn file_tree_groups_nested_paths_in_sorted_order() {
        let tree = render_file_tree([
            "engine/src/wal/rotate.rs",
            "engine/src/wal/segment.rs",
            "README.md",
            "engine/src/lib.rs",
        ]);
        assert_eq!(
            tree,
            "\
README.md
engine/
  src/
    lib.rs
    wal/
      rotate.rs
      segment.rs"
        );
    }

    #[test]
    fn markdown_and_xml_render_header_tree_and_line_ranges() {
        let bundle = PackBundle {
            question: "how does WAL segment rotation work".to_string(),
            index_pattern: "ax-*".to_string(),
            date: "2026-12-10".to_string(),
            max_tokens: 8000,
            truncated: false,
            snippets: vec![
                PackSnippet {
                    path: "src/wal/rotate.rs".to_string(),
                    lines: Some((120, 122)),
                    language: "rust".to_string(),
                    text: "pub fn rotate_segment(seg: &mut Segment) {\n    seg.flush();\n}"
                        .to_string(),
                },
                PackSnippet {
                    path: "src/config.rs".to_string(),
                    lines: Some((45, 45)),
                    language: "rust".to_string(),
                    text: "pub const MAX_SEGMENT_BYTES: u64 = 64 << 20;".to_string(),
                },
            ],
        };

        let md = render_pack(&bundle, PackFormat::Markdown);
        assert!(md.contains("made with xerj"), "{md}");
        assert!(
            md.contains("- Question: how does WAL segment rotation work"),
            "{md}"
        );
        assert!(md.contains("- Index: ax-*"), "{md}");
        assert!(md.contains("- Date: 2026-12-10"), "{md}");
        assert!(
            md.contains("src/\n  config.rs\n  wal/\n    rotate.rs"),
            "{md}"
        );
        assert!(
            md.contains("### src/wal/rotate.rs:120-122\n```rust\n"),
            "{md}"
        );
        assert!(md.contains("### src/config.rs:45\n```rust\n"), "{md}");

        let xml = render_pack(&bundle, PackFormat::Xml);
        assert!(
            xml.contains("<file_summary>\nmade with xerj (xerj pack)"),
            "{xml}"
        );
        assert!(xml.contains("<directory_structure>\nsrc/\n  config.rs\n  wal/\n    rotate.rs\n</directory_structure>"), "{xml}");
        assert!(
            xml.contains("<file path=\"src/wal/rotate.rs\" lines=\"120-122\">\npub fn rotate_segment(seg: &amp;mut Segment)"),
            "{xml}"
        );
        assert!(
            xml.contains("<file path=\"src/config.rs\" lines=\"45\">"),
            "{xml}"
        );
    }

    #[test]
    fn token_budget_drops_trailing_snippets_and_updates_file_tree() {
        let make_bundle = |max_tokens| PackBundle {
            question: "wal rotation".to_string(),
            index_pattern: "ax-*".to_string(),
            date: "2026-12-10".to_string(),
            max_tokens,
            truncated: false,
            snippets: (0..4)
                .map(|i| PackSnippet {
                    path: format!("src/mod_{i}.rs"),
                    lines: Some((10, 19)),
                    language: "rust".to_string(),
                    text: (0..10)
                        .map(|l| format!("let line_{i}_{l} = \"{}\";", "x".repeat(20)))
                        .collect::<Vec<_>>()
                        .join("\n"),
                })
                .collect(),
        };

        let mut generous = make_bundle(10_000);
        fit_to_token_budget(&mut generous, PackFormat::Markdown);
        assert_eq!(generous.snippets.len(), 4);
        assert!(!generous.truncated);

        // Tight budget: drops trailing snippets and removes their paths from the file tree.
        let mut mid = make_bundle(220);
        fit_to_token_budget(&mut mid, PackFormat::Markdown);
        assert!(mid.snippets.len() < 4 && !mid.snippets.is_empty());
        assert!(mid.truncated);
        let rendered = render_pack(&mid, PackFormat::Markdown);
        assert!(
            estimate_tokens(&rendered) <= 220,
            "tokens={}",
            estimate_tokens(&rendered)
        );
        assert!(!rendered.contains("mod_3.rs"), "{rendered}");

        // Budget smaller than one full snippet: keeps the first snippet shortened.
        let mut tiny = make_bundle(80);
        fit_to_token_budget(&mut tiny, PackFormat::Markdown);
        assert_eq!(tiny.snippets.len(), 1);
        assert!(tiny.truncated);
        assert!(tiny.snippets[0].text.ends_with('…'));
        let tiny_rendered = render_pack(&tiny, PackFormat::Markdown);
        assert!(
            estimate_tokens(&tiny_rendered) <= 80,
            "tokens={}",
            estimate_tokens(&tiny_rendered)
        );
    }

    #[test]
    fn extract_snippets_computes_line_ranges_and_deduplicates_overlapping_hits() {
        let hits = vec![
            json!({
                "_index": "ax-code",
                "_id": "src/wal.rs#rotate",
                "_score": 20.0,
                "_source": {
                    "ax_path": "src/wal.rs",
                    "ax_locator": "code:100:rotate",
                    "language": "rust",
                    "line": 100,
                    "start_line": 100,
                    "code": "fn rotate() {\n    step_one();\n    step_two();\n}"
                },
                "fields": {
                    "_passage": [{
                        "field": "impl",
                        "ordinal": 0,
                        "text": "fn rotate() {\n    step_one();\n    step_two();\n}"
                    }]
                }
            }),
            // Overlapping file-body passage on the same file: should be deduplicated.
            json!({
                "_index": "ax-code",
                "_id": "src/wal.rs#code",
                "_score": 18.0,
                "_source": {
                    "ax_path": "src/wal.rs",
                    "ax_locator": "code",
                    "language": "rust",
                    "start_line": 1
                },
                "fields": {
                    "_passage": [{
                        "field": "body",
                        "ordinal": 99,
                        "text": "fn rotate() {\n    step_one();\n    step_two();\n}\n"
                    }]
                }
            }),
            // Non-overlapping second snippet in the same file: should be kept.
            json!({
                "_index": "ax-code",
                "_id": "src/wal.rs#flush",
                "_score": 15.0,
                "_source": {
                    "ax_path": "src/wal.rs",
                    "ax_locator": "code:220:flush",
                    "language": "rust",
                    "line": 220,
                    "start_line": 220
                },
                "fields": {
                    "_passage": [{
                        "field": "impl",
                        "ordinal": 0,
                        "text": "fn flush() {\n    sync_all();\n}"
                    }]
                }
            }),
        ];

        let snippets = extract_snippets(&hits, &BTreeMap::new());
        assert_eq!(snippets.len(), 2, "{snippets:?}");
        assert_eq!(snippets[0].path, "src/wal.rs");
        assert_eq!(snippets[0].lines, Some((100, 103)));
        assert_eq!(snippets[1].path, "src/wal.rs");
        assert_eq!(snippets[1].lines, Some((220, 222)));
    }

    #[test]
    fn end_to_end_pack_against_loopback_writes_markdown_and_xml_files() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let listener = crate::test_loopback::bind();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();

        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                let Ok((mut sock, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                sock.set_nonblocking(false).unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(i + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let head = String::from_utf8_lossy(&req[..header_end]).to_ascii_lowercase();
                let body_len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while req.len() < header_end + body_len {
                    let n = sock.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let line = head.lines().next().unwrap_or("").to_string();
                let (status, body) = if line.starts_with("get / ") {
                    ("200 OK", crate::test_loopback::XERJ_ROOT.to_string())
                } else if line.contains("/_mapping") {
                    (
                        "200 OK",
                        r#"{"ax-code":{"mappings":{"properties":{"ax_path":{"type":"keyword"},"body":{"type":"text"},"defs":{"type":"text"},"name":{"type":"keyword"},"code":{"type":"text"}}}}}"#.to_string(),
                    )
                } else if line.contains("/ax-*/_search") {
                    (
                        "200 OK",
                        r#"{"hits":{"total":{"value":1},"hits":[{"_index":"ax-code","_id":"src/wal.rs#rotate","_score":12.5,"_source":{"ax_path":"src/wal.rs","ax_locator":"code:40:rotate","language":"rust","line":40,"start_line":40,"code":"pub fn rotate() {\n    fsync();\n}"},"fields":{"_passage":[{"field":"body","ordinal":0,"text":"pub fn rotate() {\n    fsync();\n}"}]}}]}}"#.to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"hits":{"total":{"value":0},"hits":[]}}"#.to_string(),
                    )
                };
                let _ = write!(
                    sock,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("context.md");
        let xml_path = dir.path().join("context.xml");

        let rc_md = run_pack_with_args(
            words(&[
                "how does rotate work",
                "--url",
                &url,
                "--api-key",
                "test-key",
                "-o",
                md_path.to_str().unwrap(),
            ])
            .into_iter(),
            String::new(),
            None,
        );
        assert_eq!(rc_md, 0);
        let md_content = std::fs::read_to_string(&md_path).unwrap();
        assert!(md_content.contains("made with xerj"), "{md_content}");
        assert!(md_content.contains("### src/wal.rs:40-42"), "{md_content}");
        assert!(md_content.contains("pub fn rotate()"), "{md_content}");

        let rc_xml = run_pack_with_args(
            words(&[
                "how does rotate work",
                "--url",
                &url,
                "--api-key",
                "test-key",
                "--format",
                "xml",
                "-o",
                xml_path.to_str().unwrap(),
            ])
            .into_iter(),
            String::new(),
            None,
        );
        assert_eq!(rc_xml, 0);
        let xml_content = std::fs::read_to_string(&xml_path).unwrap();
        assert!(xml_content.contains("<file_summary>"), "{xml_content}");
        assert!(
            xml_content.contains("<file path=\"src/wal.rs\" lines=\"40-42\">"),
            "{xml_content}"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
    }
}
