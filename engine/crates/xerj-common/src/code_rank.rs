//! Ordering of a plain-words question's hits on a code corpus.
//!
//! Shared by `xerj search` (xerj-autoindex) and the `xerj_search` MCP tool
//! (xerj-mcp), like [`crate::code_query`]: one implementation, so the two
//! surfaces cannot drift.
//!
//! The engine ranks records by BM25 over whole fields. A whole-file record
//! holds every common word of a question somewhere, so a long test file or a
//! README outranked the ten lines that answer it. This pass reorders the
//! fetched window by what the returned passage itself holds:
//!
//! 1. distinct question terms inside the best run of
//!    [`WINDOW_LINES`] consecutive passage lines (coverage first, measured
//!    close together), matched against the sub-words of each line so
//!    `sharing` reaches `isSharingAllowed` and `tar` does not reach `start`;
//! 2. question terms in the path;
//! 3. the engine's own order, blended in ([`ENGINE_WEIGHT`]);
//! 4. a penalty, not a filter, on tests, fixtures, docs, examples, generated
//!    and vendored paths, lifted when the question asks about them.
//!
//! A page that is mostly prose (docs, mail) is left to the engine.
//!
//! Reference designs, read for approach only: Meilisearch's bucket order
//! ranks by number of matched query words, then by their proximity capped at
//! a small distance, before any field weight
//! (`meilisearch/crates/milli/src/proximity.rs:7`,
//! `crates/milli/src/search/new/ranking_rule_graph/proximity/build.rs:39`);
//! Quickwit's and Lucene's identifier splitters are why a sub-word match
//! counts (`quickwit-query/src/tokenizers/code_tokenizer.rs:23`,
//! `lucene/analysis/common/.../WordDelimiterGraphFilter.java:95-139`).

use serde_json::{json, Value};

/// Lines of the window a passage is scored on.
///
/// Swept 4, 6, 8, 10, 12, 15 and 25 on 60 questions over two repositories:
/// 10 was the best or tied at rank 3, and 25 lost five answers there.
pub const WINDOW_LINES: usize = 10;

/// Weight of a question term found in the path, against one found in the
/// passage window.
pub const PATH_TERM_WEIGHT: f64 = 0.3;

/// Share of its score a demoted test, fixture, example, generated or
/// vendored path keeps.
pub const DEMOTED_CLASS_FACTOR: f64 = 0.5;

/// Share of its score a demoted documentation path keeps.
///
/// Milder than [`DEMOTED_CLASS_FACTOR`]: a README or a man page is where a
/// default value is written down. At 0.5 four "what is the default" answers
/// that were at rank 1-2 fell off the page of one repository; at 0.8 a doc
/// still sits behind source that covers the question equally (rank 3:
/// 27 against 25 of 60, rank 1: 15 against 16).
pub const DEMOTED_DOC_FACTOR: f64 = 0.8;

/// Weight of the engine's order ([`engine_strength`]) against the passage
/// window, where one question term is worth `1/terms`.
///
/// The engine scores the whole record (BM25, the phrase and coverage
/// clauses); the window scores the passage. Blended rather than replaced: on
/// 60 questions over two repositories, right lines at rank 1 / top 3 /
/// top 10 were 14/25/35 at 0, 15/26/34 at 0.1, 15/27/35 at 0.2 and 14/25/35
/// at 0.3.
pub const ENGINE_WEIGHT: f64 = 0.2;

/// A trimmed passage keeps at most this many lines.
///
/// The engine widens a passage to its enclosing block, which can be a whole
/// component of several hundred lines; the answer is then somewhere inside
/// and the first screen shows the top of the block. Cutting to 20 lines
/// round the window lost five answers at rank 3 of 60, 30 lost three, 40
/// and 60 lost one each.
pub const TRIMMED_PASSAGE_LINES: usize = 40;

/// Lines kept above the first matched line of a trimmed passage.
pub const TRIMMED_PASSAGE_LEAD: usize = 3;

/// What kind of file a path is, for ranking a code question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathClass {
    Source,
    Test,
    Doc,
    Example,
    Generated,
    Vendor,
}

const VENDOR_DIRS: &[&str] = &[
    "vendor",
    "vendors",
    "vendored",
    "node_modules",
    "third_party",
    "third-party",
    "thirdparty",
    "bower_components",
];

const GENERATED_DIRS: &[&str] = &["dist", "generated", "__generated__", ".next", "coverage"];

const GENERATED_NAMES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "cargo.lock",
    "go.sum",
    "poetry.lock",
    "uv.lock",
    "composer.lock",
    "gemfile.lock",
    "pipfile.lock",
    "flake.lock",
];

const TEST_DIRS: &[&str] = &[
    "test",
    "tests",
    "testing",
    "__tests__",
    "spec",
    "specs",
    "e2e",
    "testdata",
    "test-data",
    "test_data",
    "fixtures",
    "fixture",
    "__fixtures__",
    "__mocks__",
    "mocks",
    "mock",
    "__snapshots__",
    "snapshots",
    "testutil",
    "testutils",
];

const EXAMPLE_DIRS: &[&str] = &[
    "examples",
    "example",
    "samples",
    "sample",
    "demo",
    "demos",
    "benches",
    "bench",
    "benchmarks",
    "benchmark",
    "fuzz",
    "fuzz_targets",
];

const DOC_DIRS: &[&str] = &["docs", "doc", "documentation", "man", "manual"];

const DOC_EXTENSIONS: &[&str] = &[
    "md", "mdx", "rst", "adoc", "asciidoc", "txt", "rdoc", "pod", "tex",
];

const DOC_STEMS: &[&str] = &[
    "readme",
    "changelog",
    "changes",
    "history",
    "license",
    "licence",
    "copying",
    "notice",
    "authors",
    "contributing",
    "security",
    "code_of_conduct",
    "news",
    "todo",
];

fn is_test_dir(dir: &str) -> bool {
    TEST_DIRS.contains(&dir)
        || dir.starts_with("tests_")
        || dir.starts_with("test_")
        || dir.ends_with("_test")
        || dir.ends_with("_tests")
        || dir.ends_with("-test")
        || dir.ends_with("-tests")
}

/// `FooTest.java`, `FooTests.cs`, `FooSpec.scala`, `FooIT.java`: a lowercase
/// letter or digit, then the suffix, at the end of the file stem.
fn has_camel_test_suffix(stem: &str) -> bool {
    ["Tests", "Test", "Spec", "IT"].iter().any(|suffix| {
        stem.strip_suffix(suffix).is_some_and(|head| {
            head.chars()
                .next_back()
                .is_some_and(|c| c.is_lowercase() || c.is_ascii_digit())
        })
    })
}

/// Classify a repository-relative path.
///
/// Rules are on directory names and file-name shapes only, so the answer is
/// the same for an index built by any release: nothing is read from the
/// index. The first rule that matches wins, in the order vendor, generated,
/// test, example, doc.
pub fn path_class(path: &str) -> PathClass {
    let normal = path.replace('\\', "/");
    let segments: Vec<&str> = normal.split('/').filter(|s| !s.is_empty()).collect();
    let Some((name, dirs)) = segments.split_last() else {
        return PathClass::Source;
    };
    let lower_name = name.to_lowercase();
    let dirs: Vec<String> = dirs.iter().map(|d| d.to_lowercase()).collect();
    let (stem, ext) = match lower_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext),
        _ => (lower_name.as_str(), ""),
    };
    let original_stem = match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    };

    if dirs.iter().any(|d| VENDOR_DIRS.contains(&d.as_str())) {
        return PathClass::Vendor;
    }
    if GENERATED_NAMES.contains(&lower_name.as_str())
        || lower_name.contains(".min.")
        || matches!(ext, "lock" | "map" | "snap")
        || stem.ends_with(".pb")
        || stem.ends_with("_pb2")
        || stem.ends_with(".generated")
        || stem.ends_with(".gen")
        || stem.ends_with(".g")
        || dirs.iter().any(|d| GENERATED_DIRS.contains(&d.as_str()))
    {
        return PathClass::Generated;
    }
    if dirs.iter().any(|d| is_test_dir(d))
        || ["_test", ".test", ".spec", "_spec", "-test", "-spec", ".e2e"]
            .iter()
            .any(|suffix| stem.ends_with(suffix))
        || stem.starts_with("test_")
        || matches!(stem, "conftest" | "test")
        || has_camel_test_suffix(original_stem)
    {
        return PathClass::Test;
    }
    if dirs.iter().any(|d| EXAMPLE_DIRS.contains(&d.as_str())) {
        return PathClass::Example;
    }
    let man_page = ext.len() == 1 && ext.bytes().all(|b| b.is_ascii_digit());
    if DOC_EXTENSIONS.contains(&ext)
        || man_page
        || DOC_STEMS.contains(&stem)
        || DOC_STEMS.contains(&lower_name.as_str())
        || dirs.iter().any(|d| DOC_DIRS.contains(&d.as_str()))
    {
        return PathClass::Doc;
    }
    PathClass::Source
}

/// Words that say the question is about tests.
const TEST_INTENT_WORDS: &[&str] = &[
    "test", "tests", "testing", "tested", "spec", "specs", "fixture", "fixtures", "mock", "mocks",
    "e2e", "unittest",
];

/// Words that say the question is about documentation.
const DOC_INTENT_WORDS: &[&str] = &[
    "doc",
    "docs",
    "documentation",
    "documented",
    "readme",
    "changelog",
    "manual",
    "guide",
    "tutorial",
    "license",
    "licence",
];

/// Words that say the question is about examples or benchmarks.
const EXAMPLE_INTENT_WORDS: &[&str] = &[
    "example",
    "examples",
    "sample",
    "samples",
    "demo",
    "benchmark",
    "benchmarks",
    "bench",
    "fuzz",
];

/// Which path classes a question about a code corpus is demoted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuestionIntent {
    pub tests: bool,
    pub docs: bool,
    pub examples: bool,
}

impl QuestionIntent {
    /// Read the intent off the question's own words.
    pub fn of(query: &str) -> Self {
        let words: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        let any = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
        Self {
            tests: any(TEST_INTENT_WORDS),
            docs: any(DOC_INTENT_WORDS),
            examples: any(EXAMPLE_INTENT_WORDS),
        }
    }

    /// Whether a hit of `class` is demoted for this question. Generated and
    /// vendored files always are.
    pub fn demotes(&self, class: PathClass) -> bool {
        match class {
            PathClass::Source => false,
            PathClass::Test => !self.tests,
            PathClass::Doc => !self.docs,
            PathClass::Example => !self.examples,
            PathClass::Generated | PathClass::Vendor => true,
        }
    }
}

/// Strip one common English inflection, leaving at least three letters.
///
/// Not a stemmer: it only has to bring `logs`, `logged` and `logging` to
/// `log`, which then reaches `login` and `log_in` as the start of a word.
/// `-ed` and `-ing` come off only when a vowel is left (`string` stays), a
/// doubled final consonant is undone (`logged` -> `log`, `gzipped` ->
/// `gzip`, not `add` -> `ad`), and `-es` only after a sibilant (`boxes` ->
/// `box`, `files` -> `file`).
fn light_stem(word: &str) -> String {
    let lower = word.to_lowercase();
    let has_vowel = |s: &str| s.chars().any(|c| "aeiouy".contains(c));
    for suffix in ["ations", "ation", "ings", "ing", "ies", "ed", "es", "s"] {
        let Some(head) = lower.strip_suffix(suffix) else {
            continue;
        };
        if head.chars().count() < 3 {
            continue;
        }
        match suffix {
            "ings" | "ing" | "ed" => {
                if !has_vowel(head) {
                    continue;
                }
                return undouble(head);
            }
            "es" => {
                let sibilant = ["s", "x", "z", "ch", "sh"]
                    .iter()
                    .any(|end| head.ends_with(end));
                if !sibilant {
                    continue;
                }
            }
            "s" if head.ends_with('s') => return lower,
            _ => {}
        }
        return head.to_string();
    }
    lower
}

/// `logg` -> `log`, `gzipp` -> `gzip`: one of a doubled final consonant
/// other than `l`, `s` or `z`, when three letters are left.
fn undouble(head: &str) -> String {
    let chars: Vec<char> = head.chars().collect();
    let n = chars.len();
    if n >= 4
        && chars[n - 1] == chars[n - 2]
        && !"aeioulsz".contains(chars[n - 1])
        && chars[n - 1].is_alphabetic()
    {
        return chars[..n - 1].iter().collect();
    }
    head.to_string()
}

/// One question term, as matched against passage lines and paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchTerm {
    /// Lowercase stem ([`light_stem`]), or the lowercased name.
    pub stem: String,
    /// A name typed as such (`parse_config`, `IsAdminUser`, `utf8`): matched
    /// as a substring of the lowercased line.
    pub name: bool,
}

/// `parse_config`, `IsAdminUser`, `utf8`; not `What` or `API`.
fn typed_as_name(raw: &str) -> bool {
    if raw.contains('_') || raw.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    let mut rest = raw.chars().skip(1);
    let upper_inside = rest.clone().any(char::is_uppercase);
    let lower_inside = rest.any(char::is_lowercase);
    upper_inside && lower_inside
}

/// The match terms of a question, or empty when `query` is a lookup
/// ([`crate::code_query::question_content_terms`] decides).
pub fn question_match_terms(query: &str) -> Vec<MatchTerm> {
    let Some(words) = crate::code_query::question_content_terms(query) else {
        return Vec::new();
    };
    let mut out: Vec<MatchTerm> = Vec::new();
    for word in words {
        let term = if typed_as_name(&word) {
            MatchTerm {
                stem: word.to_lowercase(),
                name: true,
            }
        } else {
            MatchTerm {
                stem: light_stem(&word),
                name: false,
            }
        };
        if term.stem.chars().count() >= 2 && !out.iter().any(|t| t.stem == term.stem) {
            out.push(term);
        }
    }
    out
}

/// The lowercase sub-words of a line: split on anything not a letter or a
/// digit, then at `camelCase`, `HTTPServer` and letter/digit boundaries.
/// The same cuts the `word_delimiter` filter of `code_stem` makes.
fn sub_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in text.split(|c: char| !c.is_alphanumeric()) {
        let chars: Vec<char> = token.chars().collect();
        if chars.is_empty() {
            continue;
        }
        let mut start = 0;
        for i in 1..chars.len() {
            let (prev, cur) = (chars[i - 1], chars[i]);
            let next_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            let cut = (prev.is_lowercase() && cur.is_uppercase())
                || (prev.is_uppercase() && cur.is_uppercase() && next_lower)
                || (prev.is_alphabetic() != cur.is_alphabetic());
            if cut {
                out.push(chars[start..i].iter().collect::<String>().to_lowercase());
                start = i;
            }
        }
        out.push(chars[start..].iter().collect::<String>().to_lowercase());
    }
    out
}

/// A line, read once for every term.
struct Line {
    lower: String,
    words: Vec<String>,
}

impl Line {
    fn new(text: &str) -> Self {
        Self {
            lower: text.to_lowercase(),
            words: sub_words(text),
        }
    }

    /// A name matches as a substring. A word matches a sub-word that it
    /// starts (`log` -> `login`, `sharing` -> `isSharingAllowed`), or ends
    /// from four letters (`name` -> `username`); a two-letter word (`db`)
    /// must be a whole sub-word. `tar` does not match `start`.
    fn has(&self, term: &MatchTerm) -> bool {
        if term.name {
            return self.lower.contains(&term.stem);
        }
        let n = term.stem.chars().count();
        self.words.iter().any(|w| {
            w == &term.stem
                || (n >= 3 && w.starts_with(&term.stem))
                || (n >= 4 && w.ends_with(&term.stem))
        })
    }
}

/// The best window of a passage.
struct Window {
    /// Distinct terms inside it.
    covered: usize,
    /// Index of its first line that holds a term.
    first: usize,
}

/// Most distinct terms in any [`WINDOW_LINES`] consecutive lines; the
/// earliest such window wins a tie.
fn best_window(lines: &[&str], terms: &[MatchTerm]) -> Window {
    let per_line: Vec<Vec<usize>> = lines
        .iter()
        .map(|line| {
            let line = Line::new(line);
            terms
                .iter()
                .enumerate()
                .filter(|(_, term)| line.has(term))
                .map(|(i, _)| i)
                .collect()
        })
        .collect();
    let mut best = Window {
        covered: 0,
        first: 0,
    };
    for start in 0..lines.len() {
        if per_line[start].is_empty() {
            continue;
        }
        let mut seen = vec![false; terms.len()];
        let mut covered = 0;
        for held in per_line.iter().skip(start).take(WINDOW_LINES) {
            for &term in held {
                if !seen[term] {
                    seen[term] = true;
                    covered += 1;
                }
            }
        }
        if covered > best.covered {
            best = Window {
                covered,
                first: start,
            };
        }
    }
    best
}

fn source_path(hit: &Value) -> &str {
    let src = hit.get("_source");
    src.and_then(|s| s.get("ax_path"))
        .or_else(|| src.and_then(|s| s.get("path")))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// `fields._passage[0]` when it is a slice of source text, not a symbol
/// list or a title.
fn passage_object(hit: &Value) -> Option<&serde_json::Map<String, Value>> {
    let first = hit.pointer("/fields/_passage/0")?.as_object()?;
    if matches!(
        first.get("field").and_then(Value::as_str),
        Some("defs" | "defs_expanded" | "title" | "name")
    ) {
        return None;
    }
    first.get("text").and_then(Value::as_str)?;
    Some(first)
}

/// The text a hit is scored on: its passage, else the symbol declaration,
/// heading or title the printer would show.
fn scored_text(hit: &Value) -> String {
    if let Some(text) = passage_object(hit)
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
    {
        return text.to_string();
    }
    let src = hit.get("_source");
    for key in ["code", "heading", "title"] {
        if let Some(text) = src
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return text.to_string();
        }
    }
    String::new()
}

/// File line of a passage's first line, when the record says where it sits.
/// The same reading as `xccode::passage::origin_of_slice` for a lexical
/// passage: a stored `start_line` plus the passage's line offset, or the
/// offset alone on a whole-file `body`.
fn passage_first_line(hit: &Value) -> Option<u64> {
    let passage = passage_object(hit)?;
    let ordinal = passage.get("ordinal").and_then(Value::as_u64)?;
    passage.get("start_offset")?;
    let start_line = hit
        .pointer("/_source/start_line")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0);
    match start_line {
        Some(start) => start.checked_add(ordinal),
        None => ordinal.checked_add(1),
    }
}

/// Cut a long passage down to the lines round its best window, and move
/// `ordinal` and the byte offsets with it so every reader still cites the
/// right file line.
fn trim_passage(hit: &mut Value, first_matched: usize) {
    let Some(passage) = hit
        .pointer_mut("/fields/_passage/0")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let Some(text) = passage.get("text").and_then(Value::as_str) else {
        return;
    };
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() <= TRIMMED_PASSAGE_LINES {
        return;
    }
    let from = first_matched.saturating_sub(TRIMMED_PASSAGE_LEAD);
    let to = (from + TRIMMED_PASSAGE_LINES).min(lines.len());
    let dropped_bytes: usize = lines[..from].iter().map(|l| l.len() + 1).sum();
    let kept = lines[from..to].join("\n");
    let kept_bytes = kept.len() as u64;
    let ordinal = passage.get("ordinal").and_then(Value::as_u64);
    let start = passage.get("start_offset").and_then(Value::as_u64);
    passage.insert("text".into(), json!(kept));
    if let Some(ordinal) = ordinal {
        passage.insert("ordinal".into(), json!(ordinal + from as u64));
    }
    if let Some(start) = start {
        let start = start + dropped_bytes as u64;
        passage.insert("start_offset".into(), json!(start));
        passage.insert("end_offset".into(), json!(start + kept_bytes));
    }
}

/// Extensions of mail, markup and office documents.
const PROSE_EXTENSIONS: &[&str] = &[
    "mbox", "mbx", "eml", "msg", "html", "htm", "xhtml", "pdf", "docx", "doc", "odt", "rtf",
    "epub", "pptx",
];

/// Whether a hit is prose (documentation, mail, a document) rather than code.
pub fn is_prose_path(path: &str) -> bool {
    if path_class(path) == PathClass::Doc {
        return true;
    }
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    name.rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && PROSE_EXTENSIONS.contains(&ext))
}

/// The engine's own order as a 0-1 strength: 1 for its first hit, falling
/// by `1/n` a place. Rank, not the raw score: the #2327 coverage tiers put
/// scores 1000 apart, so a ratio or a min-max of them only says which tier a
/// hit is in (measured on 60 questions, right lines in the top 3: rank 27,
/// min-max 26, ratio 24).
fn engine_strength(hits: &[Value]) -> Vec<f64> {
    let n = hits.len().max(1) as f64;
    (0..hits.len()).map(|i| 1.0 - i as f64 / n).collect()
}

/// Reorder the hits of a plain-words question on a code corpus.
///
/// Returns `false` and leaves `hits` untouched when `query` is a lookup (one
/// or two words, or an identifier): the engine order, where the exact `name`
/// term leads, is already right for those. It also returns `false` when more
/// than half of the fetched hits are prose ([`is_prose_path`]: docs, mail,
/// documents): a folder of pages or a mailbox with a few scripts in it is
/// ranked by the engine, as before this pass existed. Counting the hits
/// rather than reading the dataset works on an index any release built.
///
/// For a question, each hit scores the share of the question's terms its
/// best passage window holds, plus [`PATH_TERM_WEIGHT`] for each term in its
/// path, plus [`ENGINE_WEIGHT`] times its engine strength
/// ([`engine_strength`]); then times [`DEMOTED_CLASS_FACTOR`] (or
/// [`DEMOTED_DOC_FACTOR`] for documentation) on a demoted path class. On a
/// tie a demoted path goes second, then the engine order holds. A hit whose
/// passage lines overlap a better hit of the same file moves behind every
/// hit that does not, so one place in a file takes one slot. Long passages
/// are cut to the lines round the window, and `_score` becomes the new score
/// on a 0-150 scale ([`settle_scores`] then makes it fall in page order).
pub fn rerank_question_hits(hits: &mut Vec<Value>, query: &str) -> bool {
    let terms = question_match_terms(query);
    if terms.len() < 2 || hits.is_empty() {
        return false;
    }
    let prose = hits
        .iter()
        .filter(|h| is_prose_path(source_path(h)))
        .count();
    if prose * 2 > hits.len() {
        return false;
    }
    let engine = engine_strength(hits);
    let intent = QuestionIntent::of(query);
    struct Scored {
        score: f64,
        demoted: bool,
        engine_order: usize,
        first_matched: usize,
        lines: Option<(u64, u64)>,
    }
    let mut scored: Vec<Scored> = hits
        .iter()
        .enumerate()
        .map(|(engine_order, hit)| {
            let text = scored_text(hit);
            let lines: Vec<&str> = text.split('\n').collect();
            let window = best_window(&lines, &terms);
            let path = Line::new(source_path(hit));
            let in_path = terms.iter().filter(|t| path.has(t)).count();
            let coverage =
                (window.covered as f64 + PATH_TERM_WEIGHT * in_path as f64) / terms.len() as f64;
            let mut score = coverage + ENGINE_WEIGHT * engine[engine_order];
            let class = path_class(source_path(hit));
            let demoted = intent.demotes(class);
            if demoted {
                score *= if class == PathClass::Doc {
                    DEMOTED_DOC_FACTOR
                } else {
                    DEMOTED_CLASS_FACTOR
                };
            }
            let span = passage_first_line(hit).map(|first| {
                let from = window.first.saturating_sub(TRIMMED_PASSAGE_LEAD);
                let to = (from + TRIMMED_PASSAGE_LINES).min(lines.len());
                (first + from as u64, first + to.max(from + 1) as u64 - 1)
            });
            Scored {
                score,
                demoted,
                engine_order,
                first_matched: window.first,
                lines: span,
            }
        })
        .collect();
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.demoted.cmp(&b.demoted))
            .then(a.engine_order.cmp(&b.engine_order))
    });
    // One slot per place: a hit overlapping a better hit of the same file
    // goes behind the rest, in the order it had.
    let mut kept: Vec<Scored> = Vec::with_capacity(scored.len());
    let mut repeats: Vec<Scored> = Vec::new();
    for candidate in scored {
        let path = source_path(&hits[candidate.engine_order]);
        let repeat = candidate.lines.is_some_and(|(from, to)| {
            kept.iter().any(|k| {
                k.lines.is_some_and(|(kf, kt)| from <= kt && kf <= to)
                    && source_path(&hits[k.engine_order]) == path
            })
        });
        if repeat {
            repeats.push(candidate);
        } else {
            kept.push(candidate);
        }
    }
    kept.extend(repeats);
    let mut original: Vec<Option<Value>> = std::mem::take(hits).into_iter().map(Some).collect();
    for entry in kept {
        let Some(mut hit) = original[entry.engine_order].take() else {
            continue;
        };
        trim_passage(&mut hit, entry.first_matched);
        if let Some(obj) = hit.as_object_mut() {
            obj.insert(
                "_score".into(),
                json!((entry.score * 10_000.0).round() / 100.0),
            );
        }
        hits.push(hit);
    }
    true
}

/// Make the `_score`s of a reordered page fall in page order: a repeat moved
/// behind a hit it outscored takes that hit's score. Readers that sort by
/// `_score`, or read the first hit's score as the best, see the order the
/// page was given.
pub fn settle_scores(hits: &mut [Value]) {
    let mut ceiling = f64::INFINITY;
    for hit in hits.iter_mut() {
        let Some(score) = hit.get("_score").and_then(Value::as_f64) else {
            continue;
        };
        if score > ceiling {
            if let Some(obj) = hit.as_object_mut() {
                obj.insert("_score".into(), json!(ceiling));
            }
        } else {
            ceiling = score;
        }
    }
}

/// Set `hits.max_score` of a search response to its first hit's `_score`
/// after [`settle_scores`], so the two agree once the rerank replaced the
/// engine scores. A response without hits is left alone.
pub fn sync_max_score(resp: &mut Value) {
    let first = resp.pointer("/hits/hits/0/_score").and_then(Value::as_f64);
    if let (Some(first), Some(slot)) = (first, resp.pointer_mut("/hits/max_score")) {
        *slot = json!(first);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str, start_line: u64, text: &str, engine_score: f64) -> Value {
        json!({
            "_index": "ax-docs",
            "_id": format!("{path}:{start_line}"),
            "_score": engine_score,
            "_source": { "ax_path": path, "start_line": start_line },
            "fields": { "_passage": [{
                "field": "impl",
                "ordinal": 0,
                "start_offset": 0,
                "end_offset": text.len(),
                "text": text
            }]}
        })
    }

    fn paths(hits: &[Value]) -> Vec<&str> {
        hits.iter().map(source_path).collect()
    }

    #[test]
    fn paths_are_classified_by_directory_and_file_name_shape() {
        for (path, class) in [
            ("internal/api/user_handlers.go", PathClass::Source),
            (
                "apps/server/src/core/auth/auth.service.ts",
                PathClass::Source,
            ),
            ("internal/api/user_handlers_test.go", PathClass::Test),
            (
                "apps/server/src/core/auth/auth.service.spec.ts",
                PathClass::Test,
            ),
            ("apps/client/src/menu.test.tsx", PathClass::Test),
            ("internal/reader/testdata/large_rss.xml", PathClass::Test),
            ("bookmarks/tests/test_views.py", PathClass::Test),
            ("src/test/java/FooTest.java", PathClass::Test),
            ("src/main/java/UserServiceTests.java", PathClass::Test),
            ("e2e/login.ts", PathClass::Test),
            ("README.md", PathClass::Doc),
            ("miniflux.1", PathClass::Doc),
            ("docs/configuration.html", PathClass::Doc),
            ("LICENSE", PathClass::Doc),
            ("examples/basic/main.rs", PathClass::Example),
            ("benches/search.rs", PathClass::Example),
            ("node_modules/react/index.js", PathClass::Vendor),
            ("vendor/github.com/x/y.go", PathClass::Vendor),
            ("static/app.min.js", PathClass::Generated),
            ("Cargo.lock", PathClass::Generated),
            ("api/v1/service.pb.go", PathClass::Generated),
            ("web/dist/bundle.js", PathClass::Generated),
        ] {
            assert_eq!(path_class(path), class, "{path}");
        }
    }

    /// Words that only look like a test or doc marker stay source.
    #[test]
    fn near_miss_names_stay_source() {
        for path in [
            "src/latest/index.ts",
            "src/contest.rs",
            "src/attestation.go",
            "src/inspector.ts",
            "src/GIT.java",
            "src/manual_review.py",
            "build/tools/gen.rs",
        ] {
            assert_eq!(path_class(path), PathClass::Source, "{path}");
        }
    }

    #[test]
    fn the_question_itself_lifts_a_demotion() {
        let plain = QuestionIntent::of("Who is allowed to delete a page?");
        assert!(plain.demotes(PathClass::Test) && plain.demotes(PathClass::Doc));
        let tests = QuestionIntent::of("Which tests cover deleting a page?");
        assert!(!tests.demotes(PathClass::Test) && tests.demotes(PathClass::Doc));
        let docs = QuestionIntent::of("Where do the docs describe the session timeout?");
        assert!(!docs.demotes(PathClass::Doc) && docs.demotes(PathClass::Test));
        // Generated and vendored files stay demoted whatever is asked.
        assert!(tests.demotes(PathClass::Generated) && docs.demotes(PathClass::Vendor));
        // `latest` and `contest` are not the word `test`.
        assert!(QuestionIntent::of("What is the latest contest entry?").demotes(PathClass::Test));
    }

    #[test]
    fn a_lookup_is_left_in_engine_order() {
        let mut hits = vec![
            hit("src/a_test.rs", 1, "fn segment_updater() {}", 9.0),
            hit("src/a.rs", 1, "struct SegmentUpdater;", 8.0),
        ];
        let before = hits.clone();
        for lookup in ["SegmentUpdater", "block_wand", "copy link", "Tree::flush"] {
            assert!(!rerank_question_hits(&mut hits, lookup), "{lookup}");
            assert_eq!(hits, before, "{lookup}");
        }
    }

    #[test]
    fn source_holding_the_words_together_leads_a_test_that_scatters_them() {
        let scattered = format!(
            "it('copies', () => {{}});\n{}\nconst link = 1;\n{}\nexpect(button).toBeVisible();",
            "// filler\n".repeat(20),
            "// filler\n".repeat(20)
        );
        let together =
            "const handleCopyLink = () => {\n  clipboard.copy(pageUrl);\n};\n<Button onClick={handleCopyLink} />";
        let mut hits = vec![
            hit("src/menu.test.tsx", 1, &scattered, 1026.0),
            hit("src/page-header-menu.tsx", 200, together, 1010.0),
        ];
        assert!(rerank_question_hits(
            &mut hits,
            "Where is the copy link button in the page menu?"
        ));
        assert_eq!(
            paths(&hits),
            vec!["src/page-header-menu.tsx", "src/menu.test.tsx"]
        );
        let top = hits[0]["_score"].as_f64().unwrap();
        let next = hits[1]["_score"].as_f64().unwrap();
        assert!(top > next && top <= 150.0, "{top} {next}");
    }

    /// A penalty, not a filter: the test file stays on the page, and leads
    /// when the question is about tests.
    #[test]
    fn a_question_about_tests_keeps_the_test_first() {
        let body = "fn deletes_a_page_permanently() {\n    assert!(page.delete());\n}";
        let mut hits = vec![
            hit("tests/page_delete_test.rs", 1, body, 20.0),
            hit("src/page.rs", 1, body, 19.0),
        ];
        assert!(rerank_question_hits(
            &mut hits,
            "Which tests cover deleting a page permanently?"
        ));
        assert_eq!(
            paths(&hits),
            vec!["tests/page_delete_test.rs", "src/page.rs"]
        );
        assert!(rerank_question_hits(
            &mut hits,
            "Who is allowed to delete a page permanently?"
        ));
        assert_eq!(
            paths(&hits),
            vec!["src/page.rs", "tests/page_delete_test.rs"]
        );
        assert_eq!(hits.len(), 2);
    }

    /// A hit that holds none of the words scores 0 whatever its class, so
    /// the demotion still has to act on the tie.
    #[test]
    fn a_demoted_path_goes_second_on_a_tie() {
        let mut hits = vec![
            hit("tests/a.rs", 1, "fn unrelated() {}", 12.0),
            hit("src/a.rs", 1, "fn unrelated() {}", 9.0),
        ];
        assert!(rerank_question_hits(&mut hits, "render the transcript"));
        assert_eq!(paths(&hits), vec!["src/a.rs", "tests/a.rs"]);
    }

    #[test]
    fn the_same_lines_of_one_file_take_one_slot() {
        let body = "fn is_admin_user(r: &Request) -> bool {\n    r.admin\n}";
        let mut hits = vec![
            hit("src/context.rs", 40, body, 30.0),
            hit("src/context.rs", 40, body, 29.0),
            hit("src/other.rs", 7, "fn user() {}", 28.0),
        ];
        assert!(rerank_question_hits(
            &mut hits,
            "How does the server decide the user is admin?"
        ));
        assert_eq!(
            paths(&hits),
            vec!["src/context.rs", "src/other.rs", "src/context.rs"]
        );
    }

    #[test]
    fn a_long_passage_is_cut_to_the_window_and_still_cites_the_right_line() {
        let mut lines: Vec<String> = (0..120).map(|i| format!("let filler_{i} = {i};")).collect();
        lines[80] = "if invitation.expires_at < now {".into();
        lines[81] = "    return Err(\"Invitation has expired\");".into();
        let text = lines.join("\n");
        let mut hits = vec![hit("src/invitation.rs", 100, &text, 12.0)];
        assert!(rerank_question_hits(
            &mut hits,
            "What happens when an invitation link has expired?"
        ));
        let passage = &hits[0]["fields"]["_passage"][0];
        let kept = passage["text"].as_str().unwrap();
        assert_eq!(kept.lines().count(), TRIMMED_PASSAGE_LINES);
        assert!(kept
            .lines()
            .nth(TRIMMED_PASSAGE_LEAD)
            .unwrap()
            .contains("expires_at"));
        // Line 80 of the passage is file line 180; three lead lines above it.
        assert_eq!(passage["ordinal"], json!(77));
        let start = passage["start_offset"].as_u64().unwrap() as usize;
        let end = passage["end_offset"].as_u64().unwrap() as usize;
        assert_eq!(&text[start..end], kept);
    }

    #[test]
    fn a_short_passage_is_returned_whole() {
        let text = "fn login() {\n    check_password();\n}";
        let mut hits = vec![hit("src/auth.rs", 5, text, 3.0)];
        assert!(rerank_question_hits(
            &mut hits,
            "What happens when the password is wrong at login?"
        ));
        assert_eq!(hits[0]["fields"]["_passage"][0]["text"], json!(text));
        assert_eq!(hits[0]["fields"]["_passage"][0]["ordinal"], json!(0));
    }

    fn word(stem: &str) -> MatchTerm {
        MatchTerm {
            stem: stem.into(),
            name: false,
        }
    }

    #[test]
    fn a_word_matches_the_start_of_a_sub_word_not_its_middle() {
        let has = |line: &str, stem: &str| Line::new(line).has(&word(stem));
        assert!(has("if (isSharingAllowed(space))", "sharing"));
        assert!(has("tar -xzf archive.tar.gz", "tar"));
        assert!(has("func LoginHandler(w http.ResponseWriter)", "log"));
        assert!(has("user = log_in(request)", "log"));
        // From four letters a word may also end a sub-word.
        assert!(has("const username = form.get('username')", "name"));
        // `tar` inside `start` or `avatar` is not the word.
        assert!(!has("start the server", "tar"));
        assert!(!has("set the avatar", "tar"));
        // A two-letter word must be a whole sub-word.
        assert!(has("open the db handle", "db"));
        assert!(has("openDbHandle()", "db"));
        assert!(!has("stdbool and feedback", "db"));
    }

    #[test]
    fn a_typed_name_matches_as_a_substring() {
        let terms = question_match_terms("Where is parse_config called from IsAdminUser checks?");
        let parse = terms.iter().find(|t| t.stem == "parse_config").unwrap();
        assert!(parse.name);
        assert!(Line::new("let cfg = parse_config(&raw)?;").has(parse));
        let admin = terms.iter().find(|t| t.stem == "isadminuser").unwrap();
        assert!(admin.name);
        assert!(Line::new("if ctx.IsAdminUser() {").has(admin));
        // An acronym and a capitalized first word are words, not names.
        let terms = question_match_terms("What API checks the session token?");
        assert!(terms.iter().all(|t| !t.name), "{terms:?}");
    }

    #[test]
    fn light_stem_undoes_inflection_without_overcutting() {
        for (word, stem) in [
            ("logged", "log"),
            ("logging", "log"),
            ("logs", "log"),
            ("gzipped", "gzip"),
            ("committed", "commit"),
            ("added", "add"),
            ("called", "call"),
            ("passed", "pass"),
            ("string", "string"),
            ("files", "file"),
            ("archives", "archive"),
            ("boxes", "box"),
            ("matches", "match"),
            ("class", "class"),
            ("uses", "use"),
            ("shared", "shar"),
            ("invitation", "invit"),
        ] {
            assert_eq!(light_stem(word), stem, "{word}");
        }
    }

    /// A page of docs or mail with a few scripts in it keeps the engine
    /// order: the pass does not run.
    #[test]
    fn a_page_that_is_mostly_prose_is_left_to_the_engine() {
        let mut hits = vec![
            hit(
                "pages/common/tar.md",
                1,
                "# tar\n- Extract a gzipped archive",
                9.0,
            ),
            hit("pages/common/gzip.md", 1, "# gzip\n- Compress a file", 8.0),
            hit(
                "scripts/build.sh",
                1,
                "tar -czf pages.tar.gz pages # extract archive",
                7.0,
            ),
            hit(
                "lists/dev.mbox",
                120,
                "Subject: extract a gzipped tar archive",
                6.0,
            ),
        ];
        let before = hits.clone();
        assert!(!rerank_question_hits(
            &mut hits,
            "How do I extract a gzipped tar archive?"
        ));
        assert_eq!(hits, before);
        // Mostly code: the same question is reranked.
        let mut code = vec![
            hit("src/archive.rs", 1, "fn unpack() {}", 9.0),
            hit(
                "src/extract.rs",
                1,
                "fn extract_gzipped_tar(archive: &Path) {}",
                8.0,
            ),
            hit("README.md", 1, "extract a tar archive", 7.0),
        ];
        assert!(rerank_question_hits(
            &mut code,
            "How do I extract a gzipped tar archive?"
        ));
        assert_eq!(source_path(&code[0]), "src/extract.rs");
    }

    #[test]
    fn prose_paths_are_docs_mail_and_documents() {
        for path in [
            "README.md",
            "pages/common/tar.md",
            "peps/pep-0008.rst",
            "lists/dev.mbox",
            "inbox/2023/msg.eml",
            "site/index.html",
            "notes.txt",
        ] {
            assert!(is_prose_path(path), "{path}");
        }
        for path in [
            "scripts/build.sh",
            "src/main.rs",
            "app/page.tsx",
            "Makefile",
        ] {
            assert!(!is_prose_path(path), "{path}");
        }
    }

    /// The engine order is blended in, not replaced: two passages that hold
    /// the same words keep the engine's order, with different scores.
    #[test]
    fn the_engine_order_breaks_an_equal_window() {
        let body = "fn rotate_wal_segment() {\n    fsync(segment);\n}";
        let mut hits = vec![
            hit("src/wal.rs", 1, body, 30.0),
            hit("src/segment.rs", 1, body, 10.0),
        ];
        assert!(rerank_question_hits(
            &mut hits,
            "When does the WAL rotate its segment?"
        ));
        assert_eq!(paths(&hits), vec!["src/wal.rs", "src/segment.rs"]);
        let first = hits[0]["_score"].as_f64().unwrap();
        let second = hits[1]["_score"].as_f64().unwrap();
        assert!(first > second, "{first} {second}");
    }

    #[test]
    fn settled_scores_fall_in_page_order_and_max_score_follows() {
        let mut resp = json!({"hits": {"max_score": 1026.0, "hits": [
            {"_score": 80.0}, {"_score": 95.0}, {"_score": 40.0}, {"_id": "no-score"}, {"_score": 41.0}
        ]}});
        let hits = resp
            .pointer_mut("/hits/hits")
            .and_then(Value::as_array_mut)
            .unwrap();
        settle_scores(hits);
        sync_max_score(&mut resp);
        let scores: Vec<Option<f64>> = resp["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_score"].as_f64())
            .collect();
        assert_eq!(
            scores,
            vec![Some(80.0), Some(80.0), Some(40.0), None, Some(40.0)]
        );
        assert_eq!(resp["hits"]["max_score"], json!(80.0));
        let mut empty = json!({"hits": {"max_score": null, "hits": []}});
        sync_max_score(&mut empty);
        assert_eq!(empty["hits"]["max_score"], Value::Null);
    }
}
