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
//!    letter), several words case-insensitively.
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
//! 5. **Show the line** ([`annotate`]). Every file entry that has a
//!    literal match shows its best matching line (the one holding the
//!    rarest terms) as `N: text` if it was not already on screen, and a
//!    data file whose entry had no line (`"loc": "x.jsonl"`) now cites the
//!    record line, the way `rg -n` prints it.
//!
//! Two related floors live elsewhere: inside hybrid fusion BM25's first
//! three files keep a place near the top whatever RRF says
//! (`hybrid::lexical_floor`), and `xerj prefetch` answers with this leg
//! alone ([`reply`]) when the ranked search misses its time budget,
//! instead of printing nothing.
//!
//! What this does not promise: every file of rg's own top 10 in XERJ's
//! top 10. rg's file order (most distinct words, then most matching lines)
//! and this leg's (rarest words) differ, and the page stays 10 files.
//! The measured promise is the rg gate's (`scripts/bench/rg-gate/`).
//!
//! Nothing here can make a reply fail: no root on this machine, a down
//! catalog, a timeout or no terms leaves the reply exactly as it was.
//! `XERJ_RG_FLOOR=0` turns the leg off (for A/B measurement).

use std::time::{Duration, Instant};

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

/// The terms a literal search of `query` uses (see the module doc).
pub(crate) fn literal_terms(query: &str) -> Terms {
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
}

/// What the literal leg found for one query.
#[derive(Debug, Clone, Default)]
pub(crate) struct Literal {
    /// Files by literal score, best first.
    pub files: Vec<LitFile>,
    pub truncated: bool,
    pub terms: Vec<String>,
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
            lines.truncate(ADDED_LINES);
            LitFile {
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
    }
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
        let roots =
            xerj_autoindex::staleness::fetch_folder_roots(&url, api_key.as_deref(), &prefix)?;
        let mut dirs: Vec<String> = roots
            .into_values()
            .map(|r| r.trim().to_string())
            .filter(|r| std::path::Path::new(r).is_dir())
            .collect();
        dirs.sort();
        dirs.dedup();
        // A root inside another root is walked once, by its parent.
        let all = dirs.clone();
        dirs.retain(|d| {
            !all.iter()
                .any(|o| o != d && d.starts_with(&format!("{}/", o.trim_end_matches('/'))))
        });
        if dirs.is_empty() {
            return None;
        }
        scan(&dirs, &t, deadline)
    })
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
pub(crate) fn reply(lit: &Literal, page: usize) -> Value {
    let hits: Vec<Value> = lit
        .files
        .iter()
        .take(page)
        .map(|f| literal_entry(f, &lit.terms))
        .collect();
    // The next files as bare locators: cheap, and rg would have listed them.
    let more: Vec<Value> = lit
        .files
        .iter()
        .skip(page)
        .take(REPLY_MORE)
        .map(|f| match f.best.first() {
            Some((n, _, _)) => json!(format!("{}:{n}", f.path)),
            None => json!(f.path),
        })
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
    added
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
                })
                .collect(),
            truncated: false,
            terms: terms.iter().map(|s| s.to_string()).collect(),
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
}
