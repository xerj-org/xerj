//! Query shaping shared by the code-search surfaces: `xerj search`
//! (xerj-autoindex) and the `xerj_search` MCP tool (xerj-mcp), issue #1364.
//!
//! One implementation, so the CLI and the MCP tool cannot drift on which
//! natural-language glue words a multi-word question drops.

use std::collections::BTreeSet;

use serde_json::{json, Value};

fn is_two_letter_tech_term(w: &str) -> bool {
    matches!(
        w,
        "db" | "ui"
            | "ux"
            | "ip"
            | "gc"
            | "vm"
            | "id"
            | "kv"
            | "ir"
            | "ci"
            | "pr"
            | "ai"
            | "ml"
            | "tx"
            | "rx"
            | "fs"
            | "fd"
            | "pk"
            | "fk"
    )
}

fn is_three_letter_glue_word(w: &str) -> bool {
    matches!(
        w,
        "del"
            | "por"
            | "los"
            | "las"
            | "una"
            | "uno"
            | "con"
            | "sin"
            | "sus"
            | "mis"
            | "tus"
            | "nos"
            | "les"
            | "mas"
            | "muy"
            | "tan"
            | "que"
            | "son"
            | "fue"
            | "era"
            | "ser"
            | "hay"
            | "the"
            | "and"
            | "for"
            | "not"
            | "are"
            | "but"
            | "can"
            | "all"
            | "has"
            | "had"
            | "was"
            | "one"
            | "out"
            | "who"
            | "how"
            | "why"
            | "his"
            | "her"
            | "its"
            | "our"
            | "you"
            | "any"
            | "may"
            | "via"
            | "per"
            | "des"
            | "aux"
            | "par"
            | "sur"
            | "une"
            | "est"
            | "ses"
            | "vos"
            | "ils"
            | "pas"
            | "qui"
            | "der"
            | "die"
            | "das"
            | "den"
            | "dem"
            | "ein"
            | "und"
            | "mit"
            | "von"
            | "aus"
            | "bei"
            | "vor"
            | "zur"
            | "zum"
            | "wie"
            | "wir"
            | "sie"
            | "ich"
            | "uma"
            | "dos"
            | "nas"
            | "com"
            | "sem"
            | "seu"
            | "sua"
            | "nao"
            | "gli"
            | "nel"
            | "sul"
            | "col"
            | "tra"
            | "fra"
            | "che"
            | "non"
            | "piu"
    )
}

fn is_natural_language_glue_token(clean: &str) -> bool {
    if clean.is_empty() || clean.contains('_') {
        return false;
    }
    if !clean.chars().all(|c| c.is_alphabetic() && c.is_lowercase()) {
        return false;
    }
    let char_len = clean.chars().count();
    (char_len <= 2 && !is_two_letter_tech_term(clean)) || is_three_letter_glue_word(clean)
}

/// Normalize a plain-words `xerj search` / `xerj_search` query before expanding it into
/// `multi_match` / `match_phrase` / `term` clauses (#1364):
///
/// 1. Deduplicate tokens case-insensitively while preserving first-seen order
///    so a repeated word (`"de"` ×3) never gets 3× BM25 multiplication.
/// 2. When a query has 3+ distinct tokens, drop lowercase natural-language
///    glue tokens (`"de"`, `"el"`, `"la"`, `"en"`, `"the"`, `"of"`, `"in"`, …)
///    so short function/variable names like `de` or `in` on `name^4` / `title`
///    cannot outscore files matching the query's content words, and unrelated
///    questions that only share `"de"` do not collapse onto the same top hits.
///    Single-token queries (`xerj search de`) and 2-token queries keep all
///    tokens untouched, as do UPPERCASE/camelCase acronyms (`IO`, `DB`, `ID`)
///    and alphanumeric tokens (`v2`, `u8`, `o68`).
pub fn normalize_code_search_query(query: &str) -> String {
    let mut seen = Vec::<String>::new();
    let mut dedup = Vec::<&str>::new();
    for raw in query.split_whitespace() {
        let clean = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if clean.is_empty() {
            continue;
        }
        let lower = clean.to_lowercase();
        if !seen.contains(&lower) {
            seen.push(lower);
            dedup.push(clean);
        }
    }
    // Under three distinct tokens the query is a lookup, not a question:
    // return it verbatim. Re-joining the trimmed tokens here would strip
    // identifier punctuation — R's `.mensaje_motor` (the #1364 reporter's own
    // control query) would lose its leading dot and miss the exact-`name`
    // `term` clause.
    if dedup.len() < 3 {
        return query.trim().to_string();
    }
    let content: Vec<&str> = dedup
        .iter()
        .copied()
        .filter(|tok| !is_natural_language_glue_token(tok))
        .collect();
    if content.is_empty() {
        dedup.join(" ")
    } else {
        content.join(" ")
    }
}

/// True when `q` reads as a sentence or question rather than a lookup.
///
/// Three or more words, at least two of them plain words (letters only, no
/// `_`, `::`, `.` or inner capital, so `getUserInfo` and `parse_config` are
/// not), or any query ending in `?`. Scripts without case (Persian, CJK)
/// count as plain words. One or two words are a lookup.
pub fn looks_natural_language(q: &str) -> bool {
    let q = q.trim();
    if q.is_empty() {
        return false;
    }
    if q.ends_with('?') && q.split_whitespace().count() >= 2 {
        return true;
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    if words.len() < 3 {
        return false;
    }
    let plain = words
        .iter()
        .filter(|w| {
            let w = w.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '"' | '\'' | '(' | ')'));
            let mut chars = w.chars();
            match chars.next() {
                Some(first) if first.is_alphabetic() => {
                    chars.all(|c| c.is_alphabetic() && !c.is_uppercase())
                }
                _ => false,
            }
        })
        .count();
    plain >= 2
}

/// English function words a question carries and source code does not
/// answer to. Closed classes only (articles, pronouns, auxiliaries,
/// prepositions, question words) plus the filler a question about behaviour
/// opens with (`happens`, `someone`, `something`). Nouns and verbs a
/// question is about are never listed: a hand-written keyword list that
/// dropped those lost rank-1 answers (span@1 5 -> 4 of 60).
fn is_question_function_word(w: &str) -> bool {
    matches!(
        w,
        "this"
            | "that"
            | "these"
            | "those"
            | "there"
            | "here"
            | "they"
            | "them"
            | "their"
            | "she"
            | "him"
            | "your"
            | "were"
            | "been"
            | "being"
            | "does"
            | "did"
            | "done"
            | "doing"
            | "have"
            | "having"
            | "will"
            | "would"
            | "shall"
            | "should"
            | "could"
            | "might"
            | "must"
            | "what"
            | "where"
            | "which"
            | "whom"
            | "whose"
            | "when"
            | "with"
            | "from"
            | "into"
            | "onto"
            | "off"
            | "over"
            | "under"
            | "about"
            | "after"
            | "before"
            | "between"
            | "through"
            | "during"
            | "than"
            | "then"
            | "nor"
            | "only"
            | "own"
            | "same"
            | "too"
            | "very"
            | "just"
            | "also"
            | "each"
            | "every"
            | "some"
            | "more"
            | "most"
            | "other"
            | "such"
            | "both"
            | "few"
            | "get"
            | "gets"
            | "got"
            | "happen"
            | "happens"
            | "happened"
            | "someone"
            | "something"
            | "anyone"
            | "anything"
            | "somebody"
    )
}

/// The content words of a plain-words question about code, in the order
/// asked, or `None` when `query` is a lookup.
///
/// A question is what [`looks_natural_language`] says it is. Its glue words
/// ([`normalize_code_search_query`]) and English function words are dropped;
/// what is left is what the `multi_match`, the #2327 coverage clauses and
/// [`crate::code_rank`] match on. Fewer than two content words left is a
/// lookup again: one word cannot be covered "more" or "closer together".
pub fn question_content_terms(query: &str) -> Option<Vec<String>> {
    if !looks_natural_language(query) {
        return None;
    }
    let mut seen: Vec<String> = Vec::new();
    let mut terms: Vec<String> = Vec::new();
    for raw in query.split_whitespace() {
        let clean = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if clean.is_empty() {
            continue;
        }
        let lower = clean.to_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        seen.push(lower.clone());
        // A plain word, or one with only its first letter capital (`What`
        // at the start of a sentence). `IO`, `getUser` and `parse_config`
        // are names and are always kept.
        let mut chars = clean.chars();
        let word = !clean.contains('_')
            && chars.next().is_some_and(char::is_alphabetic)
            && chars.all(|c| c.is_alphabetic() && c.is_lowercase());
        if word && (is_natural_language_glue_token(&lower) || is_question_function_word(&lower)) {
            continue;
        }
        terms.push(clean.to_string());
    }
    (terms.len() >= 2).then_some(terms)
}

/// Boost on the exact-phrase clause `xerj search` and the plain-string
/// `xerj_search` MCP tool put on content fields (`body`, and `text` /
/// `message` / `impl` where mapped).
///
/// Below the `defs` phrase boost (8) on purpose: when a query is both a
/// symbol's words and a phrase in some file, the definition still ranks
/// first. It only has to beat the `most_fields` sum a short `defs` list
/// collects from partial term overlap (`MemoryCandidate` matching
/// `memory candidate …`), which on a long file body is several times the
/// body's own BM25 score.
pub const EXACT_PHRASE_BOOST: f64 = 4.0;

/// Score added when a multi-term question matches on coverage, not on one
/// short symbol field (#2327).
///
/// A `name^4` / `code^2` hit whose text is `type Token = string` collects a
/// large BM25 score from field length. Definition pages in this crate's
/// tests sit near 172. One thousand sits above that, so a hit that contains
/// at least half the content terms sorts ahead of a one-term name. A hit
/// that contains every term gets this boost a second time.
pub const COVERAGE_MATCH_BOOST: f64 = 1000.0;

/// Extra `constant_score` clauses for a question with at least three content
/// tokens. Empty for a one- or two-token lookup — that is an identifier
/// search, and the exact `name` term stays the strongest signal.
///
/// The first clause matches at least half the tokens (rounded up). The
/// second matches every token. Both are filters: they do not multiply BM25,
/// and a document that fails them still matches the recall clauses.
pub fn coverage_match_clauses(query: &str, fields: &[String]) -> Vec<Value> {
    let shaped = normalize_code_search_query(query);
    let tokens: Vec<&str> = shaped.split_whitespace().collect();
    if tokens.len() < 3 || fields.is_empty() {
        return Vec::new();
    }
    let need = tokens.len().saturating_add(1) / 2;
    let per_term: Vec<Value> = tokens
        .iter()
        .map(|token| {
            json!({
                "multi_match": {
                    "query": token,
                    "fields": fields,
                    "type": "most_fields"
                }
            })
        })
        .collect();
    vec![
        json!({
            "constant_score": {
                "filter": {
                    "bool": {
                        "should": per_term,
                        "minimum_should_match": need
                    }
                },
                "boost": COVERAGE_MATCH_BOOST
            }
        }),
        json!({
            "constant_score": {
                "filter": {
                    "multi_match": {
                        "query": shaped,
                        "fields": fields,
                        "type": "most_fields",
                        "operator": "and"
                    }
                },
                "boost": COVERAGE_MATCH_BOOST
            }
        }),
    ]
}

/// Conventional repository layout folders. Their names are ordinary words
/// (`the docs say`, `1024 docs`, `run the tests`), not project names, so a
/// query word equal to one does not name a top-level folder.
pub const LAYOUT_FOLDERS: &[&str] = &[
    "doc",
    "docs",
    "documentation",
    "src",
    "source",
    "sources",
    "lib",
    "libs",
    "test",
    "tests",
    "testing",
    "spec",
    "specs",
    "example",
    "examples",
    "sample",
    "samples",
    "demo",
    "demos",
    "bench",
    "benches",
    "benchmark",
    "benchmarks",
    "script",
    "scripts",
    "tool",
    "tools",
    "data",
    "config",
    "configs",
    "bin",
    "build",
    "dist",
    "assets",
    "static",
    "public",
    "vendor",
    "third_party",
    "packages",
    "pkg",
    "cmd",
    "internal",
    "app",
    "apps",
    "web",
    "site",
    "include",
];

/// Query words that could name a top-level folder of the corpus: each
/// whitespace token lowercased, outer punctuation and a possessive `'s`
/// removed, the part before a `/` for a path (`fjall/src`), at least three
/// characters, not a [`LAYOUT_FOLDERS`] word. Deduplicated, first-seen order.
pub fn folder_name_candidates(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in query.to_lowercase().split_whitespace() {
        let t = tok.trim_matches(|c: char| {
            !(c.is_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/')
        });
        let t = t
            .strip_suffix("'s")
            .or_else(|| t.strip_suffix("\u{2019}s"))
            .unwrap_or(t);
        let t = t.trim_matches(['.', '/']);
        let head = t.split('/').next().unwrap_or("");
        for cand in [t, head] {
            if cand.chars().count() >= 3
                && !cand.contains('/')
                && !LAYOUT_FOLDERS.contains(&cand)
                && !out.iter().any(|o| o == cand)
            {
                out.push(cand.to_string());
            }
        }
    }
    out
}

/// Most query words tried as folder names by [`named_folder_clause`]. A long
/// pasted prompt stays a bounded request.
pub const MAX_FOLDER_CANDIDATES: usize = 128;

/// Score for a hit under a top-level folder the query names, and the
/// condition for it: one [`COVERAGE_MATCH_BOOST`].
pub fn named_folder_clause(
    query: &str,
    shaped: &str,
    fields: &[String],
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
) -> Option<Value> {
    if fields.is_empty()
        || query.split_whitespace().nth(1).is_none()
        || !mapped.is_some_and(|m| m.contains("ax_path"))
        || !field_lookup_ok(mapped, numeric, "ax_path")
    {
        return None;
    }
    let prefixes: Vec<Value> = folder_name_candidates(query)
        .into_iter()
        .take(MAX_FOLDER_CANDIDATES)
        .map(|f| json!({ "prefix": { "ax_path": format!("{f}/") } }))
        .collect();
    if prefixes.is_empty() {
        return None;
    }
    Some(json!({ "constant_score": {
        "filter": { "bool": { "filter": [
            { "bool": { "should": prefixes } },
            { "multi_match": { "query": shaped, "fields": fields, "type": "most_fields" } }
        ] } },
        "boost": COVERAGE_MATCH_BOOST
    }}))
}

/// True when `path` is a high-volume noise-sponge file (localization `.arb`
/// catalogs, Grafana dashboard JSONs, minified bundles, lockfiles, raw logs,
/// JSONL scrapes, wordlists/dictionaries, or dissected data dumps) that should
/// rank behind source code and documentation unless explicitly asked for.
pub fn path_is_noise_sponge(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    let file = low.rsplit(['/', '\\']).next().unwrap_or(&low);
    low.ends_with(".log")
        || low.ends_with(".jsonl")
        || low.ends_with(".ndjson")
        || low.ends_with(".lock")
        || low.ends_with(".arb")
        || low.ends_with(".min.js")
        || low.ends_with(".min.mjs")
        || low.ends_with(".min.css")
        || file == "dissections.json"
        || file == "package-lock.json"
        || file == "cargo.lock"
        || file == "yarn.lock"
        || file == "pnpm-lock.yaml"
        || file.contains("english_words")
        || file.contains("wordlist")
        || file.contains("dictionary")
        || (low.ends_with(".json") && (low.contains("grafana") || low.contains("dashboards/")))
        || (file.starts_with("raw.") && low.ends_with(".json"))
}

fn hit_source_path(hit: &Value) -> Option<&str> {
    hit.pointer("/_source/ax_path")
        .and_then(Value::as_str)
        .or_else(|| hit.pointer("/_source/ax_file").and_then(Value::as_str))
        .or_else(|| hit.pointer("/_source/path").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

/// Stable-partition noise-sponge hits behind source and documentation hits
/// unless the query explicitly asks for them or names the file stem, or every
/// hit on the page is a noise sponge.
pub fn demote_noise_sponges(hits: &mut Vec<Value>, query: &str) {
    if hits.len() <= 1 {
        return;
    }
    let q_low = query.to_ascii_lowercase();
    let wants_sponges = q_low.contains(".log")
        || q_low.contains(".jsonl")
        || q_low.contains("jsonl")
        || q_low.contains("ndjson")
        || q_low.contains(".arb")
        || q_low.contains("grafana")
        || q_low.contains("dashboard")
        || q_low.contains(".min.js")
        || q_low.contains(".min.css")
        || q_low.contains("wordlist")
        || q_low.contains("english_words")
        || q_low.contains("dissections")
        || q_low.contains("cargo.lock")
        || q_low.contains("package-lock")
        || q_low.contains("yarn.lock")
        || q_low.contains("pnpm-lock");
    if wants_sponges {
        return;
    }
    let is_sponge = |h: &Value| {
        let Some(p) = hit_source_path(h) else {
            return false;
        };
        if !path_is_noise_sponge(p) {
            return false;
        }
        let fname = p
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(p)
            .to_ascii_lowercase();
        let stem = fname.split('.').next().unwrap_or(&fname);
        !(stem.len() >= 4 && q_low.contains(stem))
    };
    if !hits.iter().any(is_sponge) || hits.iter().all(is_sponge) {
        return;
    }
    let (sponges, mut keep): (Vec<Value>, Vec<Value>) = hits.drain(..).partition(is_sponge);
    keep.extend(sponges);
    *hits = keep;
}

/// The text an exact-phrase content clause matches, or `None` when the query
/// is a single token the analyzer keeps whole.
///
/// This is the trimmed query as typed, not [`normalize_code_search_query`]'s
/// output: dropping glue words or duplicate tokens from a pasted error
/// message would turn it into a phrase the file does not contain. A single
/// token is left to the existing clauses — as a phrase it scores the same
/// documents as the `multi_match` and would only inflate them — unless it is
/// hyphen- or slash-joined words ([`splits_into_words`]).
pub fn exact_phrase_query(query: &str) -> Option<&str> {
    let trimmed = query.trim();
    if trimmed.split_whitespace().nth(1).is_some() || splits_into_words(trimmed) {
        return Some(trimmed);
    }
    None
}

/// One whitespace token the standard analyzer still cuts into several words:
/// letters or digits joined by `-` or `/` (`timeout-minutes`,
/// `read-under-write`, `client/server`). As bag-of-words those parts match
/// any text holding both words anywhere; the phrase clause ranks the text
/// that has them side by side, which is what the hyphenated term means.
fn splits_into_words(token: &str) -> bool {
    let b = token.as_bytes();
    (1..b.len().saturating_sub(1)).any(|i| {
        matches!(b[i], b'-' | b'/')
            && b[i - 1].is_ascii_alphanumeric()
            && b[i + 1].is_ascii_alphanumeric()
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// CJK runs (#2580)
// ─────────────────────────────────────────────────────────────────────────────

/// Boost on the `match_phrase` clause each CJK run of the query gets.
///
/// The default `standard` analyzer emits one token per Han character, so
/// `雷同` is the bag `{雷, 同}`: a long note full of `雷` and `同` outscores
/// a file that contains `雷同` itself (#2580 ranked it 4th). The phrase
/// clause only matches the characters in order, which is what the agent
/// typed. Same weight as [`EXACT_PHRASE_BOOST`] — the run is an exact
/// phrase that happens to have no spaces.
pub const CJK_RUN_PHRASE_BOOST: f64 = 4.0;

/// At most this many runs get a phrase clause, so a pasted paragraph does
/// not grow the body by one clause per phrase.
pub const MAX_CJK_RUNS: usize = 8;

/// Han (with extension A and compatibility ideographs), Hiragana, Katakana
/// and Hangul syllables: the scripts written without spaces between words.
pub fn is_cjk_char(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x309F     // Hiragana
        | 0x30A0..=0x30FF   // Katakana
        | 0x3400..=0x4DBF   // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF   // CJK Unified Ideographs
        | 0xAC00..=0xD7AF   // Hangul syllables
        | 0xF900..=0xFAFF   // CJK Compatibility Ideographs
    )
}

/// Contiguous runs of two or more CJK characters in `query`, first
/// occurrence order, without duplicates, capped at [`MAX_CJK_RUNS`].
///
/// A single character is left to the recall clauses: as a phrase it would
/// score the same documents as the `multi_match`.
pub fn cjk_runs(query: &str) -> Vec<String> {
    fn flush(current: &mut String, runs: &mut Vec<String>) {
        if current.chars().count() >= 2 && !runs.contains(current) {
            runs.push(std::mem::take(current));
        } else {
            current.clear();
        }
    }
    let mut runs: Vec<String> = Vec::new();
    let mut current = String::new();
    for c in query.chars() {
        if is_cjk_char(c) {
            current.push(c);
        } else {
            flush(&mut current, &mut runs);
        }
    }
    flush(&mut current, &mut runs);
    runs.truncate(MAX_CJK_RUNS);
    runs
}

/// Default analyzers whose terms are CJK bigrams (#3377). `xerj_cjk` is the
/// one `xerj autoindex` elects for Chinese-dominant text, `cjk` the one it
/// elects when the text carries kana.
pub const CJK_BIGRAM_ANALYZERS: &[&str] = &["cjk", "xerj_cjk"];

/// Does every index in a `GET /{pattern}/_settings` response declare a CJK
/// bigram analyzer as `index.analysis.analyzer.default`? An empty, error
/// or mixed response answers `false`, which keeps the #2580 run phrases.
pub fn settings_use_cjk_bigrams(settings: &Value) -> bool {
    let Some(indices) = settings.as_object() else {
        return false;
    };
    !indices.is_empty()
        && indices.values().all(|index| {
            let declared = index
                .pointer("/settings/index/analysis/analyzer/default/type")
                .and_then(Value::as_str);
            declared.is_some_and(|name| CJK_BIGRAM_ANALYZERS.contains(&name))
        })
}

/// Drops the #2580 CJK-run `match_phrase` clauses from a built search body.
///
/// They exist because the `standard` analyzer emits one token per Han
/// character, so a bag of characters needs the phrase to rank the document
/// that holds the term. Under a bigram analyzer the bigrams already carry
/// the adjacency, and on a natural-language question the run phrase
/// (`中华人民共和国公司法`, the law's name) ranks the section that names the
/// law above the one that answers: on the issue's 29-file PRC statute
/// corpus, passage R@1 0.45 with the clauses and 0.95 without (#3377).
pub fn drop_cjk_run_phrases(body: &mut Value, query: &str) {
    let runs = cjk_runs(query);
    if runs.is_empty() {
        return;
    }
    let Some(should) = body
        .pointer_mut("/query/bool/should")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    should.retain(|clause| {
        let Some(fields) = clause.get("match_phrase").and_then(Value::as_object) else {
            return true;
        };
        !fields.values().any(|spec| {
            spec.get("boost").and_then(Value::as_f64) == Some(CJK_RUN_PHRASE_BOOST)
                && spec
                    .get("query")
                    .and_then(Value::as_str)
                    .is_some_and(|q| runs.iter().any(|run| run == q))
        })
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Dotted member lookups (#2426)
// ─────────────────────────────────────────────────────────────────────────────

/// File extensions that make `name.ext` a file name, not `Type.member`.
const FILE_EXTENSIONS: &[&str] = &[
    "c", "cc", "cfg", "conf", "cpp", "cs", "css", "csv", "go", "h", "hpp", "html", "ini", "java",
    "js", "json", "jsx", "kt", "lock", "log", "md", "mjs", "pdf", "php", "png", "py", "rb", "rs",
    "sh", "sql", "svg", "swift", "toml", "ts", "tsx", "txt", "xml", "yaml", "yml", "zip",
];

fn is_identifier_part(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// `(Type, member)` when the query is one dotted or `::` member path:
/// `Position.open_price`, `ActiveUtils.activeDialog`, `Tree::flush`.
///
/// The `standard` tokenizer keeps `position.open_price` as one token
/// (UAX #29 does not break a word at `.` between letters), so the plain
/// `multi_match` only finds documents that spell the dotted path out —
/// never the `struct Position` that declares `open_price` (#2426). A longer
/// path (`a.b.c`) uses its last two parts. File names (`search.rs`) and
/// version strings are not member paths.
pub fn dotted_member(query: &str) -> Option<(&str, &str)> {
    let q = query.trim();
    if q.is_empty() || q.contains(char::is_whitespace) {
        return None;
    }
    let sep = if q.contains("::") { "::" } else { "." };
    let parts: Vec<&str> = q.split(sep).collect();
    if parts.len() < 2 || !parts.iter().all(|p| is_identifier_part(p)) {
        return None;
    }
    let owner = parts[parts.len() - 2];
    let member = parts[parts.len() - 1];
    if sep == "." && FILE_EXTENSIONS.contains(&member.to_ascii_lowercase().as_str()) {
        return None;
    }
    Some((owner, member))
}

/// Boost on `term name = <Type>` for a dotted member query: the owning
/// type's own definition. Same weight as the whole-query `name` term.
pub const MEMBER_OWNER_NAME_BOOST: f64 = 10.0;

/// Boost on the file-level clause "defines `<Type>` and mentions
/// `<member>`" — the file that holds the declaration.
pub const MEMBER_OWNER_FILE_BOOST: f64 = 8.0;

/// Boost on `term name = <member>`: a method or function of that name.
/// Below the owner so `open` (a common method name) does not outrank the
/// type the agent qualified it with.
pub const MEMBER_NAME_BOOST: f64 = 4.0;

// ─────────────────────────────────────────────────────────────────────────────
// Exact advisory and package identifiers (#1788)
// ─────────────────────────────────────────────────────────────────────────────

/// Constant score an exact advisory or package identifier match adds.
///
/// An ID names one record, so it must beat every other clause, including a
/// question's two [`COVERAGE_MATCH_BOOST`]s: `what does advisory
/// RUSTSEC-2021-0003 affect` ranked the advisory itself below records that
/// share `advisory` and `affect` when this was a plain boost-20 `term`
/// (measured on the rust-vulns pack, 2/30 at rank 1). A `constant_score`, so
/// the keyword's IDF does not scale it.
pub const EXACT_ID_TERM_BOOST: f64 = 3.0 * COVERAGE_MATCH_BOOST;
const _: () = assert!(EXACT_ID_TERM_BOOST > 2.0 * COVERAGE_MATCH_BOOST);

fn exact_id_clause(field: &str, id: &str) -> Value {
    json!({ "constant_score": {
        "filter": { "term": { field: id } },
        "boost": EXACT_ID_TERM_BOOST
    }})
}

/// Boost on the `match_phrase` of an identifier in a content field (the
/// advisory body that cites `CVE-2024-1234`).
pub const EXACT_ID_PHRASE_BOOST: f64 = 6.0;

/// Keyword fields an exact identifier is looked up in, when a read mapping
/// names them. `name` is handled with the code fields.
pub const EXACT_ID_KEYWORD_FIELDS: &[&str] = &["id", "aliases"];

fn all_digits(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

/// Canonical form of one advisory ID token, or `None`.
///
/// `CVE-YYYY-NNNN+`, `RUSTSEC-YYYY-NNNN`, `PYSEC-YYYY-N+`, `GO-YYYY-NNNN`
/// upper-cased; `GHSA-xxxx-xxxx-xxxx` keeps the prefix upper and the body
/// lower, as GitHub prints it.
fn advisory_id(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.split('-').collect();
    let prefix = parts.first()?.to_ascii_uppercase();
    match (prefix.as_str(), parts.len()) {
        ("CVE", 3) if all_digits(parts[1], 4, 4) && all_digits(parts[2], 4, 9) => {
            Some(format!("CVE-{}-{}", parts[1], parts[2]))
        }
        ("RUSTSEC" | "GO", 3) if all_digits(parts[1], 4, 4) && all_digits(parts[2], 4, 6) => {
            Some(format!("{prefix}-{}-{}", parts[1], parts[2]))
        }
        ("PYSEC", 3) if all_digits(parts[1], 4, 4) && all_digits(parts[2], 1, 6) => {
            Some(format!("PYSEC-{}-{}", parts[1], parts[2]))
        }
        ("GHSA", 4)
            if parts[1..]
                .iter()
                .all(|p| p.len() == 4 && p.bytes().all(|b| b.is_ascii_alphanumeric())) =>
        {
            Some(format!(
                "GHSA-{}-{}-{}",
                parts[1].to_ascii_lowercase(),
                parts[2].to_ascii_lowercase(),
                parts[3].to_ascii_lowercase()
            ))
        }
        _ => None,
    }
}

/// `pkg@version` (`serde@1.0.130`, `@scope/pkg@2.1.0`) kept as typed.
fn package_at_version(token: &str) -> Option<String> {
    let at = token.rfind('@').filter(|&i| i > 0)?;
    let (pkg, version) = (&token[..at], &token[at + 1..]);
    let pkg_ok = pkg.chars().any(|c| c.is_ascii_alphabetic())
        && pkg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '@'));
    let version_ok = version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    (pkg_ok && version_ok).then(|| token.to_string())
}

/// Advisory IDs and `pkg@version` identifiers in `query`, in order, without
/// duplicates. Surrounding punctuation (`(CVE-2024-1234),`) is trimmed.
pub fn exact_ids(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in query.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '@' | '.' | '/' | '+'))
        });
        let token = token.trim_end_matches(['.', '/']);
        if let Some(id) = advisory_id(token).or_else(|| package_at_version(token)) {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// The exact-identifier clauses for `query` (#1788): an advisory ID or
/// `pkg@version` names one record. Exact `term` on the keyword ID fields a
/// read mapping names (never on an unread mapping: autoindex indices are
/// strict and do not map `id`), on `name` when the ID is not the whole
/// query, and a phrase on each of `content_fields` that cite it. Empty when
/// the query holds no such ID.
///
/// Shared by `xerj search` / `xerj_search` (`cited` = [`IdCitation::Phrase`])
/// and the `xerj code` BM25 body ([`IdCitation::Constant`]).
pub fn exact_id_clauses(
    query: &str,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    content_fields: &[&str],
    cited: IdCitation,
) -> Vec<Value> {
    let mut out = Vec::new();
    for id in exact_ids(query) {
        for field in EXACT_ID_KEYWORD_FIELDS {
            if mapped.is_some_and(|set| set.contains(*field))
                && !numeric.is_some_and(|set| set.contains(*field))
            {
                out.push(exact_id_clause(field, &id));
            }
        }
        if id != query.trim() && field_lookup_ok(mapped, numeric, "name") {
            out.push(exact_id_clause("name", &id));
        }
        for base in content_fields {
            out.push(match cited {
                IdCitation::Phrase => json!({ "match_phrase": { *base: {
                    "query": id,
                    "boost": EXACT_ID_PHRASE_BOOST
                } } }),
                IdCitation::Constant => json!({ "constant_score": {
                    "filter": { "match_phrase": { *base: id.as_str() } },
                    "boost": EXACT_ID_CITED_BOOST
                }}),
            });
        }
    }
    out
}

/// How a content field that cites an exact ID scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdCitation {
    /// `match_phrase` at [`EXACT_ID_PHRASE_BOOST`] (BM25-scaled), the
    /// `xerj search` body #3336 measured on the rust-vulns pack, where the
    /// record's own keyword `id` carries the constant.
    Phrase,
    /// `constant_score` at [`EXACT_ID_CITED_BOOST`]. A code corpus has no
    /// `id` keyword: the ID sits in a comment or a string (`RUSTSEC-2021-0003`
    /// in a lockfile gate), and a BM25-scaled phrase scored under 3 there,
    /// behind a file that holds `rustsec`, `2021`, `0003` and `affect` apart
    /// and so collects both coverage boosts (fixture
    /// benchmarks/code-search-field-bm25-2026-11/fixtures/ids: rank 3).
    Constant,
}

/// Constant score of a content field that cites an exact ID in `xerj code`
/// ([`IdCitation::Constant`]): above a question's two coverage boosts, below
/// the keyword `id` term, so the record that IS the advisory still outranks
/// a file that only mentions it.
pub const EXACT_ID_CITED_BOOST: f64 = 2.5 * COVERAGE_MATCH_BOOST;
const _: () = assert!(EXACT_ID_CITED_BOOST > 2.0 * COVERAGE_MATCH_BOOST);
const _: () = assert!(EXACT_ID_CITED_BOOST < EXACT_ID_TERM_BOOST);

// ─────────────────────────────────────────────────────────────────────────────
// Identifier lane for `xerj code` (#1788)
// ─────────────────────────────────────────────────────────────────────────────

/// Score of a symbol whose `name` is the query's words joined as one
/// identifier (#1788): `cat pending tasks` → `cat_pending_tasks`.
///
/// A constant, and below one [`COVERAGE_MATCH_BOOST`]: a file that holds
/// every word of a three-word question still outranks the bare symbol
/// record, while the symbol beats files that only share some of the words.
/// The clause may match alone — a symbol record has no `body`, so the
/// `multi_match` never reached it for a spaced-out name. Swept 50 and 500
/// in `xerj search`-style bodies first (no change while it could not match
/// alone), then 500 as an alternative recall clause: +5 rank-1 on the 300
/// search-exact-phrase questions, no change on 208 Lucene questions.
pub const IDENT_SPELLING_BOOST: f64 = 500.0;
const _: () = assert!(IDENT_SPELLING_BOOST < COVERAGE_MATCH_BOOST);

/// The identifier spellings of a two- to six-word query of plain ASCII
/// words: `snake_case`, `camelCase`, `PascalCase`, `SCREAMING_SNAKE`,
/// sorted and deduplicated. Empty for one word (that is already the name),
/// more than six, or any word with punctuation (`Tree::flush`, a question
/// mark): those are not a name read aloud.
pub fn identifier_spellings(query: &str) -> Vec<String> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    if !(2..=6).contains(&words.len())
        || !words
            .iter()
            .all(|w| w.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Vec::new();
    }
    let capital = |w: &str| {
        let mut c = w.chars();
        c.next()
            .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
            .unwrap_or_default()
    };
    let snake = words.join("_");
    let camel = words[0].clone() + &words[1..].iter().map(|w| capital(w)).collect::<String>();
    let pascal: String = words.iter().map(|w| capital(w)).collect();
    let mut out = vec![snake.to_ascii_uppercase(), snake, camel, pascal];
    out.sort();
    out.dedup();
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// All-terms-first tier (#3007, opt-in)
// ─────────────────────────────────────────────────────────────────────────────

/// The first-pass body for `xerj search --all-terms-first`: `body` with a
/// filter that every content token of `query` matches at least one of
/// `body`'s `multi_match` fields. Scoring is unchanged; the filter only
/// narrows the candidates.
///
/// `None` for a query with fewer than two content tokens (a lookup has
/// nothing to tier) and for a body with no `multi_match` to take fields
/// from. The caller runs the plain body for the rest of the page — see
/// [`merge_tiered_hits`].
pub fn all_terms_first_body(body: &Value, query: &str) -> Option<Value> {
    let shaped = normalize_code_search_query(query);
    let tokens: Vec<&str> = shaped.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }
    let fields = body
        .pointer("/query/bool/should")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|c| c.pointer("/multi_match/fields").cloned())?;
    let must: Vec<Value> = tokens
        .iter()
        .map(|t| json!({ "multi_match": { "query": t, "fields": fields, "type": "most_fields" } }))
        .collect();
    let mut tiered = body.clone();
    let bool_q = tiered.pointer_mut("/query/bool")?.as_object_mut()?;
    bool_q.insert("filter".into(), json!([{ "bool": { "must": must } }]));
    Some(tiered)
}

/// `first` (all terms) followed by the `fallback` hits it does not already
/// hold, by `_index` + `_id`, cut to `k`. The fallback's own order is kept.
pub fn merge_tiered_hits(first: &[Value], fallback: &[Value], k: usize) -> Vec<Value> {
    let key = |h: &Value| {
        (
            h.get("_index")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            h.get("_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        )
    };
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::with_capacity(k);
    for hit in first.iter().chain(fallback.iter()) {
        if out.len() >= k {
            break;
        }
        if seen.insert(key(hit)) {
            out.push(hit.clone());
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Mapping-aware query bodies (#1601/#1284)
//
// Shared by `xerj search` and the `xerj_search` MCP tool (#1961): the MCP path
// used to build this body itself, so #1602's mapping-aware fix never reached it
// and a prose corpus answered HTTP 400 `strict_unknown_fields`.
// ─────────────────────────────────────────────────────────────────────────────

/// `name` / `code` / `defs` are the code-shaped legs (#916). A corpus that
/// maps none of them — markdown, logs, anything autoindex accepted that is
/// not source — must not be queried with those legs: autoindex indices are
/// created `strict_unknown_fields`, and a `term` or `match_phrase` on a
/// field no resolved index maps is HTTP 400 (#1601).
pub const CODE_SYMBOL_FIELDS: &[&str] = &["name", "code", "defs"];

/// Historical `xerj search` multi_match weights. Order is part of the
/// code-corpus query: do not reorder.
pub const SEARCH_MM_FIELDS: &[(&str, &str)] = &[
    ("name", "name^4"),
    ("code", "code^2"),
    ("body", "body"),
    ("defs", "defs^3"),
    ("title", "title"),
];

/// Content fields a non-code autoindex maps (`text` on prose, `impl` on
/// markdown sections, `message` on the log family). Joined only when the
/// target maps none of [`CODE_SYMBOL_FIELDS`], so a code corpus keeps the
/// #916 shape exactly.
pub const PROSE_EXTRA_FIELDS: &[&str] = &["text", "impl", "message"];

/// Analyzed content fields that get the exact-phrase clause when the
/// `multi_match` names them. `name`, `code` and `title` are keywords and
/// `defs` has its own phrase clause.
pub const PHRASE_CONTENT_FIELDS: &[&str] = &["body", "text", "impl", "message"];

/// Every field `xerj search` might name in `multi_match`, `term`, or
/// `match_phrase`. A numeric mapping of one of these on any index in the
/// wildcard fails the whole request (`For input string`, #1284).
pub const SEARCH_LOOKUP_FIELDS: &[&str] = &[
    "name", "code", "body", "defs", "title", "text", "impl", "message",
];

/// Union of property names in a `GET /{pattern}/_mapping` body.
///
/// `None` when `mapping` is not that shape, so a transport failure keeps the
/// historical code-shaped query. An empty object is a real answer (no
/// indices) and comes back empty — callers treat an empty set like an
/// unreadable mapping and do not drop clauses they cannot prove unmapped.
pub fn mapped_property_names(mapping: &Value) -> Option<BTreeSet<String>> {
    let obj = mapping.as_object()?;
    if obj.is_empty() {
        return Some(BTreeSet::new());
    }
    let mut names = BTreeSet::new();
    let mut saw_mapping = false;
    for body in obj.values() {
        let Some(props) = body
            .pointer("/mappings/properties")
            .and_then(Value::as_object)
        else {
            continue;
        };
        saw_mapping = true;
        names.extend(props.keys().cloned());
    }
    if !saw_mapping {
        return None;
    }
    Some(names)
}

/// Types stored as `long` or `double`. A `multi_match`, `term`, or
/// `match_phrase` that names one fails with `For input string: "<query>"`
/// (#1284). `keyword` is not in this list: `name` stays an exact term.
fn is_numeric_mapping_type(ty: &str) -> bool {
    matches!(
        ty,
        "long"
            | "integer"
            | "short"
            | "byte"
            | "unsigned_long"
            | "double"
            | "float"
            | "half_float"
            | "scaled_float"
    )
}

/// Field names any index in a `GET /{pattern}/_mapping` body maps as numeric.
///
/// One numeric mapping is enough to drop the field from a wildcard query:
/// the request is refused for every index, the way `xerj code` drops a
/// numeric field from its union (#1605). An unreadable body yields an empty
/// set; callers ignore that unless [`mapped_property_names`] also succeeded.
pub fn numeric_property_names(mapping: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(obj) = mapping.as_object() else {
        return out;
    };
    for body in obj.values() {
        let Some(props) = body
            .pointer("/mappings/properties")
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (key, spec) in props {
            if spec
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(is_numeric_mapping_type)
            {
                out.insert(key.clone());
            }
        }
    }
    out
}

/// A lookup clause may name `field` when it is mapped (or the mapping was
/// unreadable) and no index maps it as numeric.
pub fn field_lookup_ok(
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    field: &str,
) -> bool {
    field_mapped(mapped, field) && !numeric.is_some_and(|set| set.contains(field))
}

/// True when a numeric mapping removed a field this command would look up,
/// so the historical query must not be restored — it would name that field
/// again and the wildcard would fail.
fn numeric_drops_a_lookup(numeric: Option<&BTreeSet<String>>, candidates: &[&str]) -> bool {
    numeric.is_some_and(|set| candidates.iter().any(|name| set.contains(*name)))
}

/// Whether `field` may be named in a lookup clause.
///
/// An unreadable mapping (`None`) or an empty union keeps every historical
/// clause: dropping them with no evidence would change the #916 ranking on
/// a code corpus whose mapping we failed to read.
pub fn field_mapped(mapped: Option<&BTreeSet<String>>, field: &str) -> bool {
    match mapped {
        None => true,
        Some(set) if set.is_empty() => true,
        Some(set) => set.contains(field),
    }
}

/// True when the mapping was read and no index maps `name`, `code`, or `defs`.
pub fn code_symbol_fields_absent(mapped: Option<&BTreeSet<String>>) -> bool {
    match mapped {
        Some(set) if !set.is_empty() => CODE_SYMBOL_FIELDS.iter().all(|f| !set.contains(*f)),
        _ => false,
    }
}

/// True when the target is a source-code corpus, so the code-corpus passes
/// apply: the test/example penalty, the definition passes, and the
/// code-shaped field list (no `impl` prose leg).
///
/// The evidence is `defs`, which only the code extractor writes (a file
/// whose grammar captured at least one declaration). `name` and `code` alone
/// are not evidence: they are ordinary data-field names. rc.106 rank eval:
/// one JSONL dataset with a `name` column
/// (`corp-docs-research-llms-txt-manifest`) made a 21-index Markdown corpus
/// "code", so its Markdown `impl` sections were never searched and the
/// test-path penalty ran on prose.
///
/// The coverage tiers keep their historical gate
/// ([`code_symbol_fields_absent`]): measured on the same corpus, dropping
/// them as well moved 8 of 54 docs queries down (top-3 29 -> 25), keeping
/// them moved none down.
///
/// An unreadable mapping (`None`) or an empty union keeps the historical
/// code-shaped behavior, like [`field_mapped`].
pub fn is_code_corpus(mapped: Option<&BTreeSet<String>>) -> bool {
    match mapped {
        Some(set) if !set.is_empty() => set.contains("defs"),
        _ => true,
    }
}

/// `preferred` entries whose base field is mapped, then `extras` (bare names).
///
/// `prose_beside_code`: also name `text` and `message` when a code field is
/// mapped. A folded `docs` index stores changelog and config lines in `text`
/// next to `name`/`code`/`defs`. Leaving `text` off made `xerj search` miss
/// `tokio/CHANGELOG.md` (122 sections) while a direct `match_phrase` on
/// `text` hit them. `impl` stays off in that case so a code corpus does not
/// grow a second body leg (#916). A corpus with no code field still gets
/// every extra it maps, including `impl`.
pub fn weighted_query_fields(
    preferred: &[(&str, &str)],
    extras: &[&str],
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    prose_beside_code: bool,
) -> Vec<String> {
    let mut out: Vec<String> = preferred
        .iter()
        .filter(|(name, _)| field_lookup_ok(mapped, numeric, name))
        .map(|(_, weighted)| (*weighted).to_string())
        .collect();
    let code_present = is_code_corpus(mapped);
    if let Some(set) = mapped.filter(|set| !set.is_empty()) {
        for name in extras {
            if code_present && (*name == "impl" || !prose_beside_code) {
                continue;
            }
            if set.contains(*name)
                && !numeric.is_some_and(|nums| nums.contains(*name))
                && !out.iter().any(|f| f.split('^').next() == Some(*name))
            {
                out.push((*name).to_string());
            }
        }
    }
    out
}

/// Build the ES search request body used by `xerj search`.
///
/// `mapped` is the union of property names under the prefix. `None` (and an
/// empty union) is the historical code-shaped query.
pub fn search_query_body(query: &str, k: usize) -> Value {
    search_query_body_for_mapping(query, k, None, None)
}

/// [`search_query_body`] with the target's mapped field names (#1601) and
/// the names any index maps as numeric (#1284).
pub fn search_query_body_for_mapping(
    query: &str,
    k: usize,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
) -> Value {
    search_query_body_for_code_text(query, k, mapped, numeric, false)
}

/// [`search_query_body_for_mapping`], told whether the target is mostly code
/// ([`mapping_holds_code_text`]). When it is, a plain-words question
/// ([`question_content_terms`]) is cut to its content words and also searches
/// `impl`, and a one-identifier lookup must match the whole identifier
/// ([`require_whole_identifier`]); other lookups keep the historical body.
pub fn search_query_body_for_code_text(
    query: &str,
    k: usize,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    code_text: bool,
) -> Value {
    code_text_body(query, k, mapped, numeric, code_text, None)
}

/// [`search_query_body_for_code_text`] read off the `GET /{pattern}/_mapping`
/// body: the code-text marker, and the analyzer that keeps an identifier
/// whole on that text ([`whole_identifier`]), so an identifier lookup is
/// scored on the whole identifier alone.
pub fn search_query_body_for_code_mapping(
    query: &str,
    k: usize,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    mapping: Option<&Value>,
) -> Value {
    let code_text = mapping.is_some_and(mapping_holds_code_text);
    let whole = mapping.and_then(whole_identifier);
    code_text_body(query, k, mapped, numeric, code_text, whole.as_ref())
}

fn code_text_body(
    query: &str,
    k: usize,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    code_text: bool,
    whole: Option<&WholeIdentifier>,
) -> Value {
    let mut built = build_search_query(query, k, mapped, numeric, code_text);
    if code_text {
        require_whole_identifier(&mut built, query, whole);
    }
    if should_clauses(&built).is_empty() {
        if numeric_drops_a_lookup(numeric, SEARCH_LOOKUP_FIELDS) {
            // Restoring the historical query would name the numeric field
            // again. An empty `should` matches every document; match nothing.
            let mut built = built;
            built["query"] = json!({ "match_none": {} });
            return built;
        }
        // Nothing we can name is mapped. The historical shape is what the
        // server's 400 then explains, listing the searchable fields.
        return build_search_query(query, k, None, None, false);
    }
    built
}

/// Whether `query` is one identifier that an identifier-splitting analyzer
/// breaks into sub-words: `TopDocs`, `block_wand`, `Tree::flush`,
/// `Position.open_price`, `u8`. A plain word, a phrase, a path and a number
/// are not.
pub fn is_split_identifier(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty()
        || !q.chars().any(char::is_alphabetic)
        || !q
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '.' | '$'))
    {
        return false;
    }
    let inner = q.trim_matches(|c: char| !c.is_alphanumeric());
    if inner.contains(['_', ':', '.', '$']) {
        return true;
    }
    let chars: Vec<char> = inner.chars().collect();
    chars.windows(2).any(|w| {
        (w[0].is_lowercase() && w[1].is_uppercase())
            || (w[0].is_alphabetic() && w[1].is_numeric())
            || (w[0].is_numeric() && w[1].is_alphabetic())
    })
}

/// On a dataset analyzed as code ([`mapping_holds_code_text`]) the
/// analyzer splits an identifier into sub-words and keeps the whole token at
/// the same position: `TopDocs` is searched as `topdoc`, `top`, `doc`. An
/// any-term `multi_match` then matches every symbol with `top` or `doc` in
/// it, and even an all-terms one scores each sub-word, so a file that says
/// `weight` fifty times outranks the `struct Bm25Weight` it declares. A
/// `match_phrase` drops a delimiter compound from that stack (#3285), so
/// `block_wand` as a phrase is `block` + `wand` at one position, which
/// `block_wand_intersection` and `encode_block_wand_max_tf` hold too.
///
/// When `query` is one identifier ([`is_split_identifier`]), the legs that
/// search it as typed match the whole identifier:
///
/// - with `whole` ([`whole_identifier`]), the `multi_match` becomes an
///   all-terms filter worth one point plus one leg per field at the field's
///   weight that scores the whole token alone: a `match` with the analyzer
///   that keeps the identifier whole on a text field, a `term` on a keyword
///   field. A field mapped as text in one index and keyword in another gets
///   no leg (a single-field clause on it took ~370 ms across tantivy's code
///   and 100,000-row data indices). A one-token `match_phrase` becomes the
///   same kind of leg at its boost. On tantivy, `xerj_search Bm25Weight`
///   leads with the struct again (145.7 against 144.3 before splitting, not
///   the file body at 256.4);
/// - without it, the `multi_match` gets `operator: and` and the phrase
///   becomes an all-terms `match`.
///
/// A `::` name keeps its phrase: the tokenizer already splits it into words
/// one after another, which the phrase keeps in order. A plain-words query
/// keeps its sub-word matching.
pub fn require_whole_identifier(body: &mut Value, query: &str, whole: Option<&WholeIdentifier>) {
    if !is_split_identifier(query) {
        return;
    }
    let q = query.trim();
    let Some(should) = body
        .pointer_mut("/query/bool/should")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let is_q = |v: Option<&Value>| v.and_then(Value::as_str).map(str::trim) == Some(q);
    // The whole-token leg for one field, or `None` when the field is typed
    // differently across the indices (or not at all).
    let leg = |field: &str, boost: Option<Value>| -> Option<Value> {
        let mut m = serde_json::Map::new();
        match whole {
            Some(w) if w.keyword.contains(field) => {
                m.insert("value".into(), json!(q));
                if let Some(boost) = boost {
                    m.insert("boost".into(), boost);
                }
                return Some(json!({ "term": { field: m } }));
            }
            Some(w) if !w.text.contains(field) => return None,
            _ => {}
        }
        m.insert("query".into(), json!(q));
        m.insert("operator".into(), json!("and"));
        if let Some(w) = whole {
            m.insert("analyzer".into(), json!(w.analyzer));
        }
        if let Some(boost) = boost {
            m.insert("boost".into(), boost);
        }
        Some(json!({ "match": { field: m } }))
    };
    for clause in should.iter_mut() {
        if let Some(mm) = clause.get_mut("multi_match").and_then(Value::as_object_mut) {
            if !is_q(mm.get("query")) {
                continue;
            }
            mm.insert("operator".into(), json!("and"));
            if whole.is_none() {
                continue;
            }
            let fields: Vec<String> = mm
                .get("fields")
                .and_then(Value::as_array)
                .map(|fs| {
                    fs.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut legs = vec![json!({ "constant_score": {
                "filter": { "multi_match": mm.clone() },
                "boost": 1.0
            }})];
            for weighted in &fields {
                let (field, weight) = match weighted.split_once('^') {
                    Some((f, w)) => (f, w.parse::<f64>().ok()),
                    None => (weighted.as_str(), None),
                };
                legs.extend(leg(field, weight.map(|w| json!(w))));
            }
            *clause = json!({ "bool": { "should": legs } });
            continue;
        }
        if q.contains(':') {
            continue;
        }
        let whole_leg = clause
            .get("match_phrase")
            .and_then(Value::as_object)
            .filter(|fields| fields.len() == 1)
            .and_then(|fields| fields.iter().next())
            .filter(|(_, spec)| is_q(spec.get("query")) || is_q(Some(spec)))
            .and_then(|(field, spec)| leg(field, spec.get("boost").cloned()));
        if let Some(whole_leg) = whole_leg {
            *clause = whole_leg;
        }
    }
}

/// What [`require_whole_identifier`] needs to score an identifier on its
/// whole token, read off a `GET /{pattern}/_mapping` body by
/// [`whole_identifier`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholeIdentifier {
    /// The built-in analyzer that turns one identifier into the whole token
    /// the code-text indices indexed for it.
    pub analyzer: &'static str,
    /// Fields every index that maps them maps as text.
    pub text: BTreeSet<String>,
    /// Fields every index that maps them maps as keyword.
    pub keyword: BTreeSet<String>,
}

/// `mappings._meta` key `xerj autoindex` writes beside
/// [`CODE_TEXT_META_KEY`]: the dataset's text analyzer, `code_stem` or
/// `code`.
pub const CODE_TEXT_ANALYZER_META_KEY: &str = "xerj_text_analyzer";

/// The whole-token analyzer of the code-text indices under a mapping body:
/// `stemmer` for `code_stem` (standard, word delimiter, lowercase, stemmer:
/// the whole token is lowercased and stemmed), `standard` for `code` (no
/// stemmer); and which fields are text or keyword in every index that maps
/// them. `None` when no index carries the marker, when a marked index does
/// not name its analyzer, or when two marked indices disagree.
pub fn whole_identifier(mapping: &Value) -> Option<WholeIdentifier> {
    let indices = mapping.as_object()?;
    let mut analyzer: Option<&'static str> = None;
    for body in indices.values() {
        let Some(meta) = body.pointer("/mappings/_meta") else {
            continue;
        };
        if meta.get(CODE_TEXT_META_KEY).and_then(Value::as_str) != Some(CODE_TEXT_META_VALUE) {
            continue;
        }
        let this = match meta
            .get(CODE_TEXT_ANALYZER_META_KEY)
            .and_then(Value::as_str)?
        {
            "code_stem" => "stemmer",
            "code" => "standard",
            _ => return None,
        };
        if analyzer.is_some_and(|seen| seen != this) {
            return None;
        }
        analyzer = Some(this);
    }
    let mut kinds: std::collections::BTreeMap<String, (bool, bool, bool)> = Default::default();
    for body in indices.values() {
        let Some(props) = body
            .pointer("/mappings/properties")
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (name, spec) in props {
            let entry = kinds.entry(name.clone()).or_default();
            match spec.get("type").and_then(Value::as_str) {
                Some("text" | "semantic_text") => entry.0 = true,
                Some("keyword") => entry.1 = true,
                _ => entry.2 = true,
            }
        }
    }
    let pick = |want: fn(&(bool, bool, bool)) -> bool| {
        kinds
            .iter()
            .filter(|(_, k)| want(k))
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<String>>()
    };
    Some(WholeIdentifier {
        analyzer: analyzer?,
        text: pick(|k| k.0 && !k.1 && !k.2),
        keyword: pick(|k| k.1 && !k.0 && !k.2),
    })
}

/// `mappings._meta` key `xerj autoindex` writes on a dataset whose text is
/// analyzed as code: [`CODE_TEXT_META_VALUE`] when it is mostly code (by
/// bytes) or `--code-analyzer code` was asked for. Pages, mail and
/// documents with a few scripts in them do not carry it, and neither does an
/// index an older build created.
pub const CODE_TEXT_META_KEY: &str = "xerj_text";

/// The value of [`CODE_TEXT_META_KEY`] on a dataset analyzed as code.
pub const CODE_TEXT_META_VALUE: &str = "code";

/// Whether any index in a `GET /{pattern}/_mapping` body carries the
/// [`CODE_TEXT_META_KEY`] marker.
pub fn mapping_holds_code_text(mapping: &Value) -> bool {
    mapping.as_object().is_some_and(|indices| {
        indices.values().any(|body| {
            body.pointer("/mappings/_meta")
                .and_then(|meta| meta.get(CODE_TEXT_META_KEY))
                .and_then(Value::as_str)
                == Some(CODE_TEXT_META_VALUE)
        })
    })
}

fn should_clauses(body: &Value) -> &[Value] {
    body.pointer("/query/bool/should")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Split a camelCase / PascalCase / snake_case identifier into lowercased
/// sub-words (`replaceLiveDocument` -> `["replace", "live", "document"]`).
fn split_ident_subwords(ident: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = ident.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            if cur.len() >= 2 {
                parts.push(cur.to_ascii_lowercase());
            }
            cur.clear();
            continue;
        }
        let boundary = !cur.is_empty()
            && c.is_ascii_uppercase()
            && (chars[i - 1].is_ascii_lowercase()
                || chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase()));
        if boundary {
            if cur.len() >= 2 {
                parts.push(cur.to_ascii_lowercase());
            }
            cur.clear();
        }
        cur.push(c);
    }
    if cur.len() >= 2 {
        parts.push(cur.to_ascii_lowercase());
    }
    parts
}

fn build_search_query(
    query: &str,
    k: usize,
    mapped: Option<&BTreeSet<String>>,
    numeric: Option<&BTreeSet<String>>,
    code_text: bool,
) -> Value {
    // A plain-words question on a dataset that is mostly code (`code_text`,
    // read off the mapping by [`mapping_holds_code_text`]; the mapping names a
    // code field): content words only and the symbol bodies searched too. A
    // lookup, a prose corpus, pages or mail with a few scripts in them, an
    // index built before the marker and an unreadable mapping keep the
    // historical body below byte for byte.
    let question = mapped
        .filter(|set| code_text && !set.is_empty() && !code_symbol_fields_absent(Some(set)))
        .and_then(|_| question_content_terms(query));
    let shaped = match &question {
        Some(terms) => terms.join(" "),
        None => normalize_code_search_query(query),
    };
    let mut should = Vec::new();
    let mut fields =
        weighted_query_fields(SEARCH_MM_FIELDS, PROSE_EXTRA_FIELDS, mapped, numeric, true);
    // `impl` is a symbol's whole body. A lookup leaves it out (#916: a
    // second body leg moved identifier ranking). A question needs it: the
    // function that answers is a record of its own, and without `impl` only
    // its one-line declaration could match (span@3 21 -> 27 of 60).
    if question.is_some()
        && mapped.is_some_and(|set| set.contains("impl"))
        && !numeric.is_some_and(|set| set.contains("impl"))
        && !fields.iter().any(|f| f == "impl")
    {
        fields.push("impl".to_string());
    }
    if !fields.is_empty() {
        should.push(json!({ "multi_match": {
            "query": shaped,
            "fields": fields,
            "type": "most_fields"
        }}));
    }
    if field_lookup_ok(mapped, numeric, "defs") {
        should.push(json!({ "match_phrase": { "defs": { "query": shaped, "boost": 8 } } }));
    }
    if field_lookup_ok(mapped, numeric, "name") {
        should.push(json!({ "term": { "name": { "value": query.trim(), "boost": 10 } } }));
    }
    // An exact phrase in a content field. A pasted error message or log
    // line is the strongest signal of which file is meant, and the
    // bag-of-words `multi_match` alone ranks a short `defs` list sharing two
    // of its words above the long file holding all of them in order. Only
    // the content fields the `multi_match` already names, so the mapping and
    // numeric drops (#1601, #1284) apply unchanged. Appended last so the
    // historical clause positions do not move.
    if let Some(phrase) = exact_phrase_query(query) {
        for field in &fields {
            let base = field.split('^').next().unwrap_or(field);
            if PHRASE_CONTENT_FIELDS.contains(&base) {
                should.push(json!({ "match_phrase": { base: {
                    "query": phrase,
                    "boost": EXACT_PHRASE_BOOST
                } } }));
            }
        }
    }
    // Appended last so the #916 clause positions do not move. A one-word
    // symbol still matches the recall `multi_match`; these clauses only
    // add score when the document covers the question (#2327).
    //
    // Code corpora only (#3007). The clauses exist because a short
    // `name^4` / `code^2` symbol collects a large BM25 from field length;
    // a prose, markdown or log mapping names none of those fields, and there
    // the 1000-point tiers rank "matches half the words" above BM25:
    // BEIR nDCG@10 SciFact 0.6229 -> 0.6550, NFCorpus 0.2980 -> 0.3058
    // without them (paired randomization p = 0.0024 / 0.0064).
    //
    // A question keeps the tiers. They flatten the engine's top scores (a
    // fixed 1000 or 2000 plus a few points of BM25: 1010-1026 measured on
    // 60 questions), but its page is then ordered by `code_rank`, which
    // replaces `_score`. One 100-point clause per question word instead of
    // the tiers was tried and measured no better under that reorder (right
    // lines in the top 3: 25 against 26 of 60, 17 against 18 of 30
    // held-out), so the tiers stay.
    if !code_symbol_fields_absent(mapped) {
        should.extend(coverage_match_clauses(&shaped, &fields));
    }
    // Everything below is appended after the #916/#2327 clauses so their
    // positions do not move, and each block is empty for a query it does
    // not apply to.
    let content_fields: Vec<&str> = fields
        .iter()
        .map(|f| f.split('^').next().unwrap_or(f))
        .filter(|base| PHRASE_CONTENT_FIELDS.contains(base))
        .collect();
    // #2580: each CJK run as a phrase, so the document holding `雷同`
    // outranks one that only shares the characters `雷` and `同`.
    for run in cjk_runs(query) {
        for base in &content_fields {
            should.push(json!({ "match_phrase": { *base: {
                "query": run,
                "boost": CJK_RUN_PHRASE_BOOST
            } } }));
        }
    }
    // #2426: `Position.open_price` is one token to the analyzer. Search the
    // two parts as words, and rank the owner's definition first.
    if let Some((owner, member)) = dotted_member(query) {
        if !fields.is_empty() {
            should.push(json!({ "multi_match": {
                "query": format!("{owner} {member}"),
                "fields": fields,
                "type": "most_fields"
            }}));
        }
        if field_lookup_ok(mapped, numeric, "name") {
            should.push(
                json!({ "term": { "name": { "value": owner, "boost": MEMBER_OWNER_NAME_BOOST } } }),
            );
            should.push(
                json!({ "term": { "name": { "value": member, "boost": MEMBER_NAME_BOOST } } }),
            );
        }
        if field_lookup_ok(mapped, numeric, "defs") && !fields.is_empty() {
            should.push(json!({ "bool": {
                "must": [
                    { "match_phrase": { "defs": owner } },
                    { "multi_match": { "query": member, "fields": fields, "type": "most_fields" } }
                ],
                "boost": MEMBER_OWNER_FILE_BOOST
            }}));
        }
    }
    if let Some(clause) = named_folder_clause(query, &shaped, &fields, mapped, numeric) {
        should.push(clause);
    }
    if mapped.is_some_and(|m| m.contains("ax_path")) && field_lookup_ok(mapped, numeric, "ax_path")
    {
        // Explicit uppercase/filename stems (e.g. `SCORECARD`, `README.md`,
        // `MIXED_READ_UNDER_WRITE_FINDING`) boost documents whose `ax_path`
        // contains that filename stem, even when the stem appears sparsely in
        // body text.
        for raw in query.split_whitespace() {
            let tok = raw.trim_matches(|c: char| {
                !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
            });
            let is_upper_stem = tok.len() >= 5
                && tok
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '-')
                && tok.chars().any(|c| c.is_ascii_uppercase());
            let is_explicit_file = tok.len() >= 5
                && tok.contains('.')
                && tok.rsplit_once('.').is_some_and(|(stem, ext)| {
                    stem.len() >= 2
                        && matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "md" | "rs"
                                | "py"
                                | "ts"
                                | "js"
                                | "go"
                                | "toml"
                                | "yaml"
                                | "yml"
                                | "json"
                        )
                });
            if is_upper_stem || is_explicit_file {
                if is_upper_stem {
                    should.push(json!({
                        "wildcard": {
                            "ax_path": {
                                "value": format!("*/{tok}.*"),
                                "case_insensitive": true,
                                "boost": 1200.0
                            }
                        }
                    }));
                    should.push(json!({
                        "wildcard": {
                            "ax_path": {
                                "value": format!("{tok}.*"),
                                "case_insensitive": true,
                                "boost": 1200.0
                            }
                        }
                    }));
                }
                should.push(json!({
                    "wildcard": {
                        "ax_path": {
                            "value": format!("*{tok}*"),
                            "case_insensitive": true,
                            "boost": 12.0
                        }
                    }
                }));
            }
        }
    }
    // Partial-identifier & camelCase/snake_case matching: lets queries naming
    // a prefix/suffix of a symbol (`replaceLiveDocument` -> `replaceLiveDocumentHtml`,
    // `update_doc_content` -> `brain_update_doc_content`) hit via `name` wildcard
    // and split sub-words (`operator: "and"` so absent compound identifiers still
    // abstain cleanly) without hurting exact-match ranking.
    for raw in query.split_whitespace() {
        let tok = raw.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
        if tok.len() < 6 {
            continue;
        }
        let has_snake = tok.contains('_')
            && tok.chars().any(|c| c.is_ascii_alphabetic())
            && !tok.starts_with('_')
            && !tok.ends_with('_');
        let has_camel = tok
            .as_bytes()
            .windows(2)
            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase());
        if !(has_snake || has_camel) {
            continue;
        }
        if field_lookup_ok(mapped, numeric, "name") {
            should.push(json!({
                "wildcard": {
                    "name": {
                        "value": format!("*{tok}*"),
                        "case_insensitive": true,
                        "boost": 6.0
                    }
                }
            }));
        }
        let parts = split_ident_subwords(tok);
        if parts.len() >= 2 && !fields.is_empty() {
            should.push(json!({
                "multi_match": {
                    "query": parts.join(" "),
                    "fields": fields,
                    "type": "most_fields",
                    "operator": "and",
                    "boost": 2.0
                }
            }));
        }
    }
    should.extend(exact_id_clauses(
        query,
        mapped,
        numeric,
        &content_fields,
        IdCitation::Phrase,
    ));
    json!({
        "size": k,
        "query": { "bool": { "should": should }},
        // No `body` here: whole-file bodies are the token flood (measured ~9x
        // the size of the matching passage). `_passage` carries the snippet.
        // `ax_paths` lists every name a deduplicated file has, so the hit can
        // cite the live name instead of a backup copy (#2402).
        "_source": ["ax_path", "ax_paths", "ax_locator", "line", "start_line", "language", "kind", "code", "title", "heading", "page", "cell"],
        "fields": ["_passage"]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clauses(body: &Value) -> Vec<Value> {
        should_clauses(body).to_vec()
    }

    fn phrases_on(body: &Value, field: &str) -> Vec<(String, f64)> {
        clauses(body)
            .iter()
            .filter_map(|c| c.pointer(&format!("/match_phrase/{field}")))
            .filter_map(|p| {
                Some((
                    p.get("query")?.as_str()?.to_string(),
                    p.get("boost")?.as_f64()?,
                ))
            })
            .collect()
    }

    fn names(fields: &[&str]) -> BTreeSet<String> {
        fields.iter().map(|f| f.to_string()).collect()
    }

    fn mm_fields(body: &Value) -> Vec<String> {
        clauses(body)[0]["multi_match"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap().to_string())
            .collect()
    }

    fn term_clause_boosts(body: &Value) -> Vec<f64> {
        clauses(body)
            .iter()
            .filter_map(|c| c.pointer("/constant_score/boost"))
            .filter_map(Value::as_f64)
            .collect()
    }

    const CODE_MAPPING: &[&str] = &["name", "code", "defs", "body", "title", "impl"];

    #[test]
    fn question_terms_drop_function_words_and_keep_names() {
        let terms = |q: &str| question_content_terms(q);
        assert_eq!(
            terms("What happens when someone logs in with the wrong password?"),
            Some(vec!["logs".into(), "wrong".into(), "password".into()])
        );
        // An acronym, a camelCase name and a snake_case name are kept as typed.
        assert_eq!(
            terms("How does the API check the IsAdminUser flag in parse_config?"),
            Some(vec![
                "API".into(),
                "check".into(),
                "IsAdminUser".into(),
                "flag".into(),
                "parse_config".into()
            ])
        );
        // A repeated word counts once.
        assert_eq!(
            terms("copy the link and copy the page"),
            Some(vec!["copy".into(), "link".into(), "page".into()])
        );
        // Lookups, and a question with fewer than two content words.
        for lookup in [
            "SegmentUpdater",
            "block_wand",
            "copy link",
            "Tree::flush",
            "Tree::flush block_wand u8",
            "Where is it?",
        ] {
            assert_eq!(terms(lookup), None, "{lookup}");
        }
    }

    /// A question on a code corpus: content words only in the recall clause
    /// and the coverage tiers, and symbol bodies searched.
    #[test]
    fn a_question_on_a_code_corpus_searches_content_words_and_symbol_bodies() {
        let mapped = names(CODE_MAPPING);
        let body = search_query_body_for_code_text(
            "Where is the copy link button in the page menu?",
            5,
            Some(&mapped),
            None,
            true,
        );
        assert_eq!(
            clauses(&body)[0]["multi_match"]["query"],
            json!("copy link button page menu")
        );
        assert!(mm_fields(&body).contains(&"impl".to_string()), "{body}");
        assert_eq!(
            term_clause_boosts(&body),
            vec![COVERAGE_MATCH_BOOST, COVERAGE_MATCH_BOOST]
        );
        // The typed question is still tried as an exact phrase, on `impl` too.
        assert_eq!(
            phrases_on(&body, "impl"),
            vec![(
                "Where is the copy link button in the page menu?".to_string(),
                EXACT_PHRASE_BOOST
            )]
        );
    }

    /// One or two words, an identifier, or words that are mostly names keep
    /// the historical body: no `impl` leg, the #2327 tiers where they applied.
    #[test]
    fn a_lookup_on_a_code_corpus_keeps_the_historical_body() {
        let mapped = names(CODE_MAPPING);
        for lookup in ["SegmentUpdater", "block_wand", "copy link", "Tree::flush"] {
            let body = search_query_body_for_code_text(lookup, 5, Some(&mapped), None, true);
            assert!(!mm_fields(&body).contains(&"impl".to_string()), "{lookup}");
            assert!(term_clause_boosts(&body).is_empty(), "{lookup}");
        }
        let body = search_query_body_for_code_text(
            "Tree::flush block_wand u8",
            5,
            Some(&mapped),
            None,
            true,
        );
        assert!(!mm_fields(&body).contains(&"impl".to_string()));
        assert_eq!(
            term_clause_boosts(&body),
            vec![COVERAGE_MATCH_BOOST, COVERAGE_MATCH_BOOST]
        );
    }

    #[test]
    fn split_identifiers_are_named_and_plain_words_are_not() {
        for id in [
            "TopDocs",
            "block_wand",
            "Tree::flush",
            "Position.open_price",
            "u8",
            "getHTTPClient",
            ".mensaje_motor",
            "search.rs",
        ] {
            assert!(is_split_identifier(id), "{id}");
        }
        for not in [
            "flush",
            "Segment",
            "IO",
            "copy link",
            "src/query/bm25.rs",
            "1.2.3",
            "kebab-case",
            "",
            "How does TopDocs work?",
        ] {
            assert!(!is_split_identifier(not), "{not}");
        }
    }

    /// On a dataset analyzed as code the analyzer splits `TopDocs` into
    /// `topdocs`, `top`, `doc`; the recall leg must require all of them, or
    /// every `top`/`doc` symbol fills the page. Plain words, questions and
    /// datasets without the marker keep the any-term leg.
    #[test]
    fn an_identifier_on_a_code_corpus_must_match_whole() {
        let mapped = names(CODE_MAPPING);
        let operator = |body: &Value| clauses(body)[0]["multi_match"].get("operator").cloned();
        for id in ["TopDocs", "block_wand", "Tree::flush", "Bm25Weight"] {
            let body = search_query_body_for_code_text(id, 5, Some(&mapped), None, true);
            assert_eq!(operator(&body), Some(json!("and")), "{id}");
            let unmarked = search_query_body_for_code_text(id, 5, Some(&mapped), None, false);
            assert_eq!(operator(&unmarked), None, "{id}");
            assert_eq!(
                unmarked,
                search_query_body_for_mapping(id, 5, Some(&mapped), None)
            );
        }
        // The `defs` phrase becomes an all-terms match at the same boost; a
        // `::` name keeps its phrase.
        let body = search_query_body_for_code_text("block_wand", 5, Some(&mapped), None, true);
        assert!(phrases_on(&body, "defs").is_empty(), "{body}");
        assert!(
            clauses(&body).contains(&json!({"match": {"defs": {
                "query": "block_wand", "operator": "and", "boost": 8
            }}})),
            "{body}"
        );
        let body = search_query_body_for_code_text("Tree::flush", 5, Some(&mapped), None, true);
        assert_eq!(
            phrases_on(&body, "defs"),
            vec![("Tree::flush".to_string(), 8.0)]
        );
        // The dotted-member leg searches the two parts as words: any term.
        let member_leg = clauses(&body)
            .into_iter()
            .filter_map(|c| c.get("multi_match").cloned())
            .find(|mm| mm["query"] == json!("Tree flush"))
            .unwrap();
        assert!(member_leg.get("operator").is_none(), "{member_leg}");
        for plain in [
            "flush",
            "copy link",
            "Where is the copy link button in the page menu?",
        ] {
            let body = search_query_body_for_code_text(plain, 5, Some(&mapped), None, true);
            assert_eq!(operator(&body), None, "{plain}");
        }
        // The def body takes the same rewrite.
        let mut def = json!({"query": {"bool": {"should": [
            {"term": {"name": {"value": "TopDocs"}}},
            {"multi_match": {"query": "TopDocs", "fields": ["code"], "type": "most_fields"}},
            {"match_phrase": {"code": {"query": "TopDocs", "boost": 4}}},
            {"match_phrase": {"code": "TopDocs"}}
        ]}}});
        let mut with_analyzer = def.clone();
        require_whole_identifier(&mut def, "TopDocs", None);
        assert_eq!(
            def["query"]["bool"]["should"],
            json!([
                {"term": {"name": {"value": "TopDocs"}}},
                {"multi_match": {"query": "TopDocs", "fields": ["code"], "type": "most_fields",
                    "operator": "and"}},
                {"match": {"code": {"query": "TopDocs", "operator": "and", "boost": 4}}},
                {"match": {"code": {"query": "TopDocs", "operator": "and"}}}
            ])
        );
        // With the whole-token analyzer the recall leg is an all-terms filter
        // worth one point plus a whole-token leg per field at its weight: a
        // `match` on text, a `term` on keyword, none on a field typed both ways.
        let whole = WholeIdentifier {
            analyzer: "stemmer",
            text: names(&["code"]),
            keyword: names(&["name"]),
        };
        with_analyzer["query"]["bool"]["should"][1]["multi_match"]["fields"] =
            json!(["name^4", "code^2", "title"]);
        require_whole_identifier(&mut with_analyzer, "TopDocs", Some(&whole));
        assert_eq!(
            with_analyzer["query"]["bool"]["should"],
            json!([
                {"term": {"name": {"value": "TopDocs"}}},
                {"bool": {"should": [
                    {"constant_score": {"filter": {"multi_match": {"query": "TopDocs",
                        "fields": ["name^4", "code^2", "title"], "type": "most_fields",
                        "operator": "and"}},
                        "boost": 1.0}},
                    {"term": {"name": {"value": "TopDocs", "boost": 4.0}}},
                    {"match": {"code": {"query": "TopDocs", "operator": "and",
                        "analyzer": "stemmer", "boost": 2.0}}}
                ]}},
                {"match": {"code": {"query": "TopDocs", "operator": "and",
                    "analyzer": "stemmer", "boost": 4}}},
                {"match": {"code": {"query": "TopDocs", "operator": "and",
                    "analyzer": "stemmer"}}}
            ])
        );
    }

    #[test]
    fn whole_identifier_follows_the_marked_indices_and_field_types() {
        let idx =
            |meta: Value, props: Value| json!({"mappings": {"_meta": meta, "properties": props}});
        let code_props = json!({"name": {"type": "keyword"}, "code": {"type": "text"},
            "body": {"type": "semantic_text"}, "title": {"type": "keyword"}});
        let stem = idx(
            json!({"xerj_text": "code", "xerj_text_analyzer": "code_stem"}),
            code_props.clone(),
        );
        let code = idx(
            json!({"xerj_text": "code", "xerj_text_analyzer": "code"}),
            code_props.clone(),
        );
        let bare = idx(json!({"xerj_text": "code"}), code_props);
        let data = json!({"mappings": {"properties": {"body": {"type": "text"},
            "title": {"type": "text"}, "timestamp": {"type": "date"}}}});
        let w = |m: Value| whole_identifier(&m);
        assert_eq!(
            w(json!({"a": stem.clone(), "b": data.clone()})),
            Some(WholeIdentifier {
                analyzer: "stemmer",
                text: names(&["body", "code"]),
                keyword: names(&["name"]),
            })
        );
        assert_eq!(
            w(json!({"a": code.clone()})).map(|x| x.analyzer),
            Some("standard")
        );
        assert_eq!(w(json!({"a": stem.clone(), "b": code})), None);
        assert_eq!(w(json!({"a": stem, "b": bare})), None);
        assert_eq!(w(json!({"b": data})), None);
        assert_eq!(w(json!({"error": "no such index"})), None);
    }

    /// The lookup body read off a mapping: a marked `code_stem` index gets the
    /// whole-token legs on the `multi_match` and the `defs` phrase, every
    /// mapped field at its weight.
    #[test]
    fn an_identifier_on_a_code_stem_mapping_is_scored_on_the_whole_token() {
        let mapping = json!({"p-src": {"mappings": {
            "_meta": {"xerj_text": "code", "xerj_text_analyzer": "code_stem"},
            "properties": {
                "name": {"type": "keyword"}, "code": {"type": "text"}, "defs": {"type": "text"},
                "body": {"type": "text"}, "title": {"type": "keyword"}, "impl": {"type": "text"}
            }
        }}});
        let mapped = mapped_property_names(&mapping);
        let body = search_query_body_for_code_mapping(
            "Bm25Weight",
            5,
            mapped.as_ref(),
            None,
            Some(&mapping),
        );
        let legs = clauses(&body)[0]["bool"]["should"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(
            legs[0]["constant_score"]["filter"]["multi_match"]["operator"],
            json!("and")
        );
        let fields: Vec<(String, String, Option<f64>)> = legs[1..]
            .iter()
            .map(|l| {
                let (kind, inner) = l.as_object().unwrap().iter().next().unwrap();
                let (f, spec) = inner.as_object().unwrap().iter().next().unwrap();
                if kind == "match" {
                    assert_eq!(spec["analyzer"], json!("stemmer"), "{l}");
                }
                (
                    kind.clone(),
                    f.clone(),
                    spec.get("boost").and_then(Value::as_f64),
                )
            })
            .collect();
        let row = |k: &str, f: &str, b: Option<f64>| (k.to_string(), f.to_string(), b);
        assert_eq!(
            fields,
            vec![
                row("term", "name", Some(4.0)),
                row("match", "code", Some(2.0)),
                row("match", "body", None),
                row("match", "defs", Some(3.0)),
                row("term", "title", None),
            ]
        );
        assert!(clauses(&body).contains(&json!({"match": {"defs": {
            "query": "Bm25Weight", "operator": "and", "analyzer": "stemmer", "boost": 8
        }}})));
        // A question on the same mapping is untouched by it.
        let q = "how is the bm25 weight computed for a term";
        assert_eq!(
            search_query_body_for_code_mapping(q, 5, mapped.as_ref(), None, Some(&mapping)),
            search_query_body_for_code_text(q, 5, mapped.as_ref(), None, true)
        );
    }

    /// The question shape needs the code-text marker and a mapping that was
    /// read and names a code field. Without the marker (pages or mail with a
    /// few scripts, an index an older build made) the body is the historical
    /// one. Prose keeps its BM25-only body (#3007); an unreadable mapping
    /// keeps the #916 shape; an index without `impl` is not asked for it.
    #[test]
    fn a_question_off_a_code_corpus_is_not_reshaped() {
        let question = "Where is the copy link button in the page menu?";
        let unmarked = search_query_body_for_mapping(question, 5, Some(&mapped_all()), None);
        assert_eq!(
            unmarked,
            search_query_body_for_code_text(question, 5, Some(&mapped_all()), None, false)
        );
        assert_eq!(
            clauses(&unmarked)[0]["multi_match"]["query"],
            json!(normalize_code_search_query(question))
        );
        assert!(!mm_fields(&unmarked).contains(&"impl".to_string()));
        let prose = names(&["text", "title"]);
        let body = search_query_body_for_code_text(question, 5, Some(&prose), None, true);
        assert!(term_clause_boosts(&body).is_empty(), "{body}");
        let unread = search_query_body(question, 5);
        assert!(!mm_fields(&unread).contains(&"impl".to_string()));
        assert_eq!(
            term_clause_boosts(&unread),
            vec![COVERAGE_MATCH_BOOST, COVERAGE_MATCH_BOOST]
        );
        let no_impl = names(&["name", "code", "defs", "body", "title"]);
        let body = search_query_body_for_code_text(question, 5, Some(&no_impl), None, true);
        assert!(!mm_fields(&body).contains(&"impl".to_string()));
        assert_eq!(
            term_clause_boosts(&body),
            vec![COVERAGE_MATCH_BOOST, COVERAGE_MATCH_BOOST]
        );
        let numeric = names(&["impl"]);
        let body =
            search_query_body_for_code_text(question, 5, Some(&mapped_all()), Some(&numeric), true);
        assert!(!mm_fields(&body).contains(&"impl".to_string()));
    }

    /// The marker is read off `mappings._meta` of any index in the body.
    #[test]
    fn the_code_text_marker_is_read_from_the_mapping_meta() {
        let marked = json!({
            "p-docs": { "mappings": {
                "_meta": { CODE_TEXT_META_KEY: CODE_TEXT_META_VALUE },
                "properties": { "code": { "type": "text" } }
            }},
            "p-data": { "mappings": { "properties": { "n": { "type": "long" } } } }
        });
        assert!(mapping_holds_code_text(&marked));
        let unmarked = json!({
            "p-docs": { "mappings": { "properties": { "code": { "type": "text" } } } }
        });
        assert!(!mapping_holds_code_text(&unmarked));
        let other = json!({
            "p-docs": { "mappings": { "_meta": { CODE_TEXT_META_KEY: "prose" } } }
        });
        assert!(!mapping_holds_code_text(&other));
        assert!(!mapping_holds_code_text(&json!({"error": "no such index"})));
    }

    fn mapped_all() -> BTreeSet<String> {
        names(CODE_MAPPING)
    }

    #[test]
    fn only_defs_marks_a_code_corpus() {
        assert!(is_code_corpus(None));
        assert!(is_code_corpus(Some(&BTreeSet::new())));
        assert!(is_code_corpus(Some(&names(&[
            "name", "code", "defs", "body"
        ]))));
        assert!(!is_code_corpus(Some(&names(&[
            "name", "text", "impl", "title"
        ]))));
        assert!(!is_code_corpus(Some(&names(&["code", "message"]))));
        // A data `name` column next to Markdown: prose fields join, and the
        // coverage tiers keep their historical gate.
        let mixed = names(&["name", "text", "impl", "title", "body"]);
        let fields = weighted_query_fields(
            SEARCH_MM_FIELDS,
            PROSE_EXTRA_FIELDS,
            Some(&mixed),
            None,
            true,
        );
        assert!(fields.iter().any(|f| f == "impl"), "{fields:?}");
        let body = search_query_body_for_mapping("read under write losses", 5, Some(&mixed), None);
        assert!(body.to_string().contains("constant_score"), "{body}");
    }

    #[test]
    fn spaced_words_spell_the_identifier_four_ways() {
        assert_eq!(
            identifier_spellings("cat pending tasks"),
            vec![
                "CAT_PENDING_TASKS",
                "CatPendingTasks",
                "catPendingTasks",
                "cat_pending_tasks"
            ]
        );
        assert_eq!(
            identifier_spellings("max term length"),
            vec![
                "MAX_TERM_LENGTH",
                "MaxTermLength",
                "maxTermLength",
                "max_term_length"
            ]
        );
        assert_eq!(identifier_spellings("encode v2 Block").len(), 4);
        for not_a_name in [
            "cat_pending_tasks",
            "Tree::flush now",
            "how are segments merged?",
            "a b c d e f g",
            "",
        ] {
            assert!(identifier_spellings(not_a_name).is_empty(), "{not_a_name}");
        }
    }

    #[test]
    fn a_hyphenated_token_gets_the_phrase_clause_and_a_plain_one_does_not() {
        assert_eq!(
            exact_phrase_query(" timeout-minutes "),
            Some("timeout-minutes")
        );
        assert_eq!(
            exact_phrase_query("read-under-write"),
            Some("read-under-write")
        );
        assert_eq!(exact_phrase_query("client/server"), Some("client/server"));
        assert_eq!(exact_phrase_query("wal_max_size_mb"), None);
        assert_eq!(exact_phrase_query("DEFAULT_MAX_MINUTES"), None);
        assert_eq!(exact_phrase_query("-v"), None);
        assert_eq!(exact_phrase_query("x-"), None);
        assert_eq!(exact_phrase_query("rc.1"), None);
    }

    #[test]
    fn bigram_settings_drop_the_cjk_run_phrases_and_keep_the_rest() {
        let prose_names: BTreeSet<String> =
            ["body", "title"].iter().map(|s| s.to_string()).collect();
        let query = "公司法 第四十七条 出资";
        let mut body = search_query_body_for_mapping(query, 5, Some(&prose_names), None);
        let before = should_clauses(&body).len();
        assert!(body.to_string().contains("第四十七条"));
        drop_cjk_run_phrases(&mut body, query);
        let after = should_clauses(&body);
        assert_eq!(before - after.len(), 3, "one clause per run on `body`");
        assert!(after.iter().any(|c| c.get("multi_match").is_some()));
        // The whole-query exact phrase is not a run and stays.
        assert!(after.iter().any(|c| c.to_string().contains(query)));

        let cjk = json!({"a-docs": {"settings": {"index": {"analysis": {"analyzer": {"default": {"type": "xerj_cjk"}}}}}}});
        let mixed = json!({
            "a-docs": {"settings": {"index": {"analysis": {"analyzer": {"default": {"type": "cjk"}}}}}},
            "b-docs": {"settings": {"index": {}}}
        });
        assert!(settings_use_cjk_bigrams(&cjk));
        assert!(!settings_use_cjk_bigrams(&mixed));
        assert!(!settings_use_cjk_bigrams(&json!({})));
        assert!(!settings_use_cjk_bigrams(&json!({"error": "x"})));
    }

    #[test]
    fn cjk_runs_are_contiguous_deduplicated_and_skip_single_characters() {
        assert_eq!(cjk_runs("雷同"), vec!["雷同"]);
        assert_eq!(cjk_runs("PEG 估值 可投资性"), vec!["估值", "可投资性"]);
        assert_eq!(cjk_runs("无名小炒 and 无名小炒"), vec!["无名小炒"]);
        assert_eq!(cjk_runs("東京タワー"), vec!["東京タワー"]);
        assert_eq!(cjk_runs("한국어 검색"), vec!["한국어", "검색"]);
        assert!(
            cjk_runs("雷 同").is_empty(),
            "single characters stay recall-only"
        );
        assert!(cjk_runs("WAL rotation").is_empty());
        let repeated: String = (0..20).map(|i| format!("雷同{i}")).collect();
        assert_eq!(cjk_runs(&repeated).len(), 1, "a repeated run is one clause");
        let distinct = "一二 三四 五六 七八 九十 甲乙 丙丁 戊己 庚辛 壬癸";
        assert_eq!(cjk_runs(distinct).len(), MAX_CJK_RUNS);
    }

    /// #2580: `雷同` is one whitespace token, so the exact-phrase leg never
    /// fired and the body ORed `雷` / `同`. Every content field the
    /// `multi_match` names now gets the run as a phrase, code and prose alike.
    #[test]
    fn a_cjk_query_gets_a_phrase_clause_per_run_on_content_fields() {
        let code = search_query_body("雷同", 5);
        assert_eq!(
            phrases_on(&code, "body"),
            vec![("雷同".to_string(), CJK_RUN_PHRASE_BOOST)]
        );
        let prose_names = names(&["title", "text", "body"]);
        let prose = search_query_body_for_mapping("青椒猪杂", 5, Some(&prose_names), None);
        for field in ["text", "body"] {
            assert_eq!(
                phrases_on(&prose, field),
                vec![("青椒猪杂".to_string(), CJK_RUN_PHRASE_BOOST)],
                "{field}"
            );
        }
        let mixed = search_query_body("PEG 估值 可投资性", 5);
        let body_phrases: Vec<String> = phrases_on(&mixed, "body")
            .into_iter()
            .map(|(q, _)| q)
            .collect();
        assert_eq!(body_phrases, vec!["PEG 估值 可投资性", "估值", "可投资性"]);
        let latin = search_query_body("rotate the WAL segment", 5);
        assert_eq!(
            phrases_on(&latin, "body").len(),
            1,
            "no CJK clause for Latin text"
        );
        let keyword = names(&["name", "code"]);
        let only_keywords = search_query_body_for_mapping("雷同", 5, Some(&keyword), None);
        assert!(phrases_on(&only_keywords, "body").is_empty());
    }

    #[test]
    fn dotted_member_splits_type_and_member_but_not_file_names() {
        assert_eq!(
            dotted_member("Position.open_price"),
            Some(("Position", "open_price"))
        );
        assert_eq!(
            dotted_member(" ActiveUtils.activeDialog "),
            Some(("ActiveUtils", "activeDialog"))
        );
        assert_eq!(dotted_member("Tree::flush"), Some(("Tree", "flush")));
        assert_eq!(
            dotted_member("a.b.Position.open"),
            Some(("Position", "open"))
        );
        for not_member in [
            "search.rs",
            "README.md",
            "config.TOML",
            "1.2.3",
            "Position",
            "Position.",
            ".mensaje_motor",
            "Position.open price",
            "serde@1.0",
        ] {
            assert_eq!(dotted_member(not_member), None, "{not_member}");
        }
    }

    /// #2426: the body searches the split words and puts the owner's
    /// definition (`term name = Position`) above a method named `open_price`.
    #[test]
    fn a_dotted_member_query_ranks_the_owner_definition() {
        let body = search_query_body("Position.open_price", 5);
        let all = clauses(&body);
        assert!(
            all.iter()
                .any(|c| c.pointer("/multi_match/query") == Some(&json!("Position open_price"))),
            "{body}"
        );
        let term_boost = |value: &str| {
            all.iter()
                .find(|c| c.pointer("/term/name/value") == Some(&json!(value)))
                .and_then(|c| c.pointer("/term/name/boost"))
                .and_then(Value::as_f64)
        };
        assert_eq!(term_boost("Position"), Some(MEMBER_OWNER_NAME_BOOST));
        assert_eq!(term_boost("open_price"), Some(MEMBER_NAME_BOOST));
        assert!(all
            .iter()
            .any(|c| c.pointer("/bool/must/0/match_phrase/defs") == Some(&json!("Position"))));
        let prose_names = names(&["title", "text"]);
        let prose =
            search_query_body_for_mapping("Position.open_price", 5, Some(&prose_names), None);
        let rendered = prose.to_string();
        assert!(!rendered.contains("\"name\""), "{rendered}");
        assert!(!rendered.contains("\"defs\""), "{rendered}");
        assert!(rendered.contains("Position open_price"), "{rendered}");
        // An identifier without a dot does not grow dotted-member clauses.
        let plain = search_query_body("open_price", 5);
        assert!(
            !clauses(&plain)
                .iter()
                .any(|c| c.pointer("/bool/must/0/match_phrase/defs").is_some()),
            "{plain}"
        );
    }

    #[test]
    fn exact_ids_are_found_canonicalised_and_deduplicated() {
        assert_eq!(
            exact_ids("is cve-2021-44228 (CVE-2021-44228), fixed?"),
            vec!["CVE-2021-44228"]
        );
        assert_eq!(
            exact_ids("GHSA-JFH8-C2JP-5V3Q and RUSTSEC-2021-0124"),
            vec!["GHSA-jfh8-c2jp-5v3q", "RUSTSEC-2021-0124"]
        );
        assert_eq!(
            exact_ids("tokio@1.18.4 @scope/pkg@2.0.0-rc.1"),
            vec!["tokio@1.18.4", "@scope/pkg@2.0.0-rc.1"]
        );
        for none in [
            "CVE-21-1",
            "CVE-2021-12",
            "GHSA-abc-defg-hijk",
            "user@example.com",
            "ci@host.example:org/repo",
            "WAL rotation",
            "@1.2.3",
        ] {
            assert!(exact_ids(none).is_empty(), "{none}");
        }
    }

    /// #1788: `term` on the keyword ID fields only when a read mapping names
    /// them — an autoindex index is strict and maps no `id`.
    #[test]
    fn an_exact_id_gets_term_clauses_only_on_mapped_id_fields() {
        let pack = names(&["id", "aliases", "title", "body"]);
        let none = BTreeSet::new();
        let body =
            search_query_body_for_mapping("CVE-2021-44228 log4j", 3, Some(&pack), Some(&none));
        let all = clauses(&body);
        for field in ["id", "aliases"] {
            let clause = all
                .iter()
                .find(|c| {
                    c.pointer(&format!("/constant_score/filter/term/{field}"))
                        == Some(&json!("CVE-2021-44228"))
                })
                .unwrap_or_else(|| panic!("no {field} term in {body}"));
            assert_eq!(
                clause.pointer("/constant_score/boost"),
                Some(&json!(EXACT_ID_TERM_BOOST))
            );
        }
        assert!(phrases_on(&body, "body")
            .contains(&("CVE-2021-44228".to_string(), EXACT_ID_PHRASE_BOOST)));
        let historical = search_query_body("CVE-2021-44228", 3).to_string();
        assert!(!historical.contains("\"id\""), "{historical}");
        assert!(!historical.contains("\"aliases\""), "{historical}");
        let numeric = names(&["id"]);
        let num_body =
            search_query_body_for_mapping("CVE-2021-44228", 3, Some(&pack), Some(&numeric));
        assert!(!num_body.to_string().contains("\"id\""));
        let words = search_query_body_for_mapping("log4j remote code", 3, Some(&pack), None);
        assert!(!words.to_string().contains("\"aliases\""));
    }

    #[test]
    fn all_terms_first_filters_every_token_and_leaves_scoring_alone() {
        let body = search_query_body("heap overflow parser", 10);
        let tiered = all_terms_first_body(&body, "heap overflow parser").expect("tiered");
        assert_eq!(
            tiered["query"]["bool"]["should"],
            body["query"]["bool"]["should"]
        );
        let must = tiered
            .pointer("/query/bool/filter/0/bool/must")
            .and_then(Value::as_array)
            .unwrap();
        let tokens: Vec<&str> = must
            .iter()
            .filter_map(|m| m.pointer("/multi_match/query").and_then(Value::as_str))
            .collect();
        assert_eq!(tokens, vec!["heap", "overflow", "parser"]);
        assert!(all_terms_first_body(&search_query_body("Token", 10), "Token").is_none());
    }

    #[test]
    fn tiered_merge_keeps_first_tier_then_fills_without_duplicates() {
        let h = |id: &str| json!({"_index": "i", "_id": id});
        let first = vec![h("a"), h("b")];
        let fallback = vec![h("c"), h("a"), h("d"), h("e")];
        let merged = merge_tiered_hits(&first, &fallback, 4);
        let ids: Vec<&str> = merged.iter().map(|m| m["_id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["a", "b", "c", "d"]);
        assert_eq!(merge_tiered_hits(&first, &fallback, 1).len(), 1);
    }

    #[test]
    fn folder_candidates_are_named_words_not_layout_words() {
        let q = "Implement src/backpressure.rs like the peer project fjall (checkout under fjall/ in the peer directory); tantivy's docs say lsm-tree.";
        let c = folder_name_candidates(q);
        for want in ["fjall", "tantivy", "lsm-tree", "implement"] {
            assert!(c.iter().any(|x| x == want), "{want} in {c:?}");
        }
        for never in ["src", "docs", "src/backpressure.rs", "tantivy's", "fjall/"] {
            assert!(!c.iter().any(|x| x == never), "{never} in {c:?}");
        }
        assert_eq!(
            c.iter().filter(|x| *x == "fjall").count(),
            1,
            "deduplicated"
        );
    }

    #[test]
    fn a_named_folder_scores_only_with_ax_path_mapped_and_a_term_match() {
        let fields = vec!["body".to_string()];
        let with = names(&["body", "ax_path"]);
        let clause = named_folder_clause(
            "how does fjall stall writes",
            "fjall stall writes",
            &fields,
            Some(&with),
            None,
        )
        .expect("clause");
        let text = clause.to_string();
        assert!(text.contains("\"fjall/\""), "{text}");
        assert!(
            text.contains("multi_match"),
            "a term must match too: {text}"
        );
        assert_eq!(
            clause["constant_score"]["boost"],
            json!(COVERAGE_MATCH_BOOST)
        );
        let without = names(&["body"]);
        assert!(
            named_folder_clause("fjall stall", "fjall stall", &fields, Some(&without), None)
                .is_none()
        );
        assert!(
            named_folder_clause("fjall stall", "fjall stall", &[], Some(&with), None).is_none()
        );
        assert!(named_folder_clause("fjall stall", "fjall stall", &fields, None, None).is_none());
        assert!(named_folder_clause("fjall", "fjall", &fields, Some(&with), None).is_none());
        assert!(named_folder_clause("src docs", "src docs", &fields, Some(&with), None).is_none());
        let body =
            search_query_body_for_mapping("how does fjall stall writes", 10, Some(&with), None);
        assert_eq!(body.to_string().matches("\"fjall/\"").count(), 1);
    }

    #[test]
    fn partial_identifier_clauses_use_wildcard_and_and_subwords() {
        let mapped = names(CODE_MAPPING);
        for (q, expected_subwords) in [
            ("ResponseCache", "response cache"),
            ("cache_watermark", "cache watermark"),
            ("replaceLiveDocument", "replace live document"),
            ("update_doc_content", "update doc content"),
        ] {
            let body = search_query_body_for_mapping(q, 5, Some(&mapped), None);
            let all = clauses(&body);
            assert!(
                all.iter().any(|c| {
                    c.pointer("/wildcard/name/value") == Some(&json!(format!("*{q}*")))
                }),
                "missing name wildcard for {q}: {body}"
            );
            let sub = all
                .iter()
                .find(|c| c.pointer("/multi_match/query") == Some(&json!(expected_subwords)))
                .unwrap_or_else(|| panic!("missing subwords for {q}: {body}"));
            assert_eq!(
                sub.pointer("/multi_match/operator"),
                Some(&json!("and")),
                "subword multi_match must use operator=and so absent compound ids abstain: {sub}"
            );
        }
    }

    #[test]
    fn noise_sponges_demote_behind_source_unless_requested() {
        let hit = |path: &str| json!({"_source": {"ax_path": path}});
        let mut hits = vec![
            hit("l10n/app_ru.arb"),
            hit("monitoring/grafana_dashboard.json"),
            hit("apps/web/spa/builds/chunk.0a9f.min.js"),
            hit("logs/access_audit.log"),
            hit("Cargo.lock"),
            hit("data/english_words.txt"),
            hit("packages/editor/src/liveDoc.ts"),
            hit("packages/brain/src/docContent.ts"),
        ];
        demote_noise_sponges(
            &mut hits,
            "replaceLiveDocumentHtml brain_update_doc_content",
        );
        let paths: Vec<&str> = hits
            .iter()
            .map(|h| h.pointer("/_source/ax_path").unwrap().as_str().unwrap())
            .collect();
        assert_eq!(
            &paths[..2],
            &[
                "packages/editor/src/liveDoc.ts",
                "packages/brain/src/docContent.ts"
            ]
        );

        // When the query explicitly asks for grafana dashboards, keep original order.
        let mut grafana = vec![
            hit("monitoring/grafana_dashboard.json"),
            hit("packages/editor/src/liveDoc.ts"),
        ];
        demote_noise_sponges(&mut grafana, "grafana latency panel");
        assert_eq!(
            grafana[0].pointer("/_source/ax_path").unwrap(),
            "monitoring/grafana_dashboard.json"
        );

        // A logs-only page is never reordered.
        let mut logs_only = vec![hit("logs/a.log"), hit("logs/b.log")];
        demote_noise_sponges(&mut logs_only, "timeout");
        assert_eq!(
            logs_only[0].pointer("/_source/ax_path").unwrap(),
            "logs/a.log"
        );
    }
}
