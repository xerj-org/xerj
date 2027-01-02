//! `xerj prefetch`: the `xerj_search` answer for a prompt, sized for an
//! agent's first turn.
//!
//! It is what the Claude Code UserPromptSubmit hook runs before the first
//! turn (`xerj init --hooks`, packaging/npm/xerj).
//!
//! The page is the evidence page ([`crate::page`]): the blocks of the ranked
//! files that answer the prompt, numbered and read from disk, then the
//! definitions of the names they use. When it cannot be made (the files are
//! on another machine, the answer is records, `--index` names no indexed
//! folder), the whole prompt is sent as one plain-string `xerj_search`
//! (`call_tool_inner`, the tool path the MCP server runs) and its text answer
//! is printed under a label that says where it came from.
//!
//! Two budgets: bytes ([`PREFETCH_DEFAULT_BUDGET`]) and time (default 4000 ms,
//! the budget the hooks pass). Under the time budget optional stages are cut
//! rather than the whole answer ([`crate::budget`]): the semantic leg (the
//! page is then the keyword search's), the hints a prefetch never prints. A
//! search that still misses the budget, fails or finds nothing gets the rg
//! floor's literal page (lines read from the files on disk, `floor::reply`).
//! With neither it prints nothing and exits 0: a prefetch never blocks a
//! prompt. It never starts a node.
//!
//! Ported in rc.106 from the rc106-candidate3 `search_cli.rs` onto the
//! #3873 text answer: the compact-JSON rendering it printed there is not
//! the reply this release's `xerj_search` gives. `xerj search` keeps its
//! own output (#3881).

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{node_http_builder, resolve_auth, Ctx};

pub(crate) const PREFETCH_HELP: &str = "\
xerj prefetch — the xerj_search answer for a prompt, sized for an agent's first turn

USAGE:
    xerj prefetch [OPTIONS] \"<prompt or question>\"     (or the text on stdin with `-`)

Prints one page or nothing: the blocks of the best files that answer the
request, numbered and read from disk, the other functions of those files, and
the definitions of names the shown code uses (ranked passages from the index
when the files are not on this machine). It fails open:
with neither a ranked nor a literal page (an unreachable node, no match
anywhere) it prints nothing and exits 0. It never starts a node. Used by
the Claude Code UserPromptSubmit hook (`xerj init --hooks`).

OPTIONS:
    --url <U>          node endpoint (default $XERJ_URL or the local node)
    --prefix <P>       index prefix (default \"ax\"); --index <I> for an index or pattern
    --auth <V>         Authorization header value (or $XERJ_AUTH / $XERJ_API_KEY)
    --api-key <K>      the same as --auth \"ApiKey <K>\"
    -k, --size <N>     files of the ranked-passages answer (default 5)
    --mode <M>         auto (default) | bm25 | hybrid  (as xerj_search's `mode`)
    --budget <BYTES>   byte cap of the printed page (default 9700: Claude Code puts
                       at most 10,000 characters of a hook's text in the context)
    --timeout-ms <MS>  time budget (default 4000, as the hooks pass it). Steps
                       that miss it are left out and the ranked page still
                       prints: the semantic leg (cut with a quarter of the
                       budget left; the page is then BM25's). When the ranked
                       search itself misses it, the lines a literal search of
                       the prompt's words found on disk print instead.
    --memory <NS>      recall the agent-memory namespace NS (POST /_memory/NS/_recall)
                       instead of searching an index: the saved memories that match the
                       prompt, verbatim under their source and save time, best first; a
                       memory over the budget is cut to its lines that share words with
                       the prompt. -k defaults to 8; --mode hybrid fuses BM25 and
                       semantic recall.
";

/// Default byte budget of a prefetch block.
pub const PREFETCH_DEFAULT_BUDGET: usize = xerj_autoindex::search_hints::PREFETCH_BYTES;
/// Default time budget of a prefetch, in milliseconds: the budget both
/// Claude Code hooks pass with `--timeout-ms` (packaging/npm/xerj/lib/hook.cjs
/// and xerj-autoindex's search_hints), so a run without the flag measures
/// what an agent gets.
pub const PREFETCH_DEFAULT_TIMEOUT_MS: u64 = xerj_autoindex::search_hints::PREFETCH_MS;
/// Files a prefetch prints with a passage. The text answer adds up to as
/// many again as locators (`also:`), so the page names ten files: rg's
/// first page.
const PREFETCH_DEFAULT_FILES: u64 = 5;
/// How long a prefetch whose ranked search missed its budget still waits
/// for the literal page (started beside it; normally finished already).
const LITERAL_GRACE_MS: u64 = 300;
/// How long the evidence page is waited for before the literal leg, a walk
/// of the whole folder, is started beside it.
const LITERAL_AFTER_MS: u64 = 1200;
/// Time cap for Stage-0 unindexed working-directory literal fallback.
const STAGE0_DEADLINE_MS: u64 = 100;
/// Time cap for Turn-1 brain links + long-file section enrichment.
const ENRICH_TIMEOUT_MS: u64 = 200;
/// Minimum total file lines before attaching `(of N lines)` and cross-section
/// lines on a ranked prefetch hit.
const LONG_FILE_MIN_LINES: u64 = 200;
/// Byte cap for cross-section extra lines added to the top prefetch hit.
const LONG_FILE_EXTRA_CAP: usize = 900;
/// Longest enriched line kept, in characters.
const MAX_EXTRA_LINE_CHARS: usize = 160;
/// Longest prompt text sent as the query, in characters.
const MAX_QUERY_CHARS: usize = 1200;

#[derive(Clone, Debug, Default, PartialEq)]
struct Options {
    query: String,
    url: Option<String>,
    auth: Option<String>,
    api_key: Option<String>,
    prefix: Option<String>,
    index: Option<String>,
    size: Option<u64>,
    mode: Option<String>,
    budget: usize,
    timeout_ms: u64,
    help: bool,
    /// `--memory NS`: recall this memory namespace instead.
    memory: Option<String>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        budget: PREFETCH_DEFAULT_BUDGET,
        timeout_ms: PREFETCH_DEFAULT_TIMEOUT_MS,
        ..Options::default()
    };
    let mut words: Vec<String> = Vec::new();
    let mut it = args.iter();
    let num = |flag: &str, v: Option<&String>| -> Result<u64, String> {
        let v = v.ok_or_else(|| format!("{flag} needs a value"))?;
        v.parse::<u64>()
            .map_err(|_| format!("{flag} takes a whole number, not `{v}`"))
    };
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value = || -> Option<String> { inline.clone().or_else(|| it.next().cloned()) };
        match flag {
            "-h" | "--help" => o.help = true,
            "--url" => o.url = value(),
            "--auth" => o.auth = value(),
            "--api-key" => o.api_key = value(),
            "--prefix" => o.prefix = value(),
            "--index" => o.index = value(),
            "-k" | "--size" => o.size = Some(num(flag, value().as_ref())?),
            "--mode" => o.mode = value(),
            "--budget" => o.budget = num(flag, value().as_ref())? as usize,
            "--timeout-ms" => o.timeout_ms = num(flag, value().as_ref())?,
            "--memory" => o.memory = value(),
            "--disable-feedback" => {}
            "-" => {
                let mut s = String::new();
                std::io::Read::read_to_string(
                    &mut std::io::Read::take(std::io::stdin(), 64 * 1024),
                    &mut s,
                )
                .map_err(|e| format!("cannot read stdin: {e}"))?;
                words.push(s);
            }
            "--" => words.extend(it.by_ref().cloned()),
            f if f.starts_with('-') && f.len() > 1 => {
                return Err(format!("unknown flag `{f}`"));
            }
            _ => words.push(a.clone()),
        }
    }
    let joined = words.join(" ");
    let mut query: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.chars().count() > MAX_QUERY_CHARS {
        query = query.chars().take(MAX_QUERY_CHARS).collect();
    }
    o.query = query;
    if o.prefix.is_some() && o.index.is_some() {
        return Err("pass either --prefix or --index, not both".into());
    }
    if o.memory.is_some() && (o.prefix.is_some() || o.index.is_some()) {
        return Err(
            "--memory recalls a memory namespace; it does not take --prefix or --index".into(),
        );
    }
    Ok(o)
}

/// Files with a passage.
fn files(o: &Options) -> usize {
    o.size.unwrap_or(PREFETCH_DEFAULT_FILES).max(1) as usize
}

/// The label line above the answer.
fn label(scope: &str, literal: bool) -> String {
    if literal {
        format!(
            "XERJ literal search for this request ({scope}; the ranked search did not answer in \
             time). The lines below were read from the files on disk just now, as 1-space verbatim \
             lines under each `ok path:line` (LeanT wire), files holding the request's rarest words \
             first. Verify with Read before citing."
        )
    } else {
        format!(
            "XERJ index search for this request ({scope}). Each file once in LeanT wire (`in <dir>/` \
             + `ok path:line : kind` + 1-space verbatim passage from the index; `| on disk` = lines \
             read just now). Trailing `ok` lines with no passage are extra matched files. Verify \
             with Read before citing; open files only for what is missing."
        )
    }
}

/// The `max_tokens` a text answer gets so that `label` and it fit `budget`
/// bytes (a token is 4 bytes, `token_budget`). `None` when not even the
/// label fits.
fn answer_tokens(budget: usize, label: &str) -> Option<usize> {
    let room = budget.checked_sub(label.len() + 2)?;
    let tokens = room / 4;
    (tokens >= crate::token_budget::MIN_MAX_TOKENS).then_some(tokens)
}

/// The `xerj_search` arguments for these options.
fn tool_args(o: &Options, max_tokens: usize) -> Value {
    let mut args = json!({
        "query": o.query,
        "size": files(o),
        "format": "leant_passage",
        "max_tokens": max_tokens,
    });
    if let Some(p) = &o.prefix {
        args["prefix"] = json!(p);
    }
    if let Some(i) = &o.index {
        args["index"] = json!(i);
    }
    if let Some(m) = &o.mode {
        args["mode"] = json!(m);
    }
    args
}

/// The autoindex prefix the options search, for the literal leg.
fn prefix_of(o: &Options) -> Option<String> {
    xerj_autoindex::search::prefix_from_scope(o.prefix.as_deref(), o.index.as_deref())
}

/// The `scope` words of the label.
fn scope_words(o: &Options) -> String {
    match (&o.index, &o.prefix) {
        (Some(i), _) => format!("index {i}"),
        (None, Some(p)) => format!("index prefix {p}"),
        (None, None) => format!(
            "index prefix {}",
            xerj_autoindex::search::DEFAULT_SEARCH_PREFIX
        ),
    }
}

/// The index pattern the answer names in its count line.
fn pattern_of(o: &Options) -> String {
    match (&o.index, &o.prefix) {
        (Some(i), _) => i.clone(),
        (None, Some(p)) => format!("{p}-*"),
        (None, None) => format!("{}-*", xerj_autoindex::search::DEFAULT_SEARCH_PREFIX),
    }
}

/// The time budget the tool call runs under ([`crate::budget`]): the
/// semantic leg (in `auto` mode) is cut at it instead of the whole answer,
/// and hints a prefetch never prints are not computed.
fn policy(o: &Options) -> Option<crate::budget::Policy> {
    (o.timeout_ms > 0).then(|| {
        crate::budget::Policy::new(
            Duration::from_millis(o.timeout_ms),
            false,
            // `--mode hybrid` asked for the semantic leg; `auto` may drop it.
            o.mode.as_deref() != Some("hybrid"),
        )
    })
}

/// A ranked answer worth printing: the tool succeeded and named a file.
/// A miss reads `no match in …` (`answer::no_hits`; a prefetch computes no
/// stale-index line above it).
fn ranked_answer(result: &Value) -> Option<String> {
    if result.get("isError") == Some(&Value::Bool(true)) {
        return None;
    }
    let text = result.pointer("/content/0/text").and_then(Value::as_str)?;
    let text = text.trim_end();
    let is_miss =
        text.starts_with("no match in ") || text.starts_with("no \"") || text.starts_with("@no ");
    (!text.is_empty() && !is_miss).then(|| text.to_string())
}

/// Fast (< 1 ms) conversational / shell-action / arithmetic follow-up gate for
/// `xerj prefetch` so non-search turns abstain with 0 B instead of injecting
/// unrelated code, docs, or memories.
pub(crate) fn is_non_search_prompt(query: &str) -> bool {
    let s = query.trim();
    if s.is_empty() {
        return true;
    }
    // Any explicit code identifier (snake_case, camelCase, PascalCase, `::`) or
    // file path/extension indicates a real codebase query.
    let has_code_cue = s.split_whitespace().any(|tok| {
        let t = tok.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && c != '_' && c != '/' && c != '.' && c != ':'
        });
        if t.contains("::") {
            return true;
        }
        if t.contains('/') && t.len() >= 4 {
            return true;
        }
        if let Some((_, ext)) = t.rsplit_once('.') {
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "rs" | "py"
                    | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "go"
                    | "java"
                    | "c"
                    | "cpp"
                    | "h"
                    | "md"
                    | "toml"
                    | "yaml"
                    | "yml"
                    | "json"
            ) {
                return true;
            }
        }
        let has_snake = t.len() >= 5
            && t.contains('_')
            && t.chars().any(|c| c.is_ascii_alphabetic())
            && !t.starts_with('_')
            && !t.ends_with('_');
        let has_camel = t.len() >= 5
            && t.as_bytes()
                .windows(2)
                .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase());
        has_snake || has_camel
    });
    if has_code_cue {
        return false;
    }
    let words: Vec<String> = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if words.is_empty() {
        return true;
    }
    // Pure arithmetic / numeric questions (e.g., "what is 17 * 23?").
    let non_math = words.iter().any(|w| {
        !w.chars().all(|c| c.is_ascii_digit())
            && !matches!(
                w.as_str(),
                "what"
                    | "is"
                    | "equals"
                    | "plus"
                    | "minus"
                    | "times"
                    | "divided"
                    | "by"
                    | "compute"
                    | "calculate"
            )
    });
    if !non_math {
        return true;
    }
    if words.len() <= 12 {
        let joined = words.join(" ");
        let has_search_intent = words.iter().any(|w| {
            matches!(
                w.as_str(),
                "where"
                    | "which"
                    | "explain"
                    | "find"
                    | "search"
                    | "trace"
                    | "compare"
                    | "architecture"
                    | "defined"
                    | "implemented"
                    | "implementation"
                    | "callers"
            )
        }) || joined.contains("how does")
            || joined.contains("how do");
        let starts_conversational = [
            "looks good",
            "thanks",
            "thank you",
            "thx",
            "yes",
            "yep",
            "yeah",
            "ok",
            "okay",
            "sure",
            "sounds good",
            "sounds great",
            "great",
            "nice",
            "awesome",
            "cool",
            "perfect",
            "go ahead",
            "proceed",
            "continue",
            "please",
            "lgtm",
            "approved",
            "do it",
        ]
        .iter()
        .any(|p| joined == *p || joined.starts_with(&format!("{p} ")));
        let is_shell_or_edit_action = [
            "cargo test",
            "cargo fmt",
            "cargo clippy",
            "cargo check",
            "cargo build",
            "git status",
            "git diff",
            "git log",
            "git commit",
            "git push",
            "git pull",
            "commit and push",
            "npm test",
            "pytest",
            "format with",
            "rename that",
        ]
        .iter()
        .any(|p| joined.contains(p));
        if (starts_conversational || is_shell_or_edit_action) && !has_search_intent {
            return true;
        }
    }
    false
}

/// Stage-0 zero-wait progressive fallback: scan the caller's working directory
/// directly when a prefix has no indexed/cataloged hits yet, guarding against
/// walking `/` or `$HOME`.
fn scan_cwd_stage0(query: &str) -> Option<crate::floor::Literal> {
    let t = crate::floor::literal_terms(query);
    if t.terms.is_empty() {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if !cwd.is_dir() || cwd.parent().is_none() || home.as_deref() == Some(cwd.as_path()) {
        return None;
    }
    let dir = cwd.to_str()?.to_string();
    let deadline = Instant::now() + Duration::from_millis(STAGE0_DEADLINE_MS);
    let mut lit = crate::floor::scan(&[dir], &t, deadline)?;
    lit.single = crate::floor::single_token(query);
    lit.keyword =
        !lit.single && crate::floor::keyword_shaped(query) && crate::floor::rg_page_enabled();
    Some(lit)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Locate the first hit block (`ok <loc>` in LeanT or legacy `─── <loc>`)
/// inside a text answer: returns `(header_line_idx, bare_path, block_end_line_idx)`
/// where `block_end_line_idx` is the index of the first line after that file's passage.
fn first_hit_span(lines: &[&str]) -> Option<(usize, String, usize)> {
    let mut active_dir: Option<&str> = None;
    let mut found: Option<(usize, String, bool)> = None;
    for (idx, line) in lines.iter().enumerate() {
        if let Some(dir) = line.strip_prefix("in ") {
            let dir = dir.trim().trim_end_matches('/');
            active_dir = if dir.is_empty() || dir == "." {
                None
            } else {
                Some(dir)
            };
            continue;
        }
        if let Some(rest) = line.strip_prefix("ok ") {
            let raw_loc = rest.split_whitespace().next()?;
            let raw_loc = raw_loc.split('#').next().unwrap_or(raw_loc);
            // Strip `:line` or `:line,l2,l3`
            let rel_path = match raw_loc.rsplit_once(':') {
                Some((p, n))
                    if !p.is_empty()
                        && n.split(',').all(|part| {
                            !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())
                        }) =>
                {
                    p
                }
                _ => raw_loc,
            };
            let full_path = match active_dir {
                Some(d) if !rel_path.contains('/') => format!("{d}/{rel_path}"),
                _ => rel_path.to_string(),
            };
            found = Some((idx, full_path, true));
            break;
        }
        if let Some(rest) = line.strip_prefix("─── ") {
            let loc = rest.split_whitespace().next()?;
            let loc = loc.split('#').next().unwrap_or(loc);
            let path = match loc.rsplit_once(':') {
                Some((p, n)) if !p.is_empty() && n.parse::<u64>().is_ok() => p,
                _ => loc,
            };
            found = Some((idx, path.to_string(), false));
            break;
        }
    }
    let (header_idx, path, is_leant) = found?;
    if path.is_empty() {
        return None;
    }
    let mut end_idx = lines.len();
    for (i, line) in lines.iter().enumerate().skip(header_idx + 1) {
        let ends = if is_leant {
            !line.starts_with(' ')
        } else {
            line.starts_with("─── ")
                || line.starts_with("also: ")
                || line.contains(" file(s) from '")
                || line.contains(" result(s) from '")
                || line.contains(" definition file(s) from '")
        };
        if ends {
            end_idx = i;
            break;
        }
    }
    Some((header_idx, path, end_idx))
}

/// Fetch up to 4 bounded 1-hop high-signal Second Brain links (`mdlink`,
/// `wikilink`, `pathcite`, `supersedes`) for `top_path`. Fast 404 no-op when
/// no brain exists for `brain`.
async fn fetch_brain_links(ctx: &Ctx, brain: &str, top_path: &str) -> Vec<String> {
    let url = format!(
        "{}/_graph/{}/ego?path={}&hops=1&direction=out&types=mdlink,wikilink,pathcite,supersedes&include_nodes=true&include_evidence=false&limit=8",
        ctx.base_url.trim_end_matches('/'),
        url_encode(brain),
        url_encode(top_path),
    );
    let mut req = ctx.client.get(&url);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let Ok(resp) = req.send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = resp.json::<Value>().await else {
        return Vec::new();
    };
    let mut linked = Vec::new();
    if let Some(nodes) = body.get("nodes").and_then(Value::as_object) {
        for (_id, node) in nodes {
            let p = node
                .get("ax_path")
                .or_else(|| node.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !p.is_empty() && p != top_path && !linked.iter().any(|x| x == p) {
                linked.push(p.to_string());
                if linked.len() >= 4 {
                    break;
                }
            }
        }
    }
    linked.sort();
    linked
}

fn clip_line_chars(line: &str, max_chars: usize) -> String {
    let trimmed = line.trim_end();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn is_declaration_line(trimmed: &str) -> bool {
    let t = trimmed
        .strip_prefix("pub(crate) ")
        .or_else(|| trimmed.strip_prefix("pub(super) "))
        .or_else(|| trimmed.strip_prefix("pub "))
        .or_else(|| trimmed.strip_prefix("async "))
        .or_else(|| trimmed.strip_prefix("export "))
        .or_else(|| trimmed.strip_prefix("default "))
        .unwrap_or(trimmed);
    let t = t.strip_prefix("async ").unwrap_or(t);
    [
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "type ",
        "const ",
        "mod ",
        "def ",
        "class ",
        "function ",
        "interface ",
        "func ",
    ]
    .iter()
    .any(|kw| t.starts_with(kw))
}

fn is_comment_line(trimmed: &str) -> bool {
    trimmed.starts_with("///")
        || trimmed.starts_with("//")
        || trimmed.starts_with('#') && !trimmed.starts_with("#[") && !trimmed.starts_with("#![")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
}

/// Extract the best matching unshown lines across chunked sections of a long
/// file (for example, both the production implementation in section 1 and a
/// `#[cfg(test)]` unit test in a later section), bounded to
/// [`LONG_FILE_EXTRA_CAP`] bytes.
fn pick_section_lines(sections: &[(u64, String)], query: &str, shown_block: &str) -> String {
    let terms = crate::memory_prefetch::query_terms(query);
    if terms.is_empty() || sections.is_empty() {
        return String::new();
    }
    let shown_low = shown_block.to_ascii_lowercase();
    let shown_lines: std::collections::HashSet<&str> = shown_block
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut picked: Vec<(u64, String)> = Vec::new();
    let mut used = 0usize;

    for (start_line, body) in sections {
        let raw_lines: Vec<&str> = body.lines().collect();
        let mut best_in_section: Vec<(f64, usize)> = Vec::new();
        for (idx, raw) in raw_lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || shown_lines.contains(trimmed) {
                continue;
            }
            let low = trimmed.to_ascii_lowercase();
            let mut matched = 0usize;
            let mut novel = 0usize;
            for t in &terms {
                if low.contains(t.as_str()) {
                    matched += 1;
                    if !shown_low.contains(t.as_str()) {
                        novel += 1;
                    }
                }
            }
            if matched == 0 {
                continue;
            }
            let mut score = matched as f64 + novel as f64 * 1.5;
            if is_declaration_line(trimmed) {
                score += 1.5;
            }
            best_in_section.push((score, idx));
        }
        best_in_section.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let mut chosen: Vec<usize> = Vec::new();
        for (score, idx) in best_in_section {
            if chosen.len() >= 3 {
                break;
            }
            if !chosen.is_empty() && score < 2.0 {
                break;
            }
            if chosen.iter().any(|&c| c.abs_diff(idx) <= 1) {
                continue;
            }
            chosen.push(idx);
            // If a doc/comment line matched, also pull its immediately
            // following declaration line so the function/type signature shows.
            if is_comment_line(raw_lines[idx].trim()) {
                for (offset, next_line) in raw_lines
                    .iter()
                    .enumerate()
                    .take((idx + 4).min(raw_lines.len()))
                    .skip(idx + 1)
                {
                    let nt = next_line.trim();
                    if nt.is_empty() || nt.starts_with("#[") || nt.starts_with('@') {
                        continue;
                    }
                    if is_declaration_line(nt)
                        && !shown_lines.contains(nt)
                        && !chosen.contains(&offset)
                    {
                        chosen.push(offset);
                    }
                    break;
                }
            }
        }
        chosen.sort_unstable();
        for idx in chosen {
            let line_no = start_line.saturating_add(idx as u64);
            let rendered = format!(
                "{line_no}: {}",
                clip_line_chars(raw_lines[idx], MAX_EXTRA_LINE_CHARS)
            );
            if used + rendered.len() + 1 > LONG_FILE_EXTRA_CAP {
                continue;
            }
            if picked.iter().any(|(n, _)| *n == line_no) {
                continue;
            }
            used += rendered.len() + 1;
            picked.push((line_no, rendered));
        }
    }
    picked.sort_by_key(|(n, _)| *n);
    picked
        .into_iter()
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// For a long/chunked top file (`sections >= 2` or `total_lines >= 200`),
/// fetch its stored `body` sections and return `(total_lines, extra_lines)`
/// showing both production and test/distant matching lines.
async fn fetch_long_file_deepen(
    ctx: &Ctx,
    pattern: &str,
    top_path: &str,
    query: &str,
    shown_block: &str,
) -> Option<(u64, String)> {
    let body = json!({
        "size": 24,
        "_source": ["ax_path", "ax_locator", "start_line", "end_line", "body"],
        "query": {
            "bool": {
                "filter": [
                    {
                        "bool": {
                            "should": [
                                { "term": { "ax_path": top_path } },
                                { "term": { "path": top_path } }
                            ],
                            "minimum_should_match": 1
                        }
                    },
                    { "exists": { "field": "body" } }
                ]
            }
        }
    });
    let url = format!(
        "{}/{pattern}/_search?ignore_unavailable=true",
        ctx.base_url.trim_end_matches('/'),
    );
    let mut req = ctx.client.post(&url).json(&body);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let resp: Value = resp.json().await.ok()?;
    let hits = resp.pointer("/hits/hits").and_then(Value::as_array)?;
    if hits.is_empty() {
        return None;
    }
    let mut total_lines: u64 = 0;
    let mut sections: Vec<(u64, String)> = Vec::new();
    for h in hits {
        let Some(src) = h.get("_source") else {
            continue;
        };
        let start = src
            .get("start_line")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .unwrap_or(1);
        if let Some(end) = src.get("end_line").and_then(Value::as_u64) {
            total_lines = total_lines.max(end);
        }
        if let Some(text) = src.get("body").and_then(Value::as_str) {
            let count = text.lines().count() as u64;
            if count > 0 {
                total_lines = total_lines.max(start.saturating_add(count).saturating_sub(1));
                sections.push((start, text.to_string()));
            }
        }
    }
    if sections.len() < 2 && total_lines < LONG_FILE_MIN_LINES {
        return None;
    }
    sections.sort_by_key(|(start, _)| *start);
    let extra = pick_section_lines(&sections, query, shown_block);
    Some((total_lines, extra))
}

/// Apply `(of N lines)`, cross-section extra lines, and 1-hop `linked:` docs
/// to the first file block of a compact ranked text answer.
fn apply_enrichment(
    text: &str,
    total_lines: Option<u64>,
    extra_lines: &str,
    linked: &[String],
) -> String {
    if total_lines.is_none() && extra_lines.is_empty() && linked.is_empty() {
        return text.to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    let Some((header_idx, _, end_idx)) = first_hit_span(&lines) else {
        return text.to_string();
    };
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 8);
    for (i, &line) in lines.iter().enumerate() {
        if i == end_idx {
            if !extra_lines.is_empty() {
                for l in extra_lines.lines() {
                    out.push(l.to_string());
                }
            }
            if !linked.is_empty() {
                out.push(format!("  linked: {}", linked.join(", ")));
            }
        }
        if i == header_idx {
            if let Some(n) = total_lines.filter(|&n| n > 0) {
                out.push(format!("{line} (of {n} lines)"));
                continue;
            }
        }
        out.push(line.to_string());
    }
    if end_idx == lines.len() {
        if !extra_lines.is_empty() {
            for l in extra_lines.lines() {
                out.push(l.to_string());
            }
        }
        if !linked.is_empty() {
            out.push(format!("  linked: {}", linked.join(", ")));
        }
    }
    out.join("\n")
}

/// Concurrently attach bounded Turn-1 enrichments (1-hop Second Brain links +
/// long-file extent/cross-section lines) to the top hit of a ranked prefetch.
async fn enrich_ranked_answer(
    ctx: &Ctx,
    o: &Options,
    pattern: &str,
    text: String,
    started: Instant,
) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let Some((header_idx, top_path, end_idx)) = first_hit_span(&lines) else {
        return text;
    };
    let budget_ms = if o.timeout_ms > 0 {
        let elapsed = started.elapsed().as_millis() as u64;
        let rem = o.timeout_ms.saturating_sub(elapsed);
        if rem < 25 {
            return text;
        }
        rem.min(ENRICH_TIMEOUT_MS)
    } else {
        ENRICH_TIMEOUT_MS
    };
    let shown_block = lines[header_idx..end_idx].join("\n");
    let brain = prefix_of(o);
    let brain_fut = async {
        match brain.as_deref() {
            Some(b) => fetch_brain_links(ctx, b, &top_path).await,
            None => Vec::new(),
        }
    };
    let deepen_fut = fetch_long_file_deepen(ctx, pattern, &top_path, &o.query, &shown_block);
    let joined = tokio::time::timeout(Duration::from_millis(budget_ms), async {
        tokio::join!(brain_fut, deepen_fut)
    })
    .await;
    let Ok((linked, deepen)) = joined else {
        return text;
    };
    let (total_lines, extra_lines) = match deepen {
        Some((n, ex)) => (Some(n), ex),
        None => (None, String::new()),
    };
    apply_enrichment(&text, total_lines, &extra_lines, &linked)
}

/// `xerj prefetch`. `args` are the arguments after the subcommand.
pub async fn run_prefetch_cli(args: &[String]) -> i32 {
    crate::trace::origin();
    let whole = crate::trace::span("prefetch");
    let code = run(args).await;
    whole.end();
    code
}

async fn run(args: &[String]) -> i32 {
    let o = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xerj prefetch: {e}");
            return 0;
        }
    };
    if o.help {
        print!("{PREFETCH_HELP}");
        return 0;
    }
    if o.query.is_empty() || is_non_search_prompt(&o.query) {
        return 0;
    }
    let started = Instant::now();
    let base_url = o
        .url
        .clone()
        .or_else(|| std::env::var("XERJ_URL").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(xerj_common::localnode::default_url)
        .trim_end_matches('/')
        .to_string();
    let explicit = o
        .auth
        .clone()
        .or_else(|| o.api_key.as_ref().map(|k| format!("ApiKey {k}")));
    let env_auth = std::env::var("XERJ_AUTH").ok().or_else(|| {
        std::env::var("XERJ_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
            .map(|k| format!("ApiKey {k}"))
    });
    let t = crate::trace::span("auth");
    let (auth, _) = resolve_auth(explicit, env_auth, &base_url);
    t.end();
    let mut builder = node_http_builder(&base_url).timeout(Duration::from_secs(30));
    if o.timeout_ms > 0 {
        builder = builder.timeout(Duration::from_millis(o.timeout_ms));
    }
    let Ok(client) = builder.build() else {
        return 0;
    };
    let ctx = Ctx {
        client,
        base_url: base_url.clone(),
        auth,
    };
    if let Some(ns) = o.memory.as_deref() {
        let k = o.size.unwrap_or(crate::memory_prefetch::MEMORY_DEFAULT_K);
        let hybrid = o.mode.as_deref() == Some("hybrid");
        let fut = crate::memory_prefetch::memory_block(&ctx, ns, &o.query, k, hybrid, o.budget);
        let r = if o.timeout_ms > 0 {
            tokio::time::timeout(Duration::from_millis(o.timeout_ms), fut)
                .await
                .unwrap_or_else(|_| Err("timeout".into()))
        } else {
            fut.await
        };
        if let Ok(text) = r {
            if !text.is_empty() {
                println!("{text}");
            }
        }
        return 0;
    }
    // The rg floor's literal leg, started once and only when it may be needed:
    // the search's text answer fuses it (`floor::shared`), and it is the page
    // printed when the ranked search misses the budget.
    let start_literal = || match (crate::floor::enabled(), prefix_of(&o)) {
        (true, Some(prefix)) => Some(crate::floor::spawn_shared(
            base_url.clone(),
            crate::api_key_from_header(ctx.auth.clone()),
            prefix,
            o.query.clone(),
        )),
        _ => None,
    };
    let mut literal = None;
    if let (Some(prefix), Ok(mode)) = (
        prefix_of(&o),
        crate::hybrid::opt_mode(&json!({"mode": o.mode})),
    ) {
        let ask = crate::page::Ask {
            pattern: pattern_of(&o),
            prefix,
            query: o.query.clone(),
            budget: o.budget,
            mode,
        };
        let page = crate::budget::scope(policy(&o), crate::page::page(&ctx, &ask));
        let page = if o.timeout_ms == 0 {
            page.await
        } else {
            let mut page = Box::pin(page);
            let soon = Duration::from_millis(LITERAL_AFTER_MS.min(o.timeout_ms));
            match tokio::time::timeout(soon, &mut page).await {
                Ok(page) => page,
                Err(_) => {
                    literal = start_literal();
                    let end = started + Duration::from_millis(o.timeout_ms);
                    tokio::time::timeout_at(end.into(), page)
                        .await
                        .ok()
                        .flatten()
                }
            }
        };
        if let Some(page) = page {
            println!("{}", clip(page.trim_end(), o.budget));
            return 0;
        }
    }
    // The ranked-passages answer, in the time that is left.
    let literal = literal.or_else(start_literal);
    let mut o = o.clone();
    if o.timeout_ms > 0 {
        let spent = started.elapsed().as_millis() as u64;
        o.timeout_ms = o.timeout_ms.saturating_sub(spent).max(1);
    }
    let started = Instant::now();
    let scope = scope_words(&o);
    let head = label(&scope, false);
    let Some(max_tokens) = answer_tokens(o.budget, &head) else {
        return 0;
    };
    let msg = json!({"params": {"name": "xerj_search", "arguments": tool_args(&o, max_tokens)}});
    let search_span = crate::trace::span("tool-call");
    let call = crate::budget::scope(policy(&o), crate::call_tool_inner(&ctx, &msg));
    let call = crate::floor::with_shared(literal.clone(), call);
    let result = if o.timeout_ms > 0 {
        tokio::time::timeout(Duration::from_millis(o.timeout_ms), call)
            .await
            .ok()
    } else {
        Some(call.await)
    };
    search_span.end();
    let pattern = pattern_of(&o);
    if let Some(text) = result.as_ref().and_then(ranked_answer) {
        let enriched = enrich_ranked_answer(&ctx, &o, &pattern, text, started).await;
        println!("{}", clip(&format!("{head}\n\n{enriched}"), o.budget));
        return 0;
    }
    // The ranked search failed, missed the budget or found nothing: the
    // literal page (started with it, so normally done by now; a short grace
    // keeps the prefetch near its budget) is printed instead of nothing.
    // When the prefix is not indexed/cataloged yet, fall back to a bounded
    // Stage-0 scan of the caller's working directory (never `/` or `$HOME`).
    let _t = crate::trace::span("literal-fallback");
    let lit = match literal {
        Some(pending) => tokio::time::timeout(Duration::from_millis(LITERAL_GRACE_MS), pending)
            .await
            .ok()
            .flatten()
            .filter(|l| !l.files.is_empty()),
        None => None,
    };
    let lit = match lit {
        Some(l) => Some(l),
        None => {
            let q = o.query.clone();
            tokio::task::spawn_blocking(move || scan_cwd_stage0(&q))
                .await
                .ok()
                .flatten()
                .filter(|l| !l.files.is_empty())
        }
    };
    let Some(lit) = lit else {
        return 0;
    };
    let head = label(&scope, true);
    let Some(max_tokens) = answer_tokens(o.budget, &head) else {
        return 0;
    };
    let text = crate::answer::render_literal(
        &lit,
        &crate::answer::AnswerRequest {
            surface: crate::answer::Surface::Search,
            format: crate::answer::Format::LeanePassage,
            files: files(&o),
            full: None,
            max_tokens,
            pattern: &pattern,
            query: &o.query,
            roots: &crate::answer::NO_ROOTS,
            literal: None,
            ranked: Some("a literal search of the files on disk"),
        },
    );
    if !text.trim().is_empty() {
        println!(
            "{}",
            clip(&format!("{head}\n\n{}", text.trim_end()), o.budget)
        );
    }
    0
}

/// `s` cut to at most `max` bytes on a char boundary.
pub(crate) fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// A run without `--timeout-ms` measures the budget the Claude Code
    /// hooks pass: the npm hook and the help text say the same number (the
    /// Rust hook's constant is this one).
    #[test]
    fn the_default_time_budget_is_the_hooks_budget() {
        let hook = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../packaging/npm/xerj/lib/hook.cjs"
        ))
        .expect("packaging/npm/xerj/lib/hook.cjs");
        assert!(
            hook.contains(&format!(
                "const PREFETCH_MS = {PREFETCH_DEFAULT_TIMEOUT_MS};"
            )),
            "the npm hook passes another --timeout-ms than {PREFETCH_DEFAULT_TIMEOUT_MS}"
        );
        assert!(
            PREFETCH_HELP.contains(&format!("(default {PREFETCH_DEFAULT_TIMEOUT_MS},")),
            "{PREFETCH_HELP}"
        );
    }

    #[test]
    fn options_parse_with_the_prefetch_defaults() {
        let p = parse(&a(&["--budget=4000", "q  words\n"])).unwrap();
        assert_eq!(p.budget, 4000);
        assert_eq!(p.timeout_ms, PREFETCH_DEFAULT_TIMEOUT_MS);
        assert_eq!(files(&p), PREFETCH_DEFAULT_FILES as usize);
        assert_eq!(p.query, "q words");
        let o = parse(&a(&["--prefix", "ax", "-k", "3", "how", "does", "flush"])).unwrap();
        assert_eq!(o.query, "how does flush");
        assert_eq!(o.size, Some(3));
        assert!(parse(&a(&["--bogus", "x"])).is_err());
        assert!(parse(&a(&["--prefix", "a", "--index", "b", "x"])).is_err());
        let m = parse(&a(&["--memory", "mem-ab12", "who", "owns"])).unwrap();
        assert_eq!(m.memory.as_deref(), Some("mem-ab12"));
        assert!(parse(&a(&["--memory", "n", "--prefix", "ax", "q"])).is_err());
        assert_eq!(
            tool_args(&o, 900),
            json!({"query": "how does flush", "prefix": "ax", "size": 3,
                   "format": "leant_passage", "max_tokens": 900})
        );
    }

    #[test]
    fn a_long_prompt_is_cut_to_the_query_limit() {
        let long = "word ".repeat(1000);
        let o = parse(&a(&[long.as_str()])).unwrap();
        assert_eq!(o.query.chars().count(), MAX_QUERY_CHARS);
    }

    /// The label and the answer fit the byte budget together: the answer
    /// gets what the label leaves, in 4-byte tokens.
    #[test]
    fn the_answer_budget_is_what_the_label_leaves() {
        let head = label("index prefix ax", false);
        let tokens = answer_tokens(PREFETCH_DEFAULT_BUDGET, &head).unwrap();
        assert!(head.len() + 2 + tokens * 4 <= PREFETCH_DEFAULT_BUDGET);
        assert!(answer_tokens(head.len(), &head).is_none());
    }

    #[test]
    fn a_miss_or_an_error_is_not_a_ranked_answer() {
        let ok = json!({"content": [{"type": "text", "text": "─── src/a.rs:3\nfn a() {}\n1 file(s) from 'ax-*'. Cite path:line.\n"}]});
        assert!(ranked_answer(&ok).unwrap().starts_with("─── src/a.rs:3"));
        let miss = json!({"content": [{"type": "text", "text": "no match in ax-* for: zzz\n"}]});
        assert_eq!(ranked_answer(&miss), None);
        let err = json!({"isError": true, "content": [{"type": "text", "text": "─── x"}]});
        assert_eq!(ranked_answer(&err), None);
    }

    #[test]
    fn the_labels_say_where_the_lines_come_from_and_ask_for_verification() {
        let ranked = label("index prefix ax", false);
        assert!(ranked.contains("index prefix ax"), "{ranked}");
        assert!(ranked.contains("LeanT wire"), "{ranked}");
        assert!(ranked.contains("Verify with Read"), "{ranked}");
        let literal = label("index prefix ax", true);
        assert!(literal.starts_with("XERJ literal search"), "{literal}");
        assert!(literal.contains("LeanT wire"), "{literal}");
        assert!(literal.contains("on disk"), "{literal}");
    }

    #[test]
    fn clip_keeps_a_char_boundary() {
        assert_eq!(clip("ab─c", 3), "ab");
        assert_eq!(clip("abc", 10), "abc");
    }

    #[test]
    fn non_search_prompt_abstains_on_followups_and_keeps_code_queries() {
        for q in [
            "looks good, now run cargo test",
            "yes please commit and push those changes",
            "thanks, that worked!",
            "what is 17 * 23?",
            "ok proceed with option 2",
            "can you run git status and git diff?",
            "sounds great, let's do that",
            "please format with cargo fmt",
            "yep, go ahead",
            "rename that local variable to idx",
        ] {
            assert!(is_non_search_prompt(q), "expected abstention for: {q}");
        }
        for q in [
            "how does enforce_cache_watermark check max_bytes in ResponseCacheConfig",
            "how does NeonAsciiFolder fold Polish barred L characters",
            "where is compute_midfile_budget implemented",
            "how does refill_bucket cap token capacity in python",
            "where is bench_build_hnsw_graph defined",
            "which callers invoke enforce_cache_watermark",
            "Atlas Architecture memory and graph subsystem",
            "what database architecture decision are we using?",
        ] {
            assert!(!is_non_search_prompt(q), "unexpected abstention for: {q}");
        }
    }

    #[test]
    fn enrichment_adds_extent_cross_section_lines_and_brain_links() {
        let base = "─── src/folding_long.rs:5 [struct] (also :1121)\n\
                    pub struct NeonAsciiFolder {\n\
                        pub preserve_case: bool,\n\
                    }\n\
                    ─── src/cache.rs:6 [struct]\n\
                    pub struct ResponseCacheConfig;\n\
                    2 file(s) from 'astbench-*'. Cite path:line.";
        let sections = vec![
            (
                1,
                "//! doc\n\
                 pub struct NeonAsciiFolder {\n\
                     pub preserve_case: bool,\n\
                 }\n\
                 /// Fold Polish barred L when preserve_case is true.\n\
                 pub fn fold_barred_l(&self, input: &str) -> String {\n\
                     input.to_string()\n\
                 }"
                .to_string(),
            ),
            (
                1118,
                "#[cfg(test)]\n\
                 mod tests {\n\
                     #[test]\n\
                     fn ascii_folding_polish_barred_l_preserves_case_unit_test() {\n\
                         let _ = NeonAsciiFolder { preserve_case: true };\n\
                     }\n\
                 }"
                .to_string(),
            ),
        ];
        let extra = pick_section_lines(
            &sections,
            "how does NeonAsciiFolder handle Polish barred L and how does the unit test check case preservation",
            base,
        );
        assert!(extra.contains("fold_barred_l"), "{extra}");
        assert!(
            extra.contains("ascii_folding_polish_barred_l_preserves_case_unit_test"),
            "{extra}"
        );
        let out = apply_enrichment(
            base,
            Some(1225),
            &extra,
            &["docs/design/BRAIN_SPEC.md".to_string()],
        );
        assert!(out.contains("(of 1225 lines)"), "{out}");
        assert!(out.contains("fold_barred_l"), "{out}");
        assert!(
            out.contains("ascii_folding_polish_barred_l_preserves_case_unit_test"),
            "{out}"
        );
        assert!(out.contains("  linked: docs/design/BRAIN_SPEC.md"), "{out}");
    }
}
