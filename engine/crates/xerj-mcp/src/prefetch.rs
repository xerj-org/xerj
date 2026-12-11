//! `xerj prefetch`: the `xerj_search` answer for a prompt, sized for an
//! agent's first turn.
//!
//! It is what the Claude Code UserPromptSubmit hook runs before the first
//! turn (`xerj init --hooks`, packaging/npm/xerj): the whole prompt is sent
//! as one plain-string `xerj_search` (`call_tool_inner`, the tool path the
//! MCP server runs, so there is one ranking, not two), and the text answer
//! is printed under a label that says where it came from.
//!
//! Two budgets: bytes (default 6000) and time (default 4000 ms, the budget
//! the hooks pass). Under the time budget optional stages are cut rather
//! than the whole answer ([`crate::budget`]): the semantic leg (the page is
//! then BM25's), the hints a prefetch never prints. A ranked search that
//! still misses the budget, fails or finds nothing gets the rg floor's
//! literal page (lines read from the files on disk, `floor::reply`). With
//! neither it prints nothing and exits 0: a prefetch never blocks a prompt.
//! It never starts a node.
//!
//! Ported in rc.106 from the rc106-candidate3 `search_cli.rs` onto the
//! #3873 text answer: the compact-JSON rendering it printed there is not
//! the reply this release's `xerj_search` gives. `xerj search` keeps its
//! own output (#3881).

use std::time::Duration;

use serde_json::{json, Value};

use crate::{node_http_builder, resolve_auth, Ctx};

pub(crate) const PREFETCH_HELP: &str = "\
xerj prefetch — the xerj_search answer for a prompt, sized for an agent's first turn

USAGE:
    xerj prefetch [OPTIONS] \"<prompt or question>\"     (or the text on stdin with `-`)

Prints a short labelled answer (each file once: `─── path:line`, a passage
from the index, then other files as locators) or nothing. It fails open:
with neither a ranked nor a literal page (an unreachable node, no match
anywhere) it prints nothing and exits 0. It never starts a node. Used by
the Claude Code UserPromptSubmit hook (`xerj init --hooks`).

OPTIONS:
    --url <U>          node endpoint (default $XERJ_URL or the local node)
    --prefix <P>       index prefix (default \"ax\"); --index <I> for an index or pattern
    --auth <V>         Authorization header value (or $XERJ_AUTH / $XERJ_API_KEY)
    --api-key <K>      the same as --auth \"ApiKey <K>\"
    -k, --size <N>     files with a passage (default 5); up to 5 more follow as locators
    --mode <M>         auto (default) | bm25 | hybrid  (as xerj_search's `mode`)
    --budget <BYTES>   byte cap of the printed block (default 6000)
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
pub const PREFETCH_DEFAULT_BUDGET: usize = 6000;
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
             time). The lines below were read from the files on disk just now, as \"N: text\" \
             under each `─── path:line`, files holding the request's rarest words first. Verify \
             with Read before citing."
        )
    } else {
        format!(
            "XERJ index search for this request ({scope}). Each file once: `─── path:line`, then \
             a passage from the index as of its last run (`[on disk]`: lines read from the file \
             just now); `also:` names more files. Verify with Read before citing; open files only \
             for what is missing."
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
        "format": "compact",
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
    (!text.is_empty() && !text.starts_with("no match in ")).then(|| text.to_string())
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
    if o.query.is_empty() {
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
    let scope = scope_words(&o);
    let head = label(&scope, false);
    let Some(max_tokens) = answer_tokens(o.budget, &head) else {
        return 0;
    };
    // The rg floor's literal leg, started once: the search's text answer
    // fuses it (`floor::shared`), and it is the page printed when the
    // ranked search misses the budget.
    let literal = match (crate::floor::enabled(), prefix_of(&o)) {
        (true, Some(prefix)) => Some(crate::floor::spawn_shared(
            base_url.clone(),
            crate::api_key_from_header(ctx.auth.clone()),
            prefix,
            o.query.clone(),
        )),
        _ => None,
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
    if let Some(text) = result.as_ref().and_then(ranked_answer) {
        println!("{}", clip(&format!("{head}\n\n{text}"), o.budget));
        return 0;
    }
    // The ranked search failed, missed the budget or found nothing: the
    // literal page (started with it, so normally done by now; a short grace
    // keeps the prefetch near its budget) is printed instead of nothing.
    let Some(pending) = literal else {
        return 0;
    };
    let _t = crate::trace::span("literal-fallback");
    let lit = tokio::time::timeout(Duration::from_millis(LITERAL_GRACE_MS), pending)
        .await
        .ok()
        .flatten();
    let Some(lit) = lit.filter(|l| !l.files.is_empty()) else {
        return 0;
    };
    let head = label(&scope, true);
    let Some(max_tokens) = answer_tokens(o.budget, &head) else {
        return 0;
    };
    let pattern = pattern_of(&o);
    let text = crate::answer::render_literal(
        &lit,
        &crate::answer::AnswerRequest {
            surface: crate::answer::Surface::Search,
            format: crate::answer::Format::Compact,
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
                   "format": "compact", "max_tokens": 900})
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
        assert!(ranked.contains("Verify with Read"), "{ranked}");
        let literal = label("index prefix ax", true);
        assert!(literal.starts_with("XERJ literal search"), "{literal}");
        assert!(literal.contains("on disk"), "{literal}");
    }

    #[test]
    fn clip_keeps_a_char_boundary() {
        assert_eq!(clip("ab─c", 3), "ab");
        assert_eq!(clip("abc", 10), "abc");
    }
}
