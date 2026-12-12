//! `xerj search` (plain) and `xerj prefetch`: the MCP `xerj_search` reply,
//! rendered as text.
//!
//! The rc.106 search review measured the CLI at MRR 0.306 on its 126-query
//! eval, against 0.579 for MCP `xerj_search` with the retrieval-quality
//! ranking (docs/research/rc106-search-review.md): the CLI sent one lexical
//! request and printed 600-character passages, while the tool collapses hits
//! per file, runs the hybrid legs on a real embedder (file-level RRF) and
//! shows answer-ready lines for its first files (`deepen`). Both commands
//! here call the very same tool path (`call_tool_inner` with
//! `{"name":"xerj_search"}`), so there is one ranking, not two.
//!
//! `xerj prefetch` is what the Claude Code UserPromptSubmit hook runs before
//! the first turn: the same reply under a byte budget (default 6000) and a
//! time budget (default 4000 ms, the budget the hooks pass). Optional steps
//! are cut at it rather than the whole reply ([`crate::budget`]); a ranked search
//! that still misses it, fails or finds nothing gets the literal page. It
//! fails open: with neither page it prints nothing and exits 0. It never
//! starts a node.

use std::time::Duration;

use serde_json::{json, Value};

use crate::{node_http_builder, resolve_auth, Ctx};

const SEARCH_HELP: &str = "\
xerj search — ranked, cited lines from a running XERJ node (the MCP xerj_search reply as text)

USAGE:
    xerj search [OPTIONS] \"<what you need, in plain words>\"

One entry per file, best first: `path:line`, then the lines that answer
(\"N: text\", N is the file line) for the first files and one cited line for
the rest. On a node with a trained embedder (neural/proxy) a sentence-like
query runs BM25 and semantic kNN fused per file (RRF); identifier-shaped
queries and lexical nodes stay BM25. The header says which ran.

OPTIONS:
    --url <U>          node endpoint (default $XERJ_URL or the local node)
    --prefix <P>       index prefix to search (default \"ax\"); --index <I> for an index or pattern
    --api-key <K>      Authorization (or $XERJ_API_KEY); --auth <V> for a full header value
    -k, --size <N>     files to return (default 10)
    --mode <M>         auto (default) | bm25 | hybrid
    --budget <BYTES>   cap the printed text (0 = no cap, the default)
    --timeout-ms <MS>  give up after this long (0 = no limit, the default)
    --raw              the pre-rc.106 output: one lexical request, 600-char passages
    --json, --full <CHARS>, --all-terms-first
                       imply --raw (see xerj search --raw --help)

SEE ALSO:
    xerj def <symbol>     exact go-to-definition when you already know the name
    xerj rg <pattern>     every match on disk, ranked and compact
";

const PREFETCH_HELP: &str = "\
xerj prefetch — the xerj search reply for a prompt, sized for an agent's first turn

USAGE:
    xerj prefetch [OPTIONS] \"<prompt or question>\"     (or the text on stdin with `-`)

Prints a short labelled block (verbatim indexed lines under each path) or
nothing. It fails open: with neither a ranked nor a literal page (an
unreachable node, no hits anywhere) it prints nothing and exits 0. It never
starts a node. Used by the Claude Code UserPromptSubmit hook
(packaging/npm/xerj, mode prefetch).

OPTIONS:
    --url <U>          node endpoint (default $XERJ_URL or the local node)
    --prefix <P>       index prefix (default \"ax\"); --index <I> for an index or pattern
    --auth <V>         Authorization header value (or $XERJ_AUTH / $XERJ_API_KEY)
    -k, --size <N>     files to show (default 10; the first 8 with their lines,
                       the rest as one `path:line  text` row each)
    --budget <BYTES>   byte cap of the printed block (default 6000)
    --timeout-ms <MS>  time budget (default 4000, as the hooks pass it). Steps
                       that miss it are left out and the ranked page still
                       prints: the semantic leg (with a quarter of the budget
                       left; the page is BM25), then the answer-lines read (60
                       ms before the end; the files keep their matching lines).
                       When the ranked search itself misses it, the lines a
                       literal search of the prompt's words found on disk print
    --memory <NS>      recall the agent-memory namespace NS (POST /_memory/NS/_recall)
                       instead of searching an index: the saved memories that match the
                       prompt, verbatim under their source and save time, best first; a
                       memory over the budget is cut to its lines that share words with
                       the prompt. The label says when every saved memory is shown.
                       -k defaults to 8; --mode hybrid fuses BM25 and semantic recall.
";

/// Default byte budget of a prefetch block.
pub const PREFETCH_DEFAULT_BUDGET: usize = 6000;
/// Default time budget of a prefetch, in milliseconds: the budget both
/// Claude Code hooks pass with `--timeout-ms` (packaging/npm/xerj/lib/hook.cjs
/// and xerj-autoindex's search_hints, which says why it is 4000), so a run
/// without the flag, such as the rg gate's prefetch arm, measures what an
/// agent gets. It was 3000 while the hooks passed 4000, and the gate's
/// prefetch arm sat on a 3 s deadline that no hook uses.
pub const PREFETCH_DEFAULT_TIMEOUT_MS: u64 = xerj_autoindex::search_hints::PREFETCH_MS;
/// Files a prefetch shows: rg's first page is ten files, and the rg gate
/// (scripts/bench/rg-gate) counts a hit in the first ten (rc.106 review's
/// hook asked for 8, which lost files 9-10 the MCP reply had).
const PREFETCH_DEFAULT_SIZE: u64 = 10;
/// Files a prefetch prints with their lines; later files get one row each,
/// so two more files cost about two lines, not two blocks.
const PREFETCH_FULL_FILES: usize = 8;
/// How long a prefetch whose ranked search missed its budget still waits
/// for the literal page (started beside it; normally finished already).
const LITERAL_GRACE_MS: u64 = 300;
/// Longest prompt text sent as the query, in characters.
const MAX_QUERY_CHARS: usize = 1200;

#[derive(Debug, Default, PartialEq)]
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
    /// `xerj prefetch --memory NS`: recall this memory namespace instead.
    memory: Option<String>,
}

/// Do these `xerj search` arguments ask for the pre-rc.106 output?
pub fn wants_raw_search(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--raw" | "--json" | "--full" | "--all-terms-first"
        ) || a.starts_with("--full=")
    })
}

fn parse(args: &[String], prefetch: bool) -> Result<Options, String> {
    let mut o = Options {
        budget: if prefetch { PREFETCH_DEFAULT_BUDGET } else { 0 },
        timeout_ms: if prefetch {
            PREFETCH_DEFAULT_TIMEOUT_MS
        } else {
            0
        },
        size: prefetch.then_some(PREFETCH_DEFAULT_SIZE),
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
            "--memory" if prefetch => o.memory = value(),
            "--disable-feedback" => {}
            "-" if prefetch => {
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

/// The `xerj_search` arguments for these options.
fn tool_args(o: &Options) -> Value {
    let mut args = json!({"query": o.query});
    if let Some(p) = &o.prefix {
        args["prefix"] = json!(p);
    }
    if let Some(i) = &o.index {
        args["index"] = json!(i);
    }
    if let Some(k) = o.size {
        args["size"] = json!(k);
    }
    if let Some(m) = &o.mode {
        args["mode"] = json!(m);
    }
    args
}

/// Clip `s` to at most `max` bytes on a char boundary.
pub(crate) fn clip_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// How a compact reply is printed.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Style {
    /// `xerj search`: `path:line` headers.
    Search,
    /// `xerj prefetch`: the review hook's block (path headers, one label).
    Prefetch,
}

/// Render a compact `xerj_search` reply as text, at most `budget` bytes
/// (0 = no cap). Empty when the reply has nothing to show.
pub(crate) fn render(v: &Value, label: &str, style: Style, budget: usize) -> String {
    let mut blocks: Vec<(String, String)> = Vec::new(); // (block, its locator line)
    let mut rest: Vec<String> = Vec::new();
    for (nth, h) in v
        .get("hits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let def = h
            .get("def")
            .and_then(Value::as_str)
            .map(|d| format!("  ({d})"))
            .unwrap_or_default();
        let extent = h
            .get("total_lines")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| format!("  (of {n} lines)"))
            .unwrap_or_default();
        let linked_line = h
            .get("linked")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .map(|s| format!("  linked: {s}\n"))
            .unwrap_or_default();
        let lines = h.get("lines").and_then(Value::as_str).unwrap_or("");
        let Some(loc) = h.get("loc").and_then(Value::as_str) else {
            // A record (JSONL/CSV row) with no file line.
            if let Some(text) = h.get("text").and_then(Value::as_str) {
                let id = h.get("id").and_then(Value::as_str).unwrap_or("?");
                blocks.push((format!("[record {id}] {text}\n"), format!("[record {id}]")));
            }
            continue;
        };
        let one_line = || {
            let text = lines
                .lines()
                .next()
                .map(|l| l.split_once(": ").map_or(l, |(_, t)| t).trim())
                .unwrap_or("");
            let text: String = text.chars().take(100).collect();
            if text.is_empty() {
                format!("{loc}{def}")
            } else {
                format!("{loc}  {text}")
            }
        };
        let full = style == Style::Search || nth < PREFETCH_FULL_FILES;
        if full && lines.lines().count() > 1 {
            let head = match style {
                Style::Search => loc.to_string(),
                Style::Prefetch => match loc.rsplit_once(':') {
                    Some((p, n)) if n.parse::<u64>().is_ok() => p.to_string(),
                    _ => loc.to_string(),
                },
            };
            let mut block = format!("{head}{def}{extent}\n");
            for l in lines.lines() {
                block.push_str("  ");
                block.push_str(l);
                block.push('\n');
            }
            if !linked_line.is_empty() {
                block.push_str(&linked_line);
            }
            blocks.push((block, one_line()));
        } else if full {
            // One line or none: a one-row entry, in its rank's place. (It
            // used to join the list after every block, so a file the
            // reply ranked first — a JSONL record the rg floor promoted —
            // printed below the multi-line files.)
            let row = one_line();
            let mut block = format!("{row}\n");
            if !linked_line.is_empty() {
                block.push_str(&linked_line);
            }
            blocks.push((block, row));
        } else {
            rest.push(one_line());
        }
    }
    // Entries of `rest` up to here are the page's own files; `more`
    // (files past the page) follows them.
    let page_rest = rest.len();
    for m in v
        .get("more")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(s) = m.as_str() {
            rest.push(s.to_string());
        }
    }
    if blocks.is_empty() && rest.is_empty() {
        return String::new();
    }
    let cap = if budget == 0 { usize::MAX } else { budget };
    let mut out = format!("{label}\n\n");
    if out.len() >= cap {
        return String::new();
    }
    // Room kept for one bare `path:line` per file not yet printed — the
    // later files and the ones already moved to "Other candidates" — and
    // that section's head, so a budget spent on the first files' lines
    // still names every file (rg floor: a file the reply found is never cut
    // from it). At most a quarter of the cap.
    let head = "\nOther candidates (path:line):\n";
    let bare = |r: &str| r.split_once("  ").map_or(r, |(l, _)| l).len() + 3;
    let tail: Vec<usize> = blocks
        .iter()
        .map(|(_, l)| bare(l))
        .chain(rest.iter().map(|r| bare(r)))
        .collect();
    let reserve = |owed: usize, i: usize| {
        let need = owed + tail.iter().skip(i + 1).sum::<usize>();
        if cap == usize::MAX || need == 0 {
            0
        } else {
            (need + head.len()).min(cap / 4)
        }
    };
    let mut overflow: Vec<String> = Vec::new();
    let mut owed = 0;
    for (i, (block, loc_line)) in blocks.into_iter().enumerate() {
        let keep = reserve(owed, i);
        if out.len() + block.len() + keep <= cap {
            out.push_str(&block);
        } else if i == 0 {
            // The first file alone is over the budget: its first lines.
            let room = cap.saturating_sub(keep);
            for line in block.lines() {
                if out.len() + line.len() + 1 > room {
                    break;
                }
                out.push_str(line);
                out.push('\n');
            }
        } else {
            owed += bare(&loc_line);
            overflow.push(loc_line);
        }
    }
    let page_overflow = overflow.len() + page_rest;
    overflow.extend(rest);
    if !overflow.is_empty() {
        if out.len() + head.len() < cap {
            // Room for the bare locators of the page's files after each
            // entry: an entry's text never takes the room that names a
            // later file of the page (`xerj prefetch` showed 6 of 10 files
            // when the first rows' text spent the reserve kept above).
            let mut page_after = vec![0usize; page_overflow];
            for j in (0..page_overflow.saturating_sub(1)).rev() {
                page_after[j] = page_after[j + 1] + bare(&overflow[j + 1]);
            }
            let mut section = String::from(head);
            let mut any = false;
            for (j, r) in overflow.into_iter().enumerate() {
                let after = page_after.get(j).copied().unwrap_or(0);
                let mut line = format!("  {r}\n");
                if out.len() + section.len() + line.len() + after > cap {
                    // The text does not fit: the bare locator still does.
                    line = format!("  {}\n", r.split_once("  ").map_or(r.as_str(), |(l, _)| l));
                }
                if out.len() + section.len() + line.len() > cap {
                    break;
                }
                section.push_str(&line);
                any = true;
            }
            if any {
                out.push_str(&section);
            }
        }
    }
    clip_bytes(out.trim_end(), cap).to_string()
}

/// The label line of a block.
fn label(style: Style, v: &Value, scope: &str) -> String {
    let search = v.get("search").and_then(Value::as_str).unwrap_or("bm25");
    match style {
        Style::Search => format!("xerj search ({scope}, {search}):"),
        Style::Prefetch if search == "literal" => format!(
            "XERJ literal search for this request ({scope}; the ranked search did not answer in \
             time). The lines below were read from the files on disk just now, as \"N: text\" \
             under each path (N is the file line), files holding the query's rarest words first. \
             Verify with Read before citing."
        ),
        Style::Prefetch => format!(
            "XERJ index search for this request ({scope}, {search}). The lines below are verbatim \
             from the indexed files as of the last index run, as \"N: text\" under each path (N is \
             the file line; gaps between numbers are skipped lines). Verify with Read before \
             citing; open files only for what is missing."
        ),
    }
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

/// Run the tool once. `Err` carries a message for the user.
async fn search_once(ctx: &Ctx, o: &Options) -> Result<Value, String> {
    let msg = json!({"params": {"name": "xerj_search", "arguments": tool_args(o)}});
    let result = crate::call_tool_inner(ctx, &msg).await;
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if result.get("isError") == Some(&Value::Bool(true)) {
        return Err(text);
    }
    serde_json::from_str::<Value>(&text).map_err(|_| text)
}

/// The time budget a prefetch's tool call runs under ([`crate::budget`]):
/// the semantic leg (in `auto` mode) and the answer-lines read are cut at the
/// deadline instead of the whole reply, and hints it never prints are not
/// computed. `xerj search` runs unbudgeted, as before.
///
/// This replaces a second request: a prefetch in `auto` mode used to start
/// a BM25-only search past half its budget (a busy neural node can spend
/// 4-8 s in the semantic leg, rc.106 review) and print whichever answered
/// first. That duplicate search, with its own answer-lines read, ran on the
/// node beside the first one exactly when the node was already slow.
fn prefetch_policy(o: &Options, prefetch: bool) -> Option<crate::budget::Policy> {
    (prefetch && o.timeout_ms > 0).then(|| {
        crate::budget::Policy::new(
            Duration::from_millis(o.timeout_ms),
            false,
            // `--mode hybrid` asked for the semantic leg; `auto` (the
            // default) may drop it.
            o.mode.as_deref() != Some("hybrid"),
        )
    })
}

fn hint_lines(v: &Value) -> Vec<String> {
    v.get("hints")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|h| {
            let reason = h.get("reason").and_then(Value::as_str)?;
            let cmd = h
                .get("cli")
                .or_else(|| h.get("command"))
                .and_then(Value::as_str)
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            Some(format!("{reason}{cmd}"))
        })
        .collect()
}

/// `xerj search` (plain, compact) when `prefetch` is false, `xerj prefetch`
/// when true. `args` are the arguments after the subcommand.
pub async fn run_search_cli(args: &[String], prefetch: bool) -> i32 {
    crate::trace::origin();
    let whole = crate::trace::span(if prefetch { "prefetch" } else { "search-cli" });
    let code = run_search_cli_inner(args, prefetch).await;
    whole.end();
    code
}

/// Fast (< 1 ms) conversational / shell-action / arithmetic follow-up gate for
/// `xerj prefetch` so non-search turns abstain with 0 B instead of injecting
/// unrelated code or docs. Never blocks explicit `xerj search`.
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

async fn run_search_cli_inner(args: &[String], prefetch: bool) -> i32 {
    // One search per process: start the staleness check beside it (see
    // `crate::start_search_staleness`).
    crate::STALENESS_BESIDE_SEARCH.store(true, std::sync::atomic::Ordering::Relaxed);
    let o = match parse(args, prefetch) {
        Ok(o) => o,
        Err(e) if prefetch => {
            eprintln!("xerj prefetch: {e}");
            return 0;
        }
        Err(e) => {
            eprintln!("xerj search: {e}\n\n{SEARCH_HELP}");
            return 2;
        }
    };
    if o.help {
        print!("{}", if prefetch { PREFETCH_HELP } else { SEARCH_HELP });
        return 0;
    }
    if o.query.is_empty() {
        if prefetch {
            return 0;
        }
        eprintln!("xerj search: a query is required.\n\n{SEARCH_HELP}");
        return 2;
    }
    if prefetch && is_non_search_prompt(&o.query) {
        return 0;
    }
    let base_url = o
        .url
        .clone()
        .or_else(|| std::env::var("XERJ_URL").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(xerj_common::localnode::default_url)
        .trim_end_matches('/')
        .to_string();
    if !prefetch {
        // Same as the old CLI (#3267): a stopped loopback node is started.
        xerj_common::localnode::ensure_for_cli("xerj search", &base_url);
    }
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
    let (auth, found) = resolve_auth(explicit, env_auth, &base_url);
    t.end();
    if let (Some(found), false) = (found, prefetch) {
        eprintln!(
            "xerj search: no --api-key/XERJ_API_KEY given; using the admin key at {} ({})",
            found.path.display(),
            found.provenance()
        );
    }
    let mut builder = node_http_builder(&base_url).timeout(Duration::from_secs(30));
    if o.timeout_ms > 0 {
        builder = builder.timeout(Duration::from_millis(o.timeout_ms));
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(e) if prefetch => {
            let _ = e;
            return 0;
        }
        Err(e) => {
            eprintln!("xerj search: {e}");
            return 1;
        }
    };
    let ctx = Ctx {
        client,
        base_url: base_url.clone(),
        auth,
    };
    if let Some(ns) = o.memory.as_deref() {
        // `xerj prefetch --memory NS` (parse() accepts --memory only for prefetch).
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
    // rg floor: a prefetch whose ranked search misses its time budget (a
    // busy node, a cold model) answers with the literal leg alone — lines
    // read from the files on disk — instead of printing nothing. Shared via
    // `floor::scope_shared` so `xerj_search` reuses this walk instead of
    // starting a second one.
    let lit_prefix = prefix_of(&o);
    let literal = match (prefetch && crate::floor::enabled(), lit_prefix.clone()) {
        (true, Some(prefix)) => Some(crate::floor::spawn_shared(
            base_url.clone(),
            crate::api_key_from_header(ctx.auth.clone()),
            prefix,
            o.query.clone(),
        )),
        _ => None,
    };
    let search_span = crate::trace::span("tool-call");
    let fut = crate::floor::scope_shared(
        lit_prefix.unwrap_or_default(),
        o.query.clone(),
        literal.clone(),
        crate::budget::scope(prefetch_policy(&o, prefetch), search_once(&ctx, &o)),
    );
    let reply = if o.timeout_ms > 0 {
        match tokio::time::timeout(Duration::from_millis(o.timeout_ms), fut).await {
            Ok(r) => r,
            Err(_) => Err(format!(
                "no reply within {} ms (--timeout-ms)",
                o.timeout_ms
            )),
        }
    } else {
        fut.await
    };
    search_span.end();
    let style = if prefetch {
        Style::Prefetch
    } else {
        Style::Search
    };
    // The ranked search failed, missed the budget or found nothing: the
    // literal page (started with it, so normally done by now; a short grace
    // keeps the prefetch near its budget) is printed instead of nothing.
    let empty = |v: &Value| {
        v.get("hits")
            .and_then(Value::as_array)
            .map_or(true, |h| h.is_empty())
    };
    let reply = match (reply, literal) {
        (r, Some(handle)) if r.as_ref().map_or(true, empty) => {
            let _t = crate::trace::span("literal-fallback");
            let lit = tokio::time::timeout(Duration::from_millis(LITERAL_GRACE_MS), handle)
                .await
                .ok()
                .flatten()
                .or_else(|| {
                    let q = o.query.clone();
                    crate::floor::scan_cwd_stage0(&q).map(std::sync::Arc::new)
                });
            match lit {
                Some(lit) if !lit.files.is_empty() => {
                    let mut v =
                        crate::floor::reply(&lit, o.size.unwrap_or(PREFETCH_DEFAULT_SIZE) as usize);
                    // The literal-only reply gets the same named-folder, filename, and sponge hygiene.
                    crate::compact::named_folders_first_entries(&mut v, &o.query);
                    crate::compact::demote_noise_sponges_entries(&mut v, &o.query);
                    crate::compact::boost_filename_matches_entries(&mut v, &o.query);
                    crate::compact::apply_not_found_abstention(&mut v, &o.query);
                    Ok(v)
                }
                _ => r,
            }
        }
        (reply, _) => reply,
    };
    match reply {
        Ok(v) => {
            let t = crate::trace::span("render");
            let text = render(&v, &label(style, &v, &scope_words(&o)), style, o.budget);
            t.end();
            if prefetch {
                if !text.is_empty() {
                    println!("{text}");
                }
                return 0;
            }
            let has_hits = !text.is_empty() && v.get("not_found") != Some(&Value::Bool(true));
            let is_no_index = v.get("hints").and_then(Value::as_array).is_some_and(|hs| {
                hs.iter().any(|h| {
                    let code = h.get("code").and_then(Value::as_str).unwrap_or("");
                    let reason = h.get("reason").and_then(Value::as_str).unwrap_or("");
                    code == "no_index"
                        || code == "index_not_found"
                        || reason.contains("no index matches")
                })
            });
            for line in hint_lines(&v) {
                // When a dirty working-tree overlay produced hits, suppress a
                // contradictory "none matched" zero-hits hint from the stale index.
                if has_hits && line.contains("none matched") {
                    continue;
                }
                eprintln!("xerj search: {line}");
            }
            if let Some(failed) = v.get("semantic_failed") {
                eprintln!("xerj search: the semantic leg failed, results are BM25 only: {failed}");
            }
            if !has_hits {
                // Never print `NOT FOUND` on stdout when no index exists for the
                // prefix: stderr already told the caller this is not a search result.
                if !is_no_index {
                    let reason = v
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("no matching documents");
                    println!(
                        "NOT FOUND: {:?} in {} ({})",
                        o.query,
                        scope_words(&o),
                        reason
                    );
                }
                return 1;
            }
            println!("{text}");
            0
        }
        Err(_) if prefetch => 0,
        Err(e) => {
            eprintln!("xerj search: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// A run without `--timeout-ms` (the rg gate's prefetch arm) measures
    /// the budget the Claude Code hooks pass: the npm hook and the help text
    /// say the same number (the Rust hook's constant is this one).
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
    fn options_parse_and_prefetch_defaults() {
        let o = parse(
            &a(&["--prefix", "ax", "-k", "3", "how", "does", "flush"]),
            false,
        )
        .unwrap();
        assert_eq!(o.query, "how does flush");
        assert_eq!(o.size, Some(3));
        assert_eq!(o.budget, 0);
        assert_eq!(o.timeout_ms, 0);
        let p = parse(&a(&["--budget=4000", "q  words\n"]), true).unwrap();
        assert_eq!(p.budget, 4000);
        assert_eq!(p.timeout_ms, PREFETCH_DEFAULT_TIMEOUT_MS);
        assert_eq!(p.size, Some(PREFETCH_DEFAULT_SIZE));
        assert_eq!(p.query, "q words");
        assert!(parse(&a(&["--bogus", "x"]), false).is_err());
        assert!(parse(&a(&["--prefix", "a", "--index", "b", "x"]), false).is_err());
        let m = parse(&a(&["--memory", "mem-ab12", "who", "owns"]), true).unwrap();
        assert_eq!(m.memory.as_deref(), Some("mem-ab12"));
        assert!(parse(&a(&["--memory", "n", "--prefix", "ax", "q"]), true).is_err());
        assert!(parse(&a(&["--memory", "n", "q"]), false).is_err());
        assert!(wants_raw_search(&a(&["--json", "x"])));
        assert!(wants_raw_search(&a(&["--full=300", "x"])));
        assert!(!wants_raw_search(&a(&["-k", "3", "x"])));
        assert_eq!(
            tool_args(&o),
            json!({"query": "how does flush", "prefix": "ax", "size": 3})
        );
    }

    fn reply() -> Value {
        json!({
            "search": "hybrid, embedder neural",
            "hits": [
                {"loc": "src/wal.rs:40", "def": "fn rotate", "lines": "38: /// Rotate.\n40: fn rotate() {\n41:     flush();"},
                {"loc": "docs/wal.md:7", "lines": "7: The WAL rotates at 64 MiB."},
                {"id": "ax-rows/3", "text": "a row"}
            ]
        })
    }

    #[test]
    fn search_render_keeps_locs_and_the_reply_order() {
        let v = reply();
        let s = render(&v, "head:", Style::Search, 0);
        // The one-line entry stays in its rank's place, as one row.
        assert_eq!(
            s,
            "head:\n\nsrc/wal.rs:40  (fn rotate)\n  38: /// Rotate.\n  40: fn rotate() {\n  41:     flush();\n\
             docs/wal.md:7  The WAL rotates at 64 MiB.\n[record ax-rows/3] a row"
        );
        let p = render(&v, "head:", Style::Prefetch, 0);
        assert!(p.contains("\nsrc/wal.rs  (fn rotate)\n"), "{p}");
    }

    /// rg gate: a promoted record file (one line) ranked first prints first.
    #[test]
    fn a_one_line_first_file_prints_first() {
        let v = json!({"hits": [
            {"loc": "fb/pointers.jsonl:12", "lines": "12: {\"id\":\"gh-1\"}"},
            {"loc": "docs/a.md:3", "lines": "2: a\n3: b"},
        ]});
        for style in [Style::Search, Style::Prefetch] {
            let s = render(&v, "head:", style, 6000);
            let a = s.find("fb/pointers.jsonl").unwrap();
            let b = s.find("docs/a.md").unwrap();
            assert!(a < b, "{s}");
        }
    }

    /// Prefetch: ten files, the first eight with their lines, files 9-10 as
    /// one row each.
    #[test]
    fn prefetch_shows_ten_files_and_rows_after_eight() {
        let hits: Vec<Value> = (0..10)
            .map(|i| json!({"loc": format!("src/f{i}.rs:5"), "lines": "4: a\n5: b"}))
            .collect();
        let v = json!({"hits": hits});
        let s = render(&v, "head:", Style::Prefetch, 6000);
        assert!(s.contains("src/f7.rs\n  4: a\n  5: b"), "{s}");
        assert!(s.contains("src/f8.rs:5  a"), "{s}");
        assert!(s.contains("src/f9.rs:5  a"), "{s}");
        assert!(!s.contains("src/f9.rs\n"), "{s}");
        assert_eq!(PREFETCH_DEFAULT_SIZE, 10);
    }

    #[test]
    fn a_budget_spent_on_the_first_files_still_names_every_file() {
        let block = (1..=12)
            .map(|n| format!("{n}: {}", "x".repeat(70)))
            .collect::<Vec<_>>()
            .join("\n");
        let hits: Vec<Value> = (0..8)
            .map(|i| json!({"loc": format!("src/file{i}.rs:{}", i + 1), "lines": block}))
            .collect();
        let v = json!({"search": "bm25", "hits": hits});
        let s = render(&v, "head:", Style::Prefetch, 2400);
        assert!(s.len() <= 2400, "{}", s.len());
        for i in 0..8 {
            assert!(
                s.contains(&format!("src/file{i}.rs")),
                "file{i} missing:\n{s}"
            );
        }
    }

    /// The shape that showed 6 of 10 files (rg gate, DEV-SYNTH syn-fb-05):
    /// a first file with 20 long lines, three short blocks, then one-row
    /// JSONL records. Width 250: the rows moved to "Other candidates" spent
    /// the reserve on their text; width 260: a later row printed in place
    /// after earlier ones had moved, and their locators had no room left.
    #[test]
    fn text_of_overflowed_rows_never_hides_a_later_file_of_the_page() {
        for width in [250, 260] {
            let long = (1..=20)
                .map(|n| format!("{n}: {}", "w".repeat(width)))
                .collect::<Vec<_>>()
                .join("\n");
            let short = "1: a\n2: b\n3: c".to_string();
            let mut hits = vec![json!({"loc": "big/raw.jsonl", "lines": long})];
            for i in 0..3 {
                hits.push(json!({"loc": format!("docs/d{i}.md:1"), "lines": short}));
            }
            for i in 0..6 {
                let rec = format!(
                    "{}: {{\"id\":\"r{i}\",\"text\":\"{}\"}}",
                    100 + i,
                    "t".repeat(170)
                );
                hits.push(
                    json!({"loc": format!("cat/c{i}/pointers.jsonl:{}", 100 + i), "lines": rec}),
                );
            }
            let v = json!({"search": "hybrid", "hits": hits, "more": ["m/x.md:3", "m/y.md:4"]});
            let s = render(&v, &"L".repeat(330), Style::Prefetch, 6000);
            assert!(s.len() <= 6000, "{width}: {}", s.len());
            assert!(s.contains("big/raw.jsonl\n  1: "), "{width}:\n{s}");
            for f in (0..6).map(|i| format!("cat/c{i}/pointers.jsonl")) {
                assert!(s.contains(&f), "{width}: {f} missing:\n{s}");
            }
        }
    }

    #[test]
    fn a_literal_reply_renders_with_its_own_label() {
        let v =
            json!({"search": "literal", "hits": [{"loc": "a.jsonl:9", "lines": "9: {\"k\":1}"}]});
        let l = label(Style::Prefetch, &v, "index prefix ax");
        assert!(l.starts_with("XERJ literal search"), "{l}");
        assert!(render(&v, &l, Style::Prefetch, 6000).contains("a.jsonl:9"));
    }

    #[test]
    fn the_budget_moves_later_files_to_candidates_and_never_overflows() {
        let v = reply();
        for budget in [30usize, 60, 90, 120, 200] {
            let s = render(&v, "head:", Style::Search, budget);
            assert!(s.len() <= budget, "{budget}: {} bytes\n{s}", s.len());
        }
        // Too small for even the label: nothing.
        assert_eq!(render(&v, "a long label line", Style::Search, 5), "");
        assert_eq!(render(&json!({"hits": []}), "x", Style::Search, 0), "");
    }

    #[test]
    fn the_prefetch_label_asks_for_verification() {
        let o = parse(&a(&["--prefix", "ax", "q w"]), true).unwrap();
        let l = label(Style::Prefetch, &reply(), &scope_words(&o));
        assert!(
            l.contains("index prefix ax, hybrid, embedder neural"),
            "{l}"
        );
        assert!(l.contains("Verify with Read"), "{l}");
    }
}
