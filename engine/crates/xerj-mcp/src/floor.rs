//! The rg floor: a compact `xerj_search` reply never misses what a literal
//! search of the same words would have put in front of the agent.
//!
//! Why (rc.106 rg gate, `scripts/bench/rg-gate/`): on held-out questions an
//! agent's first `rg` call still beat the ranked reply on some cells. The
//! ranker scores passages and sections, so a large file that holds every
//! query word spread over its length (a CHANGELOG, a JSONL dump) can lose
//! to shorter sections; a JSONL record came back as a bare `path` with no
//! line; an identifier the ranker did not weigh could leave the only file
//! that contains it off the page. `rg` gets all three right by
//! construction, so the reply now carries a literal leg:
//!
//! 1. **Terms.** The query's discriminative words: quoted strings and
//!    backticked spans verbatim, then every other word of three or more
//!    characters that is not a stopword (the same words an agent's
//!    `rg -i -e w1 -e w2 …` would use). One bare word is matched with
//!    ripgrep's smart case (case-sensitive when it holds an uppercase
//!    letter), several words case-insensitively; one token is matched as
//!    typed, like `rg -F TOKEN` (`64,487` is not the word `487`).
//! 2. **Disk.** One walk of the folder the index was built from (the
//!    autoindex catalog's `root`), with ripgrep's walker and regex engine
//!    through [`xerj_autoindex::tinygrep::search_until`] — so a file and a
//!    line it reports is one `rg -n -F` reports. It starts before the
//!    ranked search and runs beside it under a deadline ([`DEADLINE_MS`]);
//!    a folder too large for that is used as far as the walk got.
//! 3. **Rank.** Each file scores the rarity (`ln(1 + N/df)`) of the terms
//!    it holds *together* — within [`SPAN`] lines, or on one line of a
//!    record file (JSONL/CSV/TSV) — plus [`SCATTERED`] of the rarity of
//!    terms it holds only apart, times a small bonus for its number of
//!    matching lines (so a one-word query orders files like `rg -c`). A
//!    file holding the rare words beats one holding many common ones, and a
//!    word list or data dump that holds every word on unrelated lines no
//!    longer beats the function or record about all of them. `coverage` is
//!    the share of the query's rarity mass a file holds anywhere, `window`
//!    the share it holds together.
//! 4. **Fuse** ([`fuse`]). The ranked reply keeps its first [`KEEP`]
//!    files; then literal files that hold at least [`STRONG`] of the
//!    rarity mass and ranked reply files alternate, literal first, up to
//!    the page. The best literal file goes first when the ranked first file
//!    holds none of what it holds (coverage lower by more than
//!    [`PROMOTE`]), or when it holds the words together ([`WINDOW_FULL`])
//!    and the ranked first file holds them only apart (window share lower
//!    by more than [`WINDOW_PROMOTE`]). Files that fall off the page are
//!    listed in `more` as locators.
//! 5. **rg's page** ([`rg_page`], keyword-shaped queries). An agent's first
//!    `rg -i -e w1 -e w2 …` lists files by how many of the words they hold,
//!    then by how many lines match; the leg knows both counts for every
//!    file, so that order is computed exactly, not guessed. The page then
//!    holds rg's first [`RG_FIRST`] files, the first [`RG_REAL`] files in
//!    that order that are not word lists or dumps ([`LitFile::listing`]:
//!    one bare word per matching line, or the words held only far apart),
//!    and any file of rg's first page whose file name spells
//!    [`NAMED_TERMS`] query words (what an agent picks off a file list by
//!    name). They go below XERJ's own files, in XERJ's order where it
//!    ranked them; the slots come from the page entries the literal leg
//!    ranks lowest (no match at all first), never from the ranked head.
//!    When three or fewer files hold every word, all of them are rg's
//!    first files and on the page — the keyword analogue of the identifier
//!    page. Where rg would break a tie by path, a definition in source goes
//!    first, then other source, then tests and docs; a file tied with the
//!    last of rg's first files on both counts is on the page too.
//! 6. **Show the line** ([`annotate`]). Every file entry that has a
//!    literal match shows its best matching line (the one holding the
//!    rarest terms) as `N: text` if it was not already on screen, and a
//!    data file whose entry had no line (`"loc": "x.jsonl"`) now cites the
//!    record line, the way `rg -n` prints it.
//!
//! Two related floors live elsewhere: inside hybrid fusion BM25's first
//! three files keep a place near the top whatever RRF says
//! (`hybrid::lexical_floor`), and `xerj prefetch` answers with this leg
//! alone ([`reply`]) when the ranked search misses its time budget,
//! instead of printing nothing. That page is built by the same two rules
//! over what the leg alone knows: the identifier page with no ranked
//! files, and rg's page over the literal order with rg's first
//! [`RG_FIRST_LITERAL`] files.
//!
//! What this does not promise: every file of rg's own top 10 in XERJ's
//! top 10. The page stays 10 files, so rg's order takes only the slots of
//! step 5, and a natural-language question (rg cannot take a sentence,
//! [`keyword_shaped`]) keeps the ranked page with the literal slots of step
//! 4 alone. The measured promise is the rg gate's
//! (`scripts/bench/rg-gate/`).
//!
//! Nothing here can make a reply fail: no root on this machine, a down
//! catalog, a timeout or no terms leaves the reply exactly as it was.
//! `XERJ_RG_FLOOR=0` turns the leg off, `XERJ_RG_PAGE=0` only step 5 (for
//! A/B measurement).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::{FutureExt, Shared};
use serde_json::{json, Value};
use xerj_autoindex::tinygrep::{self, Flavor, Spec};

/// Time the disk walk may take, counted from the start of the tool call.
/// The ranked search beside it takes longer on any non-trivial corpus.
pub(crate) const DEADLINE_MS: u64 = 700;
/// Ranked files that keep their place at the head of the page.
pub(crate) const KEEP: usize = 3;
/// Literal files considered for the page.
pub(crate) const LITERAL_FILES: usize = 7;
/// Coverage a literal file needs to take a slot on the page.
pub(crate) const STRONG: f64 = 0.7;
/// How much more coverage the best literal file needs than the ranked
/// first file to be put first.
pub(crate) const PROMOTE: f64 = 0.5;
/// Window share (terms together) the best literal file needs to be put
/// first over a ranked first file that holds them apart ...
pub(crate) const WINDOW_FULL: f64 = 0.8;
/// ... by at least this much more window share.
pub(crate) const WINDOW_PROMOTE: f64 = 0.3;
/// Coverage a line needs to be added to an entry as its literal line.
pub(crate) const LINE_COVERAGE: f64 = 0.4;
/// Lines within which query terms count as occurring together.
pub(crate) const SPAN: usize = 30;
/// Weight of a term the file holds only outside its best window.
pub(crate) const SCATTERED: f64 = 0.35;
/// Extensions of record files (one record per line).
const RECORD_EXT: &[&str] = &[".jsonl", ".ndjson", ".csv", ".tsv"];
/// Locators a literal-only reply lists after its page.
const REPLY_MORE: usize = 10;
/// Most query terms matched on disk.
const MAX_TERMS: usize = 12;
/// rg's first files that are always on a keyword query's page ([`rg_page`]).
/// Three is the first screen of an `rg -l` list: on the rc.106 dev sets
/// (DEV, DEV-SYNTH, dev-l12; offline replay of floor-off replies, 179
/// keyword forms) 3 kept every truth the page held (164 in the top 10);
/// 4 kept 163, 6 kept 158 — they push truths at XERJ ranks 5-10 off.
pub(crate) const RG_FIRST: usize = 3;
/// rg's first files on the literal-only page ([`reply`], `xerj prefetch`
/// when the ranked search is late). There XERJ's own order is the literal
/// leg's — the same evidence rg ranks — so rg's order takes more of the
/// page. Replay over the 179 keyword forms of DEV, DEV-SYNTH and dev-l12:
/// 6 is the smallest count that leaves no form whose truth is in rg's top
/// 10 and not on the page (3, 4 and 5 leave one); 143 truths in the top 10
/// against rg's 130 and the bare literal order's 144, top1 66 against 41.
pub(crate) const RG_FIRST_LITERAL: usize = 6;
/// rg-order files that are not listings ([`LitFile::listing`]) that are
/// also on the page, so a word list or dump among rg's first files does
/// not use up the slots of the files it ranks above.
pub(crate) const RG_REAL: usize = 3;
/// rg's first page: a file of it whose name spells query words gets a slot.
pub(crate) const RG_PAGE: usize = 10;
/// Query words a file name must hold to count as named by the query.
pub(crate) const NAMED_TERMS: usize = 2;
/// A file holding the words apart: its best window holds less than this
/// share of what it holds anywhere (a dump that matched by volume).
pub(crate) const APART: f64 = 0.35;
/// Share of a file's matching lines that are one bare word for the file to
/// be a word list.
pub(crate) const WORD_LIST_SHARE: f64 = 0.9;
/// Share of a query's words that must be literal terms (three or more
/// characters, not a stopword) for it to be keyword-shaped. On the dev
/// sets every keyword form scored >= 0.64 and every natural-language form
/// without a question mark <= 0.51 (forms with one are not keyword-shaped
/// at all).
pub(crate) const KEYWORD_SHARE: f64 = 0.6;
/// Longest line shown, in characters (the compact reply's limit).
const MAX_LINE_CHARS: usize = 160;
/// Lines shown for a file the literal leg added.
const ADDED_LINES: usize = 3;

const STOP: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "when", "then", "than", "are",
    "was", "were", "has", "have", "had", "not", "but", "its", "can", "will", "would", "should",
    "could", "may", "might", "must", "all", "any", "each", "such", "been", "being", "which",
    "what", "who", "whom", "whose", "where", "while", "also", "only", "very", "more", "most",
    "some", "other", "same", "how", "does", "did", "doing", "why", "use", "used", "using", "get",
    "set", "one", "two", "there", "their", "they", "them", "these", "those", "you", "your", "our",
    "out", "about", "over", "under", "after", "before", "between", "just", "like", "into", "onto",
    "per", "via", "find", "show", "tell", "give", "need", "want", "know", "let", "make", "see",
    "say", "says", "said",
];

/// The literal side of a query.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Terms {
    pub terms: Vec<String>,
    pub ignore_case: bool,
}

fn identifier_like(t: &str) -> bool {
    let chars: Vec<char> = t.chars().collect();
    t.contains(['_', ':', '.', '/', '-'])
        || t.chars().any(|c| c.is_ascii_digit())
        || chars
            .windows(2)
            .any(|w| w[0].is_lowercase() && w[1].is_uppercase())
        || chars.iter().filter(|c| c.is_uppercase()).count() >= 2
}

/// One unquoted token holding a character the word split of
/// [`literal_terms`] breaks on (`64,487`, `a=b`, `f(x)`): `rg -F TOKEN`
/// searches it as typed, and so does the leg. Split, `64,487` was the word
/// `487`, held by 54 files of the dev corpus, while `rg -F` finds the one
/// file with the number (dev-l12 l12-f11). Trailing sentence punctuation
/// is dropped; a token the split keeps whole, and one with a `*` (a glob
/// habit: `wal_*` means the prefix), is left to the split.
fn verbatim_token(query: &str) -> Option<String> {
    let q = query.trim();
    if q.is_empty()
        || q.contains(char::is_whitespace)
        || q.starts_with(['"', '`'])
        || q.contains('*')
    {
        return None;
    }
    let t = q.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    let breaks = t
        .chars()
        .any(|c| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '#' | ':' | '/' | '-')));
    let word = t.chars().count() >= 3 && t.chars().any(char::is_alphanumeric);
    (breaks && word && !STOP.contains(&t.to_lowercase().as_str())).then(|| t.to_string())
}

/// The terms a literal search of `query` uses (see the module doc).
pub(crate) fn literal_terms(query: &str) -> Terms {
    if let Some(t) = verbatim_token(query) {
        let ignore_case = !t.chars().any(char::is_uppercase);
        return Terms {
            terms: vec![t],
            ignore_case,
        };
    }
    let mut terms: Vec<String> = Vec::new();
    let push = |terms: &mut Vec<String>, t: &str| {
        let t = t.trim();
        if t.chars().count() >= 3 && !terms.iter().any(|s| s.to_lowercase() == t.to_lowercase()) {
            terms.push(t.to_string());
        }
    };
    let mut rest = String::with_capacity(query.len());
    // Quoted strings and backticked spans are one term each.
    let mut chars = query.char_indices().peekable();
    let mut last = 0;
    while let Some((i, c)) = chars.next() {
        if c == '"' || c == '`' {
            if let Some(end) = query[i + 1..].find(c) {
                let inner = &query[i + 1..i + 1 + end];
                if !inner.trim().is_empty() && inner.len() <= 120 {
                    rest.push_str(&query[last..i]);
                    rest.push(' ');
                    push(&mut terms, inner);
                    last = i + 2 + end;
                    while chars.peek().is_some_and(|(j, _)| *j < last) {
                        chars.next();
                    }
                }
            }
        }
    }
    rest.push_str(&query[last.min(query.len())..]);
    for raw in rest
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '#' | ':' | '/' | '-')))
    {
        let t = raw.trim_matches(|c: char| matches!(c, '.' | ':' | '/' | '-' | '#'));
        if t.is_empty() || STOP.contains(&t.to_lowercase().as_str()) {
            continue;
        }
        if !t.chars().any(char::is_alphanumeric) {
            continue;
        }
        push(&mut terms, t);
    }
    if terms.len() > MAX_TERMS {
        // Keep identifier-shaped and longer words: they discriminate.
        let mut ranked: Vec<(usize, &String)> = terms.iter().enumerate().collect();
        ranked.sort_by_key(|(i, t)| {
            (
                !identifier_like(t),
                std::cmp::Reverse(t.chars().count()),
                *i,
            )
        });
        let mut keep: Vec<usize> = ranked.into_iter().take(MAX_TERMS).map(|(i, _)| i).collect();
        keep.sort_unstable();
        terms = keep.into_iter().map(|i| terms[i].clone()).collect();
    }
    let ignore_case = !(terms.len() == 1 && terms[0].chars().any(char::is_uppercase));
    Terms { terms, ignore_case }
}

/// Is `query` a list of words an agent would hand to `rg` — not a question
/// or a sentence? No `?` anywhere (a prompt that asks and then instructs,
/// "…the cache? Give the threshold…", is still a question), and at least
/// [`KEYWORD_SHARE`] of its words are literal terms (three or more
/// characters, not a stopword): prose carries articles, prepositions and
/// question words, a keyword list does not. rg's file order ([`rg_page`])
/// only applies to these: for a sentence it is an order of the biggest
/// files.
pub(crate) fn keyword_shaped(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() || q.contains('?') {
        return false;
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    let terms = words
        .iter()
        .filter(|w| {
            let t = w.trim_matches(|c: char| {
                matches!(
                    c,
                    '.' | ','
                        | ';'
                        | ':'
                        | '?'
                        | '!'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '"'
                        | '\''
                        | '`'
                )
            });
            t.chars().count() >= 3 && !STOP.contains(&t.to_lowercase().as_str())
        })
        .count();
    terms as f64 >= KEYWORD_SHARE * words.len() as f64
}

/// One file the literal walk matched.
#[derive(Debug, Clone, Default)]
pub(crate) struct LitFile {
    pub path: String,
    pub score: f64,
    /// Share of the query's rarity mass anywhere in the file.
    pub coverage: f64,
    /// Share of it within one window ([`SPAN`] lines; one line of a record
    /// file).
    pub window: f64,
    /// `(line, coverage, text)` of the best lines, best first.
    pub best: Vec<(usize, f64, String)>,
    /// Matching lines (records, for a record file): `rg -c`'s count.
    pub count: usize,
    /// A matching line is a definition (`fn`, `struct`, `class`, ...).
    pub def: bool,
    /// Distinct query terms the file holds: the first key of rg's file
    /// order for a word list (`rg -c -i -e w` per word, most words first).
    pub terms_held: usize,
    /// Lines holding each term, summed over the terms: rg's second key.
    pub term_lines: usize,
    /// At least [`WORD_LIST_SHARE`] of its matching lines are one bare
    /// word, and it holds two or more terms: a word list.
    pub word_list: bool,
}

impl LitFile {
    /// rg's sort key for this file (higher first).
    fn rg_key(&self) -> (usize, usize) {
        (self.terms_held, self.term_lines)
    }

    /// A listing, not a file about the query: a word list, or a file that
    /// holds two or more of the words only far apart (its best window holds
    /// under [`APART`] of what it holds anywhere — a dump that matched by
    /// sheer volume). rg ranks these first for most word lists; they still
    /// get rg's first slots, but do not use up the slots of real files
    /// ([`RG_REAL`]).
    pub(crate) fn listing(&self) -> bool {
        self.word_list || (self.terms_held >= 2 && self.window + 1e-9 < APART * self.coverage)
    }
}

/// What the literal leg found for one query.
#[derive(Debug, Clone, Default)]
pub(crate) struct Literal {
    /// Files by literal score, best first.
    pub files: Vec<LitFile>,
    pub truncated: bool,
    pub terms: Vec<String>,
    /// The query is one token or one quoted span: an identifier, a config
    /// key, a record id (see [`fuse`]'s identifier page).
    pub single: bool,
    /// The query is a keyword list ([`keyword_shaped`]): rg's file order
    /// takes its slots on the page ([`rg_page`]).
    pub keyword: bool,
}

impl Literal {
    fn get(&self, path: &str) -> Option<&LitFile> {
        self.files.iter().find(|f| f.path == path)
    }
}

/// Is `path` a record file: one record per line (JSON Lines, CSV, TSV)?
/// Its unit of evidence is the line, not a window of lines.
pub(crate) fn is_record_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    RECORD_EXT.iter().any(|e| lower.ends_with(e))
}

/// Best rarity mass of the terms that occur together within `span` lines
/// of each other (`span` 0: on one line). `lines` is `(line, has[term])`
/// in line order.
fn window_mass(lines: &[(usize, Vec<bool>)], idf: &[f64], span: usize) -> f64 {
    let mut count = vec![0usize; idf.len()];
    let mut mass = 0.0f64;
    let mut best = 0.0f64;
    let mut lo = 0;
    for (num, has) in lines {
        for (i, h) in has.iter().enumerate() {
            if *h {
                if count[i] == 0 {
                    mass += idf[i];
                }
                count[i] += 1;
            }
        }
        while lines[lo].0 + span < *num {
            for (i, h) in lines[lo].1.iter().enumerate() {
                if *h {
                    count[i] -= 1;
                    if count[i] == 0 {
                        mass -= idf[i];
                    }
                }
            }
            lo += 1;
        }
        if mass > best {
            best = mass;
        }
    }
    best
}

/// Score a walk's matches. `n` is the number of files the walk opened.
///
/// A file's evidence is the rarity mass of the terms that occur *together*
/// — within [`SPAN`] lines, or on one line of a record file — plus
/// [`SCATTERED`] of the mass of terms it holds only elsewhere, times a
/// small bonus for the number of matching lines (rg -c's count, so a
/// one-term query orders files the way `rg -c` does). A word list or a
/// data dump that holds every query word on unrelated lines no longer
/// outranks the function or record that holds them all.
pub(crate) fn rank(
    hits: Vec<(String, Vec<(usize, String)>)>,
    t: &Terms,
    n: usize,
    truncated: bool,
) -> Literal {
    let needles: Vec<String> = t
        .terms
        .iter()
        .map(|s| {
            if t.ignore_case {
                s.to_lowercase()
            } else {
                s.clone()
            }
        })
        .collect();
    // Per file: lines matching each term; per line: which terms.
    let mut per_file: Vec<(String, Vec<usize>, Vec<(usize, Vec<bool>, String)>)> = Vec::new();
    let mut df = vec![0usize; needles.len()];
    for (path, mut lines) in hits {
        lines.sort_by_key(|(n, _)| *n);
        let mut counts = vec![0usize; needles.len()];
        let mut marked = Vec::with_capacity(lines.len());
        for (num, text) in lines {
            let hay = if t.ignore_case {
                text.to_lowercase()
            } else {
                text.clone()
            };
            let has: Vec<bool> = needles.iter().map(|n| hay.contains(n.as_str())).collect();
            if !has.iter().any(|h| *h) {
                continue;
            }
            for (i, h) in has.iter().enumerate() {
                if *h {
                    counts[i] += 1;
                }
            }
            marked.push((num, has, text));
        }
        for (i, c) in counts.iter().enumerate() {
            if *c > 0 {
                df[i] += 1;
            }
        }
        per_file.push((path, counts, marked));
    }
    let n = n.max(per_file.len()).max(1) as f64;
    let idf: Vec<f64> = df
        .iter()
        .map(|&d| {
            if d == 0 {
                0.0
            } else {
                (1.0 + n / d as f64).ln()
            }
        })
        .collect();
    let mass: f64 = idf.iter().sum::<f64>().max(f64::MIN_POSITIVE);
    let mut files: Vec<LitFile> = per_file
        .into_iter()
        .filter(|(_, _, marked)| !marked.is_empty())
        .map(|(path, counts, marked)| {
            let fmass: f64 = counts
                .iter()
                .zip(&idf)
                .filter(|(c, _)| **c > 0)
                .map(|(_, w)| w)
                .sum();
            let span = if is_record_file(&path) { 0 } else { SPAN };
            let shape: Vec<(usize, Vec<bool>)> =
                marked.iter().map(|(n, h, _)| (*n, h.clone())).collect();
            let wmass = window_mass(&shape, &idf, span).min(fmass);
            let score =
                (wmass + SCATTERED * (fmass - wmass)) * (1.0 + 0.15 * (marked.len() as f64).ln());
            let count = marked.len();
            let terms_held = counts.iter().filter(|c| **c > 0).count();
            let term_lines = counts.iter().sum();
            let bare = marked
                .iter()
                .filter(|(_, _, text)| {
                    let t = text.trim();
                    !t.is_empty() && t.chars().count() <= 40 && !t.contains(char::is_whitespace)
                })
                .count();
            let word_list =
                terms_held >= 2 && count >= 3 && bare as f64 >= WORD_LIST_SHARE * count as f64;
            let mut lines: Vec<(usize, f64, bool, String)> = marked
                .into_iter()
                .map(|(num, has, text)| {
                    let c: f64 = has
                        .iter()
                        .zip(&idf)
                        .filter(|(h, _)| **h)
                        .map(|(_, w)| w)
                        .sum();
                    let def = tinygrep::is_definition_line(&text);
                    (num, c / mass, def, text)
                })
                .collect();
            lines.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(b.2.cmp(&a.2))
                    .then(a.0.cmp(&b.0))
            });
            let def = lines.iter().any(|l| l.2);
            lines.truncate(ADDED_LINES);
            LitFile {
                count,
                def,
                terms_held,
                term_lines,
                word_list,
                path,
                score,
                coverage: fmass / mass,
                window: wmass / mass,
                best: lines.into_iter().map(|(n, c, _, t)| (n, c, t)).collect(),
            }
        })
        .collect();
    files.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.path.cmp(&b.path))
    });
    Literal {
        files,
        truncated,
        terms: t.terms.clone(),
        single: false,
        keyword: false,
    }
}

/// Is `query` one token (or one quoted/backticked span) — the form an agent
/// types for an identifier, a config key or a record id?
pub(crate) fn single_token(query: &str) -> bool {
    let q = query.trim();
    let unq = q
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .or_else(|| q.strip_prefix('`').and_then(|r| r.strip_suffix('`')));
    match unq {
        Some(inner) => !inner.trim().is_empty() && !inner.contains(['"', '`']),
        None => !q.is_empty() && !q.contains(char::is_whitespace),
    }
}

/// Where a file holding an identifier sorts on the identifier page: a
/// definition, then other source, then tests and docs, then record files
/// (by matching records).
fn identifier_class(f: &LitFile) -> u8 {
    let p = f.path.to_ascii_lowercase();
    if is_record_file(&p) {
        return 3;
    }
    let testish = p.contains("/tests/")
        || p.contains("/test/")
        || p.starts_with("tests/")
        || p.starts_with("test/")
        || p.contains("_test.")
        || p.contains("/test_")
        || p.contains(".test.")
        || p.contains("/benches/");
    let docish = p.ends_with(".md")
        || p.ends_with(".txt")
        || p.ends_with(".rst")
        || p.ends_with(".html")
        || p.contains("/docs/")
        || p.starts_with("docs/");
    if f.def && !testish && !docish {
        0
    } else if !testish && !docish {
        1
    } else {
        2
    }
}

/// Literal files of an identifier query in page order ([`identifier_class`],
/// then matching lines, then path).
fn identifier_order(files: &[LitFile]) -> Vec<&LitFile> {
    let mut v: Vec<&LitFile> = files.iter().collect();
    v.sort_by(|a, b| {
        identifier_class(a)
            .cmp(&identifier_class(b))
            .then(b.count.cmp(&a.count))
            .then(a.path.cmp(&b.path))
    });
    v
}

/// Walk `roots` for `t` until `deadline`. Paths come back relative to the
/// root they were found under, the way autoindex stores `ax_path`.
pub(crate) fn scan(roots: &[String], t: &Terms, deadline: Instant) -> Option<Literal> {
    if t.terms.is_empty() {
        return None;
    }
    let mut hits = Vec::new();
    let mut n = 0;
    let mut truncated = false;
    let mut walk_span = crate::trace::span("literal-walk");
    for root in roots {
        let spec = Spec {
            patterns: t.terms.clone(),
            paths: vec![root.clone()],
            fixed: true,
            ignore_case: t.ignore_case,
            ..Spec::default()
        };
        let walk = tinygrep::search_until(Flavor::Rg, &spec, Some(deadline)).ok()?;
        n += walk.files_scanned;
        truncated |= walk.truncated;
        let base = format!("{}/", root.trim_end_matches('/'));
        for h in walk.hits {
            if h.binary {
                continue;
            }
            let rel = h.path.strip_prefix(&base).unwrap_or(&h.path).to_string();
            hits.push((rel, h.lines));
        }
    }
    walk_span.note(format!(
        "files={n} matched={} terms={} truncated={truncated}",
        hits.len(),
        t.terms.len()
    ));
    walk_span.end();
    let _t = crate::trace::span("literal-rank");
    Some(rank(hits, t, n, truncated))
}

/// Is the leg on? `XERJ_RG_FLOOR=0|off|false` turns it off.
pub(crate) fn enabled() -> bool {
    !matches!(
        std::env::var("XERJ_RG_FLOOR")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "off" | "false" | "no")
    )
}

/// Is rg's page ([`rg_page`]) on? `XERJ_RG_PAGE=0|off|false|no` turns it
/// off and leaves the rest of the leg as it was (for A/B measurement).
pub(crate) fn rg_page_enabled() -> bool {
    !matches!(
        std::env::var("XERJ_RG_PAGE").ok().as_deref().map(str::trim),
        Some("0" | "off" | "false" | "no")
    )
}

/// A cloneable handle to a single in-flight literal disk walk so outer
/// callers (`xerj prefetch` fallback) and inner tool execution (`xerj_search`
/// compact floor) share ONE walk instead of walking the corpus twice.
pub(crate) type SharedHandle = Shared<Pin<Box<dyn Future<Output = Option<Arc<Literal>>> + Send>>>;

tokio::task_local! {
    static SHARED_LITERAL: (String, String, SharedHandle);
}

/// Start one literal walk wrapped in a cloneable [`SharedHandle`].
pub(crate) fn spawn_shared(
    url: String,
    api_key: Option<String>,
    prefix: String,
    query: String,
) -> SharedHandle {
    let handle = spawn(url, api_key, prefix, query);
    let fut: Pin<Box<dyn Future<Output = Option<Arc<Literal>>> + Send>> =
        Box::pin(async move { handle.await.ok().flatten().map(Arc::new) });
    fut.shared()
}

/// Expose an already-started literal walk to nested `xerj_search` calls on the
/// same task.
pub(crate) async fn scope_shared<F: Future>(
    prefix: String,
    query: String,
    handle: Option<SharedHandle>,
    f: F,
) -> F::Output {
    match handle {
        Some(h) => SHARED_LITERAL.scope((prefix, query, h), f).await,
        None => f.await,
    }
}

/// Reuse the task-scoped literal walk when it was already started for the same
/// `(prefix, query)`.
pub(crate) fn shared_for(prefix: &str, query: &str) -> Option<SharedHandle> {
    SHARED_LITERAL
        .try_with(|(p, q, h)| (p == prefix && q == query).then(|| h.clone()))
        .ok()
        .flatten()
}

/// Start the literal leg for a plain-string search of `prefix`; the handle
/// resolves to `None` whenever the leg cannot run.
pub(crate) fn spawn(
    url: String,
    api_key: Option<String>,
    prefix: String,
    query: String,
) -> tokio::task::JoinHandle<Option<Literal>> {
    let deadline = Instant::now() + Duration::from_millis(DEADLINE_MS);
    tokio::task::spawn_blocking(move || {
        let t = literal_terms(&query);
        if t.terms.is_empty() {
            return None;
        }
        let mut roots_span = crate::trace::span("literal-roots");
        let mut dirs: Vec<String> = match cached_roots(&url, &prefix) {
            Some(d) => {
                roots_span.note("cache");
                d
            }
            None => {
                roots_span.note("catalog");
                let roots = xerj_autoindex::staleness::fetch_folder_roots(
                    &url,
                    api_key.as_deref(),
                    &prefix,
                )?;
                let d: Vec<String> = roots
                    .into_values()
                    .map(|r| r.trim().to_string())
                    .filter(|r| std::path::Path::new(r).is_dir())
                    .collect();
                store_roots(&url, &prefix, &d);
                d
            }
        };
        dirs.sort();
        dirs.dedup();
        // A root inside another root is walked once, by its parent.
        let all = dirs.clone();
        dirs.retain(|d| {
            !all.iter()
                .any(|o| o != d && d.starts_with(&format!("{}/", o.trim_end_matches('/'))))
        });
        roots_span.end();
        if dirs.is_empty() {
            return None;
        }
        let mut lit = scan(&dirs, &t, deadline)?;
        lit.single = single_token(&query);
        lit.keyword = !lit.single && keyword_shaped(&query) && rg_page_enabled();
        Some(lit)
    })
}

/// Stage-0 zero-wait progressive fallback: scan the caller's working directory
/// directly when a prefix has no indexed/cataloged hits yet, guarding against
/// walking `/` or `$HOME`.
pub(crate) fn scan_cwd_stage0(query: &str) -> Option<Literal> {
    let t = literal_terms(query);
    if t.terms.is_empty() {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if !cwd.is_dir() || cwd.parent().is_none() || home.as_deref() == Some(cwd.as_path()) {
        return None;
    }
    let dir = cwd.to_str()?.to_string();
    let deadline = Instant::now() + Duration::from_millis(DEADLINE_MS);
    let mut lit = scan(&[dir], &t, deadline)?;
    lit.single = single_token(query);
    lit.keyword = !lit.single && keyword_shaped(query) && rg_page_enabled();
    Some(lit)
}

/// How long a cached folder-root list is trusted (seconds).
const ROOTS_TTL_S: u64 = 600;

/// `<cache>/xerj/rg-floor/<hash of url and prefix>.json`.
fn roots_cache_path(url: &str, prefix: &str) -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| std::path::PathBuf::from(h).join(".cache"))
        })?;
    // FNV-1a: a stable file name, no dependency.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url
        .trim_end_matches('/')
        .bytes()
        .chain([0u8])
        .chain(prefix.bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Some(
        base.join("xerj")
            .join("rg-floor")
            .join(format!("{h:016x}.json")),
    )
}

/// The folder roots of `prefix` read from the catalog in the last
/// [`ROOTS_TTL_S`] seconds, when every one still exists. A prefetch on a
/// loaded node then starts its walk at once instead of waiting on a catalog
/// search that can take longer than the prefetch's whole time budget.
fn cached_roots(url: &str, prefix: &str) -> Option<Vec<String>> {
    let path = roots_cache_path(url, prefix)?;
    let age = std::fs::metadata(&path)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()?;
    if age.as_secs() > ROOTS_TTL_S {
        return None;
    }
    let dirs: Vec<String> = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    (!dirs.is_empty() && dirs.iter().all(|d| std::path::Path::new(d).is_dir())).then_some(dirs)
}

/// Remember `dirs` for [`cached_roots`]; failures are ignored (the cache is
/// an optimisation).
fn store_roots(url: &str, prefix: &str, dirs: &[String]) {
    if dirs.is_empty() {
        return;
    }
    let Some(path) = roots_cache_path(url, prefix) else {
        return;
    };
    if let Some(dir) = path.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, json!(dirs).to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// `(path, line)` of a compact entry's `loc`.
fn loc_parts(entry: &Value) -> Option<(String, Option<usize>)> {
    let loc = entry.get("loc")?.as_str()?;
    match loc.rsplit_once(':') {
        Some((p, n)) if !p.is_empty() && n.parse::<usize>().is_ok() => {
            Some((p.to_string(), n.parse().ok()))
        }
        _ => Some((loc.to_string(), None)),
    }
}

/// Cut a line to [`MAX_LINE_CHARS`] around the first term it contains.
fn clip_around(line: &str, terms: &[String]) -> String {
    let line = line.trim();
    let n = line.chars().count();
    if n <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let lower = line.to_lowercase();
    let at = terms
        .iter()
        .filter_map(|t| lower.find(&t.to_lowercase()))
        .min()
        .unwrap_or(0);
    // Byte offset -> char offset (lowercasing can change lengths; clamp).
    let at_char = line
        .char_indices()
        .take_while(|(b, _)| *b < at.min(line.len()))
        .count();
    let start = at_char
        .saturating_sub(40)
        .min(n.saturating_sub(MAX_LINE_CHARS));
    let mut out: String = line.chars().skip(start).take(MAX_LINE_CHARS).collect();
    if start > 0 {
        out.insert(0, '…');
    }
    if start + MAX_LINE_CHARS < n {
        out.push('…');
    }
    out
}

fn literal_entry(f: &LitFile, terms: &[String]) -> Value {
    let mut best: Vec<&(usize, f64, String)> = f.best.iter().take(ADDED_LINES).collect();
    let loc = match best.first() {
        Some((line, _, _)) => format!("{}:{line}", f.path),
        None => f.path.clone(),
    };
    best.sort_by_key(|(n, _, _)| *n);
    let lines: Vec<String> = best
        .iter()
        .map(|(n, _, t)| format!("{n}: {}", clip_around(t, terms)))
        .collect();
    let mut e = json!({"loc": loc});
    if !lines.is_empty() {
        e["lines"] = json!(lines.join("\n"));
    }
    e
}

/// A compact reply made of the literal leg alone (`"search": "literal"`):
/// what `xerj prefetch` prints when the ranked search missed its budget.
/// Its page comes from the same two rules as a ranked reply's, applied to
/// what the leg alone knows: an identifier gets [`identifier_page`] over no
/// ranked files (every file holding it when ten or fewer do, definition
/// first; otherwise `rg -c` order), a keyword list gets [`rg_page`] over the
/// literal order with rg's first [`RG_FIRST_LITERAL`] files, and a sentence
/// keeps the literal order.
pub(crate) fn reply(lit: &Literal, page: usize) -> Value {
    let entries: Vec<Value> = if lit.single {
        let (mut out, _) = identifier_page(Vec::new(), lit, page);
        // Past the page, `rg -c` order: the next files rg would list.
        let mut by_count: Vec<&LitFile> = lit.files.iter().collect();
        by_count.sort_by(|a, b| b.count.cmp(&a.count).then(a.path.cmp(&b.path)));
        for f in by_count {
            if out.len() >= page + REPLY_MORE {
                break;
            }
            if !out
                .iter()
                .any(|e| loc_parts(e).is_some_and(|(p, _)| p == f.path))
            {
                out.push(literal_entry(f, &lit.terms));
            }
        }
        out
    } else {
        let order: Vec<Value> = lit
            .files
            .iter()
            .take(page + REPLY_MORE)
            .map(|f| literal_entry(f, &lit.terms))
            .collect();
        rg_page(order, lit, page, RG_FIRST_LITERAL).0
    };
    let hits: Vec<Value> = entries.iter().take(page).cloned().collect();
    // The next files as bare locators: cheap, and rg would have listed them.
    let more: Vec<Value> = entries
        .iter()
        .skip(page)
        .take(REPLY_MORE)
        .filter_map(|e| e.get("loc").cloned())
        .collect();
    let mut v = json!({"search": "literal", "hits": hits});
    if !more.is_empty() {
        v["more"] = json!(more);
    }
    v
}

/// Merge the literal files into a compact reply's `hits` (see the module
/// doc, step 4). Returns how many literal files were added.
pub(crate) fn fuse(value: &mut Value, lit: &Literal, page: usize) -> usize {
    if lit.files.is_empty() || page == 0 {
        return 0;
    }
    let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut ranked: Vec<Value> = std::mem::take(hits);
    let path_of = |e: &Value| loc_parts(e).map(|(p, _)| p);
    if lit.single && !lit.truncated {
        let (out, added) = identifier_page(ranked, lit, page);
        finish(value, out, page);
        return added;
    }
    let mut added = 0;
    let cov = |p: &Option<String>| {
        p.as_deref()
            .and_then(|p| lit.get(p))
            .map_or(0.0, |f| f.coverage)
    };
    // Promote: the ranked first file holds little of what the best literal
    // file holds.
    if !lit.truncated {
        let top = &lit.files[0];
        let first_cov = ranked.first().map(|e| cov(&path_of(e))).unwrap_or(0.0);
        let first_window = ranked
            .first()
            .and_then(|e| path_of(e))
            .and_then(|p| lit.get(&p))
            .map_or(0.0, |f| f.window);
        // The ranked first file lacks the query's words (coverage), or holds
        // them only apart while the literal file holds them together in one
        // window or record (a JSONL dump that mentions every word in
        // unrelated records vs the record that is about all of them).
        let together =
            top.window + 1e-9 >= WINDOW_FULL && top.window > first_window + WINDOW_PROMOTE;
        if top.coverage > first_cov + PROMOTE || together {
            let at = ranked
                .iter()
                .position(|e| path_of(e).as_deref() == Some(top.path.as_str()));
            let entry = match at {
                Some(i) => ranked.remove(i),
                None => {
                    added += 1;
                    literal_entry(top, &lit.terms)
                }
            };
            ranked.insert(0, entry);
        }
    }
    let mut out: Vec<Value> = Vec::new();
    let on_page = |out: &mut Vec<Value>, e: Value| {
        let p = path_of(&e);
        if p.is_some() && out.iter().any(|o| path_of(o) == p) {
            return;
        }
        out.push(e);
    };
    let mut rest = ranked.into_iter();
    for e in rest.by_ref().take(KEEP) {
        on_page(&mut out, e);
    }
    let mut later: std::collections::VecDeque<Value> = rest.collect();
    let mut lq: std::collections::VecDeque<&LitFile> = lit
        .files
        .iter()
        .take(LITERAL_FILES)
        .filter(|f| f.coverage + 1e-9 >= STRONG)
        .filter(|f| {
            !out.iter()
                .any(|o| path_of(o).as_deref() == Some(f.path.as_str()))
        })
        .collect();
    while !lq.is_empty() || !later.is_empty() {
        if let Some(f) = lq.pop_front() {
            let present = later
                .iter()
                .position(|e| path_of(e).as_deref() == Some(f.path.as_str()));
            let entry = match present {
                Some(i) => later.remove(i).unwrap_or(Value::Null),
                None => {
                    added += 1;
                    literal_entry(f, &lit.terms)
                }
            };
            if !entry.is_null() {
                on_page(&mut out, entry);
            }
        }
        if let Some(e) = later.pop_front() {
            on_page(&mut out, e);
        }
    }
    let (out, n) = rg_page(out, lit, page, RG_FIRST);
    finish(value, out, page);
    added + n
}

/// rg's file order for a keyword list: most distinct terms held, then most
/// matching lines summed over the terms (`rg -c -i -e w` per word, merged
/// the way an agent reads them). Where rg would fall back to the path,
/// XERJ breaks the tie: a definition in source, other source, tests and
/// docs, record files ([`identifier_class`]), then the literal score.
fn rg_order(files: &[LitFile]) -> Vec<&LitFile> {
    let mut v: Vec<&LitFile> = files.iter().collect();
    v.sort_by(|a, b| {
        b.rg_key()
            .cmp(&a.rg_key())
            .then(identifier_class(a).cmp(&identifier_class(b)))
            .then(b.score.total_cmp(&a.score))
            .then(a.path.cmp(&b.path))
    });
    v
}

/// Query terms the file name (last path component) spells, any case.
fn name_terms(path: &str, terms: &[String]) -> usize {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    terms
        .iter()
        .filter(|t| name.contains(&t.to_lowercase()))
        .count()
}

/// Step 5 of the module doc: a keyword query's page holds rg's own first
/// files. `out` is the page in order followed by the files past it; the
/// result is the same list with rg's files on the page, and how many
/// literal entries were created for files the reply did not have.
///
/// The files: rg's first `first` ([`RG_FIRST`] under a ranked reply,
/// [`RG_FIRST_LITERAL`] on the literal-only page) and the next one when it
/// ties with the last of them on rg's key (rg's own order is arbitrary
/// there); the first [`RG_REAL`] in rg's order that are not listings
/// ([`LitFile::listing`]); and files of rg's first [`RG_PAGE`] whose name
/// holds [`NAMED_TERMS`] query terms. Each one not on the page takes a free
/// slot, or the slot of the page entry the literal leg ranks lowest (no
/// literal match at all first, then the lowest literal score; the later
/// entry on a tie) past the ranked head ([`KEEP`]), and goes below XERJ's
/// own entries — in XERJ's order where the reply had it past the page, then
/// in rg's. A displaced entry moves past the page (to `more`). Nothing
/// moves for a natural-language question, an identifier (its own page), or
/// a walk cut short by the deadline (rg's order is then unknown).
pub(crate) fn rg_page(
    out: Vec<Value>,
    lit: &Literal,
    page: usize,
    first: usize,
) -> (Vec<Value>, usize) {
    if !lit.keyword || lit.single || lit.truncated || lit.files.is_empty() || page == 0 {
        return (out, 0);
    }
    let order = rg_order(&lit.files);
    let mut want: Vec<&LitFile> = Vec::new();
    let named = |f: &&&LitFile| name_terms(&f.path, &lit.terms) >= NAMED_TERMS;
    // One file past rg's first `first` that ties with the last of them.
    let tied = match (
        first.checked_sub(1).and_then(|i| order.get(i)),
        order.get(first),
    ) {
        (Some(last), Some(next)) if last.rg_key() == next.rg_key() => 1,
        _ => 0,
    };
    let picks = order
        .iter()
        .take(first + tied)
        .chain(order.iter().filter(|f| !f.listing()).take(RG_REAL))
        .chain(order.iter().take(RG_PAGE).filter(named));
    for f in picks {
        if !want.iter().any(|w| w.path == f.path) {
            want.push(f);
        }
    }
    let path_of = |e: &Value| loc_parts(e).map(|(p, _)| p);
    let on_page = out.len().min(page);
    let at = |f: &LitFile| {
        out.iter()
            .position(|e| path_of(e).as_deref() == Some(f.path.as_str()))
    };
    let missing: Vec<(usize, &LitFile)> = want
        .iter()
        .enumerate()
        .filter(|(_, f)| at(f).is_none_or(|i| i >= on_page))
        .map(|(i, f)| (i, *f))
        .collect();
    if missing.is_empty() {
        return (out, 0);
    }
    let free = page - on_page;
    let wanted = |e: &Value| path_of(e).is_some_and(|p| want.iter().any(|f| f.path == p));
    // The literal leg's score of an entry; no literal match is lowest.
    let score = |e: &Value| {
        path_of(e)
            .and_then(|p| lit.get(&p))
            .map_or(f64::NEG_INFINITY, |f| f.score)
    };
    let mut slots: Vec<usize> = (KEEP.min(on_page)..on_page)
        .filter(|&i| !wanted(&out[i]))
        .collect();
    // Lowest literal score first; on a tie the later entry gives its slot.
    // (Fewest query words first did as well under a ranked reply and kept
    // two truths fewer on the literal-only page.)
    slots.sort_by(|&a, &b| score(&out[a]).total_cmp(&score(&out[b])).then(b.cmp(&a)));
    let need = missing.len().saturating_sub(free);
    let dropped: std::collections::HashSet<usize> = slots.into_iter().take(need).collect();
    let room = free + dropped.len();
    // rg's first files win when there is less room than files.
    let mut add: Vec<(usize, usize, &LitFile)> = missing
        .into_iter()
        .take(room)
        .map(|(i, f)| (at(f).unwrap_or(usize::MAX), i, f))
        .collect();
    add.sort_by_key(|(pos, i, _)| (*pos, *i));
    let mut moved: std::collections::HashMap<usize, Value> = std::collections::HashMap::new();
    let mut head: Vec<Value> = Vec::with_capacity(page);
    let mut rest: Vec<Value> = Vec::new();
    for (i, e) in out.into_iter().enumerate() {
        if i < on_page && !dropped.contains(&i) {
            head.push(e);
        } else if add.iter().any(|(pos, _, _)| *pos == i) {
            moved.insert(i, e);
        } else {
            rest.push(e);
        }
    }
    let mut created = 0;
    for (pos, _, f) in add {
        match moved.remove(&pos) {
            Some(e) => head.push(e),
            None => {
                head.push(literal_entry(f, &lit.terms));
                created += 1;
            }
        }
    }
    head.extend(rest);
    (head, created)
}

/// The page of an identifier query (one token, [`Literal::single`]). `rg`'s
/// first page holds every file that contains the token when ten or fewer
/// do, so this page does too: the ranked files holding it (XERJ's order),
/// then the literal files the ranker missed ([`identifier_order`]), then
/// ranked files that do not hold it. When more than `page` files hold it,
/// the literal files go in `rg -c` order (most matching lines first) and
/// alternate with the ranked files holding it after the ranked head; ranked
/// files without the token still come last.
fn identifier_page(ranked: Vec<Value>, lit: &Literal, page: usize) -> (Vec<Value>, usize) {
    let path_of = |e: &Value| loc_parts(e).map(|(p, _)| p);
    let holds = |e: &Value| path_of(e).is_some_and(|p| lit.get(&p).is_some());
    let (with, without): (Vec<Value>, Vec<Value>) = ranked.into_iter().partition(holds);
    let on = |v: &[Value], p: &str| v.iter().any(|e| path_of(e).as_deref() == Some(p));
    let mut added = 0;
    let mut out: Vec<Value> = Vec::new();
    if lit.files.len() <= page {
        out.extend(with);
        for f in identifier_order(&lit.files) {
            if !on(&out, &f.path) {
                out.push(literal_entry(f, &lit.terms));
                added += 1;
            }
        }
    } else {
        let mut with = std::collections::VecDeque::from(with);
        for _ in 0..KEEP {
            if let Some(e) = with.pop_front() {
                out.push(e);
            }
        }
        // rg -c order: most matching lines first.
        let mut by_count: Vec<&LitFile> = lit.files.iter().collect();
        by_count.sort_by(|a, b| b.count.cmp(&a.count).then(a.path.cmp(&b.path)));
        let mut lq: std::collections::VecDeque<&LitFile> = by_count
            .into_iter()
            .filter(|f| !on(&out, &f.path))
            .collect();
        while out.len() < page && (!lq.is_empty() || !with.is_empty()) {
            // A ranked holder already placed from `with` is not listed twice.
            if let Some(f) = lq.pop_front().filter(|f| !on(&out, &f.path)) {
                match with
                    .iter()
                    .position(|e| path_of(e).as_deref() == Some(f.path.as_str()))
                {
                    Some(i) => out.extend(with.remove(i)),
                    None => {
                        out.push(literal_entry(f, &lit.terms));
                        added += 1;
                    }
                }
            }
            if let Some(e) = with.pop_front() {
                if !path_of(&e).is_some_and(|p| on(&out, &p)) {
                    out.push(e);
                }
            }
        }
        out.extend(with);
    }
    for e in without {
        if !path_of(&e).is_some_and(|p| on(&out, &p)) {
            out.push(e);
        }
    }
    (out, added)
}

/// Cut `out` to `page` into `value`'s hits; the rest joins `more`.
fn finish(value: &mut Value, mut out: Vec<Value>, page: usize) {
    let mut more: Vec<Value> = Vec::new();
    if out.len() > page {
        for e in out.drain(page..) {
            if let Some(l) = e.get("loc").or_else(|| e.get("id")) {
                more.push(l.clone());
            }
        }
    }
    *value.get_mut("hits").expect("hits") = json!(out);
    if !more.is_empty() {
        if let Some(obj) = value.as_object_mut() {
            let mut all: Vec<Value> = obj
                .get("more")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            all.extend(more);
            obj.insert("more".into(), json!(all));
        }
    }
}

/// The line numbers a compact entry already shows or cites.
fn shown_lines(entry: &Value) -> Vec<usize> {
    let mut out: Vec<usize> = Vec::new();
    if let Some((_, Some(n))) = loc_parts(entry) {
        out.push(n);
    }
    if let Some(lines) = entry.get("lines").and_then(Value::as_str) {
        for l in lines.lines() {
            if let Some((n, _)) = l.split_once(": ") {
                if let Ok(n) = n.trim().parse::<usize>() {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// Put each file entry's best literal line on screen (module doc, step 5).
/// Returns how many entries changed.
pub(crate) fn annotate(value: &mut Value, lit: &Literal) -> usize {
    let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) else {
        return 0;
    };
    let single = lit.terms.len() == 1;
    let mut changed = 0;
    for entry in hits.iter_mut() {
        let Some((path, line)) = loc_parts(entry) else {
            continue;
        };
        let Some(f) = lit.get(&path) else {
            continue;
        };
        let Some((best, c, text)) = f.best.first() else {
            continue;
        };
        if !single && *c + 1e-9 < LINE_COVERAGE {
            continue;
        }
        let shown = shown_lines(entry);
        if shown.contains(best) && entry.get("lines").is_some() {
            continue;
        }
        let row = format!("{best}: {}", clip_around(text, &lit.terms));
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        let mut rows: Vec<String> = obj
            .get("lines")
            .and_then(Value::as_str)
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default();
        if !shown.contains(best) {
            let pos = rows
                .iter()
                .position(|r| {
                    r.split_once(": ")
                        .and_then(|(n, _)| n.trim().parse::<usize>().ok())
                        .is_some_and(|n| n > *best)
                })
                .unwrap_or(rows.len());
            rows.insert(pos, row);
        }
        obj.insert("lines".into(), json!(rows.join("\n")));
        if line.is_none() {
            obj.insert("loc".into(), json!(format!("{path}:{best}")));
        }
        changed += 1;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(files: &[(&str, f64, f64, usize, &str)], terms: &[&str]) -> Literal {
        Literal {
            files: files
                .iter()
                .map(|(p, s, c, n, t)| LitFile {
                    path: p.to_string(),
                    score: *s,
                    coverage: *c,
                    window: *c,
                    best: vec![(*n, *c, t.to_string())],
                    count: 1,
                    ..Default::default()
                })
                .collect(),
            truncated: false,
            terms: terms.iter().map(|s| s.to_string()).collect(),
            single: false,
            keyword: false,
        }
    }

    #[test]
    fn terms_keep_quoted_spans_identifiers_and_drop_stopwords() {
        let t = literal_terms(
            "what does `flush_doc_threshold` do with the \"refresh interval\" in v2.1?",
        );
        assert_eq!(t.terms, ["flush_doc_threshold", "refresh interval", "v2.1"]);
        assert!(t.ignore_case);
        // One bare word with an uppercase letter: smart case.
        let t = literal_terms("HNSW_EF_FLOOR");
        assert_eq!(t.terms, ["HNSW_EF_FLOOR"]);
        assert!(!t.ignore_case);
        assert!(literal_terms("the of a").terms.is_empty());
    }

    #[test]
    fn many_terms_keep_identifiers_and_long_words() {
        let q = "please explain how the indexer handles retries and backoff and timeouts and errors and logging and metrics and tracing and sharding and flush_bytes";
        let t = literal_terms(q);
        assert_eq!(t.terms.len(), MAX_TERMS);
        assert!(t.terms.contains(&"flush_bytes".to_string()));
    }

    #[test]
    fn rare_terms_outrank_common_ones_and_coverage_is_the_rarity_share() {
        let t = Terms {
            terms: vec!["common".into(), "rare_ident".into()],
            ignore_case: true,
        };
        let mut hits = Vec::new();
        for i in 0..20 {
            hits.push((format!("f{i}.rs"), vec![(1, "common common".to_string())]));
        }
        hits.push((
            "only.rs".into(),
            vec![
                (7, "fn rare_ident() {}".to_string()),
                (9, "common".to_string()),
            ],
        ));
        let l = rank(hits, &t, 100, false);
        assert_eq!(l.files[0].path, "only.rs");
        assert!((l.files[0].coverage - 1.0).abs() < 1e-9);
        assert!(l.files[1].coverage < 0.5);
        assert_eq!(l.files[0].best[0].0, 7);
    }

    /// The structural promise: a file whose literal token the ranker missed
    /// is on the page, with its matching line.
    #[test]
    fn a_file_only_the_literal_leg_finds_is_on_the_page_with_its_line() {
        let mut v = json!({"search": "bm25", "hits": [
            {"loc": "a.rs:3", "lines": "3: fn a() {}"},
            {"loc": "b.rs:4", "lines": "4: fn b() {}"},
            {"loc": "c.rs:5", "lines": "5: fn c() {}"},
            {"loc": "d.rs:6", "lines": "6: fn d() {}"},
        ]});
        let l = lit(
            &[("hidden/only.rs", 5.0, 1.0, 42, "const ONLY_HERE: u32 = 7;")],
            &["ONLY_HERE"],
        );
        assert_eq!(fuse(&mut v, &l, 10), 1);
        let hits = v["hits"].as_array().unwrap();
        // Promoted to the front: the ranked first file does not hold it.
        assert_eq!(hits[0]["loc"], "hidden/only.rs:42");
        assert_eq!(hits[0]["lines"], "42: const ONLY_HERE: u32 = 7;");
        assert_eq!(hits.len(), 5);
    }

    #[test]
    fn the_ranked_head_is_kept_and_the_page_size_holds() {
        let ranked: Vec<Value> = (0..10)
            .map(|i| json!({"loc": format!("r{i}.md:1"), "lines": "1: x"}))
            .collect();
        let mut v = json!({"hits": ranked});
        // r0 holds the terms too: no promotion.
        let l = lit(
            &[
                ("r0.md", 9.0, 1.0, 1, "x"),
                ("l1.md", 8.0, 0.9, 2, "y"),
                ("l2.md", 7.0, 0.3, 3, "z"),
            ],
            &["alpha", "beta"],
        );
        fuse(&mut v, &l, 10);
        let locs: Vec<&str> = v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["loc"].as_str().unwrap())
            .collect();
        assert_eq!(
            &locs[..5],
            ["r0.md:1", "r1.md:1", "r2.md:1", "l1.md:2", "r3.md:1"]
        );
        assert_eq!(locs.len(), 10);
        // Weak literal files (coverage 0.3) take no slot; the displaced
        // ranked file is still listed.
        assert!(!locs.contains(&"l2.md:3"));
        assert_eq!(v["more"], json!(["r9.md:1"]));
    }

    #[test]
    fn a_record_file_entry_cites_and_shows_its_record_line() {
        let mut v = json!({"hits": [{"loc": "feedback/raw.jsonl"}, {"loc": "a.md:3", "lines": "2: x\n3: y"}]});
        let l = lit(
            &[(
                "feedback/raw.jsonl",
                5.0,
                1.0,
                299,
                "{\"author\":\"Christian_Dahlqvist\",\"text\":\"slow\"}",
            )],
            &["Christian_Dahlqvist"],
        );
        assert_eq!(annotate(&mut v, &l), 1);
        assert_eq!(v["hits"][0]["loc"], "feedback/raw.jsonl:299");
        assert!(v["hits"][0]["lines"]
            .as_str()
            .unwrap()
            .starts_with("299: {\"author\""));
        // An entry with no literal match is untouched.
        assert_eq!(v["hits"][1]["lines"], "2: x\n3: y");
    }

    #[test]
    fn annotate_inserts_the_literal_line_in_order_once() {
        let mut v = json!({"hits": [{"loc": "a.rs:3", "lines": "2: a\n3: b\n90: z"}]});
        let l = lit(
            &[("a.rs", 1.0, 1.0, 40, "let flush_bytes = 4;")],
            &["flush_bytes"],
        );
        assert_eq!(annotate(&mut v, &l), 1);
        assert_eq!(
            v["hits"][0]["lines"],
            "2: a\n3: b\n40: let flush_bytes = 4;\n90: z"
        );
        assert_eq!(annotate(&mut v, &l), 0);
    }

    #[test]
    fn a_literal_only_reply_lists_the_next_files_as_locators() {
        let files: Vec<(String, f64, f64, usize, String)> = (0..12)
            .map(|i| {
                (
                    format!("f{i}.rs"),
                    12.0 - i as f64,
                    1.0,
                    i + 1,
                    "x".to_string(),
                )
            })
            .collect();
        let refs: Vec<(&str, f64, f64, usize, &str)> = files
            .iter()
            .map(|(p, s, c, n, t)| (p.as_str(), *s, *c, *n, t.as_str()))
            .collect();
        let v = reply(&lit(&refs, &["x_term"]), 8);
        assert_eq!(v["search"], "literal");
        assert_eq!(v["hits"].as_array().unwrap().len(), 8);
        assert_eq!(
            v["more"],
            json!(["f8.rs:9", "f9.rs:10", "f10.rs:11", "f11.rs:12"])
        );
    }

    /// A word list holds every query word, one per line; the function that
    /// holds them together ranks above it, and only it counts as `window`.
    #[test]
    fn words_held_together_outrank_words_held_apart() {
        let t = Terms {
            terms: vec!["block".into(), "reader".into(), "offset".into()],
            ignore_case: true,
        };
        let mut words: Vec<(usize, String)> = vec![
            (100, "block".into()),
            (5000, "offset".into()),
            (9000, "reader".into()),
        ];
        words.extend((0..40).map(|i| (200 + i, format!("blocks{i}"))));
        let hits = vec![
            ("english_words.txt".to_string(), words),
            (
                "src/block_reader.rs".to_string(),
                vec![
                    (10, "/// Reads a block at an offset.".to_string()),
                    (12, "pub struct BlockReader {".to_string()),
                ],
            ),
        ];
        let l = rank(hits, &t, 50, false);
        assert_eq!(l.files[0].path, "src/block_reader.rs");
        assert!((l.files[0].window - 1.0).abs() < 1e-9);
        let words = l.get("english_words.txt").unwrap();
        assert!((words.coverage - 1.0).abs() < 1e-9);
        assert!(words.window < 0.5, "{}", words.window);
    }

    /// Record files: the terms must share one line (one record).
    #[test]
    fn a_record_file_counts_terms_on_one_record() {
        let t = Terms {
            terms: vec!["drilldowns".into(), "h5vxwl".into()],
            ignore_case: true,
        };
        let hits = vec![
            (
                "raw.jsonl".to_string(),
                vec![
                    (1, "{\"t\":\"drilldowns\"}".to_string()),
                    (2, "{\"id\":\"h5vxwl\"}".to_string()),
                ],
            ),
            (
                "pointers.jsonl".to_string(),
                vec![(7, "{\"id\":\"h5vxwl\",\"t\":\"Drilldowns\"}".to_string())],
            ),
        ];
        let l = rank(hits, &t, 10, false);
        assert_eq!(l.files[0].path, "pointers.jsonl");
        assert!(l.get("raw.jsonl").unwrap().window < 0.9);
        assert!(is_record_file("a/B.JSONL") && is_record_file("x.csv") && !is_record_file("a.md"));
    }

    /// The ranked first file holds every word but apart; the literal file
    /// holding them in one record goes first.
    #[test]
    fn a_file_holding_the_words_together_goes_first() {
        let mut v = json!({"hits": [
            {"loc": "sources/raw.jsonl:4", "lines": "4: x"},
            {"loc": "notes.md:1", "lines": "1: y"},
        ]});
        let mut l = lit(
            &[
                ("cat/pointers.jsonl", 9.0, 1.0, 12, "{rec}"),
                ("sources/raw.jsonl", 8.0, 1.0, 4, "x"),
            ],
            &["alpha", "beta"],
        );
        l.files[1].window = 0.4;
        fuse(&mut v, &l, 10);
        assert_eq!(v["hits"][0]["loc"], "cat/pointers.jsonl:12");
        // Held together by both: the ranked order stands.
        let mut v = json!({"hits": [{"loc": "sources/raw.jsonl:4"}, {"loc": "notes.md:1"}]});
        l.files[1].window = 1.0;
        fuse(&mut v, &l, 10);
        assert_eq!(v["hits"][0]["loc"], "sources/raw.jsonl:4");
    }

    fn idfile(path: &str, count: usize, def: bool) -> LitFile {
        LitFile {
            path: path.into(),
            score: count as f64,
            coverage: 1.0,
            window: 1.0,
            best: vec![(count, 1.0, format!("x {path}"))],
            count,
            def,
            ..Default::default()
        }
    }

    #[test]
    fn single_token_is_one_word_or_one_quoted_span() {
        assert!(single_token("insert_config_t"));
        assert!(single_token(" gh-es-43194 "));
        assert!(single_token("\"refresh interval\""));
        assert!(single_token("`a b`"));
        assert!(!single_token("memtable rotate"));
        assert!(!single_token(""));
    }

    /// rg's page holds every file with the token when <= 10 do; so does
    /// ours: ranked holders first, then the missed ones (definition, source,
    /// tests/docs, records), then ranked files without the token.
    #[test]
    fn an_identifier_in_few_files_puts_every_file_on_the_page() {
        let ranked: Vec<Value> = (0..10)
            .map(|i| json!({"loc": format!("noise{i}.rs:1"), "lines": "1: x"}))
            .collect();
        let mut v = json!({"hits": ranked});
        v["hits"][4] = json!({"loc": "src/use.rs:9", "lines": "9: x"});
        let mut l = Literal {
            files: vec![
                idfile("data/pointers.jsonl", 9, false),
                idfile("src/use.rs", 5, false),
                idfile("tests/t.rs", 4, false),
                idfile("src/def.rs", 1, true),
                idfile("docs/a.md", 2, false),
            ],
            terms: vec!["KEY_X".into()],
            single: true,
            ..Default::default()
        };
        fuse(&mut v, &l, 10);
        let locs: Vec<String> = v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                e["loc"]
                    .as_str()
                    .unwrap()
                    .split(':')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            &locs[..5],
            [
                "src/use.rs",
                "src/def.rs",
                "tests/t.rs",
                "docs/a.md",
                "data/pointers.jsonl"
            ]
        );
        assert_eq!(
            &locs[5..],
            [
                "noise0.rs",
                "noise1.rs",
                "noise2.rs",
                "noise3.rs",
                "noise5.rs"
            ]
        );
        // Not a single token: the ordinary fusion keeps the ranked head.
        l.single = false;
        let mut v = json!({"hits": [{"loc": "noise0.rs:1", "lines": "1: x"}]});
        fuse(&mut v, &l, 10);
        assert_ne!(v["hits"][0]["loc"], "src/use.rs:9");
    }

    /// More than a page holds it: rg -c's first files come before ranked
    /// files that lack the token.
    #[test]
    fn an_identifier_in_many_files_brings_rg_counts_before_ranked_noise() {
        let mut v = json!({"hits": [
            {"loc": "a.rs:1"}, {"loc": "noise1.rs:1"}, {"loc": "noise2.rs:1"},
            {"loc": "noise3.rs:1"}, {"loc": "noise4.rs:1"}
        ]});
        let files: Vec<LitFile> = (0..15)
            .map(|i| idfile(&format!("f{i:02}.rs"), 100 - i, false))
            .chain([idfile("a.rs", 1, true)])
            .collect();
        let l = Literal {
            files,
            terms: vec!["tok_x".into()],
            single: true,
            ..Default::default()
        };
        fuse(&mut v, &l, 10);
        let hits = v["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 10);
        assert_eq!(hits[0]["loc"], "a.rs:1");
        for (i, h) in hits.iter().enumerate().skip(1) {
            assert!(
                h["loc"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("f{:02}.rs", i - 1)),
                "{h}"
            );
        }
        assert!(v["more"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "noise1.rs:1"));
    }

    #[test]
    fn folder_roots_are_cached_per_url_and_prefix() {
        let home = std::env::temp_dir().join(format!("xerj-floor-cache-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let p = roots_cache_path("http://h:1/", "ax").unwrap();
        assert_eq!(p, roots_cache_path("http://h:1", "ax").unwrap());
        assert_ne!(p, roots_cache_path("http://h:1", "ay").unwrap());
        let dir = home.to_string_lossy().to_string();
        let url = format!("http://cache-test-{}:1", std::process::id());
        store_roots(&url, "ax", std::slice::from_ref(&dir));
        assert_eq!(cached_roots(&url, "ax"), Some(vec![dir]));
        assert_eq!(cached_roots(&url, "other"), None);
        let _ = std::fs::remove_file(roots_cache_path(&url, "ax").unwrap());
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn long_lines_are_cut_around_the_term() {
        let line = format!("{}needle{}", "a".repeat(500), "b".repeat(500));
        let c = clip_around(&line, &["needle".to_string()]);
        assert!(c.contains("needle"), "{c}");
        assert!(c.chars().count() <= MAX_LINE_CHARS + 2);
    }

    #[test]
    fn the_walk_finds_the_file_rg_would_find() {
        let dir = std::env::temp_dir().join(format!("xerj-floor-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/a.rs"),
            "fn a() {}\nconst ONLY_HERE: u32 = 7;\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/b.rs"), "fn b() {}\n").unwrap();
        let root = dir.to_string_lossy().to_string();
        let t = literal_terms("ONLY_HERE");
        let l = scan(&[root], &t, Instant::now() + Duration::from_secs(10)).unwrap();
        assert_eq!(l.files.len(), 1);
        assert_eq!(l.files[0].path, "src/a.rs");
        assert_eq!(l.files[0].best[0].0, 2);
        assert!(!l.truncated);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- rg's page (module doc, step 5) ----

    /// A literal file with rg's keys set: `held` distinct terms, `lines`
    /// matching lines summed over the terms, `window` share held together.
    /// Coverage 0.5: below [`STRONG`] and [`PROMOTE`], so the older fusion
    /// steps leave the ranked page alone and only rg's page acts.
    fn rgfile(path: &str, held: usize, lines: usize, window: f64) -> LitFile {
        LitFile {
            path: path.into(),
            score: 1.0,
            coverage: 0.5,
            window,
            best: vec![(lines.max(1), 1.0, format!("x {path}"))],
            count: lines,
            terms_held: held,
            term_lines: lines,
            ..Default::default()
        }
    }

    fn keyword_lit(files: Vec<LitFile>, terms: &[&str]) -> Literal {
        Literal {
            files,
            terms: terms.iter().map(|s| s.to_string()).collect(),
            keyword: true,
            ..Default::default()
        }
    }

    fn paths(v: &Value, key: &str) -> Vec<String> {
        v[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|e| {
                        let loc = e.get("loc").unwrap_or(e).as_str().unwrap_or("");
                        match loc.rsplit_once(':') {
                            Some((p, n)) if n.parse::<usize>().is_ok() => p.to_string(),
                            _ => loc.to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Ten ranked files: `r0`..`r9`, each holding `i % 3` of the terms.
    fn ranked_page() -> Value {
        json!({"hits": (0..10)
            .map(|i| json!({"loc": format!("r{i}.md:1"), "lines": "1: x"}))
            .collect::<Vec<_>>()})
    }

    #[test]
    fn the_walk_counts_rgs_keys_and_finds_word_lists() {
        let t = Terms {
            terms: vec!["block".into(), "reader".into(), "offset".into()],
            ignore_case: true,
        };
        let hits = vec![
            (
                "english_words.txt".to_string(),
                vec![
                    (10, "block".to_string()),
                    (11, "blockade".to_string()),
                    (12, "blocks".to_string()),
                    (900, "offset".to_string()),
                    (4000, "reader".to_string()),
                    (4001, "readers".to_string()),
                ],
            ),
            (
                "src/reader.rs".to_string(),
                vec![
                    (3, "/// Reads one block at an offset.".to_string()),
                    (4, "pub fn read_block(offset: u64) {".to_string()),
                    (9, "let reader = Reader::new();".to_string()),
                ],
            ),
        ];
        let l = rank(hits, &t, 50, false);
        let words = l.get("english_words.txt").unwrap();
        assert_eq!((words.terms_held, words.term_lines), (3, 6));
        assert!(words.word_list && words.listing());
        let src = l.get("src/reader.rs").unwrap();
        // "block" on lines 3 and 4, "offset" on 3 and 4, "reader" on 9
        // (`read_block` and "Reads" are not "reader").
        assert_eq!((src.terms_held, src.term_lines), (3, 5));
        assert!(!src.word_list && !src.listing());
        assert_eq!(rg_order(&l.files)[0].path, "english_words.txt");
    }

    #[test]
    fn keyword_lists_and_sentences() {
        for q in [
            "hybrid search RRF default fusion worse than vector alone linear",
            "write transaction lock single writer",
            "CI job timeout-minutes",
            "OR NOT _exists_ kibana search bar",
            "MCP server shipped in the installer since rc tools",
        ] {
            assert!(keyword_shaped(q), "{q}");
        }
        for q in [
            "how does fjall keep runtime counters for compactions?",
            "In this codebase, with embedding.mode left at its default and no embed endpoint, what does the node use",
            // Asks, then instructs: the `?` is not at the end.
            "Block cache sizing in lsm-tree: hot allocation fraction, estimated item count, warning threshold? Cite file:line.",
            "what is the default",
            "",
        ] {
            assert!(!keyword_shaped(q), "{q}");
        }
    }

    /// rg's first three files join the page below the ranked files, and the
    /// slots come from the entries the literal leg ranks lowest past the
    /// ranked head — r8 holds three words but only far apart, so it goes
    /// before r9 and r5, which hold two together.
    #[test]
    fn rgs_first_files_take_the_slots_of_the_entries_the_literal_leg_ranks_lowest() {
        let mut v = ranked_page();
        let mut files = vec![
            rgfile("big/CHANGELOG.md", 4, 900, 0.6),
            rgfile("dump/raw.jsonl", 4, 800, 0.5),
            rgfile("docs/guide.md", 4, 300, 0.9),
        ];
        // The ranked files (r0 holds nothing; the head stays anyway):
        // (index, words held, literal score).
        for (i, held, score) in [
            (1, 3, 3.0),
            (2, 3, 3.0),
            (3, 2, 2.5),
            (4, 3, 3.0),
            (5, 2, 2.0),
            (6, 3, 3.0),
            (7, 1, 1.0),
            (8, 3, 0.5),
            (9, 2, 2.0),
        ] {
            let mut f = rgfile(&format!("r{i}.md"), held, 5, 1.0);
            f.score = score;
            files.push(f);
        }
        let l = keyword_lit(files, &["alpha", "beta", "gamma", "delta"]);
        assert_eq!(fuse(&mut v, &l, 10), 3);
        let page = paths(&v, "hits");
        assert_eq!(page.len(), 10);
        // Head untouched; r8, r7, then r9 (tied with r5, the later first)
        // gave their slots; rg's files follow in rg's order.
        assert_eq!(
            page,
            [
                "r0.md",
                "r1.md",
                "r2.md",
                "r3.md",
                "r4.md",
                "r5.md",
                "r6.md",
                "big/CHANGELOG.md",
                "dump/raw.jsonl",
                "docs/guide.md"
            ]
        );
        assert_eq!(paths(&v, "more"), ["r7.md", "r8.md", "r9.md"]);
    }

    /// When rg's key ties at the end of its first files, rg's order there is
    /// arbitrary (the gate breaks it by path): the tied file is on the page
    /// as well.
    #[test]
    fn a_file_tied_with_rgs_third_is_on_the_page() {
        let mut v = ranked_page();
        let mut a = rgfile("docs/a_plan.md", 4, 23, 0.9);
        a.score = 0.1;
        let files = vec![
            rgfile("CHANGELOG.md", 4, 395, 0.9),
            rgfile("docs/knn.md", 4, 62, 0.9),
            rgfile("docs/z_plan.md", 4, 23, 0.9),
            a,
            rgfile("docs/other.md", 4, 12, 0.9),
        ];
        let l = keyword_lit(files, &["recall", "exact", "approximate", "hnsw"]);
        fuse(&mut v, &l, 10);
        let page = paths(&v, "hits");
        for f in [
            "CHANGELOG.md",
            "docs/knn.md",
            "docs/z_plan.md",
            "docs/a_plan.md",
        ] {
            assert!(page.contains(&f.to_string()), "{f} not on {page:?}");
        }
        assert!(!page.contains(&"docs/other.md".to_string()));
    }

    /// A word list or a dump among rg's first files gets its slot, but the
    /// first three real files in rg's order are on the page as well.
    #[test]
    fn a_word_list_does_not_use_up_the_slots_of_real_files() {
        let mut v = ranked_page();
        let mut words = rgfile("examples/english_words.txt", 5, 4000, 0.2);
        words.word_list = true;
        let files = vec![
            words,
            rgfile("dump/gh.json", 5, 3000, 0.1),
            rgfile("src/a.rs", 5, 40, 0.9),
            rgfile("src/b.rs", 5, 30, 0.8),
            rgfile("src/c.rs", 4, 90, 0.9),
            rgfile("src/d.rs", 4, 80, 0.9),
        ];
        let l = keyword_lit(files, &["one", "two", "three", "four", "five"]);
        fuse(&mut v, &l, 10);
        let page = paths(&v, "hits");
        for f in [
            "examples/english_words.txt",
            "dump/gh.json",
            "src/a.rs",
            "src/b.rs",
            "src/c.rs",
        ] {
            assert!(page.contains(&f.to_string()), "{f} not on {page:?}");
        }
        // rg's fourth real file is not reserved.
        assert!(!page.contains(&"src/d.rs".to_string()));
        assert_eq!(&page[..5], ["r0.md", "r1.md", "r2.md", "r3.md", "r4.md"]);
    }

    /// A file on rg's first page named by two query words is what an agent
    /// picks off rg's list; it gets a slot even below rg's first three.
    #[test]
    fn a_file_named_by_the_query_on_rgs_first_page_gets_a_slot() {
        let mut v = ranked_page();
        let mut files: Vec<LitFile> = (0..6)
            .map(|i| rgfile(&format!("notes/n{i}.md"), 3, 500 - i, 0.75))
            .collect();
        files.push(rgfile("docs/recipes/hybrid-search.md", 3, 87, 0.7));
        let l = keyword_lit(files, &["hybrid", "search", "fusion"]);
        fuse(&mut v, &l, 10);
        let page = paths(&v, "hits");
        assert!(page.contains(&"docs/recipes/hybrid-search.md".to_string()));
        // rg's 4th-6th files (real, but past RG_REAL) stay off.
        assert!(!page.contains(&"notes/n3.md".to_string()));
    }

    /// Files the reply had past the page come back in XERJ's order, before
    /// files only the walk found.
    #[test]
    fn rgs_files_keep_xerjs_order_where_xerj_ranked_them() {
        let out: Vec<Value> = (0..12)
            .map(|i| json!({"loc": format!("r{i}.md:1")}))
            .collect();
        let l = keyword_lit(
            vec![
                rgfile("walk-only.md", 3, 900, 0.9),
                rgfile("r11.md", 3, 800, 0.9),
                rgfile("r10.md", 3, 700, 0.9),
            ],
            &["a1x", "b2y", "c3z"],
        );
        let (got, created) = rg_page(out, &l, 10, RG_FIRST);
        assert_eq!(created, 1);
        let locs: Vec<&str> = got.iter().map(|e| e["loc"].as_str().unwrap()).collect();
        assert_eq!(&locs[7..10], ["r10.md:1", "r11.md:1", "walk-only.md:900"]);
        assert_eq!(locs.len(), 13);
    }

    #[test]
    fn a_sentence_or_a_cut_walk_keeps_the_ranked_page() {
        let files = vec![
            rgfile("big/CHANGELOG.md", 4, 900, 0.6),
            rgfile("dump/raw.jsonl", 4, 800, 0.5),
        ];
        let mut l = keyword_lit(files, &["alpha", "beta", "gamma", "delta"]);
        l.keyword = false;
        let mut v = ranked_page();
        fuse(&mut v, &l, 10);
        assert_eq!(paths(&v, "hits"), paths(&ranked_page(), "hits"));
        l.keyword = true;
        l.truncated = true;
        let mut v = ranked_page();
        fuse(&mut v, &l, 10);
        assert_eq!(paths(&v, "hits"), paths(&ranked_page(), "hits"));
    }

    /// `xerj prefetch` past its budget prints the literal page: rg's first
    /// files are on it even when the literal score ranks them low.
    #[test]
    fn the_literal_only_reply_holds_rgs_first_files() {
        let mut files: Vec<LitFile> = (0..12)
            .map(|i| {
                let mut f = rgfile(&format!("s{i:02}.rs"), 2, 10, 1.0);
                f.score = 100.0 - i as f64;
                f
            })
            .collect();
        let mut dump = rgfile("data/dump.json", 3, 5000, 0.1);
        dump.score = 1.0;
        files.push(dump);
        let l = keyword_lit(files, &["alpha", "beta", "gamma"]);
        let v = reply(&l, 10);
        let page = paths(&v, "hits");
        assert_eq!(page.len(), 10);
        assert!(page.contains(&"data/dump.json".to_string()), "{page:?}");
        assert_eq!(page[0], "s00.rs");
    }

    /// The literal-only page holds rg's first six files: four that hold
    /// three words but score low come in below the literal head, in rg's
    /// order (with rg's first three alone the fourth stayed off).
    #[test]
    fn the_literal_only_page_holds_rgs_first_six_files() {
        let mut files: Vec<LitFile> = (0..12)
            .map(|i| {
                let mut f = rgfile(&format!("a{i:02}.rs"), 2, 10, 1.0);
                f.score = 100.0 - i as f64;
                f
            })
            .collect();
        files.extend((0..4).map(|i| rgfile(&format!("b{i}.md"), 3, 4, 0.75)));
        let l = keyword_lit(files, &["alpha", "beta", "gamma"]);
        let v = reply(&l, 10);
        assert_eq!(
            paths(&v, "hits"),
            [
                "a00.rs", "a01.rs", "a02.rs", "a03.rs", "a04.rs", "a05.rs", "b0.md", "b1.md",
                "b2.md", "b3.md"
            ]
        );
        // The literal order goes on in `more`.
        assert_eq!(
            paths(&v, "more")[..4],
            ["a06.rs", "a07.rs", "a08.rs", "a09.rs"]
        );
    }

    /// Where rg's key ties, rg would sort by path; XERJ puts a definition in
    /// source first, then other source, then tests and docs.
    #[test]
    fn rgs_ties_go_to_the_definition_then_source() {
        let mut def = rgfile("src/z_cache.rs", 2, 6, 1.0);
        def.def = true;
        let files = vec![
            rgfile("docs/a_cache.md", 2, 6, 1.0),
            rgfile("tests/b_cache.rs", 2, 6, 1.0),
            rgfile("src/y_use.rs", 2, 6, 1.0),
            def,
        ];
        let order: Vec<&str> = rg_order(&files).iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            order,
            [
                "src/z_cache.rs",
                "src/y_use.rs",
                "docs/a_cache.md",
                "tests/b_cache.rs"
            ]
        );
    }

    #[test]
    fn one_token_is_searched_as_typed() {
        assert_eq!(literal_terms("64,487").terms, ["64,487"]);
        assert_eq!(literal_terms("a=b").terms, ["a=b"]);
        assert_eq!(literal_terms("parse(x)").terms, ["parse(x)"]);
        assert_eq!(literal_terms("parse(x).").terms, ["parse(x)"]);
        // Tokens the word split keeps whole, quoted spans and stopwords are
        // the split's.
        assert_eq!(literal_terms("wal_max_size_mb").terms, ["wal_max_size_mb"]);
        assert_eq!(literal_terms("Cache;").terms, ["Cache"]);
        assert_eq!(literal_terms("\"64,487\"").terms, ["64,487"]);
        assert!(literal_terms("the").terms.is_empty());
        assert_eq!(literal_terms("wal_*").terms, ["wal_"]);
        let t = literal_terms("Foo,Bar");
        assert_eq!(
            (t.terms, t.ignore_case),
            (vec!["Foo,Bar".to_string()], false)
        );
    }

    /// An identifier's literal-only page is the identifier page over no
    /// ranked files: every holder when ten or fewer (definition first), and
    /// `rg -c` order past it when more do — lane 12's literal page, now
    /// built by the same function as the ranked reply's.
    #[test]
    fn the_literal_only_identifier_page_is_the_identifier_page() {
        let few: Vec<LitFile> = vec![
            idfile("docs/guide.md", 9, false),
            idfile("src/lib.rs", 2, true),
            idfile("tests/it.rs", 5, false),
        ];
        let l = Literal {
            files: few,
            terms: vec!["tok_y".into()],
            single: true,
            ..Default::default()
        };
        assert_eq!(
            paths(&reply(&l, 10), "hits"),
            ["src/lib.rs", "docs/guide.md", "tests/it.rs"]
        );
        // `rank` hands files over by score: most matching lines first here.
        let many: Vec<LitFile> = (0..14)
            .rev()
            .map(|i| idfile(&format!("f{i:02}.rs"), 1 + i, false))
            .collect();
        let l = Literal {
            files: many,
            terms: vec!["tok_y".into()],
            single: true,
            ..Default::default()
        };
        let v = reply(&l, 10);
        let hits = paths(&v, "hits");
        assert_eq!(hits.len(), 10);
        assert_eq!(hits[0], "f13.rs");
        assert_eq!(hits[9], "f04.rs");
        assert_eq!(paths(&v, "more"), ["f03.rs", "f02.rs", "f01.rs", "f00.rs"]);
    }

    /// A ranked file placed from the holders is not listed a second time
    /// when its turn comes up in rg -c order.
    #[test]
    fn the_identifier_page_lists_each_file_once() {
        let mut v = json!({"hits": [
            {"loc": "a.rs:1"}, {"loc": "b.rs:1"}, {"loc": "c.rs:1"},
            {"loc": "d.rs:1"}, {"loc": "f02.rs:1"}
        ]});
        // f02 is a ranked holder (placed from the holders on the second
        // round) and third in rg -c order (its turn comes on the third).
        let files: Vec<LitFile> = ["a.rs", "b.rs", "c.rs", "d.rs"]
            .iter()
            .map(|p| idfile(p, 1, false))
            .chain((0..12).map(|i| idfile(&format!("f{i:02}.rs"), 100 - i, false)))
            .collect();
        let l = Literal {
            files,
            terms: vec!["tok_y".into()],
            single: true,
            ..Default::default()
        };
        fuse(&mut v, &l, 10);
        let page = paths(&v, "hits");
        let mut uniq = page.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), page.len(), "{page:?}");
        assert_eq!(page.len(), 10);
    }
}
