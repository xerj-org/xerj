//! `xerj search "<query>"` — the binary as a query client.
//!
//! Reference coding is "index a repo, then retrieve the definition before you
//! write". Indexing is already one command (`xerj autoindex`); this makes the
//! retrieval side one command too, so the whole loop is the binary plus a
//! running node — no wrapper scripts. It detects a node the same way the
//! flagship path does (health-ping the ES-compat endpoint) and runs a
//! `multi_match` biased toward symbol definitions, printing a passage to read
//! rather than a JSON blob to parse.

use std::collections::BTreeSet;

use crate::esclient::Es;
use crate::staleness;
use serde_json::{json, Value};
use xerj_common::xccode::demote_catalog_noise;
use xerj_common::xccode::render::{
    collect_folder_contexts, render_answer, render_folder_contexts, AnswerFormat, AnswerHit,
    AnswerOpts, FolderContext,
};

const USAGE: &str = "\
xerj search — retrieve code from a running XERJ node (reference coding, no scripts)
Default ranking is lexical: it matches the words you typed, and it is not a neural reading of the code.

USAGE:
    xerj search [OPTIONS] \"<what you need, in plain words>\"

OPTIONS:
    --url <U>       node endpoint (default $XERJ_URL or http://localhost:9200)
    --prefix <P>    one index prefix to search (default \"ax\" — what `xerj autoindex` writes);
                    no comma lists
    --api-key <K>   Authorization (or $XERJ_API_KEY; --insecure nodes need none)
    -k <N>          number of files to print a passage for (default 5); up to 5
                    more files follow on one `also:` line. Each file prints once.
                    A non-number is a usage error, not a silent default
    --full <CHARS>  max characters of each passage to print (default 600, and at
                    most 6 lines; any other value lifts the line cut)
    --json          print the raw response instead of formatted passages
    --leant-passage LeanT wire with 1-space verbatim passages (default; spec:
                    https://leant.org/spec, tools/xerj-code/LEANT.md;
                    legacy alias: --leane-passage)
    --leant         LeanT locator lines only (`ok <path:line> : <kind>`, no passages;
                    legacy alias: --leane)
    --text, --prose legacy box-drawing prose output (`─── path:line`)
    --meatl         one MEATL line per file instead of passages:
                    @ok f=<path:line> kind=<kind> (grammar: tools/xerj-code/MEATL.md)
    --meatl-passage the same lines with the short passage in p=\"...\", so no
                    second read is needed
    --all-terms-first
                    rank passages that contain every query word first, then fill
                    the page from the usual any-word ranking (opt-in, #3007)

EXAMPLE:
    xerj --insecure -d ./.xerj-data &                 # a node, running
    xerj autoindex ref/sled                           # index once
    xerj search \"fsync the WAL segment on rotation\"    # one line in, a passage out

SEE ALSO:
    xerj def <symbol>    exact go-to-definition when you already know the name

When the autoindex catalog records a folder on this machine for --prefix and a
file there is newer than the last index, or an indexed file has been removed,
the command prints the last index time and a reindex command, then prints the
passages. The check stats at most 4096 entries, stops after 100ms, and skips
hidden and ignored paths.

EXIT CODES:
    0 passages printed (--json: the response, with or without hits)
    1 nothing matched, no index under --prefix, or the query failed
    2 usage error, or no node answered
";

/// Extract the `_passage` snippet from a hit. The engine returns it under
/// `fields._passage` as an array whose first element is either a plain string
/// or an object carrying the text — tolerate both shapes rather than betting
/// on one (the shape has already bitten one external client).
pub(crate) fn passage_text(hit: &Value) -> Option<String> {
    let first = hit.pointer("/fields/_passage/0")?;
    match first {
        Value::String(s) => Some(s.clone()),
        Value::Object(o) => {
            if matches!(
                o.get("field").and_then(Value::as_str),
                Some("name" | "title" | "defs")
            ) && hit
                .pointer("/_source/code")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                return None;
            }
            o.get("text")
                .or_else(|| o.get("passage"))
                .or_else(|| o.get("snippet"))
                .and_then(Value::as_str)
                .map(str::to_string)
        }
        _ => None,
    }
}

/// `xerj search` has no mode flag. `--mode semantic` and `--mode hybrid`
/// belong to `xerj code`. Saying "unexpected argument" and dumping USAGE
/// hides that, and it hides that those modes embed with the index's own
/// embedder, which is lexical feature hashing for an index built before
/// rc.106 or on a node started with `--embed-mode lexical`.
pub(crate) fn search_mode_refusal(asked: &str) -> String {
    let which = if asked.is_empty() {
        String::new()
    } else {
        format!(" ({asked})")
    };
    format!(
        "xerj search: no --mode{which}. This command always sends a lexical query. \
         xerj code --mode semantic and xerj code --mode hybrid are the commands that take a mode; \
         they embed with the index's own embedder: the neural model for an index an rc.106 node built \
         while its model loaded (or one started with --embed-mode neural), lexical feature hashing \
         for an older index or one pinned lexical."
    )
}

/// #2458: an unknown flag got "unexpected argument" followed by the whole
/// USAGE, and an agent read the help dump as the answer and gave up. Name the
/// flag on one line, and point the names agents guess first at the real one.
pub(crate) fn unknown_flag_refusal(flag: &str) -> String {
    let name = flag.split_once('=').map_or(flag, |(name, _)| name);
    let hint = match name {
        "--index" | "--indices" | "-i" => {
            " Use --prefix <P> to choose the indices: it searches <P>-* (default \"ax\")."
        }
        "--max-hits" | "--size" | "--limit" | "--top" | "--top-k" | "-n" => {
            " Use -k <N> for the number of passages (default 5)."
        }
        _ => "",
    };
    format!("xerj search: unknown flag '{name}'.{hint} Run `xerj search --help` for every option.")
}

/// One line for the human printer when the node says this lexical query
/// scored a `semantic_text` field and did not consult the embedding.
///
/// The response already carries `_xerj.hints[].reason`, which tells the
/// caller to POST a `semantic` query. That reason is the wrong sentence for
/// `xerj search`: this command has no semantic mode. `--json` returns the
/// hint unchanged.
pub(crate) fn lexical_semantic_note(resp: &Value) -> Option<&'static str> {
    let hints = resp.pointer("/_xerj/hints")?.as_array()?;
    let flagged = hints
        .iter()
        .any(|hint| hint.get("code").and_then(Value::as_str) == Some("lexical_on_semantic_text"));
    flagged.then_some(
        "xerj search: these hits are lexical; this command does not consult the embedding.",
    )
}

/// The node endpoint that names the embedder this process runs (#487). It is
/// the same read `xerj autoindex` makes before a semantic run, and it carries
/// no model path, URL or key.
pub const EMBED_IDENTITY_PATH: &str = "/v1/embedding/identity";

/// [`EMBED_IDENTITY_PATH`] scoped to the indexes a search ran on:
/// `?index=<pattern>` (rc.106). From rc.106 a node's `auto` gives NEW indexes
/// the neural model while every index built earlier keeps the embedder it
/// recorded, so the node-wide answer can say `neural` for an index that
/// embeds with lexical hashing. The scoped answer is the searched indexes'
/// own embedder (lexical if any of them is), and `backend: null` when none
/// of them has a `semantic_text` field. A node before rc.106 ignores the
/// parameter and answers for the node, which then described every index.
pub fn embed_identity_path_for(pattern: &str) -> String {
    let mut path = format!("{EMBED_IDENTITY_PATH}?index=");
    for byte in pattern.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' | b',' => {
                path.push(byte as char)
            }
            other => path.push_str(&format!("%{other:02X}")),
        }
    }
    path
}

/// `_xerj.hints` code for a natural-language query on a lexical node (#2513).
pub const LEXICAL_EMBEDDER_HINT: &str = "lexical_embedder";

/// The embedder backend out of a `GET /v1/embedding/identity` body
/// (`lexical`, `neural`, `proxy`, `onnx-experimental`). An error body, an old
/// node without the endpoint, or a malformed answer is `None`: the caller then
/// states nothing rather than guessing the default.
pub fn embed_mode_from_identity(body: &Value) -> Option<String> {
    let backend = body.pointer("/data/backend")?.as_str()?.trim();
    let known = !backend.is_empty()
        && backend.len() <= 32
        && backend
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    known.then(|| backend.to_string())
}

/// Shared with the result-ranking passes in `xerj_common` (#2513).
pub use xerj_common::code_query::looks_natural_language;

/// The hint reason for `tool` when a natural-language query ran while the
/// node embeds with lexical feature hashing.
///
/// `xerj search` and a plain `xerj_search` send a keyword query whatever the
/// embedder is; the semantic and hybrid tools embed the query, and on this
/// node that embedding is also word based. Both cases say what to do next.
pub fn lexical_embedder_reason(tool: &str) -> String {
    let what = match tool {
        "xerj_semantic_search" | "xerj_hybrid_search" => {
            "This index embeds with lexical feature hashing (embed_mode: lexical), so the \
             vector leg matched shared words, not meaning."
        }
        _ => {
            "This is a keyword search, and these indexes embed with lexical feature hashing \
             (embed_mode: lexical), so semantic and hybrid search would also match words, \
             not meaning."
        }
    };
    format!(
        "{what} A natural-language question finds the passage only when it shares words with \
         it: use the words and identifiers the target text uses, or `xerj def <Symbol>` / \
         xerj_def for a definition. Meaning-based matching needs a re-index with the neural \
         embedder: from rc.106 a new index gets it by default when the node can load the model \
         (`xerj autoindex <folder> --fresh --prefix <new>`), or start the node with \
         --embed-mode neural."
    )
}

/// Add `_xerj.embed_mode` to a search response, and one
/// [`LEXICAL_EMBEDDER_HINT`] entry when `query` reads as natural language and
/// the node is lexical (#2513). `mode` is `None` when the node did not say;
/// then nothing is added. A response that is not a JSON object is left alone.
pub fn attach_embed_mode(resp: &mut Value, mode: Option<&str>, query: Option<&str>, tool: &str) {
    let Some(mode) = mode else {
        return;
    };
    let Some(obj) = resp.as_object_mut() else {
        return;
    };
    let xerj = obj.entry("_xerj").or_insert_with(|| json!({}));
    let Some(xerj) = xerj.as_object_mut() else {
        return;
    };
    xerj.insert("embed_mode".into(), json!(mode));
    if mode != "lexical" || !query.is_some_and(looks_natural_language) {
        return;
    }
    let hints = xerj.entry("hints").or_insert_with(|| json!([]));
    let Some(hints) = hints.as_array_mut() else {
        return;
    };
    if hints
        .iter()
        .any(|h| h.get("code").and_then(Value::as_str) == Some(LEXICAL_EMBEDDER_HINT))
    {
        return;
    }
    hints.push(json!({
        "code": LEXICAL_EMBEDDER_HINT,
        "reason": lexical_embedder_reason(tool),
    }));
}

/// The one stderr line `xerj search` prints for the same case.
pub(crate) fn lexical_embedder_line(resp: &Value) -> Option<&'static str> {
    let hints = resp.pointer("/_xerj/hints")?.as_array()?;
    hints
        .iter()
        .any(|h| h.get("code").and_then(Value::as_str) == Some(LEXICAL_EMBEDDER_HINT))
        .then_some(
            "xerj search: keyword match on lexical indexes (embed_mode: lexical). A question \
             finds a passage only through shared words; use the words or identifiers the code \
             uses, or `xerj def <Symbol>`.",
        )
}

/// Text to print for one hit.
///
/// Passage first, then the symbol `code`, then the stored text around the
/// matched line. When there is none of these, a section `heading` or
/// document `title` is what the header would otherwise sit on top of — a
/// blank block.
pub(crate) fn hit_display_text(hit: &Value) -> Option<String> {
    if let Some(text) = passage_text(hit) {
        return Some(text);
    }
    let src = hit.get("_source")?;
    let field = |key: &str| {
        src.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    field("code")
        .or_else(|| xerj_common::xccode::passage::matched_text(hit))
        .or_else(|| field("heading"))
        // A code file's title is its path, which the header already says.
        .or_else(|| field("title").filter(|title| *title != hit_path(hit)))
}

/// True when the query looks like a single code identifier (`IOSIntfLine`,
/// `euler_to_rotationmatrix`) rather than a plain-words phrase — the case
/// where `xerj def` is the better tool.
pub(crate) fn is_identifier(q: &str) -> bool {
    !q.is_empty()
        && !q.contains(char::is_whitespace)
        && q.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Whether a zero-hit `xerj search` should point at `xerj def`.
///
/// [`is_identifier`] stays the narrower predicate `xerj def` uses to shape
/// its query. This one also accepts a qualified name (`Tree::flush`): a
/// search that misses still reads as "try def", without changing how def
/// ranks that name. A phrase and a `path/file.rs` do not.
pub(crate) fn suggests_def(q: &str) -> bool {
    if is_identifier(q) {
        return true;
    }
    !q.is_empty()
        && !q.contains(char::is_whitespace)
        && !q.contains('/')
        && q.chars().any(|c| c.is_alphabetic())
        && q.contains(':')
        && q.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == ':')
}

pub(crate) use xerj_common::code_query::{
    field_lookup_ok, mapped_property_names, numeric_property_names, weighted_query_fields,
};
/// The mapping-aware query body is shared with the `xerj_search` MCP tool
/// (#1961); the implementation lives in `xerj_common::code_query` so the two
/// surfaces cannot drift again (#1601/#1602).
pub use xerj_common::code_query::{search_query_body, search_query_body_for_mapping};

/// Extract the 1-based starting line number from `fields._passage[0].ordinal`
/// when `_passage` comes from a document body field (ignoring synthetic
/// single-line or symbol-list metadata fields such as `defs` or `title`).
///
/// Only valid for LEXICAL passages, where the engine defines `ordinal` as
/// the zero-based line index (`PassageMatch` in xerj-query). On a semantic
/// hit it is a chunk ordinal instead; `xerj search` and `xerj def` send
/// lexical queries only, so every passage they render is lexical.
pub(crate) fn passage_line(hit: &Value) -> Option<u64> {
    let first = hit.pointer("/fields/_passage/0")?.as_object()?;
    if matches!(
        first.get("field").and_then(Value::as_str),
        Some("defs" | "title" | "name")
    ) {
        return None;
    }
    first.get("ordinal").and_then(Value::as_u64).map(|o| o + 1)
}

/// Every hit's printed location (#2644). When the hits come from two or
/// more indexed folders, each is led by its folder: `pdf/SKILL.md:3` alone
/// does not say whether it is the Claude or the Codex copy. Hits from one
/// folder print as before, however many folders the catalog holds.
pub(crate) fn hit_locations(
    hits: &[Value],
    roots: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    let found: Vec<Option<&str>> = hits
        .iter()
        .map(|h| {
            h.get("_index")
                .and_then(Value::as_str)
                .and_then(|index| staleness::root_of_index(roots, index))
        })
        .collect();
    let folders: BTreeSet<&str> = found.iter().flatten().copied().collect();
    hits.iter()
        .zip(&found)
        .map(|(h, root)| {
            let loc = hit_location(h);
            match root {
                Some(root) if folders.len() > 1 => display_join(root, &loc),
                _ => loc,
            }
        })
        .collect()
}

/// A stored root as a person would type it. Windows roots are stored in
/// their `\\?\` form, which most programs will not open.
pub(crate) fn display_root(root: &str) -> String {
    if let Some(rest) = root.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = root.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        root.to_string()
    }
}

/// A hit's location led by its indexed folder, as `xerj search` prints it
/// when the hits come from two or more folders (#2644). The MCP answer uses
/// it for the same case.
pub fn folder_location(root: &str, loc: &str) -> String {
    display_join(root, loc)
}

/// `root` joined with a hit's location (`/` separated) in the root's own separator.
fn display_join(root: &str, loc: &str) -> String {
    let root = display_root(root);
    if root.starts_with(r"\\") || root.get(1..3) == Some(r":\") {
        format!(
            "{}\\{}",
            root.trim_end_matches('\\'),
            loc.replace('/', "\\")
        )
    } else {
        format!("{}/{}", root.trim_end_matches('/'), loc)
    }
}

/// Format the header token for a search or definition hit.
///
/// A source line wins (`path:line`). A PDF page or a notebook cell is cited
/// as `path page N` / `path cell N` — never as `:1` from a passage ordinal of
/// 0, which is a chunk or a section start, not a line. A body passage with no
/// page and no cell still uses the 1-based lexical ordinal.
pub(crate) fn hit_location(hit: &Value) -> String {
    let src = hit.get("_source").unwrap_or(&Value::Null);
    let path = src
        .get("ax_path")
        .or_else(|| src.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    // #2266: the line of the matched term, when the response was annotated.
    // `start_line` / `line` stay the passage or declaration start.
    if let Some(n) = hit
        .get("match_line")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
    {
        return xerj_common::xccode::passage::cite_path_line(path, n);
    }
    if let Some(n) = src
        .get("line")
        .or_else(|| src.get("start_line"))
        .and_then(Value::as_u64)
    {
        return xerj_common::xccode::passage::cite_path_line(path, n);
    }
    let page = hit
        .pointer("/fields/_passage/0/page")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .or_else(|| src.get("page").and_then(Value::as_u64).filter(|n| *n > 0));
    if let Some(n) = page {
        return format!("{path} page {n}");
    }
    if let Some(n) = src.get("cell").and_then(Value::as_u64).filter(|n| *n > 0) {
        return format!("{path} cell {n}");
    }
    // A row of a JSONL/CSV/JSON/YAML/spreadsheet file is one record: the
    // passage ordinal counts lines of that record's own text, not of the
    // file, so `rows.jsonl:1` named a different row for every hit (#1934).
    // Cite the record by its locator instead (a byte offset or a row number).
    if let Some(loc) = record_locator(src) {
        return format!("{path}#{loc}");
    }
    match passage_line(hit) {
        Some(n) => xerj_common::xccode::passage::cite_path_line(path, n),
        None => path.to_string(),
    }
}

/// The `ax_locator` of a record that is one row or element of a data file,
/// where a passage ordinal is not a file line: `b<byte offset>` (JSONL rows,
/// log records, byte-addressed chunks), `r<N>` (CSV rows), `row<N>` (HTML
/// table rows), `<sheet>!r<N>` (spreadsheet rows), `<key>:e<N>` (JSON array
/// elements) and `d<N>` / `d<N>e<N>` (YAML documents). Whole files (`file`),
/// code records and prose sections are left to the line logic.
fn record_locator(src: &Value) -> Option<&str> {
    let loc = src.get("ax_locator").and_then(Value::as_str)?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let yaml = loc
        .strip_prefix('d')
        .is_some_and(|rest| match rest.split_once('e') {
            Some((doc, elem)) => digits(doc) && digits(elem),
            None => digits(rest),
        });
    let row = ["b", "r", "row"]
        .iter()
        .any(|p| loc.strip_prefix(p).is_some_and(digits));
    let sheet_row = loc.rsplit_once("!r").is_some_and(|(_, n)| digits(n));
    let element = loc.rsplit_once(":e").is_some_and(|(_, n)| digits(n));
    (row || yaml || sheet_row || element).then_some(loc)
}

/// A line an agent can cite: `_source.line` / `start_line`, else a lexical
/// passage ordinal. A `defs` / `title` / `name` passage has none.
pub(crate) fn citable_line(hit: &Value) -> Option<u64> {
    let src = hit.get("_source").unwrap_or(&Value::Null);
    src.get("line")
        .or_else(|| src.get("start_line"))
        .and_then(Value::as_u64)
        .or_else(|| passage_line(hit))
}

pub(crate) fn hit_path(hit: &Value) -> String {
    hit.get("_source")
        .and_then(|src| src.get("ax_path").or_else(|| src.get("path")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Move a no-line hit to just after the last lined hit on the same path.
///
/// A `defs` catalog for `src/lib.rs` can outscore `src/lib.rs:255` because the
/// phrase boost is on the symbol list, not the declaration. An agent that
/// cites the first header then cites a file with no line. Other paths keep
/// their relative order, and a bare hit whose path has no lined sibling stays
/// where the score put it. This does not demote `defs` hits as a class: that
/// phrase clause is what ranks the defining file first.
pub(crate) fn prefer_citable_line_on_the_same_path(hits: &mut [Value]) {
    let mut last_lined: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, hit) in hits.iter().enumerate() {
        let path = hit_path(hit);
        if path.is_empty() {
            continue;
        }
        if citable_line(hit).is_some() {
            last_lined.insert(path, i);
        }
    }
    if last_lined.is_empty() {
        return;
    }
    let mut bare_of_mixed: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, hit) in hits.iter().enumerate() {
        let path = hit_path(hit);
        if last_lined.contains_key(&path) && citable_line(hit).is_none() {
            bare_of_mixed.entry(path).or_default().push(i);
        }
    }
    if bare_of_mixed.is_empty() {
        return;
    }
    let mut order = Vec::with_capacity(hits.len());
    for (i, hit) in hits.iter().enumerate() {
        let path = hit_path(hit);
        if bare_of_mixed
            .get(&path)
            .is_some_and(|idxs| idxs.contains(&i))
        {
            continue;
        }
        order.push(i);
        if last_lined.get(&path) == Some(&i) {
            if let Some(bares) = bare_of_mixed.get(&path) {
                order.extend(bares.iter().copied());
            }
        }
    }
    debug_assert_eq!(order.len(), hits.len());
    if order.iter().enumerate().all(|(n, i)| n == *i) {
        return;
    }
    let original = hits.to_vec();
    for (dest, src) in order.into_iter().enumerate() {
        hits[dest] = original[src].clone();
    }
}

/// How many hits to fetch before the local test/example penalty trims to `k`.
///
/// The extra window is the one `xerj def` uses, so an implementation just
/// outside the engine's top `k` can outrank a higher-BM25 test file. The
/// query stays a plain bool: a `function_score` wildcard on `ax_path` is the
/// path `xerj def` already measured at 422ms against 6ms.
pub fn search_fetch_size(k: usize) -> usize {
    crate::def::def_collect_size(k)
}

/// Order a plain-word search page.
///
/// On a code corpus, [`crate::def::penalize_demoted_paths`] halves the score
/// of test/example/fuzz/bench paths and the page is trimmed back to `page`
/// after the existing same-path and catalog passes. A prose corpus skips
/// the penalty and the trim — the node was asked for `page` hits already.
///
/// Returns whether `xerj_common::code_rank` reordered the page (a question
/// whose fetched hits are mostly code); its `_score`s then fall in page order.
pub(crate) fn rank_plain_search_hits(
    hits: &mut Vec<Value>,
    code_corpus: bool,
    page: usize,
    query: &str,
) -> bool {
    // A question on a code corpus is ordered by what each passage holds
    // (`xerj_common::code_rank`): coverage of the question inside a
    // ten-line window, the path, the engine's order, and a penalty on
    // test/doc/generated paths. That pass replaces the two below for a
    // question; a lookup, or a page that is mostly docs or mail, returns
    // `false` there and keeps them.
    let reranked = code_corpus && xerj_common::code_rank::rerank_question_hits(hits, query);
    if reranked {
        // Ordered above.
    } else if code_corpus {
        crate::def::penalize_demoted_paths_for_query(hits, query);
        // README/docs/demo/icon hits behind implementation for a question
        // (#2513), then the sparse-definition pass. The same entry point
        // the `xerj_search` MCP tool calls.
        xerj_common::xccode::render::demote_sparse_definition_hits(hits, query);
    } else {
        // A one-word symbol (`type Token`) must not stay ahead of a hit
        // that covers more terms of a multi-term question (#2327). One-token
        // lookups are unchanged inside that pass. A prose corpus is all
        // documentation, so the doc-path penalty does not apply.
        xerj_common::xccode::render::demote_sparse_definitions(hits, query);
    }
    prefer_citable_line_on_the_same_path(hits);
    let mut ordered = demote_catalog_noise(std::mem::take(hits));
    xerj_common::code_query::demote_noise_sponges(&mut ordered, query);
    if code_corpus {
        ordered.truncate(page);
    }
    if reranked {
        xerj_common::code_rank::settle_scores(&mut ordered);
    }
    *hits = ordered;
    reranked
}

/// Fill a short all-terms page (#3007) from the plain any-term body.
///
/// The first tier keeps its order; fallback hits it already holds are
/// skipped. `_xerj.all_terms_first` records how many hits came from each
/// tier, so a `--json` reader can tell the tiers apart.
fn fill_from_any_term_tier(
    es: &Es,
    pattern: &str,
    body: &Value,
    resp: &mut Value,
    code_corpus: bool,
    k: usize,
    query: &str,
) -> anyhow::Result<()> {
    let first: Vec<Value> = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let merged = if first.len() < k {
        let mut fallback_resp = es.search_without_savings(pattern, body)?;
        let mut fallback: Vec<Value> = fallback_resp
            .pointer_mut("/hits/hits")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        rank_plain_search_hits(&mut fallback, code_corpus, k, query);
        if let (Some(slot), Some(total)) = (
            resp.pointer_mut("/hits/total"),
            fallback_resp.pointer("/hits/total"),
        ) {
            *slot = total.clone();
        }
        xerj_common::code_query::merge_tiered_hits(&first, &fallback, k)
    } else {
        first.clone()
    };
    let first_count = first.len().min(merged.len());
    let any_term = merged.len() - first_count;
    if let Some(slot) = resp.pointer_mut("/hits/hits") {
        *slot = Value::Array(merged);
    }
    if let Some(obj) = resp.as_object_mut() {
        let xerj = obj.entry("_xerj").or_insert_with(|| json!({}));
        if let Some(xerj) = xerj.as_object_mut() {
            xerj.insert(
                "all_terms_first".into(),
                json!({ "all_terms": first_count, "any_term": any_term }),
            );
        }
    }
    Ok(())
}

/// `ax_locator` of the record that holds a whole code file's text (`body`,
/// `defs`); its symbols are separate records with `name` and `impl`.
const FILE_BODY_LOCATOR: &str = "code";

/// Most file-body hits on one page whose symbols are looked up (#3378).
const CARD_COLLAPSE_MAX_PATHS: usize = 5;

/// Symbol records read back per page, across those paths.
const CARD_COLLAPSE_SYMBOL_FETCH: usize = 64;

/// Fewest query terms a symbol body must hold to stand in for its file.
const CARD_COLLAPSE_MIN_TERMS: usize = 2;

fn is_file_body_hit(hit: &Value) -> bool {
    hit.pointer("/_source/ax_locator").and_then(Value::as_str) == Some(FILE_BODY_LOCATOR)
}

fn hit_key(hit: &Value) -> (String, String) {
    let s = |p: &str| hit.get(p).and_then(Value::as_str).unwrap_or("").to_string();
    (s("_index"), s("_id"))
}

/// Paths of file-body hits that are not already behind a symbol of the same
/// file, in page order, at most [`CARD_COLLAPSE_MAX_PATHS`].
fn file_body_paths_to_collapse(hits: &[Value]) -> Vec<String> {
    let mut symbol_seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<String> = Vec::new();
    for hit in hits {
        let path = hit_path(hit);
        if path.is_empty() {
            continue;
        }
        if is_file_body_hit(hit) {
            if !symbol_seen.contains(&path) && !out.contains(&path) {
                out.push(path);
            }
        } else if hit.pointer("/_source/name").is_some() || hit.pointer("/_source/kind").is_some() {
            symbol_seen.insert(path);
        }
        if out.len() >= CARD_COLLAPSE_MAX_PATHS {
            break;
        }
    }
    out
}

/// A best symbol must outscore the next symbol of its file by this factor.
const CARD_COLLAPSE_MARGIN: f64 = 1.2;

/// A symbol whose body names this many other candidate symbols of its file
/// is a dispatcher (`main` building a command table), not an answer.
const CARD_COLLAPSE_HUB_NAMES: usize = 2;

/// One query for the symbol records of `paths`. Each content term is one
/// clause (a BM25 `match` on the symbol body `impl`, or the exact `name`), and
/// a symbol must hold [`CARD_COLLAPSE_MIN_TERMS`] of them. `name` and `impl`
/// are read back for the dispatcher check; `impl` is dropped before display.
fn symbols_by_term_coverage_body(paths: &[String], terms: &[&str], source: &Value) -> Value {
    let per_term: Vec<Value> = terms
        .iter()
        .map(|term| {
            json!({ "bool": { "should": [
                { "match": { "impl": term } },
                { "term": { "name": { "value": term, "boost": 2.0 } } }
            ] } })
        })
        .collect();
    let mut fields: Vec<Value> = source.as_array().cloned().unwrap_or_default();
    for extra in ["name", "impl"] {
        if !fields.iter().any(|f| f.as_str() == Some(extra)) {
            fields.push(json!(extra));
        }
    }
    json!({
        "size": CARD_COLLAPSE_SYMBOL_FETCH,
        "query": { "bool": {
            "filter": [
                { "terms": { "ax_path": paths } },
                { "exists": { "field": "name" } }
            ],
            "should": per_term,
            "minimum_should_match": CARD_COLLAPSE_MIN_TERMS
        } },
        "_source": fields,
        "fields": ["_passage"]
    })
}

fn source_str<'a>(hit: &'a Value, field: &str) -> &'a str {
    hit.pointer(&format!("/_source/{field}"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// True when `body` holds `name` as a whole identifier.
fn names_identifier(body: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    body.match_indices(name).any(|(at, _)| {
        let before = body[..at].chars().next_back();
        let after = body[at + name.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

/// Put the best symbol of a file ahead of that file's body hit (#3378).
///
/// The file-body record holds every word of the file, so a question whose
/// words sit in one function ranked the whole file first, and its passage
/// line pointed at whatever region matched the most words (a field report saw
/// `repo_list` cited for a question about `cmd_commit`). The symbol records
/// could not compete: `xerj search` does not name `impl` on a code corpus
/// (#916, #1705).
///
/// `symbols` are the symbol records of those files with the engine's score.
/// Per path, a symbol whose body names [`CARD_COLLAPSE_HUB_NAMES`] other
/// candidates is a dispatcher and is skipped. The best remaining symbol is
/// moved (or inserted) right before the file-body hit when it outscores the
/// next one by [`CARD_COLLAPSE_MARGIN`]; a closer call leaves the page as the
/// engine ranked it. The file hit stays, right after its symbol. Returns how
/// many symbols were placed.
pub(crate) fn place_best_symbol_before_file_body(
    hits: &mut Vec<Value>,
    symbols: &[Value],
) -> usize {
    let score = |h: &Value| h.get("_score").and_then(Value::as_f64).unwrap_or(0.0);
    let mut by_path: std::collections::HashMap<String, Vec<&Value>> =
        std::collections::HashMap::new();
    for sym in symbols {
        let path = hit_path(sym);
        if !path.is_empty() {
            by_path.entry(path).or_default().push(sym);
        }
    }
    let mut placed = 0;
    for path in file_body_paths_to_collapse(hits) {
        let Some(cands) = by_path.get_mut(&path) else {
            continue;
        };
        cands.sort_by(|a, b| score(b).total_cmp(&score(a)));
        let names: Vec<&str> = cands.iter().map(|c| source_str(c, "name")).collect();
        let answers: Vec<&Value> = cands
            .iter()
            .copied()
            .filter(|c| {
                let own = source_str(c, "name");
                let body = source_str(c, "impl");
                let named = names
                    .iter()
                    .filter(|n| **n != own && names_identifier(body, n))
                    .count();
                named < CARD_COLLAPSE_HUB_NAMES
            })
            .collect();
        let Some(sym) = answers.first().copied() else {
            continue;
        };
        if answers
            .get(1)
            .is_some_and(|next| score(sym) < CARD_COLLAPSE_MARGIN * score(next))
        {
            continue;
        }
        let Some(card_at) = hits
            .iter()
            .position(|h| is_file_body_hit(h) && hit_path(h) == path)
        else {
            continue;
        };
        let key = hit_key(sym);
        let mut moved = match hits.iter().position(|h| hit_key(h) == key) {
            Some(at) if at < card_at => continue,
            Some(at) => hits.remove(at),
            None => sym.clone(),
        };
        // `--json` keeps descending scores: the file hit's score. The body
        // read for the dispatcher check is not part of the page.
        if let Some(obj) = moved.as_object_mut() {
            obj.insert("_score".into(), json!(score(&hits[card_at])));
            obj.insert(
                "_xerj_symbol_of_file".into(),
                json!({ "reason": "best symbol of a matching file (#3378)" }),
            );
            if let Some(src) = obj.get_mut("_source").and_then(Value::as_object_mut) {
                src.remove("impl");
            }
        }
        hits.insert(card_at, moved);
        placed += 1;
    }
    placed
}

/// Read the symbols of the file-body hits on the page and place each file's
/// best one ahead of it ([`place_best_symbol_before_file_body`]). A question
/// of fewer than three content terms is a lookup and is left alone, and so is
/// a failed read: the page stays as the engine ranked it.
pub(crate) fn collapse_file_bodies_into_symbols(
    es: &Es,
    pattern: &str,
    body: &Value,
    hits: &mut Vec<Value>,
    query: &str,
    page: usize,
) {
    let shaped = xerj_common::code_query::normalize_code_search_query(query);
    let terms: Vec<&str> = shaped.split_whitespace().collect();
    if terms.len() < 3 {
        return;
    }
    let paths = file_body_paths_to_collapse(hits);
    if paths.is_empty() {
        return;
    }
    // Only the indices holding those file records: their symbols live beside
    // them, and another index under the pattern may not map `impl`.
    let mut indices: Vec<&str> = hits
        .iter()
        .filter(|h| is_file_body_hit(h) && paths.contains(&hit_path(h)))
        .filter_map(|h| h.get("_index").and_then(Value::as_str))
        .collect();
    indices.sort_unstable();
    indices.dedup();
    let target = if indices.is_empty() {
        pattern.to_string()
    } else {
        indices.join(",")
    };
    let source = body.get("_source").cloned().unwrap_or(Value::Null);
    let req = symbols_by_term_coverage_body(&paths, &terms, &source);
    let Ok(resp) = es.search_without_savings(&target, &req) else {
        return;
    };
    let symbols = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if place_best_symbol_before_file_body(hits, &symbols) > 0 {
        hits.truncate(page);
    }
}

/// What the node held when a search or def returned no hits.
///
/// `None` means that read failed. An empty `Some` is a real answer.
pub(crate) struct CorpusSnapshot {
    /// Indices matching `{prefix}-*`.
    pub under_prefix: Option<Vec<String>>,
    /// Non-system indices other than the autoindex catalog.
    pub all_indices: Option<Vec<String>>,
    /// `prefix` values on catalog run documents.
    pub catalog_prefixes: Option<Vec<String>>,
    /// Whether a catalog run document names this prefix: written at the end
    /// of a run, so `Some(false)` means no run under it has finished yet.
    pub finished_run: Option<bool>,
    /// Whether every index under the prefix maps autoindex's provenance
    /// fields, which it creates them with. Read only when `finished_run` is
    /// `Some(false)`; `None` otherwise or when the read failed.
    pub autoindex_mapped: Option<bool>,
}

/// Exit code of `xerj search` and `xerj def` when the printed result has no
/// passage: the prefix names no index, or the query matched nothing.
pub const EXIT_NO_MATCH: i32 = 1;

/// Lines to print, and the process exit code, when `xerj search` or
/// `xerj def` has no hits.
///
/// The exit code is always [`EXIT_NO_MATCH`]. A prefix that matches no index
/// names the prefixes already on the node, in that same line. The line says it is not a search result:
/// it returns before any query runs, and a one-line reading of "no indices
/// named …" was taken for an instant empty search (#2321). The
/// `xerj autoindex <folder>` hint is only for a node whose catalog and index
/// list are both empty — a miss against a real corpus is not a reason to
/// tell the operator to index again.
pub(crate) fn empty_lookup_report(
    command: &str,
    prefix: &str,
    query: &str,
    identifier: bool,
    snap: &CorpusSnapshot,
) -> (Vec<String>, i32) {
    let pattern = format!("{prefix}-*");
    let prefix_absent = matches!(snap.under_prefix, Some(ref names) if names.is_empty());
    let mut lines = Vec::new();
    if prefix_absent {
        lines.push(missing_prefix_line(&pattern, prefix, snap));
    } else if command == "def" {
        lines.push(format!("no definition in {pattern} for: {query}"));
        lines.push(format!(
            "(broader ranked retrieval: xerj search \"{query}\")"
        ));
    } else {
        lines.push(format!("no match in {pattern} for: {query}"));
    }
    if matches!(command, "search" | "pack") && identifier {
        lines.push(format!(
            "(looks like a symbol name — try: xerj def {query})"
        ));
    } else if matches!(command, "search" | "pack") && !prefix_absent {
        // #3269: a sentence that matched nothing gets one concrete retry.
        lines.push(format!(
            "({})",
            crate::zero_hits::no_match_suggestion(query)
        ));
    }

    // A missing catalog index (the search failed) on a node with no user
    // indices is an empty catalog. A failed read while indices exist is not:
    // those indices are listed below instead of the autoindex hint.
    let no_indices = matches!(snap.all_indices, Some(ref names) if names.is_empty());
    let no_prefixes = match &snap.catalog_prefixes {
        Some(prefixes) => prefixes.is_empty(),
        None => no_indices,
    };
    let catalog_empty = no_indices && no_prefixes;
    // #2670: a first run creates its indices before they hold anything
    // searchable. The prefix is right, so none of the hints below apply. A
    // longer catalog prefix (`rp-2` under `rp-*`) or indices autoindex did
    // not create keep those hints: there the prefix may well be wrong.
    let sibling = format!("{prefix}-");
    let longer_prefix = snap
        .catalog_prefixes
        .iter()
        .flatten()
        .any(|p| p.starts_with(&sibling));
    let unfinished = !prefix_absent
        && snap.finished_run == Some(false)
        && snap.autoindex_mapped == Some(true)
        && !longer_prefix;
    if unfinished {
        lines.push(format!(
            "(no xerj autoindex run under --prefix {prefix} has finished on this node yet: \
             if one is running, search again once it finishes; if it stopped, rerun the \
             same command to resume)"
        ));
    } else if catalog_empty {
        lines.push("(index a relevant repo first: xerj autoindex <folder>)".to_string());
    } else if let Some(prefixes) = snap.catalog_prefixes.as_ref().filter(|p| !p.is_empty()) {
        // The missing-prefix headline already lists these. A real miss (the
        // prefix exists, the query did not match) still needs the line.
        if !prefix_absent {
            lines.push(format!("prefixes on this node: {}", prefixes.join(", ")));
        }
        // #3269: the closest prefix, not the first in sort order.
        let other = crate::zero_hits::closest_prefix(prefix, prefixes)
            .or_else(|| prefixes.iter().find(|p| p.as_str() != prefix).cloned());
        if let Some(other) = other {
            lines.push(format!("try: xerj {command} --prefix {other} \"{query}\""));
        }
    } else if let Some(indices) = snap.all_indices.as_ref().filter(|n| !n.is_empty()) {
        if !prefix_absent {
            lines.push(format!(
                "indices on this node: {}",
                join_capped(indices, 20)
            ));
        }
        lines.push(
            "the catalog lists no prefixes; --prefix is the index name before the dataset slug"
                .to_string(),
        );
    }
    // Nothing matched is exit 1 whatever the reason, as `grep`, `xerj code`
    // and `xerj ask` do. A real miss used to exit 0, so a script or an agent
    // that checked the status read "no match" as an answer.
    (lines, EXIT_NO_MATCH)
}

/// The refusal line for a prefix that matches nothing.
///
/// Prefixes from the catalog win. Index names are the fallback when the
/// catalog has none (an autoindex that aborted before writing a run or
/// dataset document still left `{prefix}-{slug}` indices).
///
/// #3269: the line also names the closest prefix — a suffix of the real name
/// (`foo` for `grp-foo`), the same letters with another separator (`ab` for
/// `a-b`), or a near spelling — and says so when the node holds no index at
/// all, instead of ending after the headline.
fn missing_prefix_line(pattern: &str, prefix: &str, snap: &CorpusSnapshot) -> String {
    let mut line = format!("no indices named {pattern} — this is not a search result");
    if let Some(prefixes) = snap.catalog_prefixes.as_ref().filter(|p| !p.is_empty()) {
        line.push_str(&format!("; prefixes on this node: {}", prefixes.join(", ")));
    } else if let Some(indices) = snap.all_indices.as_ref().filter(|n| !n.is_empty()) {
        line.push_str(&format!(
            "; indices on this node: {}",
            join_capped(indices, 20)
        ));
    } else if snap.all_indices.as_ref().is_some_and(|n| n.is_empty()) {
        line.push_str("; this node holds no indices yet");
    }
    let known = crate::zero_hits::node_prefixes(
        snap.catalog_prefixes.as_deref().unwrap_or_default(),
        snap.all_indices.as_deref().unwrap_or_default(),
    );
    if let Some(closest) = crate::zero_hits::closest_prefix(prefix, &known) {
        line.push_str(&format!("; closest: {closest}"));
    }
    line
}

fn join_capped(items: &[String], cap: usize) -> String {
    if items.len() <= cap {
        items.join(", ")
    } else {
        format!(
            "{}, … ({} more)",
            items[..cap].join(", "),
            items.len() - cap
        )
    }
}

pub(crate) fn corpus_snapshot(es: &Es, prefix: &str) -> CorpusSnapshot {
    let under_prefix = es.cat_indices_json(&format!("{prefix}-*")).ok();
    let all_indices = es.cat_indices().ok().map(|rows| {
        let catalog = xerj_common::AUTOINDEX_CATALOG_INDEX;
        let mut names: Vec<String> = rows
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| name != catalog)
            .collect();
        names.sort();
        names
    });
    let has_indices = under_prefix.as_ref().is_some_and(|n| !n.is_empty());
    let finished_run = if has_indices {
        catalog_has_run_for(es, prefix)
    } else {
        None
    };
    let autoindex_mapped = if finished_run == Some(false) {
        all_autoindex_mapped(es, prefix)
    } else {
        None
    };
    CorpusSnapshot {
        under_prefix,
        all_indices,
        catalog_prefixes: catalog_run_prefixes(es),
        finished_run,
        autoindex_mapped,
    }
}

/// Whether every index matching `{prefix}-*` maps `ax_run`, a provenance
/// field autoindex puts in each mapping it creates (`build_mapping`).
fn all_autoindex_mapped(es: &Es, prefix: &str) -> Option<bool> {
    let v = es.get_json(&format!("/{prefix}-*/_mapping")).ok()?;
    let indices = v.as_object().filter(|o| !o.is_empty())?;
    Some(
        indices
            .values()
            .all(|m| m.pointer("/mappings/properties/ax_run").is_some()),
    )
}

/// Whether a catalog run document names `prefix` exactly.
///
/// A missing catalog is `Some(false)`. `None` when the answer is not known:
/// the read failed or timed out, more runs exist than were read, or a run
/// predates the `prefix` field (rc.68) and names no corpus.
fn catalog_has_run_for(es: &Es, prefix: &str) -> Option<bool> {
    let body = json!({
        "size": 200,
        "query": { "term": { "doc_kind": "run" } },
        "_source": ["prefix", crate::catalog::CORPUS_SCOPE_FIELD]
    });
    let Some(v) = es
        .search_present(xerj_common::AUTOINDEX_CATALOG_INDEX, &body)
        .ok()?
    else {
        return Some(false);
    };
    if v.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let hits = v.pointer("/hits/hits").and_then(Value::as_array)?;
    let mut found = false;
    for hit in hits {
        let named = hit
            .pointer("/_source/prefix")
            .or_else(|| hit.pointer(&format!("/_source/{}", crate::catalog::CORPUS_SCOPE_FIELD)))
            .and_then(Value::as_str);
        match named {
            Some(name) if name == prefix => found = true,
            Some(_) => {}
            None => return None,
        }
    }
    if found {
        return Some(true);
    }
    let total = v.pointer("/hits/total/value").and_then(Value::as_u64)?;
    (total <= hits.len() as u64).then_some(false)
}

/// Distinct `prefix` values on catalog run and dataset documents, sorted.
///
/// Run documents are the historical source. Dataset documents carry the same
/// field and are written as indexing proceeds, so a run that aborted before
/// its run document (#2321) still names the prefix. `None` when the catalog
/// cannot be read — that is not the same as an empty catalog. A dataset
/// query that fails leaves the run prefixes in place.
fn catalog_run_prefixes(es: &Es) -> Option<Vec<String>> {
    let runs = catalog_kind_body(es, "run")?;
    let mut prefixes = prefixes_from_catalog_body(&runs);
    if let Some(datasets) = catalog_kind_body(es, "dataset") {
        for prefix in prefixes_from_catalog_body(&datasets) {
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        }
        prefixes.sort();
    }
    Some(prefixes)
}

fn catalog_kind_body(es: &Es, doc_kind: &str) -> Option<Value> {
    let body = json!({
        "size": 200,
        "query": { "term": { "doc_kind": doc_kind } },
        "_source": ["prefix"]
    });
    es.search(xerj_common::AUTOINDEX_CATALOG_INDEX, &body).ok()
}

fn prefixes_from_catalog_body(v: &Value) -> Vec<String> {
    let mut prefixes = BTreeSet::new();
    let Some(hits) = v.pointer("/hits/hits").and_then(Value::as_array) else {
        return Vec::new();
    };
    for hit in hits {
        if let Some(prefix) = hit.pointer("/_source/prefix").and_then(Value::as_str) {
            if !prefix.is_empty() {
                prefixes.insert(prefix.to_string());
            }
        }
    }
    prefixes.into_iter().collect()
}

/// What `xerj search` / `xerj def` print when the query request itself fails.
///
/// A missing index (`index_not_found_exception`, or a body that says
/// `no such index`) is the case the prefix sentence was written for. Every
/// other failure — including HTTP 400 `For input string`, which is a numeric
/// field being queried as text — must not tell the reader to change `--prefix`.
pub(crate) fn query_failure_message(
    command: &str,
    url: &str,
    pattern: &str,
    err: impl std::fmt::Display,
) -> String {
    let err = err.to_string();
    let mut msg = format!("xerj {command}: query failed against {url}/{pattern}: {err}");
    let lower = err.to_ascii_lowercase();
    if lower.contains("index_not_found") || lower.contains("no such index") {
        msg.push_str(
            "\n(is the prefix right? `xerj autoindex` writes 'ax' by default — \
             pass --prefix if you indexed under another.)",
        );
    }
    msg
}

/// Default `--full` width, and the width suggested when the user asked for 0.
const DEFAULT_FULL_CHARS: usize = 600;

/// Default `--prefix` for `xerj search`, `xerj def`, and MCP `xerj_search`
/// when the caller names neither an index nor a prefix. This is the prefix
/// `xerj autoindex` writes when `--prefix` is omitted.
pub const DEFAULT_SEARCH_PREFIX: &str = "ax";

/// A `--prefix` the way `xerj autoindex` stored it, plus the index pattern
/// `xerj search` and `xerj def` query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPrefix {
    /// Prefix autoindex stored (`my-proj`, not `My_Proj`).
    pub prefix: String,
    /// `{prefix}-*` index pattern.
    pub pattern: String,
}

/// Resolve a prefix the way `xerj autoindex --prefix` stores it.
///
/// Autoindex keeps lower-case `[a-z0-9]` runs joined by `-`
/// ([`crate::dataset::sanitize_prefix`]) and refuses a result that cannot
/// name an index ([`crate::dataset::index_prefix_error`]). Searching the
/// characters the caller typed (`My_Proj-*`) misses the corpus those
/// commands wrote (`my-proj-*`). `xerj search`, `xerj def`, and the
/// `xerj_search` MCP tool all call this, so the three cannot drift.
///
/// A comma is refused, not a list (#2405): `a,b` sanitises into the single
/// prefix `a-b` and would search `a-b-*`, a corpus no autoindex run wrote.
/// The rewrite note cannot fix that silently, so the error names the stored
/// value and the per-prefix alternatives instead.
pub fn resolve_prefix(prefix: &str) -> Result<ResolvedPrefix, String> {
    let trimmed = prefix.trim();
    if trimmed.contains(',') {
        let stored = crate::dataset::sanitize_prefix(trimmed);
        let parts: Vec<String> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(crate::dataset::sanitize_prefix)
            .filter(|p| !p.is_empty())
            .collect();
        let mut err = format!(
            "{trimmed:?} names more than one prefix. --prefix takes exactly one: \
             a comma is not a list separator, and this value would have been \
             stored as {stored:?} and searched {stored}-*, which no autoindex run wrote."
        );
        if parts.len() >= 2 {
            let flags = parts
                .iter()
                .map(|p| format!("--prefix {p}"))
                .collect::<Vec<_>>()
                .join(", then ");
            let patterns = parts
                .iter()
                .map(|p| format!("{p}-*"))
                .collect::<Vec<_>>()
                .join(",");
            err.push_str(&format!(
                " Run one search per prefix ({flags}), or query the node directly: \
                 POST /{patterns}/_search"
            ));
        } else if let [part] = parts.as_slice() {
            err.push_str(&format!(" Pass that part alone: --prefix {part}."));
        }
        return Err(err);
    }
    if trimmed.is_empty() {
        return Err(
            "must contain at least one [a-z0-9] character; for example \"project\" searches project-*"
                .into(),
        );
    }
    let sanitized = crate::dataset::sanitize_prefix(trimmed);
    if sanitized.is_empty() {
        return Err(format!(
            "{trimmed:?} keeps no [a-z0-9] character. xerj autoindex --prefix stores \
             lower-case [a-z0-9] runs joined by '-'; for example \"project\" searches project-*"
        ));
    }
    if let Some(err) = crate::dataset::index_prefix_error(&sanitized) {
        // That sentence is about the walk autoindex has not started. Search
        // and def have nothing to walk.
        return Err(err.trim_end_matches(" Nothing was walked.").to_string());
    }
    Ok(ResolvedPrefix {
        pattern: format!("{sanitized}-*"),
        prefix: sanitized,
    })
}

/// The autoindex prefix a `xerj_search` call can be checked for staleness.
///
/// An explicit `prefix` wins, resolved the same way as `--prefix`. Neither
/// argument is the CLI default `ax`. An `index` of `{prefix}-*` is that
/// prefix. A concrete index name is not: `proj-docs` is a dataset, and
/// guessing the prefix would check the wrong folder. Both arguments is
/// `None` — the tool already rejects that pair.
pub fn prefix_from_scope(prefix: Option<&str>, index: Option<&str>) -> Option<String> {
    let prefix = prefix.map(str::trim).filter(|s| !s.is_empty());
    let index = index.map(str::trim).filter(|s| !s.is_empty());
    match (prefix, index) {
        (Some(_), Some(_)) => None,
        (Some(prefix), None) => resolve_prefix(prefix).ok().map(|r| r.prefix),
        (None, None) => Some(DEFAULT_SEARCH_PREFIX.to_string()),
        (None, Some(index)) => wildcard_prefix(index),
    }
}

/// `{prefix}-*` → `prefix`. Any other pattern is not one autoindex folder.
fn wildcard_prefix(index: &str) -> Option<String> {
    if index.contains([',', ' ', '\t']) {
        return None;
    }
    let stem = index.strip_suffix("-*")?;
    if stem.is_empty() || stem.contains(['*', '?']) {
        return None;
    }
    resolve_prefix(stem).ok().map(|r| r.prefix)
}

/// Stderr note when the stored prefix is not the characters the caller typed.
/// `None` when they already match, including surrounding whitespace.
pub fn prefix_rewrite_note(given: &str, resolved: &ResolvedPrefix) -> Option<String> {
    let given = given.trim();
    if given == resolved.prefix {
        None
    } else {
        Some(format!(
            "--prefix {given:?} is stored as {:?}; searching {}",
            resolved.prefix, resolved.pattern
        ))
    }
}

/// Characters of a passage a `--meatl-passage` line and the MCP `meatl_passage`
/// format carry in `p`: enough for a signature and its first lines.
pub const MEATL_PASSAGE_CHARS: usize = 320;

/// The hits of a `xerj search` response as the renderer's answer hits:
/// the cited location, the kind and the passage to print.
///
/// `roots` is the catalog's index-to-folder map. With hits from two or more
/// indexed folders each location is led by its folder (#2644); pass an empty
/// map to print locations as stored.
pub fn answer_hits(
    hits: &[Value],
    roots: &std::collections::BTreeMap<String, String>,
) -> Vec<AnswerHit> {
    let locations = hit_locations(hits, roots);
    hits.iter()
        .zip(locations)
        .map(|(h, loc)| {
            let src = h.get("_source").unwrap_or(&Value::Null);
            let bare = hit_location(h);
            let path = hit_path(h);
            let text = hit_display_text(h);
            AnswerHit {
                focus: text
                    .as_deref()
                    .and_then(|t| xerj_common::xccode::passage::matched_line_in(h, t)),
                // A line, not a page, a cell or a record locator.
                has_line: !path.is_empty()
                    && bare
                        .strip_prefix(path.as_str())
                        .and_then(|rest| rest.strip_prefix(':'))
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
                path: match loc.strip_suffix(bare.as_str()) {
                    // Two folders: the folder is part of the file's identity.
                    Some(folder) if !path.is_empty() => format!("{folder}{path}"),
                    _ => path,
                },
                loc,
                kind: src
                    .get("kind")
                    .and_then(Value::as_str)
                    .filter(|k| !k.is_empty())
                    .map(str::to_string),
                notes: Vec::new(),
                score: h.get("_score").and_then(Value::as_f64),
                archived: xerj_common::xccode::render::source_looks_archived(src),
                text,
                more: Vec::new(),
                weak: false,
            }
        })
        .collect()
}

/// Resolve deduplicated `.xerj-context` notes for `hits` under their indexed
/// local folder roots (#3802). Never fails and returns an empty list when
/// `roots` is empty, the roots are not local directories, or no `.xerj-context`
/// file exists.
pub(crate) fn folder_contexts_for_hits(
    hits: &[Value],
    roots: &std::collections::BTreeMap<String, String>,
    fallback_root: Option<&str>,
) -> Vec<FolderContext> {
    if hits.is_empty() || (roots.is_empty() && fallback_root.is_none()) {
        return Vec::new();
    }
    let resolved: Vec<(Option<&str>, String)> = hits
        .iter()
        .map(|h| {
            let index = h.get("_index").and_then(Value::as_str).unwrap_or("");
            let root = staleness::root_of_index(roots, index)
                .or_else(|| {
                    (roots.len() == 1 && index.is_empty())
                        .then(|| roots.values().next().unwrap().as_str())
                })
                .or_else(|| fallback_root.filter(|r| !r.trim().is_empty()));
            (root, hit_path(h))
        })
        .collect();
    let unique_roots: BTreeSet<&str> = resolved.iter().filter_map(|(r, _)| *r).collect();
    if unique_roots.is_empty() {
        return Vec::new();
    }
    if unique_roots.len() == 1 {
        let root = *unique_roots.iter().next().unwrap();
        let rels: Vec<&str> = resolved
            .iter()
            .filter_map(|(r, p)| (r == &Some(root) && !p.is_empty()).then_some(p.as_str()))
            .collect();
        return collect_folder_contexts(std::path::Path::new(root), &rels);
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (root, path) in &resolved {
        let Some(root) = root else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        for mut ctx in collect_folder_contexts(std::path::Path::new(root), &[path.as_str()]) {
            ctx.dir = if ctx.dir == "." {
                display_root(root)
            } else {
                display_join(root, &ctx.dir)
            };
            if seen.insert(ctx.dir.clone()) {
                out.push(ctx);
            }
        }
    }
    out
}

/// Resolve deduplicated `.xerj-context` notes for the hits actually rendered
/// (e.g. `shown` + `tail`), preserving display rank order (#3802).
pub(crate) fn folder_contexts_for_answer(
    displayed: &[AnswerHit],
    raw_hits: &[Value],
    roots: &std::collections::BTreeMap<String, String>,
) -> Vec<FolderContext> {
    if displayed.is_empty() || roots.is_empty() {
        return Vec::new();
    }
    let locations = hit_locations(raw_hits, roots);
    let mut by_display_path: std::collections::HashMap<String, &Value> =
        std::collections::HashMap::new();
    for (h, loc) in raw_hits.iter().zip(locations) {
        let bare = hit_location(h);
        let path = hit_path(h);
        let display_path = match loc.strip_suffix(bare.as_str()) {
            Some(folder) if !path.is_empty() => format!("{folder}{path}"),
            _ => path,
        };
        if !display_path.is_empty() {
            by_display_path.entry(display_path).or_insert(h);
        }
    }
    let ordered: Vec<Value> = displayed
        .iter()
        .filter_map(|a| by_display_path.get(&a.path).map(|v| (*v).clone()))
        .collect();
    folder_contexts_for_hits(&ordered, roots, None)
}

/// The stale-index note as a MEATL line: `@weak why=index-stale fix="..."`.
pub fn stale_meatl_line(hint: &staleness::StalenessHint) -> String {
    xerj_common::xccode::render::meatl_weak_line("index-stale", stale_fix_command(hint))
}

/// The stale-index note as a LeanT line: `weak index-stale | fix: ...`.
pub fn stale_leane_line(hint: &staleness::StalenessHint) -> String {
    xerj_common::xccode::render::leane_weak_line("index-stale", stale_fix_command(hint))
}

/// The reindex command a stale-index reason ends with.
pub fn stale_fix_command(hint: &staleness::StalenessHint) -> Option<&str> {
    hint.reason
        .split_once("Reindex with: ")
        .map(|(_, command)| command.trim())
        .filter(|command| !command.is_empty())
}

/// `why` of the `@no` line: the prefix holds nothing, or nothing matched.
pub(crate) fn no_match_slug(exit: i32) -> &'static str {
    if exit == 0 {
        "no-match"
    } else {
        "no-index-under-prefix"
    }
}

/// Accurate LeanT `no` reason slug derived from the corpus snapshot: emits
/// `no-index-under-prefix` only when the prefix actually has zero indices, and
/// `zero-hits` when indices exist under the prefix but nothing matched.
pub(crate) fn leane_no_match_slug(snap: &CorpusSnapshot) -> &'static str {
    if matches!(snap.under_prefix, Some(ref names) if names.is_empty()) {
        "no-index-under-prefix"
    } else {
        "zero-hits"
    }
}

/// `-k` / `--full`. A value that does not parse used to be consumed and
/// dropped, so `xerj search -k abc` kept the default of 5 and never said so.
pub(crate) fn parse_count_arg(flag: &str, next: Option<String>) -> Result<usize, String> {
    match next {
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| format!("{flag} must be a non-negative whole number, got '{v}'")),
        None => Err(format!("{flag} needs a number")),
    }
}

/// What `(--full N to see more)` should offer. `full * 2` when `full` is 0
/// is 0, so the hint told the reader to pass the value that hid the passage.
pub(crate) fn fuller_than(full: usize) -> usize {
    if full == 0 {
        DEFAULT_FULL_CHARS
    } else {
        full.saturating_mul(2)
    }
}

#[derive(Debug)]
struct ParsedSearch {
    url: String,
    api_key: Option<String>,
    prefix: String,
    k: usize,
    full: usize,
    as_json: bool,
    /// Output layout (`--leant-passage` default, `--leant`, `--meatl`,
    /// `--meatl-passage`, or `--text`/`--prose` for legacy CLI output;
    /// `--leane-passage`/`--leane` accepted as legacy aliases).
    output_format: AnswerFormat,
    all_terms_first: bool,
    query: Option<String>,
}

#[derive(Debug)]
enum SearchCli {
    Help,
    /// A flag the command refuses (e.g. `--mode`): the one-line reason is
    /// already printed to stderr, and the caller exits 2 without the USAGE
    /// dump the generic `Err` path adds.
    Refuse,
    Query(ParsedSearch),
}

fn parse_search_cli(
    args: impl Iterator<Item = String>,
    mut url: String,
    mut api_key: Option<String>,
) -> Result<SearchCli, String> {
    let mut prefix = DEFAULT_SEARCH_PREFIX.to_string();
    let mut k: usize = 5;
    let mut full: usize = DEFAULT_FULL_CHARS;
    let mut as_json = false;
    let mut output_format = AnswerFormat::LeanePassage;
    let mut all_terms_first = false;
    let mut query: Option<String> = None;

    let mut it = args;
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(SearchCli::Help),
            "--url" => url = it.next().unwrap_or_default(),
            "--prefix" => prefix = it.next().unwrap_or(prefix),
            "--api-key" => api_key = it.next(),
            "-k" => k = parse_count_arg("-k", it.next())?,
            "--full" => full = parse_count_arg("--full", it.next())?,
            "--json" => as_json = true,
            "--leant" | "--leane" => output_format = AnswerFormat::Leane,
            "--leant-passage" | "--leane-passage" => output_format = AnswerFormat::LeanePassage,
            "--text" | "--prose" => output_format = AnswerFormat::Cli,
            "--meatl" => output_format = AnswerFormat::Meatl,
            "--meatl-passage" => output_format = AnswerFormat::MeatlPassage,
            "--all-terms-first" => all_terms_first = true,
            // Read by feedback::enabled from the raw argv. Accepted so
            // `xerj search --disable-feedback` is not an unexpected argument.
            "--disable-feedback" => {}
            "--mode" => {
                let asked = it.next().unwrap_or_default();
                eprintln!("{}", search_mode_refusal(&asked));
                return Ok(SearchCli::Refuse);
            }
            "--" => {
                if let Some(rest) = it.next() {
                    if query.is_none() {
                        query = Some(rest);
                    } else {
                        return Err(format!("unexpected argument '{rest}'"));
                    }
                }
                if let Some(extra) = it.next() {
                    return Err(format!("unexpected argument '{extra}'"));
                }
                break;
            }
            other if !other.starts_with('-') && query.is_none() => query = Some(other.to_string()),
            other if other.starts_with('-') => {
                eprintln!("{}", unknown_flag_refusal(other));
                return Ok(SearchCli::Refuse);
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }
    Ok(SearchCli::Query(ParsedSearch {
        url,
        api_key,
        prefix,
        k,
        full,
        as_json,
        output_format,
        all_terms_first,
        query,
    }))
}

/// Start the staleness check on its own thread so it overlaps the search.
/// The check uses its own blocking client with a short timeout, and the
/// printed result waits for it only until [`staleness::HINT_DEADLINE`]. If
/// no thread can be started there is no hint (#1122): the CLI does not
/// abort and does not walk the tree before it prints.
pub(crate) fn spawn_staleness_check(
    url: &str,
    api_key: Option<&str>,
    prefix: &str,
) -> staleness::PendingHint {
    staleness::spawn_check(url, api_key, prefix)
}

/// #3377: does every index behind `pattern` declare a CJK bigram default
/// analyzer? An unreadable settings body answers `false`.
pub(crate) fn cjk_bigram_indices(es: &Es, pattern: &str) -> bool {
    es.get_json(&format!("/{pattern}/_settings"))
        .ok()
        .is_some_and(|settings| xerj_common::code_query::settings_use_cjk_bigrams(&settings))
}

/// Rare code/config identifiers explicitly named in a query (CamelCase with
/// >= 2 humps, snake_case, or SCREAMING_SNAKE >= 7 chars).
fn explicit_rare_identifiers(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in query.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if raw.len() < 7 {
            continue;
        }
        let has_snake = raw.contains('_')
            && raw.chars().any(|c| c.is_ascii_alphabetic())
            && !raw.starts_with('_')
            && !raw.ends_with('_');
        let has_camel = raw
            .as_bytes()
            .windows(2)
            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
            && raw.chars().any(|c| c.is_ascii_lowercase());
        if has_snake || has_camel {
            let low = raw.to_ascii_lowercase();
            if !out.contains(&low) {
                out.push(low);
            }
        }
    }
    out
}

fn value_contains_any_ci(v: &Value, needles: &[String]) -> bool {
    match v {
        Value::String(s) => {
            let low = s.to_ascii_lowercase();
            needles.iter().any(|n| low.contains(n.as_str()))
        }
        Value::Array(arr) => arr.iter().any(|item| value_contains_any_ci(item, needles)),
        Value::Object(map) => map.values().any(|val| value_contains_any_ci(val, needles)),
        _ => false,
    }
}

/// Abstain cleanly when a search query names explicit rare CamelCase/snake_case
/// identifiers and zero returned engine hits actually contain any of them —
/// preventing BM25 OR-match noise from masquerading as a hit.
fn apply_rare_identifier_abstention(resp: &mut Value, query: &str) {
    let ids = explicit_rare_identifiers(query);
    if ids.is_empty() {
        return;
    }
    let has_hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .is_some_and(|hits| !hits.is_empty());
    if !has_hits {
        return;
    }
    let any_hit_matches_id = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .is_some_and(|hits| {
            hits.iter().any(|h| {
                h.get("_id").is_some_and(|v| value_contains_any_ci(v, &ids))
                    || h.get("_source")
                        .is_some_and(|v| value_contains_any_ci(v, &ids))
                    || h.get("fields")
                        .is_some_and(|v| value_contains_any_ci(v, &ids))
            })
        });
    if !any_hit_matches_id {
        if let Some(hits_obj) = resp.get_mut("hits").and_then(Value::as_object_mut) {
            hits_obj.insert("hits".into(), json!([]));
            hits_obj.insert("total".into(), json!({ "value": 0, "relation": "eq" }));
        }
        if let Some(obj) = resp.as_object_mut() {
            obj.insert("not_found".into(), json!(true));
            obj.insert(
                "zero_hits_reason".into(),
                json!(crate::zero_hits::REASON_NO_MATCH),
            );
            obj.insert(
                "zero_hits_hint".into(),
                json!(format!(
                    "none of the requested identifier(s) ({}) matched any indexed document",
                    ids.join(", ")
                )),
            );
        }
    }
}

/// A plain default-format `xerj search`, as [`Ranked`] gets it.
pub struct RankedQuestion<'a> {
    pub url: &'a str,
    pub api_key: Option<&'a str>,
    /// Index pattern, `ax-*`.
    pub pattern: &'a str,
    pub query: &'a str,
    pub files: usize,
    /// `--full`, when given.
    pub full: Option<usize>,
}

/// Answers a [`RankedQuestion`] with the page `xerj_search` prints over MCP
/// (BM25, the semantic leg for a question on a node with a real embedder, and
/// the literal leg over the files on disk). `None` when it has no page: the
/// BM25 path below answers, or says why nothing matched. The code lives in
/// `xerj-mcp`, which depends on this crate, so the binary passes it in.
pub type Ranked = fn(&RankedQuestion) -> Option<String>;

/// The folder notes (`.xerj-context`) for the files a LeanT page names.
fn folder_contexts_for_leane(
    page: &str,
    roots: &std::collections::BTreeMap<String, String>,
) -> Vec<FolderContext> {
    let mut dir = "";
    let mut paths = Vec::new();
    for line in page.lines() {
        if let Some(d) = line.strip_prefix("in ") {
            dir = d;
        } else if let Some(loc) = line.strip_prefix("ok ") {
            let end = loc.find([':', '#', ' ']).unwrap_or(loc.len());
            paths.push(format!("{dir}{}", &loc[..end]));
        }
    }
    let folders: std::collections::BTreeSet<&str> = roots.values().map(String::as_str).collect();
    let mut out = Vec::new();
    for root in &folders {
        let lead = format!("{}/", root.trim_end_matches('/'));
        let rel: Vec<&str> = paths
            .iter()
            .filter_map(|p| match p.strip_prefix(&lead) {
                Some(rel) => Some(rel),
                None => (folders.len() == 1).then_some(p.as_str()),
            })
            .collect();
        out.extend(xerj_common::xccode::render::collect_folder_contexts(
            std::path::Path::new(root),
            &rel,
        ));
    }
    out
}

/// Entry point for the `search` subcommand. Returns a process exit code.
pub fn run_search_cli(ranked: Option<Ranked>) -> i32 {
    let url = std::env::var("XERJ_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let api_key = std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty());

    // Arguments after the subcommand, including a flag that was written before it.
    let parsed = match parse_search_cli(
        xerj_common::argv::args_after_subcommand().into_iter(),
        url,
        api_key,
    ) {
        Ok(SearchCli::Help) => {
            print!("{USAGE}");
            return 0;
        }
        // The refusal line is already on stderr; exit 2 without a USAGE dump.
        Ok(SearchCli::Refuse) => return 2,
        Ok(SearchCli::Query(parsed)) => parsed,
        Err(e) => {
            eprintln!("xerj search: {e}\n\n{USAGE}");
            return 2;
        }
    };
    let ParsedSearch {
        mut url,
        mut api_key,
        prefix,
        k,
        full,
        as_json,
        output_format,
        all_terms_first,
        query,
    } = parsed;

    let query = match query {
        Some(q) if !q.trim().is_empty() => q,
        _ => {
            eprintln!("xerj search: a query is required.\n\n{USAGE}");
            return 2;
        }
    };
    let resolved = match resolve_prefix(&prefix) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("xerj search: {e}\n\n{USAGE}");
            return 2;
        }
    };
    if let Some(note) = prefix_rewrite_note(&prefix, &resolved) {
        eprintln!("xerj search: {note}");
    }
    let prefix = resolved.prefix;
    let pattern = resolved.pattern;
    if url.is_empty() {
        // #3267: the local node's recorded port, not a fixed :9200.
        url = xerj_common::localnode::default_url();
    }
    // #3267: a stopped loopback node is started (detached) before the query.
    xerj_common::localnode::ensure_for_cli("xerj search", &url);
    if api_key.is_none() && xerj_common::localauth::url_is_loopback(&url) {
        if let Some(found) =
            xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&url)
        {
            eprintln!(
                "xerj search: no --api-key/XERJ_API_KEY given; using the admin key at {} ({})",
                found.path.display(),
                found.provenance()
            );
            if let Some(warning) = found.foreign_warning("--api-key or XERJ_API_KEY") {
                eprintln!("xerj search: warning: {warning}");
            }
            api_key = Some(found.key);
        }
    }

    let es = match Es::new(&url, api_key.clone()) {
        Ok(es) => es,
        Err(e) => {
            eprintln!("xerj search: could not build client for {url}: {e}");
            return 2;
        }
    };

    // Detect the node. If nothing answers, say exactly how to start one rather
    // than dumping a transport error — this is the most common first-run miss.
    if let Err(e) = es.ping() {
        if Es::ping_failure_is_auth(&e) {
            eprintln!("xerj search: the node at {url} answered, but authentication failed.\n{e:#}");
            return 2;
        }
        eprintln!(
            "xerj search: no XERJ node reachable at {url} ({e}).\n\n\
             Start one, then index a repo:\n  \
             xerj --insecure -d ./.xerj-data &\n  \
             xerj autoindex <folder>\n\n\
             (or point at an existing node with --url / $XERJ_URL)"
        );
        return 2;
    }

    if let Some(ranked) = ranked
        .filter(|_| !as_json && !all_terms_first && output_format == AnswerFormat::LeanePassage)
    {
        let page = ranked(&RankedQuestion {
            url: &url,
            api_key: api_key.as_deref(),
            pattern: &pattern,
            query: &query,
            files: k.max(1),
            full: (full != DEFAULT_FULL_CHARS).then_some(full),
        });
        if let Some(page) = page {
            let roots = staleness::fetch_folder_roots(&url, api_key.as_deref(), &prefix)
                .unwrap_or_default();
            let contexts = folder_contexts_for_leane(&page, &roots);
            print!("{}", render_folder_contexts(&contexts, output_format));
            println!("{}", page.trim_end());
            return 0;
        }
    }

    // Defs-first shape (same rationale as the catalog's suggested query, and
    // measured on an 80-task cross-file benchmark: the phrase clause on `defs`
    // is what ranks the file that DEFINES a symbol above files that merely
    // mention it — 38%→94% correct-file-at-rank-1 vs the plain multi_match).
    // The multi_match stays as the recall floor; the phrase clauses are
    // self-gating (a multi-word conceptual query that matches no `defs` line
    // simply contributes no score). `name` is a keyword field on symbol docs
    // (issue #500), so the `term` clause fires only when the whole query IS
    // the identifier — the strongest possible signal.
    //
    // Those legs name fields a non-code autoindex does not map. The indices
    // are strict, so the clause is HTTP 400 rather than a silent miss
    // (#1601). Read the mapping and drop a leg no resolved index maps; an
    // unreadable mapping keeps the code-shaped query.
    let raw_mapping = es.get_json(&format!("/{pattern}/_mapping")).ok();
    let mapped = raw_mapping.as_ref().and_then(mapped_property_names);
    // Types are only trusted when the name union was readable. An error body
    // has no properties, and treating that as "nothing is numeric" while the
    // names fall back to the historical query is the #1601 contract.
    let numeric = mapped
        .as_ref()
        .and(raw_mapping.as_ref().map(numeric_property_names));
    // A readable mapping without `defs` (only the code extractor writes it)
    // is not a code corpus: a data `name` column next to Markdown is prose.
    // An unreadable mapping keeps the code-shaped query, and the same
    // test/example penalty (#2122).
    let code_corpus = xerj_common::code_query::is_code_corpus(mapped.as_ref());
    // Mostly code, by the marker autoindex writes: a question is shaped for
    // code (content words, symbol bodies). Pages or mail with a few scripts
    // and indexes an older build made keep the historical body.
    let code_text = raw_mapping
        .as_ref()
        .is_some_and(xerj_common::code_query::mapping_holds_code_text);
    // Text shows each file once, so it ranks a wider window than the `-k`
    // files it prints, as `xerj_search` does. `--json` keeps its `-k` hits.
    let page = if as_json { k } else { cli_text_window(k) };
    let mut body = xerj_common::code_query::search_query_body_for_code_mapping(
        &query,
        page,
        mapped.as_ref(),
        numeric.as_ref(),
        raw_mapping.as_ref(),
    );
    // #3377: an index that analyzes with CJK bigrams needs no run phrases.
    if !xerj_common::code_query::cjk_runs(&query).is_empty() && cjk_bigram_indices(&es, &pattern) {
        xerj_common::code_query::drop_cjk_run_phrases(&mut body, &query);
    }
    // A question's page is reordered by passage (`code_rank`); the per-file
    // symbol lookup below (#3378) is not needed for it, the symbol bodies
    // are already in the query.
    let question = code_corpus
        && code_text
        && xerj_common::code_query::question_content_terms(&query).is_some()
        && mapped.as_ref().is_some_and(|set| !set.is_empty());
    if code_corpus && page > 0 {
        body["size"] = json!(search_fetch_size(page));
    }
    // The catalog read and mtime walk run beside the query instead of after
    // it. On a cold node the catalog's sorted run lookup was ~0.26 s on top
    // of the search (#2422). A failed search exits without waiting for it.
    // A missing catalog, a remote folder, or a check that hits its cap or
    // its deadline leaves the response unchanged (#2345).
    let stale = spawn_staleness_check(&url, api_key.as_deref(), &prefix);
    let folders = {
        let (url, api_key, prefix) = (url.to_string(), api_key.clone(), prefix.to_string());
        xerj_common::thread_spawn::try_spawn_or_defer("xerj-folder-roots", move || {
            staleness::fetch_folder_roots(&url, api_key.as_deref(), &prefix)
        })
    };
    // #3007 opt-in: the all-terms tier first, ranked on its own, then the
    // usual body fills what it left of the page.
    let first_tier = if all_terms_first {
        xerj_common::code_query::all_terms_first_body(&body, &query)
    } else {
        None
    };
    let mut resp = match es.search_without_savings(&pattern, first_tier.as_ref().unwrap_or(&body)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}", query_failure_message("search", &url, &pattern, e));
            return 1;
        }
    };
    // Test/example penalty, then the same-path line preference and the
    // catalog partition (#1504). `--json` sees the same order as the printer.
    // The penalty trims the wider fetch back to the page (`-k` for `--json`).
    let reranked = resp
        .pointer_mut("/hits/hits")
        .and_then(Value::as_array_mut)
        .is_some_and(|hits| rank_plain_search_hits(hits, code_corpus, page, &query));
    if reranked {
        xerj_common::code_rank::sync_max_score(&mut resp);
    }
    if first_tier.is_some() {
        if let Err(e) =
            fill_from_any_term_tier(&es, &pattern, &body, &mut resp, code_corpus, page, &query)
        {
            eprintln!("{}", query_failure_message("search", &url, &pattern, e));
            return 1;
        }
    }
    // #3378: a file's best symbol ahead of the whole-file record. Needs the
    // symbol fields mapped; autoindex indices are strict (#1601).
    let symbols_mapped = mapped
        .as_ref()
        .is_some_and(|set| set.contains("impl") && set.contains("name"));
    if code_corpus && symbols_mapped && page > 0 && !question {
        if let Some(hits) = resp.pointer_mut("/hits/hits").and_then(Value::as_array_mut) {
            collapse_file_bodies_into_symbols(&es, &pattern, &body, hits, &query, page);
        }
    }
    // Same annotation `xerj_search` adds (#2266), so `--json` and the printed
    // header cite the matched line. `xerj code --json` is the raw server
    // body and does not share this hit post-pass.
    xerj_common::xccode::passage::annotate_search_match_lines(&mut resp, &query);
    apply_rare_identifier_abstention(&mut resp, &query);
    // #2513: say which embedder the searched indexes run, so a question that
    // missed is not read as a semantic miss. An old node or a refused read
    // adds nothing.
    let embed_mode = es
        .get_json(&embed_identity_path_for(&pattern))
        .ok()
        .and_then(|body| embed_mode_from_identity(&body));
    attach_embed_mode(
        &mut resp,
        embed_mode.as_deref(),
        Some(&query),
        "xerj search",
    );
    let hint = stale.finish();
    if as_json {
        if let Some(hint) = &hint {
            staleness::attach(&mut resp, hint);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&resp).unwrap_or_default()
        );
        return 0;
    }
    // One line, not two: the embedder line already says the hits are lexical.
    if let Some(line) = lexical_embedder_line(&resp).or_else(|| lexical_semantic_note(&resp)) {
        eprintln!("{line}");
    }
    if let Some(hint) = &hint {
        if output_format.is_meatl() {
            print!("{}", stale_meatl_line(hint));
        } else if output_format.is_leane() {
            print!("{}", stale_leane_line(hint));
        } else {
            println!("{}", hint.cli_line());
        }
    }

    let hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if hits.is_empty() {
        let snap = corpus_snapshot(&es, &prefix);
        let (lines, exit) =
            empty_lookup_report("search", &prefix, &query, suggests_def(&query), &snap);
        if output_format.is_meatl() {
            // The first line is the reason; the retry hints stay on stderr.
            print!(
                "{}",
                xerj_common::xccode::render::meatl_no_line(&query, no_match_slug(exit))
            );
            for line in lines {
                eprintln!("{line}");
            }
            return exit;
        }
        if output_format.is_leane() {
            let prefix_absent = matches!(snap.under_prefix, Some(ref names) if names.is_empty());
            let rare_ids = explicit_rare_identifiers(&query);
            let slug = leane_no_match_slug(&snap);
            print!(
                "{}",
                xerj_common::xccode::render::leane_no_line(&query, slug)
            );
            if !prefix_absent && !rare_ids.is_empty() {
                println!(
                    "mode NOT FOUND: none of the requested identifier(s) ({}) matched any indexed document",
                    rare_ids.join(", ")
                );
            }
            for line in lines {
                eprintln!("{line}");
            }
            return exit;
        }
        let prefix_absent = matches!(snap.under_prefix, Some(ref names) if names.is_empty());
        let rare_ids = explicit_rare_identifiers(&query);
        if !prefix_absent && !rare_ids.is_empty() {
            println!(
                "NOT FOUND: {:?} in {pattern} (none of the requested identifier(s) ({}) matched any indexed document)",
                query,
                rare_ids.join(", ")
            );
        }
        for line in lines {
            println!("{line}");
        }
        return exit;
    }

    let folders = folders.join().ok().flatten().unwrap_or_default();
    let answer = answer_hits(&hits, &folders);
    if output_format.is_meatl() {
        // A locator list: one line per file, the other lines in `more`.
        let mut answer = xerj_common::xccode::render::one_hit_per_file(answer, k.max(1));
        xerj_common::xccode::render::mark_weak_hits(&mut answer);
        let contexts = folder_contexts_for_answer(&answer, &hits, &folders);
        print!("{}", render_folder_contexts(&contexts, output_format));
        print!(
            "{}",
            render_answer(
                &answer,
                &AnswerOpts {
                    format: output_format,
                    snippet_chars: full.min(MEATL_PASSAGE_CHARS),
                    show_score: false,
                    more_hint: None,
                    max_lines: None,
                },
            )
        );
        return 0;
    }
    if output_format.is_leane() {
        let files = k.max(1);
        let window = if output_format == AnswerFormat::LeanePassage {
            files + CLI_TAIL_FILES
        } else {
            files
        };
        let mut shown = xerj_common::xccode::render::one_hit_per_file(answer, window);
        xerj_common::xccode::render::mark_weak_hits(&mut shown);
        let contexts = folder_contexts_for_answer(&shown, &hits, &folders);
        let tail = if output_format == AnswerFormat::LeanePassage {
            shown.split_off(files.min(shown.len()))
        } else {
            Vec::new()
        };
        print!("{}", render_folder_contexts(&contexts, output_format));
        print!(
            "{}",
            render_answer(
                &shown,
                &AnswerOpts {
                    format: output_format,
                    snippet_chars: if output_format == AnswerFormat::LeanePassage {
                        full
                    } else {
                        0
                    },
                    show_score: false,
                    more_hint: None,
                    max_lines: (output_format == AnswerFormat::LeanePassage
                        && full == DEFAULT_FULL_CHARS)
                        .then_some(CLI_PASSAGE_LINES),
                },
            )
        );
        if !tail.is_empty() {
            print!(
                "{}",
                render_answer(
                    &tail,
                    &AnswerOpts {
                        format: AnswerFormat::Leane,
                        snippet_chars: 0,
                        show_score: false,
                        more_hint: None,
                        max_lines: None,
                    },
                )
            );
        }
        return 0;
    }
    print!(
        "{}",
        cli_text_page_with_roots(answer, &hits, &folders, k, full, &pattern)
    );
    0
}

/// Files `xerj search` names after the ones that carry a passage, as
/// locators on one `also:` line. A right file ranked sixth to tenth costs a
/// dozen tokens to name and a second search to miss. Same as `xerj_search`.
pub const CLI_TAIL_FILES: usize = 5;

/// Lines of each passage at the default `--full`. Five files of this many
/// lines, their headers and the `also:` line fit in the first 50 lines, so
/// `xerj search ... | head -60` still shows all ten files.
pub const CLI_PASSAGE_LINES: usize = 6;

/// Hits ranked for a text answer: wide enough that one hit per file still
/// fills `-k` files and the `also:` line. The window `xerj_search` uses.
pub fn cli_text_window(k: usize) -> usize {
    if k == 0 {
        return 0;
    }
    k.saturating_add(CLI_TAIL_FILES)
        .saturating_mul(3)
        .clamp(30, 200)
        .max(k)
}

/// The text `xerj search` prints for a ranked page.
///
/// One block per file, in rank order: a symbol hit and the file-body hit of
/// the same file used to print as two blocks, so five hits named about three
/// files and `| head -60` cut the rest. The file's other matched
/// lines go on its header (`(also :131 :214)`). `-k` files carry a passage,
/// up to [`CLI_TAIL_FILES`] more follow as locators. A hit below half of the
/// best score keeps a quarter of its passage. At the default `--full` a
/// passage is also cut to [`CLI_PASSAGE_LINES`] lines.
///
/// Passage-first: `_passage` is the engine's matching snippet; `code` is the
/// symbol declaration. Never the whole file body, the 9x token flood this
/// command exists to avoid. A hit with neither prints its heading or title.
#[cfg(test)]
pub(crate) fn cli_text_page(
    answer: Vec<AnswerHit>,
    k: usize,
    full: usize,
    pattern: &str,
) -> String {
    let files = k.max(1);
    let mut shown = xerj_common::xccode::render::one_hit_per_file(answer, files + CLI_TAIL_FILES);
    xerj_common::xccode::render::mark_weak_hits(&mut shown);
    cli_text_page_rendered(shown, files, full, pattern, &[])
}

pub(crate) fn cli_text_page_with_roots(
    answer: Vec<AnswerHit>,
    raw_hits: &[Value],
    roots: &std::collections::BTreeMap<String, String>,
    k: usize,
    full: usize,
    pattern: &str,
) -> String {
    let files = k.max(1);
    let mut shown = xerj_common::xccode::render::one_hit_per_file(answer, files + CLI_TAIL_FILES);
    xerj_common::xccode::render::mark_weak_hits(&mut shown);
    let contexts = folder_contexts_for_answer(&shown, raw_hits, roots);
    cli_text_page_rendered(shown, files, full, pattern, &contexts)
}

fn cli_text_page_rendered(
    mut shown: Vec<AnswerHit>,
    files: usize,
    full: usize,
    pattern: &str,
    contexts: &[FolderContext],
) -> String {
    let tail = shown.split_off(files.min(shown.len()));
    let mut out = render_folder_contexts(contexts, AnswerFormat::Cli);
    out.push_str(&render_answer(
        &shown,
        &AnswerOpts {
            format: AnswerFormat::Cli,
            snippet_chars: full,
            show_score: true,
            more_hint: Some(format!("--full {} to see more", fuller_than(full))),
            max_lines: (full == DEFAULT_FULL_CHARS).then_some(CLI_PASSAGE_LINES),
        },
    ));
    if !tail.is_empty() {
        let locators: Vec<&str> = tail.iter().map(|h| h.loc.as_str()).collect();
        out.push_str(&format!("\nalso: {}\n", locators.join(" ")));
    }
    let records = shown.iter().chain(&tail).all(|h| h.path.is_empty());
    let unit = if records { "result(s)" } else { "file(s)" };
    out.push_str(&format!(
        "\n{} {unit} from '{pattern}'. Cite ax_path:line (ax_path#locator for a data row) for anything you rely on.\n",
        shown.len() + tail.len()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_body(path: &str, score: f64) -> Value {
        json!({"_index": "ax-docs", "_id": format!("{path}#code"), "_score": score,
               "_source": {"ax_path": path, "ax_locator": "code", "start_line": 1}})
    }

    fn symbol(path: &str, name: &str, line: u64, score: f64) -> Value {
        symbol_with_body(
            path,
            name,
            line,
            score,
            &format!("def {name}(args):\n    pass"),
        )
    }

    fn symbol_with_body(path: &str, name: &str, line: u64, score: f64, body: &str) -> Value {
        json!({"_index": "ax-docs", "_id": format!("{path}#{name}"), "_score": score,
               "_source": {"ax_path": path, "ax_locator": format!("code:{line}:{name}"),
                           "kind": "function", "name": name, "impl": body,
                           "line": line, "start_line": line}})
    }

    fn ids(hits: &[Value]) -> Vec<String> {
        hits.iter().map(|h| hit_key(h).1).collect()
    }

    /// #3378, the field report's shape: one Python file, a question about
    /// `cmd_commit`. The file body held every word and ranked first. `main`
    /// scores higher than `cmd_commit` only because it builds the command
    /// table and so names every command; it is skipped as a dispatcher.
    /// `cmd_commit` goes right before the file record, which stays.
    #[test]
    fn the_best_non_dispatcher_symbol_goes_before_its_file_record() {
        let mut hits = vec![
            file_body("gh_api.py", 1004.5),
            symbol("other.py", "x", 3, 12.0),
        ];
        let symbols = vec![
            symbol_with_body(
                "gh_api.py",
                "main",
                183,
                13.2,
                "def main():\n    for name, fn in [(\"commit\", cmd_commit), (\"branch-create\", branch_create)]:",
            ),
            symbol("gh_api.py", "cmd_commit", 117, 8.75),
            symbol("gh_api.py", "branch_create", 138, 4.46),
        ];
        assert_eq!(place_best_symbol_before_file_body(&mut hits, &symbols), 1);
        assert_eq!(
            ids(&hits),
            vec!["gh_api.py#cmd_commit", "gh_api.py#code", "other.py#x"]
        );
        assert_eq!(
            hits[0]["_score"],
            json!(1004.5),
            "takes the file hit's sort score"
        );
        assert!(hits[0]["_xerj_symbol_of_file"].is_object());
        assert!(
            hits[0]["_source"].get("impl").is_none(),
            "the body read for the dispatcher check is not printed"
        );
    }

    /// Two symbols within the margin say nothing about which part of the
    /// file is meant, and a file whose only candidate is a dispatcher has no
    /// answer: the page is unchanged.
    #[test]
    fn a_close_call_or_only_a_dispatcher_leaves_the_page_alone() {
        let page = vec![file_body("a.py", 2000.0), symbol("b.py", "y", 9, 5.0)];
        let mut close = page.clone();
        let symbols = vec![symbol("a.py", "f", 1, 5.0), symbol("a.py", "g", 20, 4.5)];
        assert_eq!(place_best_symbol_before_file_body(&mut close, &symbols), 0);
        assert_eq!(ids(&close), ids(&page));

        let mut hub_only = page.clone();
        let symbols = vec![
            symbol_with_body("a.py", "main", 30, 9.0, "f(); g()"),
            symbol("a.py", "f", 1, 2.0),
            symbol("a.py", "g", 20, 1.9),
        ];
        assert_eq!(
            place_best_symbol_before_file_body(&mut hub_only, &symbols),
            0
        );
        assert_eq!(ids(&hub_only), ids(&page));
    }

    /// A symbol already ranked above its file is left where it is; one
    /// ranked below is moved up, not duplicated.
    #[test]
    fn a_symbol_already_on_the_page_is_moved_not_duplicated() {
        let mut above = vec![symbol("a.py", "f", 4, 50.0), file_body("a.py", 40.0)];
        let symbols = vec![symbol("a.py", "f", 4, 3.0)];
        assert_eq!(place_best_symbol_before_file_body(&mut above, &symbols), 0);
        assert_eq!(ids(&above), vec!["a.py#f", "a.py#code"]);

        let mut below = vec![
            file_body("a.py", 2000.0),
            symbol("c.py", "z", 2, 30.0),
            symbol("a.py", "f", 4, 10.0),
        ];
        assert_eq!(place_best_symbol_before_file_body(&mut below, &symbols), 1);
        assert_eq!(ids(&below), vec!["a.py#f", "a.py#code", "c.py#z"]);
    }

    #[test]
    fn a_name_counts_only_as_a_whole_identifier() {
        assert!(names_identifier("(\"commit\", cmd_commit),", "cmd_commit"));
        assert!(names_identifier("cmd_commit", "cmd_commit"));
        assert!(!names_identifier("cmd_commit_all()", "cmd_commit"));
        assert!(!names_identifier("x_cmd_commit", "cmd_commit"));
        assert!(!names_identifier("anything", ""));
    }

    /// The symbol read is one bounded query: one clause per content term, at
    /// least two of them, the page's `_source` list plus `name` and `impl`.
    #[test]
    fn the_symbol_read_is_one_clause_per_term_and_keeps_the_source_list() {
        let source = json!(["ax_path", "kind"]);
        let body = symbols_by_term_coverage_body(
            &["gh_api.py".to_string()],
            &["commit", "blob", "ref"],
            &source,
        );
        assert_eq!(body["query"]["bool"]["should"].as_array().unwrap().len(), 3);
        assert_eq!(
            body["query"]["bool"]["minimum_should_match"],
            json!(CARD_COLLAPSE_MIN_TERMS)
        );
        assert_eq!(
            body["query"]["bool"]["filter"][0]["terms"]["ax_path"],
            json!(["gh_api.py"])
        );
        assert_eq!(body["_source"], json!(["ax_path", "kind", "name", "impl"]));
        assert_eq!(body["size"], json!(CARD_COLLAPSE_SYMBOL_FETCH));
    }

    /// The folder is printed only when the hits themselves come from two or
    /// more folders: a catalog that also holds `ax-2` must not lengthen the
    /// paths of a search whose hits all come from `ax`.
    #[test]
    fn hits_from_one_folder_keep_short_paths_beside_other_folders() {
        let hit = |index: &str, path: &str, line: u64| json!({"_index": index, "_source": {"ax_path": path, "start_line": line}});
        let mut roots = std::collections::BTreeMap::new();
        roots.insert("skills-claude".to_string(), "/h/.claude/skills".to_string());
        roots.insert("skills-codex".to_string(), "/h/.codex/skills".to_string());
        let one = [
            hit("skills-codex-docs", "pdf/SKILL.md", 3),
            hit("skills-codex-docs", "xlsx/SKILL.md", 1),
        ];
        assert_eq!(
            hit_locations(&one, &roots),
            vec!["pdf/SKILL.md:3", "xlsx/SKILL.md:1"]
        );
        // An index no catalog prefix claims keeps its relative path.
        let two = [
            hit("skills-codex-docs", "pdf/SKILL.md", 3),
            hit("skills-claude-docs", "pdf/SKILL.md", 3),
            hit("skills-docs", "a.md", 1),
        ];
        assert_eq!(
            hit_locations(&two, &roots),
            vec![
                "/h/.codex/skills/pdf/SKILL.md:3",
                "/h/.claude/skills/pdf/SKILL.md:3",
                "a.md:1"
            ]
        );
    }

    /// A Windows root is stored as `\\?\C:\...`. Joined as is with a
    /// `/` path it prints a path Windows will not open.
    #[test]
    fn a_windows_root_prints_as_a_path_windows_opens() {
        assert_eq!(
            display_join(r"\\?\C:\Users\me\.claude\skills", "pdf/SKILL.md:3"),
            r"C:\Users\me\.claude\skills\pdf\SKILL.md:3"
        );
        assert_eq!(
            display_join(r"\\?\UNC\srv\share\skills", "pdf/SKILL.md:3"),
            r"\\srv\share\skills\pdf\SKILL.md:3"
        );
        assert_eq!(
            display_join("/h/.claude/skills", "pdf/SKILL.md:3"),
            "/h/.claude/skills/pdf/SKILL.md:3"
        );
    }

    /// The CLI's catalog read must overlap the query, not follow it (#2422).
    /// A catalog that answers after 600 ms must not hold up the caller, at
    /// the start or when the result is ready to print: the hint is dropped
    /// at its deadline.
    #[test]
    fn staleness_check_runs_beside_the_search_and_never_holds_the_result() {
        use std::io::{Read, Write};
        let listener = crate::test_loopback::bind();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf);
            std::thread::sleep(std::time::Duration::from_millis(600));
            let body = r#"{"hits":{"hits":[]}}"#;
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let started = std::time::Instant::now();
        let handle = spawn_staleness_check(&url, None, "sr");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "starting the check blocked for {:?}",
            started.elapsed()
        );
        assert!(handle.finish().is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(400),
            "the result waited {:?} for a catalog that answers at 600 ms",
            started.elapsed()
        );
        server.join().unwrap();
    }
    use xerj_common::code_query::normalize_code_search_query;

    /// `My_Proj` is stored as `my-proj-*`. Searching the typed characters
    /// misses the corpus. A trailing `-*` is the pattern, not part of the
    /// prefix. A prefix that cannot name an index is refused before HTTP.
    #[test]
    fn resolve_prefix_matches_what_autoindex_stores() {
        let project = resolve_prefix("project").unwrap();
        assert_eq!(project.prefix, "project");
        assert_eq!(project.pattern, "project-*");
        assert!(prefix_rewrite_note("project", &project).is_none());
        assert!(prefix_rewrite_note("  project  ", &project).is_none());

        let rewritten = resolve_prefix("  My_Proj  ").unwrap();
        assert_eq!(rewritten.prefix, "my-proj");
        assert_eq!(rewritten.pattern, "my-proj-*");
        assert_eq!(
            crate::dataset::sanitize_prefix("My_Proj"),
            rewritten.prefix,
            "resolution must be sanitize_prefix, not a second copy of the rules"
        );
        let note = prefix_rewrite_note("My_Proj", &rewritten).unwrap();
        assert!(note.contains("my-proj-*"), "{note}");

        assert_eq!(
            resolve_prefix("owner--repo").unwrap().pattern,
            "owner--repo-*"
        );
        assert_eq!(resolve_prefix("project-*").unwrap().pattern, "project-*");
        assert_eq!(
            resolve_prefix(DEFAULT_SEARCH_PREFIX).unwrap().pattern,
            "ax-*"
        );

        assert_eq!(prefix_from_scope(None, None).as_deref(), Some("ax"));
        assert_eq!(
            prefix_from_scope(Some("My_Proj"), None).as_deref(),
            Some("my-proj")
        );
        assert_eq!(
            prefix_from_scope(None, Some("ok-knowledge-*")).as_deref(),
            Some("ok-knowledge")
        );
        assert_eq!(prefix_from_scope(Some("proj"), Some("proj-*")), None);
        assert_eq!(prefix_from_scope(None, Some("proj-docs")), None);
        assert_eq!(prefix_from_scope(None, Some("a,b-*")), None);
        assert_eq!(prefix_from_scope(Some("___"), None), None);

        let empty = resolve_prefix("___").unwrap_err();
        assert!(empty.contains("[a-z0-9]"), "{empty}");
        assert!(resolve_prefix("   ").is_err());
        let digit = resolve_prefix("2042").unwrap_err();
        assert!(digit.contains("2042"), "{digit}");
        assert!(
            !digit.contains("walked"),
            "search must not talk about a walk it does not do: {digit}"
        );
        assert!(digit.contains("lowercase letter"), "{digit}");
    }

    /// #2405: `a,b` sanitises to `a-b` and searches `a-b-*`, a corpus no
    /// autoindex run wrote. The comma is a refusal, not a list.
    #[test]
    fn a_comma_list_is_refused_not_joined() {
        let err = resolve_prefix("a,b").unwrap_err();
        assert!(err.contains("\"a-b\""), "{err}");
        assert!(err.contains("a-*,b-*"), "{err}");
        assert!(err.contains("--prefix a"), "{err}");
        assert!(err.contains("--prefix b"), "{err}");
        let err = resolve_prefix(" refsec , refdoc ").unwrap_err();
        assert!(err.contains("refsec-*,refdoc-*"), "{err}");
        let err = resolve_prefix("My_Proj,Other").unwrap_err();
        assert!(err.contains("my-proj-*,other-*"), "{err}");
        assert!(prefix_from_scope(Some("a,b"), None).is_none());
    }

    #[test]
    fn help_says_the_default_ranking_is_lexical() {
        assert!(
            USAGE.contains("Default ranking is lexical") && USAGE.contains("not a neural reading"),
            "{USAGE}"
        );
    }

    /// HTTP 400 `For input string` is a numeric field, not a wrong prefix.
    /// A missing index still gets the prefix sentence.
    #[test]
    fn query_failure_blames_the_prefix_only_when_the_index_is_missing() {
        let numeric = query_failure_message(
            "search",
            "http://127.0.0.1:9200",
            "ax-*",
            "search /ax-* HTTP 400: {\"error\":{\"reason\":\"For input string: \\\"fingerprint dedupe comment\\\"\"}}",
        );
        assert!(numeric.contains("For input string"), "{numeric}");
        assert!(
            !numeric.contains("is the prefix right"),
            "a parse failure must not blame --prefix, got: {numeric}"
        );
        assert!(
            numeric.starts_with("xerj search: query failed against http://127.0.0.1:9200/ax-*: ")
        );

        let missing = query_failure_message(
            "def",
            "http://127.0.0.1:9200",
            "nope-*",
            "search /nope-* HTTP 404: {\"error\":{\"type\":\"index_not_found_exception\"}}",
        );
        assert!(missing.contains("index_not_found_exception"), "{missing}");
        assert!(missing.contains("is the prefix right"), "{missing}");
        assert!(missing.contains("xerj def:"), "{missing}");

        let phrase = query_failure_message(
            "search",
            "http://localhost:9200",
            "ax-*",
            "no such index: ax-missing",
        );
        assert!(phrase.contains("is the prefix right"), "{phrase}");

        let other = query_failure_message(
            "search",
            "http://localhost:9200",
            "ax-*",
            "search /ax-* HTTP 403: {\"error\":{\"type\":\"security_exception\"}}",
        );
        assert!(!other.contains("is the prefix right"), "{other}");
    }

    /// #2513: questions are told apart from lookups, in any script.
    #[test]
    fn natural_language_queries_are_told_apart_from_lookups() {
        for nl in [
            "when is a worktree path allowed",
            "how is WAL rotation implemented",
            "getUserInfo user info api",
            "where does it retry?",
            "قوانین نام گذاری کلون ها",
        ] {
            assert!(looks_natural_language(nl), "{nl}");
        }
        for lookup in [
            "",
            "parse_config",
            "IOSIntfLine",
            "Tree::flush",
            "rotate keys",
            "src/lib.rs parse_config Tree::flush",
            "WAL HNSW BM25",
        ] {
            assert!(!looks_natural_language(lookup), "{lookup}");
        }
    }

    #[test]
    fn embed_mode_is_read_from_the_identity_body_and_never_guessed() {
        let body = json!({"data": {"backend": "lexical", "identity_sha256": "a"}});
        assert_eq!(embed_mode_from_identity(&body).as_deref(), Some("lexical"));
        let neural = json!({"data": {"backend": "neural"}});
        assert_eq!(embed_mode_from_identity(&neural).as_deref(), Some("neural"));
        for bad in [
            json!({"error": "not found"}),
            json!({"data": {"backend": ""}}),
            json!({"data": {"backend": 7}}),
            json!({"data": {"backend": "<script>"}}),
        ] {
            assert_eq!(embed_mode_from_identity(&bad), None, "{bad}");
        }
    }

    #[test]
    fn the_identity_read_is_scoped_to_the_searched_indexes() {
        assert_eq!(
            embed_identity_path_for("ax-*"),
            "/v1/embedding/identity?index=ax-*"
        );
        assert_eq!(
            embed_identity_path_for("a-*,b.c_d"),
            "/v1/embedding/identity?index=a-*,b.c_d"
        );
        assert_eq!(
            embed_identity_path_for("x y&z#"),
            "/v1/embedding/identity?index=x%20y%26z%23"
        );
    }

    #[test]
    fn embed_mode_and_one_hint_are_attached_beside_existing_hints() {
        let mut resp = json!({"hits": {"hits": []},
            "_xerj": {"hints": [{"code": "index_stale", "reason": "r"}]}});
        let q = Some("when is a worktree path allowed");
        attach_embed_mode(&mut resp, Some("lexical"), q, "xerj search");
        attach_embed_mode(&mut resp, Some("lexical"), q, "xerj search");
        assert_eq!(resp["_xerj"]["embed_mode"], "lexical");
        let hints = resp["_xerj"]["hints"].as_array().unwrap();
        assert_eq!(hints.len(), 2, "{resp}");
        assert_eq!(hints[0]["code"], "index_stale");
        assert_eq!(hints[1]["code"], LEXICAL_EMBEDDER_HINT);
        assert!(lexical_embedder_line(&resp).is_some());

        let mut neural = json!({"hits": {"hits": []}});
        attach_embed_mode(&mut neural, Some("neural"), q, "xerj search");
        assert_eq!(neural["_xerj"]["embed_mode"], "neural");
        assert!(neural["_xerj"].get("hints").is_none());
        assert!(lexical_embedder_line(&neural).is_none());

        let mut unknown = json!({"hits": {"hits": []}});
        attach_embed_mode(&mut unknown, None, q, "xerj search");
        assert!(unknown.get("_xerj").is_none(), "{unknown}");

        let reason = lexical_embedder_reason("xerj_semantic_search");
        assert!(reason.contains("vector leg"), "{reason}");
        assert!(reason.contains("--embed-mode neural"), "{reason}");
    }

    #[test]
    fn search_refuses_a_mode_flag_and_names_the_embedder() {
        for asked in ["semantic", "hybrid", "bm25"] {
            let line = search_mode_refusal(asked);
            assert!(line.contains(&format!("({asked})")), "{line}");
            assert!(line.contains("always sends a lexical query"), "{line}");
            assert!(line.contains("xerj code --mode semantic"), "{line}");
            assert!(line.contains("--embed-mode neural"), "{line}");
            assert!(line.contains("lexical feature hashing"), "{line}");
            assert!(!line.contains("POST"), "{line}");
        }
        let bare = search_mode_refusal("");
        assert!(bare.contains("no --mode."));
        assert!(!bare.contains("()"), "{bare}");
    }

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn disable_feedback_is_not_an_unexpected_argument() {
        for args in [
            vec!["--disable-feedback", "needle"],
            vec!["needle", "--disable-feedback"],
            vec!["--disable-feedback", "--json", "needle"],
        ] {
            let parsed = parse_search_cli(words(&args).into_iter(), String::new(), None)
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            match parsed {
                SearchCli::Query(q) => assert_eq!(q.query.as_deref(), Some("needle")),
                SearchCli::Help => panic!("help from {args:?}"),
                SearchCli::Refuse => panic!("refusal from {args:?}"),
            }
        }
    }

    /// #3007: the all-terms tier is opt-in, off by default, and in USAGE.
    #[test]
    fn all_terms_first_is_an_opt_in_flag() {
        let on = parse_search_cli(
            words(&["--all-terms-first", "heap overflow"]).into_iter(),
            String::new(),
            None,
        );
        match on {
            Ok(SearchCli::Query(q)) => assert!(q.all_terms_first),
            other => panic!("{other:?}"),
        }
        match parse_search_cli(words(&["heap overflow"]).into_iter(), String::new(), None) {
            Ok(SearchCli::Query(q)) => assert!(!q.all_terms_first),
            other => panic!("{other:?}"),
        }
        assert!(USAGE.contains("--all-terms-first"));
    }

    /// #2513 on the CLI: a code corpus demotes README/docs for a question; a
    /// prose corpus (all documentation) keeps the engine order.
    #[test]
    fn readme_demotion_is_code_corpus_only() {
        let page = || {
            vec![
                hit("ax_path", "README.zh-CN.md", 14.0),
                hit("ax_path", "engine/src/wal/rotate.rs", 10.0),
            ]
        };
        let mut code = page();
        rank_plain_search_hits(&mut code, true, 5, "WAL rotation");
        assert_eq!(code[0]["_source"]["ax_path"], "engine/src/wal/rotate.rs");
        let mut prose = page();
        rank_plain_search_hits(&mut prose, false, 5, "WAL rotation");
        assert_eq!(prose[0]["_source"]["ax_path"], "README.zh-CN.md");
        let mut lookup = page();
        rank_plain_search_hits(&mut lookup, true, 5, "rotate");
        assert_eq!(lookup[0]["_source"]["ax_path"], "README.zh-CN.md");
    }

    /// #2458: a guessed flag is refused by name, with the real flag when the
    /// guess is a common one, not answered with the USAGE dump.
    #[test]
    fn an_unknown_flag_is_named_not_answered_with_usage() {
        for args in [
            vec!["--index", "docs", "needle"],
            vec!["needle", "--max-hits", "5"],
            vec!["--max-hits=5", "needle"],
            vec!["--bogus", "needle"],
        ] {
            let parsed = parse_search_cli(words(&args).into_iter(), String::new(), None)
                .unwrap_or_else(|e| panic!("{args:?} took the USAGE path: {e}"));
            assert!(matches!(parsed, SearchCli::Refuse), "{args:?}: {parsed:?}");
        }
        let index = unknown_flag_refusal("--index");
        assert!(index.contains("unknown flag '--index'"), "{index}");
        assert!(index.contains("--prefix <P>"), "{index}");
        let hits = unknown_flag_refusal("--max-hits=5");
        assert!(hits.contains("unknown flag '--max-hits'"), "{hits}");
        assert!(hits.contains("-k <N>"), "{hits}");
        let other = unknown_flag_refusal("--bogus");
        assert!(other.contains("unknown flag '--bogus'"), "{other}");
        assert!(other.contains("xerj search --help"), "{other}");
        assert!(!other.contains("USAGE"), "{other}");
        // A second positional is still a usage error, not a flag refusal.
        let err = parse_search_cli(words(&["one", "two"]).into_iter(), String::new(), None)
            .expect_err("two queries");
        assert!(err.contains("unexpected argument 'two'"), "{err}");

        // POSIX `--` ends flag parsing so queries (including leading `-`) pass cleanly.
        let parsed = parse_search_cli(
            words(&["--prefix", "proj", "--", "-leading-dash query"]).into_iter(),
            String::new(),
            None,
        )
        .expect("posix -- separator");
        match parsed {
            SearchCli::Query(q) => {
                assert_eq!(q.prefix, "proj");
                assert_eq!(q.query.as_deref(), Some("-leading-dash query"));
            }
            other => panic!("expected Query after --, got {other:?}"),
        }
    }

    #[test]
    fn a_non_numeric_k_is_a_usage_error() {
        let err = parse_search_cli(
            words(&["-k", "abc", "flush"]).into_iter(),
            String::new(),
            None,
        )
        .expect_err("-k abc must not be ignored");
        assert!(err.contains("-k"), "{err}");
        assert!(err.contains("abc"), "{err}");
        assert!(parse_count_arg("--full", Some("nope".into()))
            .unwrap_err()
            .contains("nope"));
        assert!(parse_count_arg("-k", None)
            .unwrap_err()
            .contains("needs a number"));
    }

    #[test]
    fn a_zero_full_hint_offers_the_default_width() {
        assert_eq!(fuller_than(0), DEFAULT_FULL_CHARS);
        assert_ne!(fuller_than(0), 0);
        assert_eq!(fuller_than(600), 1200);
        let parsed = parse_search_cli(
            words(&["--full", "0", "rotate keys"]).into_iter(),
            String::new(),
            None,
        )
        .unwrap();
        let SearchCli::Query(parsed) = parsed else {
            panic!("expected a query");
        };
        assert_eq!(parsed.full, 0);
        assert_eq!(parsed.query.as_deref(), Some("rotate keys"));
    }

    /// #1364: multi-word natural-language queries strip repeated/glue particles
    /// (`de`, `la`, `por`, `en`, `the`, `of`) so a 2-letter function named `de`
    /// cannot hijack `name^4`/`title` and unrelated questions do not return
    /// identical top hits, while single-identifier lookups (`de`), acronyms
    /// (`IO`, `WAL`), and 2-letter tech terms (`db`, `gc`, `tx`) are preserved.
    #[test]
    fn normalize_code_search_query_strips_multiword_glue_and_deduplicates() {
        assert_eq!(
            normalize_code_search_query(
                "factor de calibracion de la encuesta multiplicador de ponderacion"
            ),
            "factor calibracion encuesta multiplicador ponderacion"
        );
        assert_eq!(
            normalize_code_search_query("ponderacion de hogares por departamento en la encuesta"),
            "ponderacion hogares departamento encuesta"
        );
        assert_eq!(
            normalize_code_search_query("ingreso total del hogar correccion por inflacion"),
            "ingreso total hogar correccion inflacion"
        );
        // Single-token lookup for a function literally named `de` is untouched.
        assert_eq!(normalize_code_search_query("de"), "de");
        // Identifier punctuation survives a short lookup verbatim: the
        // reporter's control query `.mensaje_motor` (an R name with a leading
        // dot) must still reach the exact-`name` term clause unchanged.
        assert_eq!(
            normalize_code_search_query(".mensaje_motor"),
            ".mensaje_motor"
        );
        let lookup = search_query_body(".mensaje_motor", 5);
        assert_eq!(
            lookup["query"]["bool"]["should"][2]["term"]["name"]["value"],
            ".mensaje_motor"
        );
        assert_eq!(
            lookup["query"]["bool"]["should"][0]["multi_match"]["query"],
            ".mensaje_motor"
        );
        // Two-letter technical terms, uppercase acronyms, and alphanumeric tokens stay.
        assert_eq!(
            normalize_code_search_query("fsync the WAL segment on db tx rotation v2"),
            "fsync WAL segment db tx rotation v2"
        );
        assert_eq!(
            normalize_code_search_query("indicador de agua potable o68"),
            "indicador agua potable o68"
        );

        let body = search_query_body(
            "factor de calibracion de la encuesta multiplicador de ponderacion",
            5,
        );
        assert_eq!(
            body["query"]["bool"]["should"][0]["multi_match"]["query"],
            "factor calibracion encuesta multiplicador ponderacion"
        );
    }

    /// #1364: if `_passage` came back from a bare identifier metadata field
    /// (`name` or `title`) on a symbol doc that carries `_source.code`,
    /// `passage_text` yields `None` so the caller falls back to `_source.code`
    /// (`de <- function(col)`) instead of printing bare `de`.
    #[test]
    fn passage_text_skips_bare_name_field_when_source_code_is_present() {
        let hit = json!({
            "_source": {
                "ax_path": "hogares_ech.R",
                "line": 1221,
                "kind": "function",
                "name": "de",
                "title": "de",
                "code": "de <- function(col)"
            },
            "fields": {
                "_passage": [{
                    "field": "name",
                    "ordinal": 0,
                    "text": "de"
                }]
            }
        });
        assert_eq!(passage_text(&hit), None);
        assert_eq!(
            hit_display_text(&hit).as_deref(),
            Some("de <- function(col)")
        );
    }

    /// A notebook hit can match on BM25 and still come back with no `_passage`.
    /// The human line then has a path and a score and nothing under them.
    /// Heading wins over title; a real passage still wins over both.
    #[test]
    fn a_hit_with_no_passage_prints_its_heading_or_title() {
        let headed = json!({
            "_source": {
                "ax_path": "10-Iterators.ipynb",
                "title": "Iterators",
                "heading": "map and filter"
            }
        });
        assert_eq!(hit_display_text(&headed).as_deref(), Some("map and filter"));

        let titled = json!({
            "_source": { "ax_path": "Index.ipynb", "title": "Index" }
        });
        assert_eq!(hit_display_text(&titled).as_deref(), Some("Index"));

        let with_passage = json!({
            "_source": {
                "ax_path": "a.ipynb",
                "title": "should not win",
                "heading": "nope"
            },
            "fields": { "_passage": [{ "field": "body", "text": "the matching cell" }] }
        });
        assert_eq!(
            hit_display_text(&with_passage).as_deref(),
            Some("the matching cell")
        );

        let blank = json!({ "_source": { "ax_path": "empty.ipynb" } });
        assert_eq!(hit_display_text(&blank), None);

        let source = search_query_body("map and filter", 5);
        assert!(
            source["_source"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f == "heading"),
            "{source}"
        );
    }

    #[test]
    fn a_lexical_on_semantic_text_hint_is_one_line_and_not_the_post_recipe() {
        let flagged = json!({
            "_xerj": { "hints": [{
                "code": "lexical_on_semantic_text",
                "reason": "body is semantic_text, but this query scored it with BM25. POST a semantic query.",
                "try": { "request": "POST /smoke-nb-docs/_search" }
            }] }
        });
        let note = lexical_semantic_note(&flagged).unwrap();
        assert!(note.contains("lexical"));
        assert!(note.contains("does not consult the embedding"));
        assert!(!note.contains("POST"), "{note}");
        assert!(!note.contains('\n'), "{note}");

        let other = json!({
            "_xerj": { "hints": [{ "code": "unknown_field", "reason": "no such field" }] }
        });
        assert!(lexical_semantic_note(&other).is_none());
        assert!(lexical_semantic_note(&json!({"hits": []})).is_none());
    }

    /// #1365: whole-file hits (`ax-code-*`, `ax-docs-md-*`, `ax-text-*`) carry
    /// no `_source.line` or `_source.start_line`, so `hit_location` must
    /// convert `fields._passage[0].ordinal` (0-based line index of the snippet)
    /// to a 1-based `:line` suffix when `_passage` comes from the file body
    /// (and ignore synthetic metadata fields like `defs` or `title`).
    #[test]
    fn whole_file_hit_uses_one_based_passage_ordinal_when_source_has_no_line() {
        let whole_file_hit = json!({
            "_source": {
                "ax_path": "crates/fjall/src/batch.rs",
                "language": "rust"
            },
            "fields": {
                "_passage": [{
                    "field": "body",
                    "ordinal": 41,
                    "start_offset": 1200,
                    "end_offset": 1450,
                    "text": "pub fn commit(&mut self) -> crate::Result<()> {\n    Ok(())\n}"
                }]
            }
        });
        assert_eq!(
            hit_location(&whole_file_hit),
            "crates/fjall/src/batch.rs:42"
        );

        let symbol_hit = json!({
            "_source": {
                "ax_path": "crates/fjall/src/batch.rs",
                "line": 108,
                "kind": "function"
            },
            "fields": {
                "_passage": [{
                    "field": "code",
                    "ordinal": 0,
                    "text": "pub fn commit(&mut self) -> crate::Result<()>"
                }]
            }
        });
        assert_eq!(hit_location(&symbol_hit), "crates/fjall/src/batch.rs:108");

        let windows_hit = json!({
            "_source": { "ax_path": "C:/src/main.rs", "line": 12 }
        });
        assert_eq!(
            hit_location(&windows_hit),
            "C:/src/main.rs (line 12)",
            "a drive letter must not be parsed as the line"
        );

        let synthetic_defs_hit = json!({
            "_source": {
                "ax_path": "crates/fjall/src/batch.rs"
            },
            "fields": {
                "_passage": [{
                    "field": "defs",
                    "ordinal": 0,
                    "text": "fn commit"
                }]
            }
        });
        assert_eq!(
            hit_location(&synthetic_defs_hit),
            "crates/fjall/src/batch.rs"
        );
    }

    /// #1941: a prose section record carries `start_line` (the file line the
    /// section starts on), so the header cites that line instead of the
    /// record-relative `ordinal + 1` — the `guide.md:1` this issue reported
    /// for a passage at line 245.
    #[test]
    fn a_prose_section_is_cited_at_its_file_start_line() {
        let hit = json!({
            "_source": {
                "ax_path": "guide.md",
                "ax_locator": "s2",
                "ax_format": "txt-prose",
                "section": 2,
                "start_line": 169
            },
            "fields": { "_passage": [{ "field": "body", "ordinal": 0 }] }
        });
        assert_eq!(hit_location(&hit), "guide.md:169");
    }

    /// #2266: once the response carries `match_line`, the header cites that
    /// line. `start_line` stays the passage start for hits that have no match.
    #[test]
    fn hit_location_cites_match_line_ahead_of_the_passage_start() {
        let mut hit = json!({
            "_source": {
                "ax_path": "guide.md",
                "ax_locator": "s2",
                "start_line": 169
            },
            "fields": { "_passage": [{
                "field": "body",
                "ordinal": 0,
                "text": "Intro.\nThe token is required when unbound."
            }] }
        });
        assert_eq!(hit_location(&hit), "guide.md:169");
        let mut resp = json!({ "hits": { "hits": [hit] } });
        xerj_common::xccode::passage::annotate_search_match_lines(&mut resp, "unbound");
        hit = resp["hits"]["hits"][0].clone();
        assert_eq!(hit["match_line"], 170);
        assert_eq!(hit_location(&hit), "guide.md:170");
    }

    /// #1934: two JSONL rows both printed as `xerj-prs.jsonl:1` because the
    /// passage ordinal counts lines inside the row's own `body`. A data row
    /// is cited by its locator; whole files, code and sections keep lines.
    #[test]
    fn a_data_row_is_cited_by_its_locator_not_a_passage_ordinal() {
        let row = |loc: &str, ordinal: u64| {
            json!({
                "_source": { "ax_path": "xerj-prs.jsonl", "ax_locator": loc },
                "fields": { "_passage": [{ "field": "body", "ordinal": ordinal }] }
            })
        };
        assert_eq!(hit_location(&row("b0", 0)), "xerj-prs.jsonl#b0");
        assert_eq!(hit_location(&row("b68801", 0)), "xerj-prs.jsonl#b68801");
        assert_ne!(
            hit_location(&row("b9229", 0)),
            hit_location(&row("b68801", 0)),
            "two rows never share a citation"
        );
        for (loc, want) in [
            ("r17", "xerj-prs.jsonl#r17"),
            ("row3", "xerj-prs.jsonl#row3"),
            ("Sheet1!r5", "xerj-prs.jsonl#Sheet1!r5"),
            ("items:e12", "xerj-prs.jsonl#items:e12"),
            ("d0e4", "xerj-prs.jsonl#d0e4"),
            ("d2", "xerj-prs.jsonl#d2"),
        ] {
            assert_eq!(hit_location(&row(loc, 3)), want);
        }
        // Lines still win where they are lines.
        assert_eq!(hit_location(&row("file", 4)), "xerj-prs.jsonl:5");
        assert_eq!(hit_location(&row("code", 4)), "xerj-prs.jsonl:5");
        assert_eq!(hit_location(&row("s2", 4)), "xerj-prs.jsonl:5");
        assert_eq!(hit_location(&row("bogus", 4)), "xerj-prs.jsonl:5");
        let lined = json!({
            "_source": { "ax_path": "a.jsonl", "ax_locator": "b40", "line": 3 }
        });
        assert_eq!(hit_location(&lined), "a.jsonl:3");
        // No locator (an older index, or `xerj def`): unchanged.
        let bare = json!({
            "_source": { "ax_path": "a.rs" },
            "fields": { "_passage": [{ "field": "body", "ordinal": 9 }] }
        });
        assert_eq!(hit_location(&bare), "a.rs:10");
    }

    /// A PDF passage with ordinal 0 is page 4, not line 1. A notebook section
    /// heading is cell 19, not line 1. A symbol line still wins over a page.
    #[test]
    fn pdf_page_and_notebook_cell_are_not_cited_as_line_one() {
        let pdf = json!({
            "_source": { "ax_path": "nonfree/naacl06-shinyama.pdf" },
            "fields": { "_passage": [{
                "field": "body",
                "ordinal": 0,
                "page": 4,
                "text": "extractable text"
            }] }
        });
        let loc = hit_location(&pdf);
        assert_eq!(loc, "nonfree/naacl06-shinyama.pdf page 4");
        assert!(!loc.ends_with(":1"), "{loc}");

        let from_source = json!({
            "_source": { "ax_path": "samples/rc4-40.pdf", "page": 2 }
        });
        assert_eq!(hit_location(&from_source), "samples/rc4-40.pdf page 2");

        let notebook = json!({
            "_source": {
                "ax_path": "11-List-Comprehensions.ipynb",
                "cell": 19,
                "title": "Conditionals on the Value"
            },
            "fields": { "_passage": [{
                "field": "body",
                "ordinal": 0,
                "text": "a list comprehension filters"
            }] }
        });
        assert_eq!(
            hit_location(&notebook),
            "11-List-Comprehensions.ipynb cell 19"
        );

        let symbol_on_a_page = json!({
            "_source": { "ax_path": "notes.pdf", "line": 12, "page": 3 },
            "fields": { "_passage": [{ "field": "code", "ordinal": 0, "page": 3 }] }
        });
        assert_eq!(hit_location(&symbol_on_a_page), "notes.pdf:12");

        let source = search_query_body("list comprehension", 5);
        let fields = source["_source"].as_array().unwrap();
        assert!(fields.iter().any(|f| f == "page"), "{source}");
        assert!(fields.iter().any(|f| f == "cell"), "{source}");
    }

    /// A defs catalog of `src/lib.rs` outscored `mod ensure;` at `src/lib.rs:255`
    /// on an anyhow index. The line has to lead that path. A later file stays
    /// after both, and a bare hit with no lined sibling is left alone.
    #[test]
    fn a_bare_defs_hit_does_not_outrank_a_lined_hit_on_the_same_path() {
        let mut hits = vec![
            json!({
                "_score": 23.42,
                "_source": { "ax_path": "src/lib.rs" },
                "fields": { "_passage": [{
                    "field": "defs",
                    "ordinal": 0,
                    "text": "module ensure"
                }] }
            }),
            json!({
                "_score": 15.53,
                "_source": { "ax_path": "src/lib.rs", "line": 255, "kind": "module" },
                "fields": { "_passage": [{
                    "field": "code",
                    "ordinal": 0,
                    "text": "mod ensure;"
                }] }
            }),
            json!({
                "_score": 12.09,
                "_source": { "ax_path": "tests/test_chain.rs" },
                "fields": { "_passage": [{
                    "field": "body",
                    "ordinal": 0,
                    "text": "ensure the chain"
                }] }
            }),
        ];
        prefer_citable_line_on_the_same_path(&mut hits);
        assert_eq!(hit_location(&hits[0]), "src/lib.rs:255");
        assert_eq!(hit_location(&hits[1]), "src/lib.rs");
        assert_eq!(hit_location(&hits[2]), "tests/test_chain.rs:1");

        let mut only_bare = vec![
            json!({
                "_source": { "ax_path": "only.rs" },
                "fields": { "_passage": [{ "field": "defs", "ordinal": 0 }] }
            }),
            json!({ "_source": { "ax_path": "other.rs", "line": 4 } }),
        ];
        prefer_citable_line_on_the_same_path(&mut only_bare);
        assert_eq!(hit_location(&only_bare[0]), "only.rs");
        assert_eq!(hit_location(&only_bare[1]), "other.rs:4");

        let mut sandwiched = vec![
            json!({ "_source": { "ax_path": "src/lib.rs", "line": 10 } }),
            json!({
                "_source": { "ax_path": "src/lib.rs" },
                "fields": { "_passage": [{ "field": "defs", "ordinal": 0 }] }
            }),
            json!({ "_source": { "ax_path": "src/lib.rs", "line": 20 } }),
            json!({ "_source": { "ax_path": "other.rs", "line": 1 } }),
        ];
        prefer_citable_line_on_the_same_path(&mut sandwiched);
        assert_eq!(hit_location(&sandwiched[0]), "src/lib.rs:10");
        assert_eq!(hit_location(&sandwiched[1]), "src/lib.rs:20");
        assert_eq!(hit_location(&sandwiched[2]), "src/lib.rs");
        assert_eq!(hit_location(&sandwiched[3]), "other.rs:1");
    }

    fn index_mapping(fields: &[&str]) -> Value {
        let mut props = serde_json::Map::new();
        for f in fields {
            props.insert((*f).to_string(), json!({ "type": "text" }));
        }
        json!({ "c-docs": { "mappings": { "properties": props } } })
    }

    fn names_of(fields: &[&str]) -> BTreeSet<String> {
        mapped_property_names(&index_mapping(fields)).expect("mapping shape")
    }

    /// #1601: a markdown/prose corpus maps `body`/`title`/`text`/`impl` and
    /// none of `defs`/`name`/`code`. The code-shaped `term` and `match_phrase`
    /// legs are what strict autoindex indices refuse with HTTP 400.
    #[test]
    fn prose_mapping_drops_unmapped_code_legs() {
        let mapped = names_of(&["body", "title", "text", "impl"]);
        let body = search_query_body_for_mapping("retention ceiling", 5, Some(&mapped), None);
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        assert!(should[0].get("match_phrase").is_none(), "{body}");
        assert!(should.iter().all(|c| c.get("term").is_none()), "{body}");
        assert_eq!(
            should[0]["multi_match"]["fields"],
            json!(["body", "title", "text", "impl"])
        );
        // The exact-phrase legs name only mapped content fields; `title` is
        // a keyword and gets none.
        assert_eq!(phrase_fields(&body), vec!["body", "text", "impl"], "{body}");
        let rendered = body["query"].to_string();
        assert!(!rendered.contains("\"defs\""), "{rendered}");
        assert!(!rendered.contains("\"name\""), "{rendered}");
        assert!(!rendered.contains("\"code\""), "{rendered}");
    }

    /// #3007: the 1000-point coverage tiers (#2327) stay on code corpora and
    /// the historical unread-mapping body, and leave a prose mapping, where
    /// they ranked "matches half the words" above BM25 (BEIR SciFact nDCG@10
    /// 0.6229 with them, 0.6550 without).
    #[test]
    fn coverage_clauses_only_on_code_corpora() {
        let question = "microstructural development of newborn white matter";
        let has_coverage = |body: &Value| body.to_string().contains("constant_score");
        let prose = names_of(&["title", "text"]);
        let body = search_query_body_for_mapping(question, 10, Some(&prose), None);
        assert!(!has_coverage(&body), "{body}");
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        assert_eq!(should[0]["multi_match"]["fields"], json!(["title", "text"]));
        let code = names_of(&["name", "code", "body", "defs", "text"]);
        assert!(has_coverage(&search_query_body_for_mapping(
            question,
            10,
            Some(&code),
            None
        )));
        assert!(has_coverage(&search_query_body(question, 10)));
    }

    /// A log index whose text lives in `message` still gets a query the
    /// strict mapping will accept.
    #[test]
    fn log_mapping_searches_message_and_names_no_code_field() {
        let mapped = names_of(&["message", "ts", "host"]);
        let body = search_query_body_for_mapping("SIP 403 Forbidden", 3, Some(&mapped), None);
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        // Recall multi_match and the exact-phrase leg. No coverage clauses:
        // those are for code corpora (#2327), and on prose they cost BEIR
        // nDCG (#3007).
        assert_eq!(should.len(), 2, "{body}");
        assert_eq!(should[0]["multi_match"]["fields"], json!(["message"]));
        assert!(!body.to_string().contains("constant_score"), "{body}");
        assert_eq!(phrase_fields(&body), vec!["message"], "{body}");
        let rendered = body["query"].to_string();
        assert!(!rendered.contains("\"code\""), "{rendered}");
        assert!(!rendered.contains("\"name\""), "{rendered}");
        assert!(!rendered.contains("\"defs\""), "{rendered}");
    }

    /// Fields named by the exact-phrase legs, in order. The `defs` phrase
    /// leg is the symbol clause, not one of these.
    fn phrase_fields(body: &Value) -> Vec<String> {
        body["query"]["bool"]["should"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.get("match_phrase").and_then(Value::as_object))
            .flat_map(|m| m.keys().cloned())
            .filter(|f| f != "defs")
            .collect()
    }

    /// A pasted error message is matched as typed, glue words included:
    /// the normalized `multi_match` text drops `the`/`must`, and a phrase
    /// built from that would not occur in the file.
    #[test]
    fn exact_phrase_leg_matches_the_query_as_typed() {
        let query = "  the boosted whole-value doc must rank first ";
        let body = search_query_body(query, 5);
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        let leg = should
            .iter()
            .find_map(|c| c.pointer("/match_phrase/body"))
            .unwrap_or_else(|| panic!("no exact-phrase leg on body: {body}"));
        assert_eq!(leg["query"], "the boosted whole-value doc must rank first");
        assert_eq!(
            leg["boost"],
            json!(xerj_common::code_query::EXACT_PHRASE_BOOST)
        );
        assert_ne!(
            should[0]["multi_match"]["query"], leg["query"],
            "the multi_match keeps the normalized text"
        );
    }

    /// One token is a lookup: no phrase leg, and the #916 clauses stay at
    /// their historical positions for every query.
    #[test]
    fn single_token_query_gets_no_exact_phrase_leg() {
        for query in ["normalize_code_search_query", "IOSIntfLine", "  flush  "] {
            let body = search_query_body(query, 5);
            assert!(phrase_fields(&body).is_empty(), "{body}");
        }
        let body = search_query_body("rotate the WAL segment", 5);
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        assert!(should[0].get("multi_match").is_some(), "{body}");
        assert!(should[1].pointer("/match_phrase/defs").is_some(), "{body}");
        assert!(should[2].pointer("/term/name").is_some(), "{body}");
        assert_eq!(phrase_fields(&body), vec!["body"], "{body}");
        // Three content tokens (glue word "the" is dropped) grow the coverage
        // clauses. A one-token lookup above does not.
        assert!(
            should.iter().any(|c| c.get("constant_score").is_some()),
            "{body}"
        );
        assert!(
            !search_query_body("Token", 5)
                .to_string()
                .contains("constant_score"),
            "an exact symbol lookup must not grow a coverage clause"
        );
    }

    /// A content field some index maps as numeric is dropped from the
    /// phrase legs too (#1284): naming it fails the whole wildcard request.
    #[test]
    fn exact_phrase_leg_skips_a_numeric_content_field() {
        let mapped = names_of(&["name", "code", "body", "defs", "title", "message"]);
        let numeric: BTreeSet<String> = ["message".to_string()].into_iter().collect();
        let body =
            search_query_body_for_mapping("SIP 403 Forbidden", 3, Some(&mapped), Some(&numeric));
        assert_eq!(phrase_fields(&body), vec!["body"], "{body}");
    }

    /// A lookup on a code corpus — and on an unreadable mapping — keeps the
    /// #916 shape, including when the union also carries prose fields. A
    /// plain-words question is reshaped (`code_query::question_content_terms`)
    /// but searches the same field list where `impl` is not mapped.
    #[test]
    fn code_mapping_and_unreadable_mapping_keep_the_historical_query() {
        let question = "fsync the WAL segment";
        let code_only = names_of(&["name", "code", "body", "defs", "title"]);
        assert_eq!(
            search_query_body_for_mapping(question, 5, Some(&code_only), Some(&BTreeSet::new()))
                ["query"]["bool"]["should"][0]["multi_match"]["fields"],
            search_query_body(question, 5)["query"]["bool"]["should"][0]["multi_match"]["fields"],
        );
        let query = "fsync WalSegment";
        let historical = search_query_body(query, 5);
        assert_eq!(
            search_query_body_for_mapping(query, 5, None, None),
            historical
        );
        let empty = BTreeSet::new();
        assert_eq!(
            search_query_body_for_mapping(query, 5, Some(&empty), None),
            historical
        );
        assert!(mapped_property_names(&json!({"error": "no such index"})).is_none());
        assert_eq!(
            search_query_body_for_mapping(query, 5, Some(&code_only), Some(&BTreeSet::new())),
            historical,
            "a code corpus with no prose field keeps the #916 field list"
        );
        // A folded docs index maps `text` (changelogs, line-oriented files)
        // beside the code fields. Search it. `impl` stays off so the code
        // legs do not grow a second body.
        let mixed = names_of(&[
            "name", "code", "body", "defs", "title", "text", "impl", "message",
        ]);
        let body = search_query_body_for_mapping(query, 5, Some(&mixed), Some(&BTreeSet::new()));
        let fields = body["query"]["bool"]["should"][0]["multi_match"]["fields"]
            .as_array()
            .unwrap();
        let bare: Vec<&str> = fields
            .iter()
            .map(|f| f.as_str().unwrap().split('^').next().unwrap())
            .collect();
        assert!(bare.contains(&"text"), "{bare:?}");
        assert!(bare.contains(&"message"), "{bare:?}");
        assert!(!bare.contains(&"impl"), "{bare:?}");
        assert!(bare.contains(&"body") && bare.contains(&"defs"), "{bare:?}");
        // One index in the union mapping `defs` is enough to keep the leg:
        // strict mode refuses a field no resolved index maps, not a field
        // some index does not map.
        let partial = names_of(&["body", "defs", "title"]);
        let body = search_query_body_for_mapping(query, 5, Some(&partial), None);
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        assert!(
            should.iter().any(|c| c.get("match_phrase").is_some()),
            "{body}"
        );
        assert!(should.iter().all(|c| c.get("term").is_none()), "{body}");
        assert_eq!(
            should[0]["multi_match"]["fields"],
            json!(["body", "defs^3", "title"])
        );
    }

    fn snap(
        under: Option<Vec<&str>>,
        all: Option<Vec<&str>>,
        prefixes: Option<Vec<&str>>,
    ) -> CorpusSnapshot {
        let owned =
            |v: Option<Vec<&str>>| v.map(|names| names.into_iter().map(str::to_string).collect());
        CorpusSnapshot {
            under_prefix: owned(under),
            all_indices: owned(all),
            catalog_prefixes: owned(prefixes),
            finished_run: None,
            autoindex_mapped: None,
        }
    }

    #[test]
    fn a_missing_prefix_exits_nonzero_and_names_prefixes_on_the_node() {
        let (lines, exit) = empty_lookup_report(
            "search",
            "typo",
            "flush the tree",
            false,
            &snap(
                Some(vec![]),
                Some(vec!["sled-docs"]),
                Some(vec!["eng", "sled"]),
            ),
        );
        assert_eq!(exit, 1);
        let text = lines.join("\n");
        let headline = lines.first().expect("headline");
        assert!(
            headline.starts_with("no indices named typo-* — this is not a search result"),
            "{headline}"
        );
        assert!(
            headline.contains("prefixes on this node: eng, sled"),
            "the refusal line itself must name the prefixes: {headline}"
        );
        assert!(text.contains("no indices named typo-*"), "{text}");
        assert!(text.contains("prefixes on this node: eng, sled"), "{text}");
        assert!(
            text.contains("xerj search --prefix eng \"flush the tree\""),
            "{text}"
        );
        assert!(
            !text.contains("xerj autoindex"),
            "a node that already has a catalog must not be told to index: {text}"
        );
    }

    #[test]
    fn an_empty_catalog_keeps_the_autoindex_hint() {
        let (lines, exit) = empty_lookup_report(
            "search",
            "ax",
            "Db",
            true,
            &snap(Some(vec![]), Some(vec![]), Some(vec![])),
        );
        assert_eq!(exit, 1);
        let text = lines.join("\n");
        assert!(text.contains("xerj autoindex <folder>"), "{text}");
        assert!(text.contains("xerj def Db"), "{text}");
        assert!(suggests_def("Tree::flush"));
        assert!(suggests_def("Db"));
        assert!(!suggests_def("flush the tree"));
        assert!(!suggests_def("src/lib.rs"));
        assert!(
            !is_identifier("Tree::flush"),
            "def's query shape stays the narrower predicate"
        );
        let (qualified, _) = empty_lookup_report(
            "search",
            "eng",
            "Tree::flush",
            suggests_def("Tree::flush"),
            &snap(
                Some(vec!["eng-docs"]),
                Some(vec!["eng-docs"]),
                Some(vec!["eng"]),
            ),
        );
        let qualified = qualified.join("\n");
        assert!(
            qualified.contains("no match in eng-* for: Tree::flush"),
            "{qualified}"
        );
        assert!(
            qualified.contains("xerj def Tree::flush"),
            "a qualified name with zero hits must name def: {qualified}"
        );
        assert!(!text.contains("prefixes on this node"), "{text}");

        let (missing_catalog, exit) = empty_lookup_report(
            "search",
            "ax",
            "Db",
            false,
            &snap(Some(vec![]), Some(vec![]), None),
        );
        assert_eq!(exit, 1);
        let text = missing_catalog.join("\n");
        assert!(
            text.contains("xerj autoindex <folder>"),
            "a node with no catalog index and no user indices is empty: {text}"
        );
    }

    #[test]
    fn a_miss_on_a_real_prefix_exits_one_and_lists_the_others() {
        let (lines, exit) = empty_lookup_report(
            "search",
            "sled",
            "not a thing",
            false,
            &snap(
                Some(vec!["sled-docs"]),
                Some(vec!["sled-docs", "eng-docs"]),
                Some(vec!["sled"]),
            ),
        );
        assert_eq!(exit, EXIT_NO_MATCH, "{lines:?}");
        let text = lines.join("\n");
        assert!(text.contains("no match in sled-*"), "{text}");
        assert!(text.contains("prefixes on this node: sled"), "{text}");
        assert!(!text.contains("try: xerj search --prefix"), "{text}");
        assert!(!text.contains("xerj autoindex"), "{text}");

        let (def_lines, def_exit) = empty_lookup_report(
            "def",
            "nope",
            "Db",
            false,
            &snap(Some(vec![]), None, Some(vec!["sled"])),
        );
        assert_eq!(def_exit, 1);
        let def_text = def_lines.join("\n");
        assert!(def_text.contains("no indices named nope-*"), "{def_text}");
        assert!(
            def_text.contains("xerj def --prefix sled \"Db\""),
            "{def_text}"
        );
    }

    #[test]
    fn indices_are_listed_when_the_catalog_has_no_prefix() {
        let (lines, exit) = empty_lookup_report(
            "search",
            "typo",
            "q",
            false,
            &snap(
                Some(vec![]),
                Some(vec!["sled-docs", "eng-logs"]),
                Some(vec![]),
            ),
        );
        assert_eq!(exit, 1);
        let text = lines.join("\n");
        let headline = lines.first().expect("headline");
        assert!(
            headline.contains("indices on this node: sled-docs, eng-logs"),
            "index names stand in for prefixes on the refusal line: {headline}"
        );
        assert!(
            text.contains("indices on this node: sled-docs, eng-logs"),
            "{text}"
        );
        assert!(text.contains("catalog lists no prefixes"), "{text}");
        assert!(!text.contains("xerj autoindex"), "{text}");
    }

    /// #3269: `--prefix foo` on a node that only holds `grp-foo-*` names
    /// `grp-foo` as the closest prefix and the retry uses it, not the first
    /// prefix in sort order. An index-only node (no catalog) derives its
    /// prefixes from the index names; an empty node says so.
    #[test]
    fn a_missing_prefix_names_the_closest_one() {
        let (lines, exit) = empty_lookup_report(
            "search",
            "foo",
            "q",
            false,
            &snap(
                Some(vec![]),
                Some(vec!["aaa-docs", "grp-foo-docs"]),
                Some(vec!["aaa", "grp-foo"]),
            ),
        );
        assert_eq!(exit, 1);
        assert!(lines[0].contains("closest: grp-foo"), "{lines:?}");
        let text = lines.join("\n");
        assert!(
            text.contains("try: xerj search --prefix grp-foo \"q\""),
            "{text}"
        );

        let (lines, _) = empty_lookup_report(
            "search",
            "ab",
            "q",
            false,
            &snap(Some(vec![]), Some(vec!["a-b-docs"]), None),
        );
        assert!(lines[0].contains("closest: a-b"), "{lines:?}");

        let (lines, _) = empty_lookup_report(
            "def",
            "nope",
            "Db",
            false,
            &snap(Some(vec![]), Some(vec![]), Some(vec![])),
        );
        assert!(
            lines[0].contains("this node holds no indices yet"),
            "{lines:?}"
        );
    }

    #[test]
    fn a_sentence_that_matched_nothing_gets_one_retry_line() {
        let (lines, exit) = empty_lookup_report(
            "search",
            "sled",
            "how does the tree flush work",
            false,
            &snap(
                Some(vec!["sled-docs"]),
                Some(vec!["sled-docs"]),
                Some(vec!["sled"]),
            ),
        );
        assert_eq!(exit, EXIT_NO_MATCH);
        let text = lines.join("\n");
        assert!(text.contains("no match in sled-*"), "{text}");
        assert!(text.contains("two or three distinctive words"), "{text}");
    }

    #[test]
    fn catalog_prefix_values_keep_dataset_documents_and_drop_an_empty_prefix() {
        let body = json!({
            "hits": {"hits": [
                {"_source": {"doc_kind": "dataset", "prefix": "repo"}},
                {"_source": {"doc_kind": "run", "prefix": "repo"}},
                {"_source": {"doc_kind": "dataset", "prefix": "other"}},
                {"_source": {"prefix": ""}}
            ]}
        });
        assert_eq!(
            prefixes_from_catalog_body(&body),
            vec!["other".to_string(), "repo".to_string()]
        );
        assert!(prefixes_from_catalog_body(&json!({"hits": {}})).is_empty());
    }

    /// #1284: one index mapping `code` as `long` fails a wildcard `multi_match`
    /// or `match_phrase` on `code` for every index. Drop it. `keyword` `name`
    /// stays. A prose field that is numeric on any index is dropped too, and
    /// when that was the only lookup the query matches nothing rather than
    /// restoring the historical legs.
    #[test]
    fn a_numeric_field_is_dropped_from_multi_match_term_and_phrase() {
        let mapping = json!({
            "p-code": { "mappings": { "properties": {
                "name": { "type": "keyword" },
                "code": { "type": "text" },
                "defs": { "type": "text" },
                "title": { "type": "text" },
                "body": { "type": "text" }
            }}},
            "p-metrics": { "mappings": { "properties": {
                "code": { "type": "long" },
                "title": { "type": "integer" },
                "line": { "type": "long" }
            }}}
        });
        let names = mapped_property_names(&mapping).expect("mapping");
        let numeric = numeric_property_names(&mapping);
        assert!(numeric.contains("code") && numeric.contains("title") && numeric.contains("line"));
        assert!(!numeric.contains("name"), "keyword is not numeric");
        assert!(
            numeric_property_names(&json!({
                "only": { "mappings": { "properties": {
                    "half": { "type": "half_float" },
                    "scaled": { "type": "scaled_float" },
                    "unsigned": { "type": "unsigned_long" }
                }}}
            }))
            .len()
                == 3
        );

        let body = search_query_body_for_mapping("timeout", 5, Some(&names), Some(&numeric));
        let query = body["query"].to_string();
        assert!(!query.contains("code"), "{query}");
        assert!(!query.contains("title"), "{query}");
        assert!(query.contains("name"), "{query}");
        assert!(query.contains("defs"), "{query}");
        assert!(query.contains("body"), "{query}");
        let fields = body["query"]["bool"]["should"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|clause| clause.get("multi_match"))
            .unwrap()["fields"]
            .as_array()
            .unwrap();
        assert!(fields
            .iter()
            .all(|f| f.as_str().unwrap().split('^').next() != Some("code")));
        assert!(fields
            .iter()
            .all(|f| f.as_str().unwrap().split('^').next() != Some("title")));

        let prose = json!({
            "logs": { "mappings": { "properties": {
                "message": { "type": "double" }
            }}}
        });
        let prose_names = mapped_property_names(&prose).unwrap();
        let prose_numeric = numeric_property_names(&prose);
        let none =
            search_query_body_for_mapping("timeout", 5, Some(&prose_names), Some(&prose_numeric));
        assert!(none["query"].get("match_none").is_some(), "{none}");
    }

    fn hit(path_key: &str, path: &str, score: f64) -> Value {
        json!({
            "_score": score,
            "_source": { path_key: path }
        })
    }

    /// #2122: a test/example path that only barely leads is ranked behind the
    /// implementation, and it is still in the page. A test that scores more
    /// than twice as high stays ahead of the implementation. A `*.test.ts`
    /// file is not a demoted path — the predicate is `path_is_demoted`, not
    /// a second rule list.
    #[test]
    fn code_search_penalizes_test_paths_and_keeps_them() {
        let mut hits = vec![
            hit("ax_path", "src/tests/render.test.tsx", 12.0),
            hit("ax_path", "examples/App.tsx", 11.0),
            hit("ax_path", "src/render.tsx", 9.0),
            hit("path", "tests/render_contract.rs", 30.0),
            hit("ax_path", "src/Foo.test.tsx", 14.0),
            hit("ax_path", "src/fixtures/transcript.json", 8.0),
        ];
        rank_plain_search_hits(&mut hits, true, 5, "");
        let paths: Vec<&str> = hits
            .iter()
            .map(|h| {
                h["_source"]
                    .get("ax_path")
                    .or_else(|| h["_source"].get("path"))
                    .and_then(Value::as_str)
                    .unwrap()
            })
            .collect();
        // 30→15 and 14 stay ahead of the implementation at 9. 12→6 drops behind
        // it but stays on the page. 11→5.5 falls off the page of 5; it is
        // not deleted when the page has room (asserted below).
        assert_eq!(
            paths,
            vec![
                "tests/render_contract.rs",
                "src/Foo.test.tsx",
                "src/render.tsx",
                "src/fixtures/transcript.json",
                "src/tests/render.test.tsx",
            ],
            "{paths:?}"
        );
        let mut wide = vec![
            hit("ax_path", "examples/App.tsx", 11.0),
            hit("ax_path", "src/render.tsx", 9.0),
        ];
        rank_plain_search_hits(&mut wide, true, 5, "");
        assert_eq!(wide.len(), 2, "a demoted hit stays when it still fits");
        assert_eq!(wide[0]["_source"]["ax_path"], "src/render.tsx");
        assert_eq!(wide[1]["_source"]["ax_path"], "examples/App.tsx");
        assert_eq!(wide[1]["_score"], json!(5.5));
        assert_eq!(wide[0]["_score"], json!(9.0));

        let mut only_tests = vec![
            hit("ax_path", "tests/a.rs", 10.0),
            hit("ax_path", "fuzz/targets/b.rs", 8.0),
        ];
        rank_plain_search_hits(&mut only_tests, true, 5, "");
        assert_eq!(only_tests[0]["_source"]["ax_path"], "tests/a.rs");
        assert_eq!(only_tests[1]["_source"]["ax_path"], "fuzz/targets/b.rs");
        assert_eq!(only_tests[0]["_score"], json!(5.0));

        let mut prose = vec![
            hit("ax_path", "tests/a.rs", 12.0),
            hit("ax_path", "src/render.tsx", 9.0),
        ];
        rank_plain_search_hits(&mut prose, false, 1, "");
        assert_eq!(prose.len(), 2, "a prose page is not trimmed");
        assert_eq!(prose[0]["_source"]["ax_path"], "tests/a.rs");
        assert_eq!(prose[0]["_score"], json!(12.0));
    }

    /// The fetch is wider than `-k` on purpose, and the query body does not
    /// grow a `function_score` / `ax_path` wildcard to do the demotion.
    #[test]
    fn code_search_window_is_local_and_wider_than_the_page() {
        assert_eq!(search_fetch_size(5), 45);
        assert!(search_fetch_size(5) > 5);
        let body = search_query_body("render the transcript", 5);
        let rendered = body["query"].to_string();
        assert!(!rendered.contains("function_score"), "{rendered}");
        assert!(!rendered.contains("ax_path"), "{rendered}");
        assert_eq!(body["size"], 5, "the builder stays at k; the CLI widens");
    }

    /// Catalog stubs still sink, on a code page and a prose page.
    #[test]
    fn path_penalty_does_not_undo_catalog_demotion() {
        let mut hits = vec![
            json!({"_score": 30.0, "_source": {"ax_path": "src/model.pyi"}}),
            hit("ax_path", "tests/test_model.py", 12.0),
            hit("ax_path", "src/model.py", 9.0),
        ];
        rank_plain_search_hits(&mut hits, true, 5, "");
        let paths: Vec<&str> = hits
            .iter()
            .map(|h| h["_source"]["ax_path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            vec!["src/model.py", "tests/test_model.py", "src/model.pyi"]
        );
    }

    /// Serve `xerj search`'s no-hit reads from fixed bodies until `stop` is
    /// set: `rp-docs` exists with the `ax_run` provenance field when
    /// `autoindex` is set, and the catalog search answers `catalog` (`None`
    /// is a missing catalog).
    fn no_hit_node(
        catalog: Option<&'static str>,
        autoindex: bool,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering;
        let listener = crate::test_loopback::bind();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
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
                let (status, body) = if line.contains("/_mapping") {
                    let props = if autoindex {
                        r#"{"ax_run":{"type":"keyword"},"body":{"type":"text"}}"#
                    } else {
                        r#"{"body":{"type":"text"}}"#
                    };
                    (
                        "200 OK",
                        format!(r#"{{"rp-docs":{{"mappings":{{"properties":{props}}}}}}}"#),
                    )
                } else if line.contains("/_cat/indices/") {
                    ("200 OK", r#"[{"index":"rp-docs"}]"#.to_string())
                } else if line.contains("/_cat/indices") {
                    (
                        "200 OK",
                        "green open rp-docs u1 1 0 0 0 1kb 1kb\n".to_string(),
                    )
                } else if line.contains("/autoindex-catalog/_search") {
                    match catalog {
                        Some(body) => ("200 OK", body.to_string()),
                        None => (
                            "404 Not Found",
                            r#"{"error":{"type":"index_not_found_exception","reason":"no such index [autoindex-catalog]"},"status":404}"#
                                .to_string(),
                        ),
                    }
                } else {
                    ("404 Not Found", r#"{"error":"unexpected"}"#.to_string())
                };
                let _ = write!(
                    sock,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, stop, server)
    }

    fn no_hit_report(
        command: &str,
        catalog: Option<&'static str>,
        autoindex: bool,
    ) -> (String, i32) {
        let (url, stop, server) = no_hit_node(catalog, autoindex);
        let es = Es::new(&url, None).unwrap();
        let snap = corpus_snapshot(&es, "rp");
        let (lines, exit) = empty_lookup_report(command, "rp", "refresh_once", false, &snap);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        server.join().unwrap();
        (lines.join("\n"), exit)
    }

    /// #2670: during a first `xerj autoindex` run the prefix's indices exist
    /// before they hold anything searchable. A miss then must say no run has
    /// finished under the prefix, not hint that `--prefix` is wrong. A prefix
    /// whose run did finish, a longer finished prefix (`rp-2` also matches
    /// `rp-*`) and indices autoindex did not create keep the old hints.
    #[test]
    fn a_miss_before_any_run_finished_says_so_instead_of_blaming_the_prefix() {
        let runs = |prefix: &str| -> &'static str {
            match prefix {
                "" => r#"{"hits":{"total":{"value":0,"relation":"eq"},"hits":[]}}"#,
                "other" => {
                    r#"{"hits":{"total":{"value":1,"relation":"eq"},"hits":[{"_source":{"doc_kind":"run","prefix":"other"}}]}}"#
                }
                "rp-2" => {
                    r#"{"hits":{"total":{"value":1,"relation":"eq"},"hits":[{"_source":{"doc_kind":"run","prefix":"rp-2"}}]}}"#
                }
                _ => {
                    r#"{"hits":{"total":{"value":1,"relation":"eq"},"hits":[{"_source":{"doc_kind":"run","prefix":"rp"}}]}}"#
                }
            }
        };
        let pending = "no xerj autoindex run under --prefix rp has finished on this node yet";
        for (label, catalog) in [
            ("empty catalog", Some(runs(""))),
            ("missing catalog", None),
            ("another prefix finished", Some(runs("other"))),
        ] {
            let (text, exit) = no_hit_report("search", catalog, true);
            assert_eq!(exit, EXIT_NO_MATCH, "{label}: {text}");
            assert!(
                text.contains("no match in rp-* for: refresh_once"),
                "{label}: {text}"
            );
            assert!(text.contains(pending), "{label}: {text}");
            assert!(
                !text.contains("--prefix is the index name") && !text.contains("try: xerj"),
                "{label}: the prefix is right, its run has not finished: {text}"
            );
        }

        let (text, _) = no_hit_report("def", Some(runs("")), true);
        assert!(
            text.contains("no definition in rp-* for: refresh_once"),
            "{text}"
        );
        assert!(text.contains(pending), "{text}");

        let (text, _) = no_hit_report("search", Some(runs("rp")), true);
        assert!(
            text.contains("no match in rp-* for: refresh_once"),
            "{text}"
        );
        assert!(!text.contains("has finished on this node"), "{text}");

        let (text, _) = no_hit_report("search", Some(runs("rp-2")), true);
        assert!(!text.contains("has finished on this node"), "{text}");
        assert!(text.contains("try: xerj search --prefix rp-2"), "{text}");

        let (text, _) = no_hit_report("search", Some(runs("")), false);
        assert!(!text.contains("has finished on this node"), "{text}");
        assert!(text.contains("--prefix is the index name"), "{text}");
    }

    // ── `--meatl`, and the answer hits the MCP tools render from ───────────

    fn parsed(args: &[&str]) -> ParsedSearch {
        match parse_search_cli(args.iter().map(|a| a.to_string()), String::new(), None) {
            Ok(SearchCli::Query(parsed)) => parsed,
            other => panic!("not a query: {other:?}"),
        }
    }

    #[test]
    fn format_flags_default_to_leane_passage_and_preserve_legacy_modes() {
        assert_eq!(
            parsed(&["retry policy"]).output_format,
            AnswerFormat::LeanePassage
        );
        assert_eq!(
            parsed(&["--leant", "retry policy"]).output_format,
            AnswerFormat::Leane
        );
        assert_eq!(
            parsed(&["--leant-passage", "retry policy"]).output_format,
            AnswerFormat::LeanePassage
        );
        // Legacy aliases must parse identically to `--leant` / `--leant-passage`.
        assert_eq!(
            parsed(&["--leane", "retry policy"]).output_format,
            parsed(&["--leant", "retry policy"]).output_format
        );
        assert_eq!(
            parsed(&["--leane-passage", "retry policy"]).output_format,
            parsed(&["--leant-passage", "retry policy"]).output_format
        );
        assert_eq!(
            parsed(&["--text", "retry policy"]).output_format,
            AnswerFormat::Cli
        );
        assert_eq!(
            parsed(&["--prose", "retry policy"]).output_format,
            AnswerFormat::Cli
        );
        assert_eq!(
            parsed(&["--meatl", "retry policy"]).output_format,
            AnswerFormat::Meatl
        );
        assert_eq!(
            parsed(&["retry policy", "--meatl-passage"]).output_format,
            AnswerFormat::MeatlPassage
        );
        assert!(USAGE.contains("--leant ") && USAGE.contains("--leant-passage"));
        assert!(USAGE.contains("LeanT"), "{USAGE}");
        assert!(USAGE.contains("https://leant.org/spec"), "{USAGE}");
        assert!(USAGE.contains("tools/xerj-code/LEANT.md"), "{USAGE}");
        assert!(USAGE.contains("--leane") && USAGE.contains("--leane-passage"));
        assert!(USAGE.contains("--meatl ") && USAGE.contains("--meatl-passage"));
        assert!(USAGE.contains("tools/xerj-code/MEATL.md"), "{USAGE}");
    }

    #[test]
    fn answer_hits_carry_the_cited_location_the_kind_and_the_passage() {
        let hits = vec![
            json!({"_index": "ax-docs", "_score": 12.5,
                   "_source": {"ax_path": "src/wal.rs", "line": 40, "kind": "function",
                               "code": "fn rotate(&mut self)"}}),
            json!({"_index": "ax-docs", "_score": 3.0,
                   "_source": {"ax_path": "guide.pdf", "page": 3, "title": "Rotation"}}),
            json!({"_index": "ax-docs", "_score": 2.0,
                   "_source": {"ax_path": "archive/old/wal.rs", "start_line": 7},
                   "fields": {"_passage": [{"field": "body", "ordinal": 6, "text": "old rotate"}]}}),
        ];
        let answer = answer_hits(&hits, &std::collections::BTreeMap::new());
        assert_eq!(answer[0].loc, "src/wal.rs:40");
        assert_eq!(answer[0].path, "src/wal.rs");
        assert!(answer[0].has_line);
        assert_eq!(answer[0].kind.as_deref(), Some("function"));
        assert_eq!(answer[0].text.as_deref(), Some("fn rotate(&mut self)"));
        assert_eq!(answer[0].score, Some(12.5));
        // A page is cited as a page: it is not a line.
        assert_eq!(answer[1].loc, "guide.pdf page 3");
        assert!(!answer[1].has_line);
        assert_eq!(answer[1].text.as_deref(), Some("Rotation"));
        assert!(answer[2].archived);
        assert_eq!(answer[2].loc, "archive/old/wal.rs:7");

        // The lines `--meatl` prints: one per file, grammar-checked.
        let lines = render_answer(
            &xerj_common::xccode::render::one_hit_per_file(answer, 5),
            &AnswerOpts {
                format: AnswerFormat::MeatlPassage,
                snippet_chars: MEATL_PASSAGE_CHARS,
                show_score: false,
                more_hint: None,
                max_lines: None,
            },
        );
        assert_eq!(
            lines,
            "@ok f=src/wal.rs:40 kind=function p=\"fn rotate(&mut self)\"\n\
             @ok f=\"guide.pdf page 3\" p=\"Rotation\"\n\
             @ok f=archive/old/wal.rs:7 archived p=\"old rotate\"\n"
        );
        for line in lines.lines() {
            assert_eq!(
                xerj_common::xccode::render::meatl_check(line),
                Ok(()),
                "{line}"
            );
        }
    }

    #[test]
    fn hits_from_two_folders_keep_the_folder_in_the_file_identity() {
        let hits = vec![
            json!({"_index": "ax-a-docs", "_source": {"ax_path": "pdf/SKILL.md", "line": 3}}),
            json!({"_index": "ax-b-docs", "_source": {"ax_path": "pdf/SKILL.md", "line": 3}}),
        ];
        let mut roots = std::collections::BTreeMap::new();
        // Catalog prefix -> the folder it was indexed from.
        roots.insert("ax-a".to_string(), "/home/u/.claude/skills".to_string());
        roots.insert("ax-b".to_string(), "/home/u/.codex/skills".to_string());
        let answer = answer_hits(&hits, &roots);
        assert_eq!(answer[0].loc, "/home/u/.claude/skills/pdf/SKILL.md:3");
        assert_ne!(answer[0].path, answer[1].path, "two folders, two files");
        let kept = xerj_common::xccode::render::one_hit_per_file(answer, 5);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn a_stale_index_is_one_meatl_line_with_the_reindex_command() {
        let hint = staleness::StalenessHint {
            code: "index_stale",
            reason: "The index for prefix `tv` was last built at 2026-10-23T23:46:52Z. `src/a.rs` is newer than that index, so a page on disk can be missing from these results. Reindex with: xerj autoindex /repo --prefix tv".into(),
            indexed_at: "2026-10-23T23:46:52Z".into(),
            root: "/repo".into(),
            run_id: String::new(),
            prefix: "tv".into(),
            path: "src/a.rs".into(),
            change: "newer",
        };
        assert_eq!(
            stale_fix_command(&hint),
            Some("xerj autoindex /repo --prefix tv")
        );
        let line = stale_meatl_line(&hint);
        assert_eq!(
            line,
            "@weak why=index-stale fix=\"xerj autoindex /repo --prefix tv\"\n"
        );
        assert_eq!(
            xerj_common::xccode::render::meatl_check(line.trim_end()),
            Ok(())
        );
        assert_eq!(no_match_slug(0), "no-match");
        assert_eq!(no_match_slug(1), "no-index-under-prefix");
    }

    /// The page a symbol-heavy question gets back: each file twice, its
    /// best symbol and then its file-body passage, every passage 20 lines.
    fn twice_per_file(files: usize) -> Vec<Value> {
        let passage: String = (0..20)
            .map(|i| format!("line {i} of the passage\n"))
            .collect();
        let mut hits = Vec::new();
        for f in 0..files {
            let path = format!("src/f{f}.py");
            let score = 100.0 - f as f64;
            let mut sym = symbol(&path, &format!("s{f}"), 10 + f as u64, score);
            sym["fields"] = json!({"_passage": [{"field": "impl", "text": passage}]});
            hits.push(sym);
            let mut body = file_body(&path, score);
            body["fields"] = json!({"_passage": [{"field": "body", "text": passage}]});
            hits.push(body);
        }
        hits
    }

    fn header_locs(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|l| l.strip_prefix("─── "))
            .map(|l| l.split("  ").next().unwrap_or("").to_string())
            .collect()
    }

    /// A symbol hit and the file-body hit of the same file used to print as
    /// two blocks, so `-k 5` named about three files and an agent's
    /// `| head -60` never saw the right one.
    #[test]
    fn each_file_prints_once_and_ten_files_fit_in_sixty_lines() {
        let hits = twice_per_file(12);
        let answer = answer_hits(&hits, &std::collections::BTreeMap::new());
        let text = cli_text_page(answer, 5, DEFAULT_FULL_CHARS, "ax-*");

        let locs = header_locs(&text);
        let paths: BTreeSet<String> = locs
            .iter()
            .map(|l| {
                l.split(" (also")
                    .next()
                    .unwrap_or("")
                    .rsplit_once(':')
                    .unwrap()
                    .0
                    .to_string()
            })
            .collect();
        assert_eq!(locs.len(), 5, "{text}");
        assert_eq!(paths.len(), 5, "one block per file:\n{text}");

        let head: Vec<&str> = text.lines().take(60).collect();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for f in 0..12 {
            if head.iter().any(|l| l.contains(&format!("src/f{f}.py:"))) {
                seen.insert(format!("src/f{f}.py"));
            }
        }
        assert_eq!(seen.len(), 10, "ten files in the first 60 lines:\n{text}");
        let also = head
            .iter()
            .find(|l| l.starts_with("also: "))
            .expect("an also: line");
        assert_eq!(
            also.split_whitespace().count(),
            1 + CLI_TAIL_FILES,
            "{also}"
        );
        assert!(
            !text.contains("src/f10.py") && !text.contains("src/f11.py"),
            "{text}"
        );
        assert!(
            text.lines().count() <= 50,
            "{} lines:\n{text}",
            text.lines().count()
        );
        assert!(text.contains("\n10 file(s) from 'ax-*'."), "{text}");

        // No path:line is printed twice anywhere on the page.
        let mut cited: Vec<String> = locs.clone();
        cited.extend(also.split_whitespace().skip(1).map(str::to_string));
        let distinct: BTreeSet<&String> = cited.iter().collect();
        assert_eq!(distinct.len(), cited.len(), "{text}");
    }

    #[test]
    fn a_passage_is_cut_to_six_lines_only_at_the_default_width() {
        let answer = || answer_hits(&twice_per_file(1), &std::collections::BTreeMap::new());
        let passage_lines =
            |text: &str| text.lines().filter(|l| l.starts_with("    line ")).count();
        let cut = cli_text_page(answer(), 5, DEFAULT_FULL_CHARS, "ax-*");
        assert_eq!(passage_lines(&cut), CLI_PASSAGE_LINES, "{cut}");
        assert!(cut.contains("… (--full 1200 to see more)"), "{cut}");
        let wide = cli_text_page(answer(), 5, 2000, "ax-*");
        assert_eq!(passage_lines(&wide), 20, "{wide}");
        assert!(!wide.contains("also: "), "{wide}");
    }

    #[test]
    fn the_text_window_is_wide_enough_for_one_hit_per_file() {
        assert_eq!(cli_text_window(0), 0);
        assert_eq!(cli_text_window(5), 30);
        assert_eq!(cli_text_window(20), 75);
        assert_eq!(cli_text_window(500), 500);
    }

    #[test]
    fn rare_identifier_abstention_clears_unrelated_hits_and_keeps_matches() {
        let mut noisy = json!({
            "hits": {
                "total": {"value": 1, "relation": "eq"},
                "hits": [{
                    "_id": "src/config.rs#configure",
                    "_score": 5.0,
                    "_source": {
                        "ax_path": "src/config.rs",
                        "code": "pub fn configure_engine() {}"
                    }
                }]
            }
        });
        apply_rare_identifier_abstention(
            &mut noisy,
            "where is QuantumFluxStabilizer configured in the engine",
        );
        assert_eq!(noisy["not_found"], json!(true));
        assert_eq!(noisy["hits"]["hits"], json!([]));

        // Real match (including partial camelCase match) is preserved.
        let mut matched = json!({
            "hits": {
                "total": {"value": 1, "relation": "eq"},
                "hits": [{
                    "_id": "src/liveDoc.ts#replaceLiveDocumentHtml",
                    "_score": 10.0,
                    "_source": {
                        "ax_path": "packages/editor/src/liveDoc.ts",
                        "code": "export function replaceLiveDocumentHtml() {}"
                    }
                }]
            }
        });
        apply_rare_identifier_abstention(&mut matched, "where is replaceLiveDocument defined");
        assert!(matched.get("not_found").is_none());
        assert_eq!(matched["hits"]["hits"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn rank_plain_search_hits_demotes_arb_grafana_and_minified_bundles() {
        let mut hits = vec![
            file_body("l10n/app_ru.arb", 30.0),
            file_body("monitoring/grafana_dashboard.json", 25.0),
            file_body("apps/web/spa/builds/chunk.0a9f.min.js", 20.0),
            file_body("packages/editor/src/liveDoc.ts", 5.0),
            file_body("packages/brain/src/docContent.ts", 4.0),
        ];
        rank_plain_search_hits(
            &mut hits,
            true,
            5,
            "replaceLiveDocumentHtml brain_update_doc_content",
        );
        assert_eq!(
            hits[0].pointer("/_source/ax_path").unwrap(),
            "packages/editor/src/liveDoc.ts"
        );
        assert_eq!(
            hits[1].pointer("/_source/ax_path").unwrap(),
            "packages/brain/src/docContent.ts"
        );
    }

    #[test]
    fn search_folder_context_inherits_overrides_dedups_and_stays_silent_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src/payments/v2")).unwrap();
        std::fs::create_dir_all(root.join("src/payments/legacy")).unwrap();
        std::fs::create_dir_all(root.join("src/util")).unwrap();

        let hits = vec![
            symbol("src/payments/legacy/charge.rs", "charge", 10, 12.0),
            symbol("src/payments/legacy/refund.rs", "refund", 20, 11.0),
            symbol("src/payments/v2/stripe.rs", "stripe_pay", 5, 10.0),
            symbol("src/util/fmt.rs", "fmt_amt", 3, 9.0),
        ];
        let mut roots = std::collections::BTreeMap::new();
        roots.insert("ax".to_string(), root.display().to_string());

        // Absent: zero output change in both LeanT and legacy text.
        let answer_absent = answer_hits(&hits, &roots);
        assert!(folder_contexts_for_answer(&answer_absent, &hits, &roots).is_empty());
        assert_eq!(
            cli_text_page_with_roots(answer_absent.clone(), &hits, &roots, 5, 600, "ax-*"),
            cli_text_page(answer_absent, 5, 600, "ax-*")
        );

        // Parent .xerj-context inherited by legacy/, overridden by v2/.
        std::fs::write(
            root.join("src/payments/.xerj-context"),
            "PCI scope — never log card numbers.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/payments/v2/.xerj-context"),
            "v2 Stripe flow\x07\x1b[31m — feature-flagged\n",
        )
        .unwrap();

        let answer = answer_hits(&hits, &roots);
        let contexts = folder_contexts_for_answer(&answer, &hits, &roots);
        assert_eq!(contexts.len(), 2, "{contexts:?}");
        assert_eq!(contexts[0].dir, "src/payments");
        assert_eq!(contexts[0].note, "PCI scope — never log card numbers.");
        assert_eq!(contexts[1].dir, "src/payments/v2");
        assert_eq!(contexts[1].note, "v2 Stripe flow — feature-flagged");

        // LeanT output emits each unique directory once and passes leane_check.
        let leane = format!(
            "{}{}",
            render_folder_contexts(&contexts, AnswerFormat::LeanePassage),
            render_answer(
                &answer,
                &AnswerOpts {
                    format: AnswerFormat::LeanePassage,
                    snippet_chars: 200,
                    show_score: false,
                    more_hint: None,
                    max_lines: None,
                },
            )
        );
        assert_eq!(leane.matches("ctx src/payments/ : ").count(), 1, "{leane}");
        assert_eq!(
            leane.matches("ctx src/payments/v2/ : ").count(),
            1,
            "{leane}"
        );
        assert_eq!(xerj_common::xccode::render::leane_check(&leane), Ok(()));

        // Legacy text output also includes deduplicated context lines.
        let cli = cli_text_page_with_roots(answer, &hits, &roots, 5, 600, "ax-*");
        assert_eq!(cli.matches("context src/payments/: ").count(), 1, "{cli}");
        assert_eq!(
            cli.matches("context src/payments/v2/: ").count(),
            1,
            "{cli}"
        );
    }
}
