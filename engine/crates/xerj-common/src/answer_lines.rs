//! Answer-ready lines: which lines of a retrieved file an agent is shown.
//!
//! File ranking and line selection are separate problems. On the rc.106 rank
//! eval (126 queries over 30 ground-truth questions), the compact
//! `xerj_search` reply ranked the truth file first or second-third in 81
//! queries but showed a truth line in 38 to 55 of them: each file got one
//! six-line window around its single best-scoring line. The agent then had
//! to Grep and Read the file it had just been pointed at, and every extra
//! tool call replays the whole conversation (about 18,000 cached tokens per
//! turn in the Claude Code runs of `benchmarks/rc106-agent-vs-grep-2026-12`).
//!
//! This module picks lines by definition instead. For source code it scores
//! every symbol span the index recorded (`symbols[]`: name, kind,
//! `start_line`, `end_line`, plus the doc comment above it) by which query
//! terms it contains, takes the best non-overlapping spans, and shows each
//! one's declaration line and its best matching lines. For prose with line
//! numbers ([`pick_prose`]) it shows the paragraphs, list items and table
//! rows that answer, under their heading trail, within a byte budget. For
//! anything else with no usable symbols it takes several short windows. Offline simulation on the same ranked files (harness:
//! `xerj-bench-data/fable-eval/psym.py`): truth line shown 38/126 with one
//! window per file at 4.8 kB per reply, 82/126 with [`TIERS`] at 4.9 kB.
//!
//! Matching is lexical. Terms are split into sub-words (`flush_doc_threshold`
//! and `flushDocThreshold` both give `flush`, `doc`, `threshold`) and lightly
//! stemmed, so `flushed` in a question finds `should_flush` in code. Nothing
//! here is semantic.

use std::collections::{BTreeMap, HashMap};

/// A definition the index recorded for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: String,
    /// 1-based first line.
    pub start: u32,
    /// 1-based last line (>= `start`).
    pub end: u32,
}

/// How much of one file to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Depth {
    /// Symbol spans shown (code).
    pub spans: usize,
    /// Lines shown per span.
    pub span_lines: usize,
    /// Windows shown when there are no usable symbols (prose).
    pub windows: usize,
}

/// Depth by rank: the first file gets the most lines, the third the least.
/// Files after these keep the single cited line they already had.
pub const TIERS: [Depth; 3] = [
    Depth {
        spans: 8,
        span_lines: 4,
        windows: 4,
    },
    Depth {
        spans: 4,
        span_lines: 4,
        windows: 3,
    },
    Depth {
        spans: 3,
        span_lines: 4,
        windows: 2,
    },
];

/// Lines before / after a window's best line.
const WINDOW_BEFORE: u32 = 1;
const WINDOW_AFTER: u32 = 3;
/// A window's score looks this many lines either side for more terms.
const WINDOW_REACH: u32 = 2;
/// Most query terms scored (a `u32` mask).
const MAX_TERMS: usize = 32;
/// A span scoring under this share of the file's best span is not shown: in
/// a long file a one-term span is noise beside a five-term one. Kept low on
/// purpose: a two-part question ("which threshold, and which exit code")
/// has a second answer that matches fewer terms than the first. In the
/// simulation 0.4 and 0.5 kept every truth line and saved 3% and 6% of the
/// bytes; 0.7 lost 6 of 49.
const WEAK_SPAN: f64 = 0.33;
/// A container (`mod`, `impl`, `trait`, `class`) longer than this is scored
/// by its head line only; its members are scored on their own.
const CONTAINER_LINES: u32 = 80;

fn is_stop_word(w: &str) -> bool {
    matches!(
        w,
        "a" | "an"
            | "the"
            | "of"
            | "to"
            | "in"
            | "on"
            | "for"
            | "and"
            | "or"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "it"
            | "its"
            | "this"
            | "that"
            | "these"
            | "those"
            | "with"
            | "as"
            | "at"
            | "by"
            | "from"
            | "if"
            | "then"
            | "else"
            | "when"
            | "where"
            | "what"
            | "which"
            | "who"
            | "how"
            | "why"
            | "do"
            | "does"
            | "did"
            | "can"
            | "could"
            | "should"
            | "would"
            | "will"
            | "my"
            | "me"
            | "we"
            | "our"
            | "you"
            | "your"
            | "not"
            | "no"
            | "so"
            | "than"
            | "into"
            | "out"
            | "up"
            | "about"
            | "after"
            | "before"
            | "all"
            | "any"
            | "each"
            | "more"
            | "most"
            | "other"
            | "some"
            | "such"
            | "only"
            | "also"
            | "just"
            | "there"
            | "here"
            | "they"
            | "them"
            | "their"
            | "has"
            | "have"
            | "had"
            | "get"
            | "gets"
            | "got"
            | "per"
            | "via"
            | "one"
            | "two"
    )
}

/// A light suffix stemmer: enough that `flushed`, `flushes` and `flushing`
/// meet `flush`. It never shortens a word below three characters.
fn stem(word: &str) -> &str {
    const SUFFIXES: [&str; 10] = [
        "izations", "ization", "ations", "ation", "ings", "ing", "ed", "ies", "es", "s",
    ];
    if !word.is_ascii() {
        return word;
    }
    for suffix in SUFFIXES {
        if word.len() >= suffix.len() + 3 && word.ends_with(suffix) {
            return &word[..word.len() - suffix.len()];
        }
    }
    word
}

/// Sub-words of one text, lowercased and stemmed: split at every
/// non-alphanumeric character, at a lower-to-upper case change, and between
/// letters and digits.
fn sub_words(text: &str, mut each: impl FnMut(&str)) {
    let mut word = String::new();
    let mut prev: Option<char> = None;
    let mut flush = |word: &mut String| {
        if !word.is_empty() {
            each(stem(word));
            word.clear();
        }
    };
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            flush(&mut word);
            prev = None;
            continue;
        }
        if let Some(p) = prev {
            let lower_to_upper = p.is_lowercase() && c.is_uppercase();
            // `HTTPServer`: the last capital of a run starts the next word.
            let acronym_end = p.is_uppercase()
                && c.is_uppercase()
                && chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            let digit_edge = p.is_ascii_digit() != c.is_ascii_digit();
            if lower_to_upper || acronym_end || digit_edge {
                flush(&mut word);
            }
        }
        word.extend(c.to_lowercase());
        prev = Some(c);
    }
    flush(&mut word);
}

/// The distinct content terms of a query, in first-seen order.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    sub_words(query, |w| {
        if w.chars().count() >= 2
            && !is_stop_word(w)
            && out.len() < MAX_TERMS
            && !out.iter().any(|t| t == w)
        {
            out.push(w.to_string());
        }
    });
    out
}

/// Bit `i` set when the text contains `terms[i]` as a sub-word.
fn mask_of(text: &str, index: &HashMap<&str, u32>) -> u32 {
    let mut mask = 0u32;
    sub_words(text, |w| {
        if let Some(bit) = index.get(w) {
            mask |= 1 << bit;
        }
    });
    mask
}

fn weight_sum(mask: u32, weights: &[f64]) -> f64 {
    weights
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, w)| w)
        .sum()
}

fn is_comment_or_attribute(line: &str) -> bool {
    let t = line.trim_start();
    ["//", "#[", "#!", "/*", "*", "\"\"\"", "'''", "@"]
        .iter()
        .any(|p| t.starts_with(p))
}

fn is_container(kind: &str) -> bool {
    matches!(
        kind,
        "module" | "mod" | "impl" | "trait" | "class" | "interface" | "namespace"
    )
}

/// File text by 1-based line number. Sparse: a prose file arrives as
/// sections, and a section the index did not return is simply absent.
#[derive(Debug, Default, Clone)]
pub struct FileLines {
    lines: BTreeMap<u32, String>,
}

impl FileLines {
    /// Add `body`, whose first line is file line `start` (0 is read as 1).
    /// A line already present is kept unless the new text is longer: chunked
    /// prose sections overlap, and a chunk can begin mid-line.
    pub fn add(&mut self, start: u32, body: &str) {
        let start = start.max(1);
        for (i, text) in body.lines().enumerate() {
            let Some(line) = start.checked_add(i as u32) else {
                break;
            };
            match self.lines.get(&line) {
                Some(old) if old.len() >= text.len() => {}
                _ => {
                    self.lines.insert(line, text.to_string());
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn get(&self, line: u32) -> Option<&str> {
        self.lines.get(&line).map(String::as_str)
    }
}

/// Lines with at least one term, in line order, with their term masks.
fn matched_lines(file: &FileLines, index: &HashMap<&str, u32>) -> Vec<(u32, u32)> {
    file.lines
        .iter()
        .filter_map(|(&line, text)| {
            let mask = mask_of(text, index);
            (mask != 0).then_some((line, mask))
        })
        .collect()
}

struct Span {
    /// First line shown as part of the span: the top of its doc comment.
    top: u32,
    /// The declaration line.
    decl: u32,
    end: u32,
    score: f64,
}

fn pick_spans(
    file: &FileLines,
    symbols: &[Symbol],
    matched: &[(u32, u32)],
    index: &HashMap<&str, u32>,
    terms: usize,
    depth: &Depth,
) -> Vec<u32> {
    struct Candidate {
        top: u32,
        decl: u32,
        end: u32,
        mask: u32,
        name_mask: u32,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut df = vec![0u32; terms];
    for sym in symbols {
        if sym.start == 0 || file.get(sym.start).is_none() {
            continue;
        }
        let mut end = sym.end.max(sym.start);
        if is_container(&sym.kind) && end - sym.start > CONTAINER_LINES {
            end = sym.start;
        }
        let mut top = sym.start;
        while top > 1
            && file
                .get(top - 1)
                .is_some_and(|l| !l.trim().is_empty() && is_comment_or_attribute(l))
        {
            top -= 1;
        }
        let from = matched.partition_point(|(l, _)| *l < top);
        let to = matched.partition_point(|(l, _)| *l <= end);
        let mask = matched[from..to].iter().fold(0u32, |m, (_, x)| m | x);
        if mask == 0 {
            continue;
        }
        for (i, slot) in df.iter_mut().enumerate() {
            if mask & (1 << i) != 0 {
                *slot += 1;
            }
        }
        candidates.push(Candidate {
            top,
            decl: sym.start,
            end,
            mask,
            name_mask: mask_of(&sym.name, index),
        });
    }
    // A term in every span says little; one in a single span says a lot.
    let weights: Vec<f64> = df.iter().map(|&n| 1.0 / (2.0 + n as f64).ln()).collect();
    let mut spans: Vec<Span> = candidates
        .iter()
        .map(|c| {
            let length = (c.end - c.top + 1) as f64;
            let raw = weight_sum(c.mask, &weights)
                + 0.3 * c.mask.count_ones() as f64
                + weight_sum(c.name_mask & c.mask, &weights);
            Span {
                top: c.top,
                decl: c.decl,
                end: c.end,
                score: raw / (1.0 + 0.15 * (1.0 + length / 30.0).ln()),
            }
        })
        .collect();
    spans.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.decl.cmp(&b.decl))
    });
    let best = spans.first().map(|s| s.score).unwrap_or(0.0);
    let mut chosen: Vec<&Span> = Vec::new();
    for span in &spans {
        // Sorted by score: everything after the first weak span is weaker.
        if chosen.len() >= depth.spans || span.score < WEAK_SPAN * best {
            break;
        }
        if chosen
            .iter()
            .any(|c| span.top <= c.end && c.top <= span.end)
        {
            continue;
        }
        chosen.push(span);
    }
    let mut shown: Vec<u32> = Vec::new();
    for span in chosen {
        if (span.end - span.top + 1) as usize <= depth.span_lines {
            shown.extend(span.top..=span.end);
            continue;
        }
        let mut lines: Vec<u32> = vec![span.decl];
        let from = matched.partition_point(|(l, _)| *l < span.top);
        let to = matched.partition_point(|(l, _)| *l <= span.end);
        let mut by_weight: Vec<(u32, f64)> = matched[from..to]
            .iter()
            .map(|(l, m)| (*l, weight_sum(*m, &weights)))
            .collect();
        by_weight.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        for (line, _) in by_weight {
            // The matched line and the one after it: a condition and what
            // it does, a signature and its first statement.
            for l in [line, line + 1] {
                if lines.len() < depth.span_lines && l <= span.end && !lines.contains(&l) {
                    lines.push(l);
                }
            }
        }
        shown.extend(lines);
    }
    shown
}

fn pick_windows(matched: &[(u32, u32)], terms: usize, depth: &Depth) -> Vec<u32> {
    let mut df = vec![0u32; terms];
    for (_, mask) in matched {
        for (i, slot) in df.iter_mut().enumerate() {
            if mask & (1 << i) != 0 {
                *slot += 1;
            }
        }
    }
    let weights: Vec<f64> = df.iter().map(|&n| 1.0 / (2.0 + n as f64).ln()).collect();
    let mut scored: Vec<(f64, u32)> = matched
        .iter()
        .enumerate()
        .map(|(at, &(line, own))| {
            let mut seen = own;
            let mut i = at;
            while i > 0 && matched[i - 1].0 + WINDOW_REACH >= line {
                i -= 1;
                seen |= matched[i].1;
            }
            let mut j = at + 1;
            while j < matched.len() && matched[j].0 <= line + WINDOW_REACH {
                seen |= matched[j].1;
                j += 1;
            }
            let score = weight_sum(seen, &weights)
                + 0.5 * weight_sum(own, &weights)
                + 0.3 * seen.count_ones() as f64;
            (score, line)
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
    });
    let mut windows: Vec<(u32, u32)> = Vec::new();
    for (_, line) in scored {
        if windows.len() >= depth.windows {
            break;
        }
        let lo = line.saturating_sub(WINDOW_BEFORE).max(1);
        let hi = line.saturating_add(WINDOW_AFTER);
        if windows.iter().any(|(a, b)| lo <= *b && *a <= hi) {
            continue;
        }
        windows.push((lo, hi));
    }
    windows.into_iter().flat_map(|(lo, hi)| lo..=hi).collect()
}

/// The lines of `file` to show for `terms`, ascending. Empty when no line
/// contains a term.
pub fn pick(file: &FileLines, symbols: &[Symbol], terms: &[String], depth: &Depth) -> Vec<u32> {
    if terms.is_empty() || file.is_empty() {
        return Vec::new();
    }
    let index: HashMap<&str, u32> = terms
        .iter()
        .take(MAX_TERMS)
        .enumerate()
        .map(|(i, t)| (t.as_str(), i as u32))
        .collect();
    let matched = matched_lines(file, &index);
    if matched.is_empty() {
        return Vec::new();
    }
    let mut shown = if symbols.is_empty() {
        Vec::new()
    } else {
        pick_spans(file, symbols, &matched, &index, index.len(), depth)
    };
    if shown.is_empty() {
        shown = pick_windows(&matched, index.len(), depth);
    }
    shown.retain(|l| file.get(*l).is_some_and(|t| !t.trim().is_empty()));
    shown.sort_unstable();
    shown.dedup();
    shown
}

/// `shown` as `N: text` lines, dedented by their common indent and clipped
/// at `max_chars` characters. Line numbers carry the gaps.
pub fn render(file: &FileLines, shown: &[u32], max_chars: usize) -> String {
    let texts: Vec<(u32, &str)> = shown
        .iter()
        .filter_map(|&l| file.get(l).map(|t| (l, t.trim_end())))
        .collect();
    let indent = texts
        .iter()
        .map(|(_, t)| t.len() - t.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for (line, text) in texts {
        let body = if text.is_char_boundary(indent) {
            &text[indent..]
        } else {
            text.trim_start()
        };
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line.to_string());
        out.push_str(": ");
        if body.chars().count() > max_chars {
            out.extend(body.chars().take(max_chars));
            out.push('…');
        } else {
            out.push_str(body);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Prose: section-aware lines.
//
// The window picker above added one truth line in 54 docs queries for about
// 2.6 kB (docs/research/rc106-search-review.md, section 5 item 3): windows
// around single best lines spend their bytes on context and never say which
// section a line sits in, so "which release", "which report" and "when"
// questions lost the line that answers them: the heading.
//
// A prose file is cut into units (a paragraph, a list item, a table row, a
// heading). Each unit is scored by the query terms it contains, weighted by
// how rare each term is in the file, plus a smaller credit for terms in the
// units either side (proximity) and in its heading trail. The best units are
// shown as their first line and their best matching lines, under the
// innermost headings above them, until a byte budget is spent. A query term
// that occurs on at most [`RARE_LINES`] lines of the file and that no shown
// unit contains gets its first line from what is left of the budget.
// ---------------------------------------------------------------------------

/// Byte budget of a prose entry's lines, by the entry's position in the
/// reply. Prose has no definitions, so its depth is a budget, not a count of
/// spans. Entries after these keep the single cited line they already had.
///
/// Chosen by offline simulation over the rank eval's served replies (54 docs
/// and 72 code queries): three files at 2000/1200/800 bytes showed a truth
/// line for 36 of 54 docs queries, five files at 1600/1000/600/400/400 for
/// 37, and 250 bytes more for files six to ten for 39. Measured through
/// `xerj mcp` on the rank-eval node: 38 of 54 (31 before), 5.8 kB per docs
/// reply (6.1 kB before); code unchanged at 49 of 72.
pub const PROSE_BUDGETS: [usize; 10] = [1600, 1000, 600, 400, 400, 250, 250, 250, 250, 250];
/// Units shown at most per prose file.
const PROSE_UNITS: usize = 6;
/// Lines shown at most per unit (its first line, its best matching lines).
const UNIT_LINES: usize = 4;
/// Innermost headings shown above a unit.
const TRAIL_DEPTH: usize = 2;
/// A term on at most this many lines of the file is rare.
const RARE_LINES: usize = 2;
/// Weight of terms found only in the neighbouring units / the heading trail.
const NEAR_WEIGHT: f64 = 0.3;
const TRAIL_WEIGHT: f64 = 0.5;

/// ATX heading level (`#` .. `######` followed by a space), 0 otherwise.
pub fn heading_level(line: &str) -> usize {
    let t = line.trim_start();
    if line.len() - t.len() > 3 {
        return 0;
    }
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    let rest = &t[hashes..];
    if (1..=6).contains(&hashes) && rest.starts_with([' ', '\t']) && !rest.trim().is_empty() {
        hashes
    } else {
        0
    }
}

/// Does `line` begin a list item (`- `, `* `, `+ `, `1. `, `1) `)?
fn is_list_item(line: &str) -> bool {
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix(['-', '*', '+']) {
        return rest.starts_with(' ');
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &t[digits..];
    (1..=9).contains(&digits) && (rest.starts_with(". ") || rest.starts_with(") "))
}

/// Units of the present lines: `(first, last)` line numbers. A blank line or
/// a gap in the text ends a unit; a heading and a table row are units of
/// their own; a list item starts one and runs on over its continuation lines.
fn prose_units(file: &FileLines) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut open: Option<(u32, u32)> = None;
    for (&line, text) in &file.lines {
        let t = text.trim();
        let alone = heading_level(text) > 0 || t.starts_with('|');
        if let Some((first, last)) = open {
            if t.is_empty() || line != last + 1 || alone || is_list_item(text) {
                out.push((first, last));
                open = None;
            } else {
                open = Some((first, line));
                continue;
            }
        }
        if t.is_empty() {
            continue;
        }
        if alone {
            out.push((line, line));
        } else {
            open = Some((line, line));
        }
    }
    if let Some(unit) = open {
        out.push(unit);
    }
    out
}

/// Headings above `line` among `heads` (ascending `(line, level)`),
/// outermost first: the nearest heading, then the nearest one of a lower
/// level above that, and so on up to a level-1 heading.
fn heading_trail(heads: &[(u32, usize)], line: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut level = 7;
    let end = heads.partition_point(|(l, _)| *l < line);
    for &(l, lv) in heads[..end].iter().rev() {
        if lv < level {
            out.push(l);
            level = lv;
            if level == 1 {
                break;
            }
        }
    }
    out.reverse();
    out
}

/// Is the section that holds `line` known? True when a heading of level 1
/// or 2, or line 1, is reached by walking up the present lines without a
/// gap. A long file read in part can hold a matching paragraph without the
/// release or chapter heading it sits under; the caller then reads the
/// lines above it and picks again.
pub fn section_known(file: &FileLines, line: u32) -> bool {
    let mut l = line;
    loop {
        match file.get(l) {
            None => return false,
            Some(text) if (1..=2).contains(&heading_level(text)) => return true,
            Some(_) if l <= 1 => return true,
            Some(_) => l -= 1,
        }
    }
}

/// Rendered size of one prose line in bytes ([`render_prose`]).
fn line_cost(line: u32, text: &str, max_chars: usize) -> usize {
    let t = text.trim();
    let kept: usize = t.chars().take(max_chars).map(char::len_utf8).sum();
    let clipped = if t.chars().count() > max_chars { 3 } else { 0 };
    line.to_string().len() + 3 + kept + clipped
}

/// The lines of a prose `file` to show for `terms`, ascending, within
/// `budget` bytes of [`render_prose`] text. Empty when no line contains a
/// term.
pub fn pick_prose(file: &FileLines, terms: &[String], budget: usize, max_chars: usize) -> Vec<u32> {
    if terms.is_empty() || file.is_empty() || budget == 0 {
        return Vec::new();
    }
    let index: HashMap<&str, u32> = terms
        .iter()
        .take(MAX_TERMS)
        .enumerate()
        .map(|(i, t)| (t.as_str(), i as u32))
        .collect();
    let nterms = index.len();
    let masks: BTreeMap<u32, u32> = file
        .lines
        .iter()
        .map(|(&l, t)| (l, mask_of(t, &index)))
        .filter(|(_, m)| *m != 0)
        .collect();
    if masks.is_empty() {
        return Vec::new();
    }
    let mut df = vec![0usize; nterms];
    for &m in masks.values() {
        for (i, slot) in df.iter_mut().enumerate() {
            if m & (1 << i) != 0 {
                *slot += 1;
            }
        }
    }
    let weights: Vec<f64> = df
        .iter()
        .map(|&n| {
            if n == 0 {
                0.0
            } else {
                1.0 / (2.0 + n as f64).ln()
            }
        })
        .collect();
    let mask_at = |l: u32| masks.get(&l).copied().unwrap_or(0);
    let heads: Vec<(u32, usize)> = file
        .lines
        .iter()
        .filter_map(|(&l, t)| {
            let lv = heading_level(t);
            (lv > 0).then_some((l, lv))
        })
        .collect();
    let units = prose_units(file);
    let unit_masks: Vec<u32> = units
        .iter()
        .map(|&(a, b)| masks.range(a..=b).fold(0u32, |m, (_, x)| m | x))
        .collect();

    struct Unit {
        score: f64,
        first: u32,
        last: u32,
    }
    let mut scored: Vec<Unit> = Vec::new();
    for (i, &(first, last)) in units.iter().enumerate() {
        let own = unit_masks[i];
        if own == 0 {
            continue;
        }
        let mut near = 0u32;
        if i > 0 {
            near |= unit_masks[i - 1];
        }
        if let Some(next) = unit_masks.get(i + 1) {
            near |= next;
        }
        let trail = heading_trail(&heads, first)
            .into_iter()
            .fold(0u32, |m, l| m | mask_at(l));
        let length = (last - first + 1) as f64;
        let raw = weight_sum(own, &weights)
            + NEAR_WEIGHT * weight_sum(near & !own, &weights)
            + TRAIL_WEIGHT * weight_sum(trail & !own, &weights)
            + 0.3 * own.count_ones() as f64;
        scored.push(Unit {
            score: raw / (1.0 + 0.1 * (1.0 + length / 4.0).ln()),
            first,
            last,
        });
    }
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.first.cmp(&b.first))
    });

    let mut shown: Vec<u32> = Vec::new();
    let mut used = 0usize;
    // `false` when the line does not fit the budget.
    let mut add = |l: u32, shown: &mut Vec<u32>| -> bool {
        let Some(text) = file.get(l) else {
            return true;
        };
        if shown.contains(&l) || text.trim().is_empty() {
            return true;
        }
        let cost = line_cost(l, text, max_chars);
        if used + cost > budget {
            return false;
        }
        shown.push(l);
        used += cost;
        true
    };

    let best = scored.first().map(|u| u.score).unwrap_or(0.0);
    for unit in scored.iter().take(PROSE_UNITS) {
        // Sorted by score: everything after the first weak unit is weaker.
        if unit.score < WEAK_SPAN * best {
            break;
        }
        let trail = heading_trail(&heads, unit.first);
        let skip = trail.len().saturating_sub(TRAIL_DEPTH);
        for &h in &trail[skip..] {
            if !add(h, &mut shown) {
                break;
            }
        }
        let mut by_weight: Vec<(u32, f64)> = masks
            .range(unit.first..=unit.last)
            .map(|(&l, &m)| (l, weight_sum(m, &weights)))
            .collect();
        by_weight.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        // The unit's first line (the sentence or item it starts with), then
        // each matching line and the line after it.
        let mut lines: Vec<u32> = vec![unit.first];
        for (l, _) in by_weight {
            for x in [l, l + 1] {
                if x <= unit.last && !lines.contains(&x) {
                    lines.push(x);
                }
            }
        }
        lines.truncate(UNIT_LINES);
        lines.sort_unstable();
        for l in lines {
            if !add(l, &mut shown) {
                break;
            }
        }
    }
    // The rare-term floor: a term on one or two lines of the file is the
    // most specific thing the query said. When no unit above showed it, its
    // first line goes in with what is left of the budget. (Reserving it
    // first was measured: with the 250-byte budgets of entries six to ten it
    // displaced the unit that answered, 38 -> 37 of 54 docs queries.)
    for (bit, &n) in df.iter().enumerate() {
        if n == 0 || n > RARE_LINES {
            continue;
        }
        let covered = shown.iter().any(|l| mask_at(*l) & (1 << bit) != 0);
        if covered {
            continue;
        }
        if let Some((&l, _)) = masks.iter().find(|(_, m)| **m & (1 << bit) != 0) {
            add(l, &mut shown);
        }
    }
    shown.sort_unstable();
    shown
}

/// `shown` prose lines as `N: text`, each trimmed and clipped at
/// `max_chars` characters: prose indentation carries nothing worth bytes.
pub fn render_prose(file: &FileLines, shown: &[u32], max_chars: usize) -> String {
    let mut out = String::new();
    for &line in shown {
        let Some(text) = file.get(line) else {
            continue;
        };
        let t = text.trim();
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line.to_string());
        out.push_str(": ");
        if t.chars().count() > max_chars {
            out.extend(t.chars().take(max_chars));
            out.push('…');
        } else {
            out.push_str(t);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> FileLines {
        let mut f = FileLines::default();
        f.add(1, text);
        f
    }

    fn sym(name: &str, kind: &str, start: u32, end: u32) -> Symbol {
        Symbol {
            name: name.into(),
            kind: kind.into(),
            start,
            end,
        }
    }

    #[test]
    fn terms_split_identifiers_and_drop_glue_words() {
        assert_eq!(
            query_terms("What decides when writes get flushed? flush_doc_threshold HTTPServer v2"),
            [
                "decid",
                "writ",
                "flush",
                "doc",
                "threshold",
                "http",
                "server"
            ]
        );
        assert_eq!(
            query_terms("flushDocThreshold"),
            ["flush", "doc", "threshold"]
        );
        assert!(query_terms("the of and").is_empty());
    }

    const GATE: &str = "\
//! The decision gate.

/// Exit code for a run that needs a decision.
pub const EXIT_NEEDS_DECISION: i32 = 4;

/// Default threshold in minutes.
pub const DEFAULT_MAX_MINUTES: u64 = 10;

pub fn unrelated() {
    let a = 1;
    let b = 2;
    let c = 3;
    let d = 4;
    let e = 5;
}

/// Is the estimate over the threshold?
pub fn over_threshold(estimate: &Estimate, max_minutes: u64) -> bool {
    if max_minutes == 0 {
        return false;
    }
    let upper = estimate.upper_minutes();
    let noise = 1;
    let more = 2;
    upper > max_minutes as f64
}
";

    fn gate_symbols() -> Vec<Symbol> {
        vec![
            sym("EXIT_NEEDS_DECISION", "const", 4, 4),
            sym("DEFAULT_MAX_MINUTES", "const", 7, 7),
            sym("unrelated", "function", 9, 15),
            sym("over_threshold", "function", 18, 26),
        ]
    }

    #[test]
    fn a_question_shows_the_definitions_that_answer_it() {
        let f = file(GATE);
        let terms = query_terms("threshold in minutes and the exit code when it needs a decision");
        let shown = pick(&f, &gate_symbols(), &terms, &TIERS[0]);
        // Both constants with their doc comments, and the function.
        for line in [3, 4, 6, 7, 18] {
            assert!(shown.contains(&line), "line {line} missing from {shown:?}");
        }
        // The unrelated function contributes nothing.
        assert!(!shown.iter().any(|l| (9..=15).contains(l)), "{shown:?}");
        let text = render(&f, &shown, 160);
        assert!(
            text.contains("4: pub const EXIT_NEEDS_DECISION: i32 = 4;"),
            "{text}"
        );
        assert!(text.contains("18: pub fn over_threshold("), "{text}");
    }

    #[test]
    fn a_long_span_shows_its_declaration_and_best_lines_only() {
        let f = file(GATE);
        let terms = query_terms("estimate upper minutes");
        let depth = Depth {
            spans: 1,
            span_lines: 4,
            windows: 1,
        };
        let shown = pick(&f, &gate_symbols(), &terms, &depth);
        assert!(shown.len() <= 4, "{shown:?}");
        assert!(shown.contains(&18), "declaration line: {shown:?}");
        assert!(
            shown.contains(&22),
            "the line with all three terms: {shown:?}"
        );
    }

    #[test]
    fn an_identifier_finds_its_definition_through_sub_words() {
        let f = file(GATE);
        let shown = pick(
            &f,
            &gate_symbols(),
            &query_terms("DEFAULT_MAX_MINUTES"),
            &TIERS[2],
        );
        assert!(shown.contains(&7), "{shown:?}");
    }

    #[test]
    fn prose_gets_several_windows_not_one() {
        let mut text = String::new();
        for i in 1..=60 {
            match i {
                5 => text.push_str("The audit was completed in March.\n"),
                40 => text.push_str("The firm that ran the audit was Example LLP.\n"),
                _ => text.push_str("Filler sentence about nothing in particular.\n"),
            }
        }
        let f = file(&text);
        let shown = pick(
            &f,
            &[],
            &query_terms("when was the audit completed and which firm"),
            &TIERS[0],
        );
        assert!(shown.contains(&5) && shown.contains(&40), "{shown:?}");
        assert!(shown.len() <= 4 * 5, "{shown:?}");
    }

    #[test]
    fn symbols_that_match_nothing_fall_back_to_windows() {
        let f = file("// module note about retention\nfn a() {}\nfn b() {}\n");
        let symbols = vec![sym("a", "function", 2, 2), sym("b", "function", 3, 3)];
        // Line 1 is the doc comment of `a`, so the span path finds it; a
        // symbol-less match must still be found when no span has a term.
        let shown = pick(&f, &symbols[1..], &query_terms("retention"), &TIERS[0]);
        assert_eq!(shown.first(), Some(&1), "{shown:?}");
    }

    #[test]
    fn no_term_in_the_file_shows_nothing() {
        let f = file("fn a() {}\n");
        assert!(pick(&f, &[], &query_terms("zebra"), &TIERS[0]).is_empty());
        assert!(pick(&f, &[], &[], &TIERS[0]).is_empty());
    }

    #[test]
    fn sections_merge_by_line_and_keep_the_longer_text() {
        let mut f = FileLines::default();
        f.add(10, "tail of a line\nsecond");
        f.add(8, "eight\nnine\nthe whole tail of a line");
        assert_eq!(f.get(10), Some("the whole tail of a line"));
        assert_eq!(f.get(11), Some("second"));
        assert_eq!(f.get(9), Some("nine"));
        assert_eq!(f.get(12), None);
    }

    #[test]
    fn render_dedents_numbers_and_clips() {
        let f = file("fn a() {\n        let long = 1234567890;\n        b();\n}\n");
        assert_eq!(render(&f, &[2, 3], 10), "2: let long =…\n3: b();");
    }

    const NOTES: &str = "\
# Release notes

## [1.0.0-rc.16] - 2026-08-13

### Added

- **`xerj mcp` ships in the installed binary.** A complete, tested
  10-tool MCP server that no user could obtain is now a subcommand.
- The installer verifies checksums.

## [1.0.0-rc.15] - 2026-08-10

### Fixed

- A crash on empty folders.
- Unrelated wording in the help text, which is long enough to cost bytes
  when it is shown, and says nothing about the question at all.
";

    #[test]
    fn prose_shows_the_matching_item_under_its_heading_trail() {
        let f = file(NOTES);
        let terms = query_terms("which release first shipped the MCP server in the installer");
        let shown = pick_prose(&f, &terms, 1600, 160);
        // The release heading, its subsection, and the item that answers.
        for line in [3, 5, 7, 8] {
            assert!(shown.contains(&line), "line {line} missing from {shown:?}");
        }
        // The other release says nothing about it.
        assert!(!shown.iter().any(|l| (11..=17).contains(l)), "{shown:?}");
        let text = render_prose(&f, &shown, 160);
        assert!(
            text.contains("3: ## [1.0.0-rc.16] - 2026-08-13\n5: ### Added\n7: - **`xerj mcp`"),
            "{text}"
        );
        // Continuation lines are trimmed: prose indent is not worth bytes.
        assert!(text.contains("\n8: 10-tool MCP server"), "{text}");
    }

    #[test]
    fn prose_stays_inside_its_byte_budget() {
        let f = file(NOTES);
        let terms = query_terms("release installer MCP server crash folders help text wording");
        for budget in [40usize, 120, 300, 1600] {
            let shown = pick_prose(&f, &terms, budget, 160);
            let text = render_prose(&f, &shown, 160);
            // `render_prose` joins with one newline per line; the budget
            // counts `N: text` per line.
            assert!(
                text.len() <= budget + shown.len(),
                "{budget}: {} {text}",
                text.len()
            );
        }
        assert!(pick_prose(&f, &terms, 0, 160).is_empty());
    }

    #[test]
    fn a_rare_term_keeps_its_line_when_a_better_unit_takes_the_budget() {
        // Five lines say "retention policy" in long sentences, one short
        // line names the auditor. A budget too small for more than one
        // unit still shows the auditor's line.
        let mut text = String::new();
        for i in 0..5 {
            text.push_str(&format!(
                "The retention policy keeps audit logs for a long time, paragraph {i}, and the retention policy is reviewed.\n\n"
            ));
        }
        text.push_str("Auditor: Example LLP.\n");
        let f = file(&text);
        let terms = query_terms("retention policy audit auditor");
        let shown = pick_prose(&f, &terms, 140, 160);
        assert!(shown.contains(&11), "{shown:?}");
    }

    #[test]
    fn prose_units_split_at_items_rows_headings_and_gaps() {
        let mut f = file("# T\npara one\npara two\n- item\n  more\n| a | b |\n| c | d |\n\nlast\n");
        f.add(20, "after a gap");
        assert_eq!(
            prose_units(&f),
            vec![(1, 1), (2, 3), (4, 5), (6, 6), (7, 7), (9, 9), (20, 20)]
        );
    }

    #[test]
    fn headings_and_list_items_are_recognised() {
        assert_eq!(heading_level("## [1.0.0] - 2026"), 2);
        assert_eq!(heading_level("#hashtag"), 0);
        assert_eq!(heading_level("####### seven"), 0);
        assert_eq!(heading_level("    # indented code"), 0);
        assert!(is_list_item("- a") && is_list_item("12. b") && is_list_item("3) c"));
        assert!(!is_list_item("-- no") && !is_list_item("1.5 is a number"));
    }

    #[test]
    fn a_section_is_known_only_when_its_heading_was_read() {
        let mut f = FileLines::default();
        f.add(100, "## Release\ntext\nmore");
        f.add(500, "matching paragraph");
        assert!(section_known(&f, 102));
        assert!(!section_known(&f, 500));
        f.add(103, &"filler\n".repeat(397));
        assert!(section_known(&f, 500));
        // A file read from line 1 with no heading is known too.
        assert!(section_known(&file("a\nb\nc"), 3));
    }
}
