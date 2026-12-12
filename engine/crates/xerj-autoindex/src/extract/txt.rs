//! Plain text: prose files become one document record (title = first line, or
//! a frontmatter `title:`; body split into ~32KB sections); line-oriented
//! files become overlapping line-window chunks.
//!
//! ## Why line-oriented text is chunked, not emitted per line
//!
//! `extract_lines` used to emit ONE record per line. That makes BM25 nearly
//! useless for anything but exact-substring lookup: relevance is scored per
//! document, so a single line can only match when it literally contains the
//! query terms. A question phrased in its own words — the normal case for an
//! agent — matches nothing, because no single line carries all of it.
//!
//! Measured on this repository (234 files, 170k LOC + docs + 460 commit
//! messages), answering 8 "where/why is X" questions:
//!
//!   one record per line ....... 3/8 answers found
//!   40-line windows, 10 overlap 8/8 answers found
//!
//! The window carries enough surrounding context that a natural-language
//! query matches the region, and the overlap stops an answer from being split
//! across a boundary. `start_line` / `end_line` travel with each chunk so a
//! caller can jump straight to the source — the old per-line record only
//! carried an opaque byte locator.

use super::{
    emit_document_extra, ExtractStats, FieldOrigin, RawRecord, Sink, MAX_RECORDS_PER_FILE,
};
use anyhow::Result;
use serde_json::{Map, Value};
use std::io::Read;
use std::path::Path;

const TXT_CAP: u64 = 16 << 20;

/// Lines per chunk, and how many of them the next chunk repeats.  40/10 is the
/// configuration measured at 8/8 answer recall (see module docs); the overlap
/// is what keeps an answer that straddles a boundary retrievable from both
/// sides.
const CHUNK_LINES: usize = 40;
const CHUNK_OVERLAP: usize = 10;
/// Byte ceiling per chunk, so a file of very long lines cannot produce a
/// multi-megabyte record that would blow up `_source` on every hit. Stored
/// lines are split into pieces of at most this ceiling (see
/// `extract_lines`): the window holds CHUNK_LINES entries, so an uncut
/// line is what used to let the window reach 40 x MAX_LINE.
const CHUNK_MAX_BYTES: usize = 8 << 10;
/// Largest frontmatter block `split_frontmatter` will hand to the YAML parser.
/// The sniffer only routes frontmatter here when it closes inside its 8 KiB
/// prefix, so this bounds the parse locally rather than by that invariant.
const FRONTMATTER_MAX_BYTES: usize = 64 << 10;

/// `skill`: the logical file is an agent skill's `SKILL.md` ([`is_skill_file`]).
pub fn extract_prose(path: &Path, gzip: bool, skill: bool, sink: Sink) -> Result<ExtractStats> {
    extract_prose_with_name(path, path, gzip, skill, sink)
}

/// [`extract_prose`], preserving the logical filename so technical
/// documentation formats (`.rst`, `.adoc`/`.asciidoc`, `.org`, `.tex`) get
/// heading-aware section splitting even when reading content-addressed
/// snapshot blobs (#294). Markdown and plain-text files take the existing
/// paragraph-sectioning path unchanged.
pub fn extract_prose_with_name(
    path: &Path,
    logical: &Path,
    gzip: bool,
    skill: bool,
    sink: Sink,
) -> Result<ExtractStats> {
    let mut stats = ExtractStats::default();
    let Some(bytes) = super::read_whole(path, gzip, TXT_CAP)? else {
        stats.junk += 1;
        return Ok(stats);
    };
    let (text, _) = crate::sniff::decode_text(&bytes);
    let card = if skill { skill_card(&text) } else { None };
    let title = card
        .as_ref()
        .and_then(|c| c.name.clone())
        .or_else(|| prose_title(&text).map(|t| cap_title(&t)))
        .unwrap_or_else(|| {
            logical
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "untitled".into())
        });
    let extra = card.map(|c| c.fields()).unwrap_or_default();

    if let Some(markup) = doc_markup(logical) {
        if let Some(sections) = split_markup_sections(&text, markup, &title) {
            emit_markup_sections(sections, &extra, MAX_RECORDS_PER_FILE, sink, &mut stats);
            return Ok(stats);
        }
    }

    // #1941: a prose section's record must carry the file line it starts on,
    // or a hit has no line to cite (`guide.md:1` for a passage at line 245).
    // `body` below is `text.trim()`, so shift by the newlines the trim removed.
    let leading = &text[..text.len() - text.trim_start().len()];
    let base_line = 1 + leading.bytes().filter(|b| *b == b'\n').count() as u64;
    emit_document_extra(
        &title,
        &[],
        &extra,
        text.trim(),
        Some(base_line),
        MAX_RECORDS_PER_FILE,
        sink,
        &mut stats,
    );
    Ok(stats)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocMarkup {
    Rst,
    AsciiDoc,
    Org,
    Latex,
}

fn doc_markup(logical: &Path) -> Option<DocMarkup> {
    let name = logical.file_name()?.to_str()?.to_ascii_lowercase();
    let name = name.strip_suffix(".gz").unwrap_or(&name);
    let (_, ext) = name.rsplit_once('.')?;
    match ext {
        "rst" => Some(DocMarkup::Rst),
        "adoc" | "asciidoc" => Some(DocMarkup::AsciiDoc),
        "org" => Some(DocMarkup::Org),
        "tex" => Some(DocMarkup::Latex),
        _ => None,
    }
}

struct MarkupSection {
    title: String,
    headings: Vec<String>,
    body: String,
    start_line: u64,
    end_line: u64,
}

struct DetectedHeading {
    /// 0-based index of the first line belonging to this heading.
    start_idx: usize,
    level: usize,
    text: String,
}

fn is_rst_adornment(line: &str) -> Option<char> {
    let t = line.trim_end();
    if t.len() < 3 || t.starts_with([' ', '\t']) {
        return None;
    }
    let mut chars = t.chars();
    let first = chars.next()?;
    let valid = matches!(
        first,
        '=' | '-' | '~' | '^' | '"' | '+' | '#' | '*' | '`' | '\'' | ':' | '.' | '_'
    );
    (valid && chars.all(|c| c == first)).then_some(first)
}

fn detect_rst_headings(lines: &[&str]) -> Vec<DetectedHeading> {
    let mut out = Vec::new();
    let mut styles: Vec<(char, bool)> = Vec::new();
    let mut level_for = |style: (char, bool)| -> usize {
        if let Some(pos) = styles.iter().position(|&s| s == style) {
            pos + 1
        } else {
            styles.push(style);
            styles.len()
        }
    };
    let mut i = 0usize;
    while i < lines.len() {
        // Overline + title + underline.
        if i + 2 < lines.len() {
            if let (Some(top), Some(bot)) =
                (is_rst_adornment(lines[i]), is_rst_adornment(lines[i + 2]))
            {
                let title = lines[i + 1].trim();
                if top == bot
                    && !title.is_empty()
                    && is_rst_adornment(lines[i + 1]).is_none()
                    && lines[i + 2].trim_end().len() + 2 >= title.chars().count()
                {
                    let level = level_for((top, true));
                    out.push(DetectedHeading {
                        start_idx: i,
                        level,
                        text: cap_title(title),
                    });
                    i += 3;
                    continue;
                }
            }
        }
        // Title + underline.
        if i + 1 < lines.len() {
            let line = lines[i];
            let title = line.trim();
            if !title.is_empty()
                && !line.starts_with([' ', '\t'])
                && !title.starts_with(".. ")
                && is_rst_adornment(line).is_none()
            {
                if let Some(ch) = is_rst_adornment(lines[i + 1]) {
                    if lines[i + 1].trim_end().len() + 2 >= title.chars().count() {
                        let level = level_for((ch, false));
                        out.push(DetectedHeading {
                            start_idx: i,
                            level,
                            text: cap_title(title),
                        });
                        i += 2;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out
}

fn detect_asciidoc_headings(lines: &[&str]) -> Vec<DetectedHeading> {
    let mut out = Vec::new();
    let mut fence: Option<&'static str> = None;
    for (i, &line) in lines.iter().enumerate() {
        let t = line.trim_end();
        for marker in ["----", "....", "```"] {
            if t == marker || (marker == "```" && t.starts_with(marker)) {
                match fence {
                    None => fence = Some(marker),
                    Some(open) if open == marker => fence = None,
                    Some(_) => {}
                }
                break;
            }
        }
        if fence.is_some() {
            continue;
        }
        let level = line.bytes().take_while(|&b| b == b'=').count();
        if !(1..=6).contains(&level) {
            continue;
        }
        let rest = &line[level..];
        if !rest.starts_with([' ', '\t']) {
            continue;
        }
        let mut text = rest.trim();
        // Strip optional symmetric trailing `===`.
        if let Some(stripped) = text.strip_suffix(&"=".repeat(level)) {
            if stripped.ends_with([' ', '\t']) {
                text = stripped.trim();
            }
        }
        if !text.is_empty() {
            out.push(DetectedHeading {
                start_idx: i,
                level,
                text: cap_title(text),
            });
        }
    }
    out
}

fn detect_org_headings(lines: &[&str]) -> Vec<DetectedHeading> {
    let mut out = Vec::new();
    let mut in_block = false;
    for (i, &line) in lines.iter().enumerate() {
        let lower = line.trim().to_ascii_lowercase();
        if lower.starts_with("#+begin_src") || lower.starts_with("#+begin_example") {
            in_block = true;
            continue;
        }
        if lower.starts_with("#+end_src") || lower.starts_with("#+end_example") {
            in_block = false;
            continue;
        }
        if in_block {
            continue;
        }
        let level = line.bytes().take_while(|&b| b == b'*').count();
        if !(1..=6).contains(&level) {
            continue;
        }
        let rest = &line[level..];
        if !rest.starts_with([' ', '\t']) {
            continue;
        }
        let text = rest.trim();
        if !text.is_empty() {
            out.push(DetectedHeading {
                start_idx: i,
                level,
                text: cap_title(text),
            });
        }
    }
    out
}

fn parse_latex_heading(line: &str) -> Option<(usize, String)> {
    let t = line.trim_start();
    if t.starts_with('%') {
        return None;
    }
    const CMDS: &[(&str, usize)] = &[
        ("\\part", 1),
        ("\\chapter", 2),
        ("\\section", 3),
        ("\\subsection", 4),
        ("\\subsubsection", 5),
        ("\\paragraph", 6),
    ];
    for &(cmd, level) in CMDS {
        let Some(mut rest) = t.strip_prefix(cmd) else {
            continue;
        };
        if let Some(after_star) = rest.strip_prefix('*') {
            rest = after_star;
        }
        rest = rest.trim_start();
        // Skip optional short title `[...]`.
        if rest.starts_with('[') {
            let mut depth = 0usize;
            let mut end = None;
            for (idx, ch) in rest.char_indices() {
                match ch {
                    '[' => depth += 1,
                    ']' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            end = Some(idx + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            rest = rest[end?..].trim_start();
        }
        if !rest.starts_with('{') {
            continue;
        }
        let mut depth = 0usize;
        let mut close = None;
        for (idx, ch) in rest.char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = close?;
        let inner = rest[1..close].trim();
        if !inner.is_empty() {
            return Some((level, cap_title(inner)));
        }
    }
    None
}

fn detect_latex_headings(lines: &[&str]) -> Vec<DetectedHeading> {
    let mut out = Vec::new();
    let mut in_verbatim = false;
    for (i, &line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.contains("\\begin{verbatim}") || t.contains("\\begin{lstlisting}") {
            in_verbatim = true;
            continue;
        }
        if t.contains("\\end{verbatim}") || t.contains("\\end{lstlisting}") {
            in_verbatim = false;
            continue;
        }
        if in_verbatim {
            continue;
        }
        if let Some((level, text)) = parse_latex_heading(line) {
            out.push(DetectedHeading {
                start_idx: i,
                level,
                text,
            });
        }
    }
    out
}

/// Split a technical markup document (`.rst`, `.adoc`, `.org`, `.tex`) into
/// heading-delimited sections carrying accurate 1-based `start_line`/`end_line`
/// and hierarchical heading titles. Returns `None` when no headings are found.
fn split_markup_sections(
    text: &str,
    markup: DocMarkup,
    fallback_title: &str,
) -> Option<Vec<MarkupSection>> {
    let lines: Vec<&str> = text.lines().collect();
    let headings = match markup {
        DocMarkup::Rst => detect_rst_headings(&lines),
        DocMarkup::AsciiDoc => detect_asciidoc_headings(&lines),
        DocMarkup::Org => detect_org_headings(&lines),
        DocMarkup::Latex => detect_latex_headings(&lines),
    };
    if headings.is_empty() {
        return None;
    }

    let mut sections: Vec<MarkupSection> = Vec::new();
    let trim_slice = |start: usize, end: usize| -> Option<(String, u64, u64)> {
        let mut s = start;
        while s < end && lines[s].trim().is_empty() {
            s += 1;
        }
        let mut e = end;
        while e > s && lines[e - 1].trim().is_empty() {
            e -= 1;
        }
        if s >= e {
            return None;
        }
        Some((lines[s..e].join("\n"), (s + 1) as u64, e as u64))
    };

    // Optional preamble before the first heading.
    if headings[0].start_idx > 0 {
        if let Some((body, start_line, end_line)) = trim_slice(0, headings[0].start_idx) {
            let preamble_title = if markup == DocMarkup::Org {
                lines[..headings[0].start_idx]
                    .iter()
                    .find_map(|l| {
                        let t = l.trim();
                        if t.len() >= 8 && t[..8].eq_ignore_ascii_case("#+title:") {
                            let v = t[8..].trim();
                            (!v.is_empty()).then(|| cap_title(v))
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| fallback_title.to_string())
            } else {
                fallback_title.to_string()
            };
            sections.push(MarkupSection {
                title: preamble_title,
                headings: Vec::new(),
                body,
                start_line,
                end_line,
            });
        }
    }

    let mut stack: Vec<(usize, String)> = Vec::new();
    for (hi, h) in headings.iter().enumerate() {
        let end = headings
            .get(hi + 1)
            .map(|next| next.start_idx)
            .unwrap_or(lines.len());
        stack.retain(|(lvl, _)| *lvl < h.level);
        stack.push((h.level, h.text.clone()));
        let trail: Vec<String> = stack.iter().map(|(_, t)| t.clone()).collect();
        let title = cap_title(&trail.join(" / "));
        if let Some((body, start_line, end_line)) = trim_slice(h.start_idx, end) {
            sections.push(MarkupSection {
                title,
                headings: trail,
                body,
                start_line,
                end_line,
            });
        }
    }

    (!sections.is_empty()).then_some(sections)
}

fn emit_markup_sections(
    sections: Vec<MarkupSection>,
    extra: &Map<String, Value>,
    max_records: usize,
    sink: Sink,
    stats: &mut ExtractStats,
) {
    let mut expanded: Vec<(String, Vec<String>, String, u64, u64)> = Vec::new();
    for sec in sections {
        if sec.body.len() <= super::SECTION_CHARS {
            expanded.push((
                sec.title,
                sec.headings,
                sec.body,
                sec.start_line,
                sec.end_line,
            ));
            if expanded.len() > max_records {
                break;
            }
        } else {
            super::for_each_section_lined(&sec.body, &mut |sub, rel_line| {
                let start_line = sec.start_line + rel_line - 1;
                let span = sub.lines().count().max(1) as u64;
                let end_line = start_line + span - 1;
                expanded.push((
                    sec.title.clone(),
                    sec.headings.clone(),
                    sub,
                    start_line,
                    end_line,
                ));
                expanded.len() <= max_records
            });
            if expanded.len() > max_records {
                break;
            }
        }
    }
    if expanded.len() > max_records {
        expanded.truncate(max_records);
        stats.truncated = true;
    }
    let multi = expanded.len() > 1;
    for (i, (title, headings, body, start_line, end_line)) in expanded.into_iter().enumerate() {
        let mut fields = extra.clone();
        fields.insert("title".into(), Value::String(title));
        if !headings.is_empty() {
            fields.insert(
                "headings".into(),
                Value::Array(headings.into_iter().map(Value::String).collect()),
            );
        }
        if multi {
            fields.insert("section".into(), Value::Number((i as u64).into()));
        }
        fields.insert("start_line".into(), Value::Number(start_line.into()));
        fields.insert("end_line".into(), Value::Number(end_line.into()));
        fields.insert("body".into(), Value::String(body));
        stats.records += 1;
        if !sink(RawRecord {
            fields,
            locator: format!("s{i}"),
            group: None,
            origin: FieldOrigin::Extractor,
        }) {
            return;
        }
    }
}

/// The title of a prose document: the first non-blank line, unless the text
/// opens with a frontmatter block.
///
/// #2556: the sniffer routes frontmatter over a prose body here (#551), so for
/// every Jekyll/Hugo/Obsidian page the first line is the opening `---` and
/// every page was titled `---`. A frontmatter `title:` wins; without one, the
/// first line after the block. A bare `---` rule is never the title, even when
/// the leading block is not frontmatter we can parse. `None` when there is no
/// line to use.
fn prose_title(text: &str) -> Option<String> {
    let mut rest = text;
    if let Some((title, after)) = split_frontmatter(text) {
        if title.is_some() {
            return title;
        }
        rest = after;
    }
    rest.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && *l != "---")
        .map(str::to_string)
}

/// A prose title, at most 200 characters, with `…` when it was cut.
fn cap_title(t: &str) -> String {
    cap_chars(t, 200)
}

/// A SKILL.md `description` is stamped on every record of its file, so it is
/// bounded too: 1024 characters, the Agent Skills format's own limit.
const DESCRIPTION_MAX_CHARS: usize = 1024;

/// `t`, at most `max` characters, with `…` when it was cut.
fn cap_chars(t: &str, max: usize) -> String {
    let mut s: String = t.chars().take(max).collect();
    if s.len() < t.len() {
        s.push('…');
    }
    s
}

/// Splits a leading frontmatter block off `text`: its `title:` (whitespace
/// collapsed, `None` when absent or blank) and the text after the closing
/// fence. See [`frontmatter`] for what counts as a block.
fn split_frontmatter(text: &str) -> Option<(Option<String>, &str)> {
    let (map, rest) = frontmatter(text)?;
    Some((frontmatter_line(&map, "title"), rest))
}

/// Splits a leading frontmatter block off `text`: its YAML mapping and the
/// text after the closing fence. The block must parse as a YAML mapping, so
/// prose between two `---` rules is not frontmatter.
fn frontmatter(text: &str) -> Option<(serde_yaml::Mapping, &str)> {
    let (block, rest) = frontmatter_block(text)?;
    // #3157: an over-budget block is not frontmatter, same as a block
    // strict YAML refuses.
    if matches!(
        crate::yaml_budget::check_yaml_node_budget(
            block,
            crate::yaml_budget::yaml_node_budget(block)
        ),
        crate::yaml_budget::YamlBudgetOutcome::OverBudget
    ) {
        return None;
    }
    let serde_yaml::Value::Mapping(map) = serde_yaml::from_str(block).ok()? else {
        return None;
    };
    Some((map, rest))
}

/// Splits a leading fenced block off `text`, unparsed: the text between the
/// fences and the text after the closing one. The fences follow the sniffer's
/// #551 lookahead (first non-blank line `---`, next `---` line closes it); the
/// block must be at most `FRONTMATTER_MAX_BYTES`.
fn frontmatter_block(text: &str) -> Option<(&str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let mut offset = 0;
    loop {
        let line = lines.next()?;
        offset += line.len();
        if !line.trim().is_empty() {
            if line.trim() != "---" {
                return None;
            }
            break;
        }
    }
    let block_start = offset;
    for line in lines {
        let line_start = offset;
        if line_start - block_start > FRONTMATTER_MAX_BYTES {
            return None;
        }
        offset += line.len();
        if line.trim() == "---" {
            return Some((&text[block_start..line_start], &text[offset..]));
        }
    }
    None
}

/// A frontmatter key as one line of text: a string, number or bool (`title:
/// 1984` is a YAML number, still a title), whitespace collapsed. `None` when
/// the key is absent, not a scalar, or blank.
fn frontmatter_line(map: &serde_yaml::Mapping, key: &str) -> Option<String> {
    map.get(key)
        .and_then(|v| match v {
            serde_yaml::Value::String(s) => Some(s.clone()),
            serde_yaml::Value::Number(n) => Some(n.to_string()),
            serde_yaml::Value::Bool(b) => Some(b.to_string()),
            _ => None,
        })
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
}

/// `s` cut to at most `max` bytes, on a char boundary.
fn truncate_to_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `s` split into pieces of at most `max` bytes, each on a char boundary.
/// An oversize line is split, never truncated, so every byte of it stays
/// searchable. The cut reuses [`truncate_to_bytes`]; a piece is never empty
/// while bytes remain, since a single char wider than `max` is kept whole
/// rather than stalling the split.
fn split_to_bytes(mut s: &str, max: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    while s.len() > max {
        let mut piece = truncate_to_bytes(s, max);
        if piece.is_empty() {
            piece = &s[..s.chars().next().unwrap().len_utf8()];
        }
        pieces.push(piece);
        s = &s[piece.len()..];
    }
    if !s.is_empty() {
        pieces.push(s);
    }
    pieces
}

/// Whether `logical` is an agent skill's definition file. Skill loaders read a
/// file named exactly `SKILL.md`; the name is the logical one, never the
/// content path, which can be a snapshot blob (#294).
pub(crate) fn is_skill_file(logical: &Path) -> bool {
    logical.file_name().is_some_and(|n| n == "SKILL.md")
}

/// The logical file name when it names a Markdown file (`.md`, `.markdown`,
/// `.mdx`), for [`extract_lines`]' window titles.
pub(crate) fn markdown_name(logical: &Path) -> Option<&str> {
    let name = logical.file_name()?.to_str()?;
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    matches!(ext.as_str(), "md" | "markdown" | "mdx").then_some(name)
}

/// #2644: what a SKILL.md's frontmatter says the skill is. An agent with
/// hundreds of skills finds one by what it is for, and two keys already say
/// that: `name` and `description`. Without them as fields, a prose SKILL.md was
/// titled by the first line after its frontmatter and a line-window one had no
/// title at all.
struct SkillCard {
    name: Option<String>,
    description: Option<String>,
}

impl SkillCard {
    /// The fields every record of the file carries: `title` from `name`, and
    /// `description`. A key the frontmatter does not have adds nothing.
    fn fields(self) -> Map<String, Value> {
        let mut fields = Map::new();
        if let Some(name) = self.name {
            fields.insert("title".into(), Value::String(name));
        }
        if let Some(description) = self.description {
            fields.insert("description".into(), Value::String(description));
        }
        fields
    }
}

/// The skill card in `text`'s frontmatter. `None` when there is no
/// frontmatter, or it has neither key as a non-blank scalar.
///
/// A block strict YAML refuses is still a skill's frontmatter to the loaders
/// that read it: an `argument-hint: [path] [--dry-run]` line, which 3 of 78
/// skills in one real library carry, is two flow sequences on one line and a
/// YAML syntax error. For such a block the two keys are read from their own
/// lines ([`loose_line`]). A leading byte-order mark, which a Windows editor
/// may write, is skipped here only, so no other file's title changes.
fn skill_card(text: &str) -> Option<SkillCard> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (block, _) = frontmatter_block(text)?;
    // #3157: an over-budget block is treated exactly like one strict YAML
    // refuses, so the two keys are read from their own lines.
    let over_budget = matches!(
        crate::yaml_budget::check_yaml_node_budget(
            block,
            crate::yaml_budget::yaml_node_budget(block)
        ),
        crate::yaml_budget::YamlBudgetOutcome::OverBudget
    );
    let parsed = (!over_budget).then(|| serde_yaml::from_str(block));
    let card = match parsed {
        Some(Ok(serde_yaml::Value::Mapping(map))) => SkillCard {
            name: frontmatter_line(&map, "name"),
            description: frontmatter_line(&map, "description"),
        },
        Some(Ok(_)) => return None,
        _ => SkillCard {
            name: loose_line(block, "name"),
            description: loose_line(block, "description"),
        },
    };
    let card = SkillCard {
        name: card.name.map(|n| cap_title(&n)),
        description: card
            .description
            .map(|d| cap_chars(&d, DESCRIPTION_MAX_CHARS)),
    };
    (card.name.is_some() || card.description.is_some()).then_some(card)
}

/// `key`'s value in a frontmatter block YAML refused, when it is written on
/// one top-level line: plain, or wrapped in one pair of quotes. A block
/// scalar (`>`, `|`), a flow collection, an anchor or a tag is not guessed at,
/// and neither is a quoted value with an escape in it, nor one continued on
/// an indented line. Whitespace collapsed; `None` when blank.
fn loose_line(block: &str, key: &str) -> Option<String> {
    let mut lines = block.lines();
    let value = loop {
        let line = lines.next()?;
        if let Some(v) = line.strip_prefix(key).and_then(|r| r.strip_prefix(':')) {
            break v.trim();
        }
    };
    if lines
        .next()
        .is_some_and(|n| n.starts_with([' ', '\t']) && !n.trim().is_empty())
    {
        return None;
    }
    let value = if let Some(q) = value.strip_prefix('\'') {
        q.strip_suffix('\'')?.replace("''", "'")
    } else if let Some(q) = value.strip_prefix('"') {
        let q = q.strip_suffix('"')?;
        if q.contains('\\') {
            return None;
        }
        q.to_string()
    } else {
        if value.starts_with(['>', '|', '[', '{', '&', '*', '!', '#']) {
            return None;
        }
        value.split(" #").next().unwrap_or_default().to_string()
    };
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!value.is_empty()).then_some(value)
}

/// The skill card of a SKILL.md read as line windows. The windows stream, so
/// the frontmatter is read first from the head of the file: as much as the
/// longest block [`frontmatter`] accepts, plus room for the fences. Each line
/// is decoded on its own, as the windows decode theirs, so one Latin-1 byte
/// further down cannot re-decode the frontmatter as Windows-1252. The head
/// is read whole even when `limit_bytes` bounds a sampling pass.
fn skill_card_from_head(path: &Path, gzip: bool) -> Result<Option<SkillCard>> {
    let mut head = Vec::new();
    super::open_reader(path, gzip, Some(FRONTMATTER_MAX_BYTES as u64 + 8192))?
        .read_to_end(&mut head)?;
    let text: String = head
        .split_inclusive(|b| *b == b'\n')
        .map(|line| crate::sniff::decode_text(line).0)
        .collect();
    Ok(skill_card(&text))
}

/// `skill`: the logical file is an agent skill's `SKILL.md` ([`is_skill_file`]);
/// every window then carries its [`SkillCard`] fields.
///
/// `markdown`: the logical file name when the file is Markdown. Each window
/// then carries a `title`: the file name's words and the heading trail in
/// force at the window's first line ([`MarkdownTrail`]).
pub fn extract_lines(
    path: &Path,
    gzip: bool,
    limit_bytes: Option<u64>,
    skill: bool,
    markdown: Option<&str>,
    sink: Sink,
) -> Result<ExtractStats> {
    let extra = if skill {
        skill_card_from_head(path, gzip)?
            .map(SkillCard::fields)
            .unwrap_or_default()
    } else {
        Map::new()
    };
    let mut r = super::open_reader(path, gzip, limit_bytes)?;
    let mut stats = ExtractStats::default();
    let mut offset = 0u64;
    let mut buf: Vec<u8> = Vec::new();

    // Sliding window over the file's lines.  Each entry carries the line's
    // text, its 1-based line number, and the byte offset it started at (the
    // offset of the window's first line becomes the chunk locator, so ids stay
    // stable across re-runs exactly like the old per-line records did).
    //
    // Blank lines are kept INSIDE a window as empty entries (#3333): a
    // record's `text` then holds every line of `start_line..=end_line`, so
    // line `i` of the text is file line `start_line + i`. Dropping them stored
    // 40 lines for a 1..=42 span, and every citation below a blank line was
    // off by the blanks above it. A window never starts or ends on a blank
    // line, and the 40-line / 10-overlap sizes still count non-blank lines, so
    // chunk boundaries and locators stay the ones a blank-dropping run chose.
    let mut window: Vec<WindowLine> = Vec::with_capacity(CHUNK_LINES);
    let mut filled = 0usize;
    let mut line_no = 0usize;
    let mut stopped = false;
    let mut trail = markdown.map(MarkdownTrail::new);

    loop {
        buf.clear();
        let n = super::jsonl::read_capped_line(&mut r, &mut buf)?;
        if n == 0 {
            break;
        }
        let start = offset;
        offset += n as u64;
        line_no += 1;
        let (line, encoding) = crate::sniff::decode_text(&buf);
        // A Windows-1252 decode maps every raw byte to exactly one char (a
        // high byte grows to 2-3 UTF-8 bytes); a UTF-8 decode keeps the raw
        // bytes. Piece offsets below must count raw bytes, not decoded ones.
        let one_byte_per_char = encoding == crate::sniff::WINDOWS_1252_LOSSY;
        let line = line.trim_end_matches(['\n', '\r']);
        let blank = line.trim().is_empty();
        let context = trail.as_mut().map(|t| t.advance(line));
        if blank && window.is_empty() {
            continue;
        }
        // B8: a stored line used to be kept whole up to MAX_LINE (16 MiB),
        // so the 40-line window could reach 640 MiB, and the first line of
        // a chunk was emitted whole however long it was. Splitting each
        // oversize line into <=8 KiB pieces keeps the window at most
        // 40 x 8 KiB and no chunk over the cap, without dropping any bytes:
        // every piece keeps the line's number, and its byte offset advances
        // by the piece's RAW length so the chunk locator points at the raw
        // byte the piece starts on and stays inside its own line. Advancing
        // by the decoded length let the tail of a long Windows-1252 line
        // claim the next line's offset, so two chunks shared one doc id.
        if blank {
            window.push(WindowLine {
                text: String::new(),
                line: line_no,
                byte: start,
                blank: true,
                context,
            });
            continue;
        }
        let mut piece_start = start;
        for piece in split_to_bytes(line, CHUNK_MAX_BYTES) {
            window.push(WindowLine {
                text: piece.to_string(),
                line: line_no,
                byte: piece_start,
                blank: false,
                context: context.clone(),
            });
            piece_start += if one_byte_per_char {
                piece.chars().count()
            } else {
                piece.len()
            } as u64;
            filled += 1;
            if filled >= CHUNK_LINES {
                let ok = flush_window(&mut window, &extra, false, &mut stats, sink);
                filled = window.iter().filter(|l| !l.blank).count();
                if !ok {
                    stopped = true;
                    break;
                }
            }
        }
        if stopped {
            break;
        }
    }
    // Trailing partial window (also the whole-file case for short files).
    if !stopped {
        flush_window(&mut window, &extra, true, &mut stats, sink);
    }
    Ok(stats)
}

/// One buffered line of an [`extract_lines`] window.
struct WindowLine {
    text: String,
    /// 1-based file line.
    line: usize,
    /// Byte offset the line starts at.
    byte: u64,
    blank: bool,
    /// Markdown only: the window title for a window starting here.
    context: Option<std::rc::Rc<str>>,
}

/// The heading trail of a Markdown file, line by line.
///
/// A 40-line window usually starts inside a section, so its text does not
/// hold the heading that says what the section is about, and no window holds
/// the file's name. Documentation search indexes the page title and heading
/// hierarchy as short fields beside the content for this reason (DocSearch's
/// `hierarchy.lvl0..lvl6` records; approach only, no code borrowed). A
/// window's `title` is `<file name words> / <h1> / <h2> / ...` as in force
/// at its first line; ATX headings inside fenced code blocks do not count.
///
/// The field only ranks where the dataset maps `title` as `text` (inference
/// decides; a corpus whose sampled titles are short file names maps it
/// `keyword`, and there the trail is stored but inert).
struct MarkdownTrail {
    stem: String,
    headings: Vec<(usize, String)>,
    fence: Option<&'static str>,
    current: std::rc::Rc<str>,
}

impl MarkdownTrail {
    fn new(name: &str) -> Self {
        let stem = name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(name)
            .rsplit_once('.')
            .map_or(name, |(stem, _)| stem);
        let stem = stem
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let current = std::rc::Rc::from(stem.as_str());
        Self {
            stem,
            headings: Vec::new(),
            fence: None,
            current,
        }
    }

    /// The title in force at `line` (a heading line starts its own section).
    fn advance(&mut self, line: &str) -> std::rc::Rc<str> {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        for marker in ["```", "~~~"] {
            if indent <= 3 && t.starts_with(marker) {
                match self.fence {
                    None => self.fence = Some(marker),
                    Some(open) if open == marker => self.fence = None,
                    Some(_) => {}
                }
                return self.current.clone();
            }
        }
        if self.fence.is_some() || indent > 3 {
            return self.current.clone();
        }
        let level = t.bytes().take_while(|&b| b == b'#').count();
        if !(1..=6).contains(&level) {
            return self.current.clone();
        }
        let rest = &t[level..];
        if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
            return self.current.clone();
        }
        let text = rest.trim().trim_end_matches('#').trim();
        let text: String = text.chars().take(200).collect();
        self.headings.retain(|(l, _)| *l < level);
        if !text.is_empty() {
            self.headings.push((level, text));
        }
        let mut title = self.stem.clone();
        for (_, h) in &self.headings {
            if !title.is_empty() {
                title.push_str(" / ");
            }
            title.push_str(h);
        }
        self.current = std::rc::Rc::from(title.as_str());
        self.current.clone()
    }
}

/// Index of the first of the last `keep` non-blank lines in `window[..end]`
/// (`end` when `keep` is 0).
fn tail_start(window: &[WindowLine], end: usize, keep: usize) -> usize {
    if keep == 0 {
        return end;
    }
    let mut seen = 0usize;
    for i in (0..end).rev() {
        if !window[i].blank {
            seen += 1;
            if seen == keep {
                return i;
            }
        }
    }
    0
}

/// Emit the window's leading lines as one record, up to `CHUNK_MAX_BYTES`,
/// then drop the non-overlapping prefix of what was emitted.  `drain` (end of
/// file) keeps emitting until every buffered line is in a record.  Returns
/// false when the sink asks us to stop.
///
/// Only lines that made it into the record may be dropped: when the byte cap
/// cuts the window short, the lines past the cut stay buffered and lead the
/// next record.  Dropping `window.len() - CHUNK_OVERLAP` lines regardless lost
/// every line between the cut and the overlap tail — one long line among
/// short ones made up to 29 neighbours unsearchable — and reported an
/// `end_line` the record's text did not reach.
fn flush_window(
    window: &mut Vec<WindowLine>,
    extra: &Map<String, Value>,
    drain: bool,
    stats: &mut ExtractStats,
    sink: Sink,
) -> bool {
    loop {
        // A record never starts on a blank line.
        let lead = window.iter().take_while(|l| l.blank).count();
        window.drain(..lead);
        if window.is_empty() {
            return true;
        }
        let mut used = 0usize;
        let mut taken = 0usize;
        for l in window.iter() {
            if used > 0 && used + l.text.len() + 1 > CHUNK_MAX_BYTES {
                break;
            }
            used += l.text.len() + 1;
            taken += 1;
        }
        // ...nor ends on one: `end_line` is the last non-blank line taken.
        // `window[0]` is non-blank, so there always is one.
        let last = (0..taken).rev().find(|&i| !window[i].blank).unwrap_or(0);
        let emitted = last + 1;
        let mut text = String::with_capacity(used);
        for (i, l) in window[..emitted].iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(&l.text);
        }
        let start_line = window[0].line;
        let start_byte = window[0].byte;
        let end_line = window[last].line;

        let mut ok = true;
        if !text.trim().is_empty() {
            let mut fields = extra.clone();
            // A skill card's `title` (its `name`) wins over the trail.
            if let Some(title) = window[0].context.as_deref().filter(|t| !t.is_empty()) {
                fields
                    .entry("title")
                    .or_insert_with(|| Value::String(title.to_string()));
            }
            fields.insert("text".into(), Value::String(text));
            fields.insert(
                "start_line".into(),
                Value::Number((start_line as u64).into()),
            );
            fields.insert("end_line".into(), Value::Number((end_line as u64).into()));
            stats.records += 1;
            ok = sink(RawRecord {
                fields,
                locator: format!("b{start_byte}"),
                group: None,
                // text/start_line/end_line describe this chunker, not the file.
                origin: FieldOrigin::Extractor,
            });
        }
        let nonblank = window[..emitted].iter().filter(|l| !l.blank).count();
        if taken == window.len() {
            if drain {
                window.clear();
            } else {
                let from = tail_start(window, emitted, CHUNK_OVERLAP.min(nonblank));
                window.drain(..from);
            }
            return ok;
        }
        // Cut short by the byte cap: keep the overlap tail of what was
        // emitted plus everything after it.  At least one non-blank line is
        // always dropped, so a run of oversized lines still advances.
        let from = tail_start(window, emitted, CHUNK_OVERLAP.min(nonblank - 1));
        window.drain(..from);
        if !drain || !ok {
            return ok;
        }
    }
}

#[cfg(test)]
mod chunk_tests {
    use super::*;
    use std::io::Write;

    /// Each Markdown window is titled with the file name's words and the
    /// heading trail in force at its first line; a `#` line inside a fenced
    /// block is not a heading; a plain text file gets no title.
    #[test]
    fn markdown_windows_carry_the_file_name_and_heading_trail() {
        let dir = std::env::temp_dir().join(format!("xerj-md-trail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("blob");
        let mut text =
            String::from("# Hybrid search\n\nIntro.\n\n## Fusion\n\n```sh\n# not a heading\n```\n");
        for i in 0..60 {
            text.push_str(&format!("fusion line {i}\n"));
        }
        text.push_str("### When kNN alone is better\n");
        for i in 0..60 {
            text.push_str(&format!("knn line {i}\n"));
        }
        text.push_str("## Next\n");
        for i in 0..80 {
            text.push_str(&format!("next line {i}\n"));
        }
        std::fs::write(&p, &text).unwrap();
        let titled = |name: Option<&str>| {
            let mut out = Vec::new();
            let mut sink = |r: RawRecord| {
                out.push((
                    r.fields["start_line"].as_u64().unwrap(),
                    r.fields
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                ));
                true
            };
            extract_lines(&p, false, None, false, name, &mut sink).unwrap();
            out
        };
        let md = titled(markdown_name(Path::new("docs/recipes/hybrid-search.md")));
        assert_eq!(
            md[0],
            (1, Some("hybrid search / Hybrid search".to_string()))
        );
        let lines: Vec<&str> = text.lines().collect();
        for (start, title) in &md {
            let title = title.as_deref().unwrap();
            let line = lines[*start as usize - 1];
            let want = if line.starts_with("knn") || line.starts_with("### When") {
                "hybrid search / Hybrid search / Fusion / When kNN alone is better"
            } else if line.starts_with("next") || line.starts_with("## Next") {
                "hybrid search / Hybrid search / Next"
            } else if line.starts_with("fusion") {
                "hybrid search / Hybrid search / Fusion"
            } else {
                continue;
            };
            assert_eq!(title, want, "window at line {start}: {line}");
        }
        assert!(md
            .iter()
            .any(|(_, t)| t.as_deref().unwrap().ends_with("/ Next")));
        assert!(titled(None).iter().all(|(_, t)| t.is_none()));
        assert_eq!(markdown_name(Path::new("notes.txt")), None);
        assert_eq!(markdown_name(Path::new("README.MD")), Some("README.MD"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn run(lines: &[&str]) -> Vec<(String, u64, u64, String)> {
        let dir = std::env::temp_dir().join(format!("xerj-chunk-{}", lines.len()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.txt");
        let mut f = std::fs::File::create(&p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        drop(f);
        let mut out = Vec::new();
        {
            let mut sink = |r: RawRecord| {
                out.push((
                    r.fields["text"].as_str().unwrap().to_string(),
                    r.fields["start_line"].as_u64().unwrap(),
                    r.fields["end_line"].as_u64().unwrap(),
                    r.locator.clone(),
                ));
                true
            };
            extract_lines(&p, false, None, false, None, &mut sink).unwrap();
        }
        let _ = std::fs::remove_file(&p);
        out
    }

    #[test]
    fn short_file_is_one_chunk_covering_every_line() {
        let lines: Vec<String> = (1..=10).map(|i| format!("line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let out = run(&refs);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].1, out[0].2), (1, 10));
        assert!(out[0].0.contains("line 1") && out[0].0.contains("line 10"));
    }

    /// The property that fixed retrieval: consecutive chunks OVERLAP, so an
    /// answer straddling a boundary is findable from either side.
    #[test]
    fn consecutive_chunks_overlap_by_the_configured_amount() {
        let lines: Vec<String> = (1..=100).map(|i| format!("line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let out = run(&refs);
        assert!(out.len() >= 2, "100 lines must produce several chunks");
        for w in out.windows(2) {
            let (_, _s0, e0, _) = &w[0];
            let (_, s1, _, _) = &w[1];
            assert!(
                s1 <= e0,
                "chunk {s1} must start at/before previous end {e0}"
            );
            let repeated = e0 - s1 + 1;
            assert_eq!(
                repeated as usize, CHUNK_OVERLAP,
                "expected {CHUNK_OVERLAP} repeated lines across the boundary"
            );
        }
    }

    #[test]
    fn every_line_appears_in_some_chunk() {
        let lines: Vec<String> = (1..=95).map(|i| format!("unique{i}")).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let out = run(&refs);
        for i in 1..=95 {
            let tok = format!("unique{i}");
            assert!(
                out.iter()
                    .any(|(t, _, _, _)| t.split('\n').any(|l| l == tok)),
                "line {i} lost"
            );
        }
    }

    #[test]
    fn line_numbers_are_one_based_and_ordered() {
        let lines: Vec<String> = (1..=60).map(|i| format!("l{i}")).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let out = run(&refs);
        assert_eq!(out[0].1, 1, "first chunk starts at line 1, not 0");
        for (_, s, e, _) in &out {
            assert!(s <= e);
        }
    }

    /// B8: the line window holds up to CHUNK_LINES lines, and each line is
    /// capped only by MAX_LINE (16 MiB), so the window itself can reach
    /// 40 * 16 MiB = 640 MiB. The first line of a chunk is also emitted
    /// whole however long it is, so one oversize line becomes one oversize
    /// record. Chunks must stay within the byte cap.
    #[test]
    fn a_window_of_oversize_lines_stays_within_the_chunk_byte_cap() {
        let long = "x".repeat(1 << 20);
        let lines: Vec<&str> = (0..40).map(|_| long.as_str()).collect();
        let out = run(&lines);
        assert!(!out.is_empty(), "oversize lines must still chunk");
        for (t, _, _, _) in &out {
            assert!(
                t.len() <= CHUNK_MAX_BYTES,
                "chunk of {} bytes exceeds the cap",
                t.len()
            );
        }
        assert_eq!(out[0].1, 1, "chunking starts at line 1");
        assert_eq!(
            out.last().unwrap().2,
            40,
            "every line is still covered by some chunk"
        );
    }

    /// FAIL-BEFORE (review): an oversize line was truncated to its first
    /// 8 KiB, so everything past that was dropped and unsearchable. The
    /// line is split into <=8 KiB pieces instead, so the tail of a 28 KiB
    /// line must show up in some chunk, with the line's own number on it.
    /// The cut at 8192 falls inside a multi-byte char, so the split must
    /// land on a char boundary, never a replacement char.
    #[test]
    fn oversize_line_is_split_not_truncated_so_its_tail_stays_searchable() {
        let mut long = "a".repeat(CHUNK_MAX_BYTES - 1);
        long.push_str(&"é".repeat(10));
        long.push_str(&"x".repeat(20_000));
        long.push_str("TAILMARKER");
        let out = run(&[long.as_str()]);
        assert!(!out.is_empty(), "an oversize line must still chunk");
        for (t, s, e, _) in &out {
            assert!(
                t.len() <= CHUNK_MAX_BYTES,
                "chunk of {} bytes exceeds the cap",
                t.len()
            );
            assert_eq!(
                (*s, *e),
                (1, 1),
                "every piece of the split line keeps its line number"
            );
            assert!(
                !t.contains('\u{FFFD}'),
                "a split must land on a char boundary, not mid-char"
            );
        }
        assert!(
            out.iter().any(|(t, _, _, _)| t.contains("TAILMARKER")),
            "the last bytes of the long line must show up in some chunk"
        );
        assert!(
            out.iter().any(|(t, _, _, _)| t.contains('é')),
            "multi-byte chars must survive the split intact"
        );
    }

    /// FAIL-BEFORE (review of #3213): a piece's byte offset advanced by the
    /// DECODED length, but a non-UTF-8 line is decoded as Windows-1252, where
    /// every high byte grows to 2 UTF-8 bytes. The tail piece of line 1 then
    /// claimed raw offset 8192, which is where line 2 really starts, so both
    /// chunks got locator `b8192`, the same doc id, and the tail of line 1 was
    /// overwritten. Every locator must be distinct and every piece's offset
    /// must stay inside its own line's raw byte range.
    #[test]
    fn split_windows_1252_line_keeps_raw_offsets_so_locators_never_collide() {
        let mut raw = vec![0xE9u8; CHUNK_MAX_BYTES - 1];
        raw.push(b'\n');
        raw.extend(std::iter::repeat_n(b'a', 9000));
        raw.push(b'\n');
        let line2_start = CHUNK_MAX_BYTES as u64;
        let out = run_bytes(&raw);
        let locators: Vec<&str> = out.iter().map(|(_, _, _, l)| l.as_str()).collect();
        let distinct: std::collections::HashSet<&str> = locators.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            locators.len(),
            "duplicate chunk locators: {locators:?}"
        );
        for (t, s, _, loc) in &out {
            let byte: u64 = loc.trim_start_matches('b').parse().unwrap();
            if *s == 1 {
                assert!(
                    byte < line2_start,
                    "line-1 piece at raw {byte} runs into line 2"
                );
            } else {
                assert!(
                    byte >= line2_start,
                    "line-2 piece at raw {byte} before line 2"
                );
            }
            assert!(t.len() <= CHUNK_MAX_BYTES);
        }
        let e_count: usize = out
            .iter()
            .filter(|(_, s, _, _)| *s == 1)
            .map(|(t, _, _, _)| t.chars().filter(|c| *c == '\u{e9}').count())
            .sum();
        assert!(
            e_count >= CHUNK_MAX_BYTES - 1,
            "every byte of line 1 must survive the split, got {e_count}"
        );
    }

    /// A file of very long lines must not produce an unbounded record.
    #[test]
    fn chunk_is_byte_capped() {
        let long = "x".repeat(4000);
        let lines: Vec<&str> = (0..50).map(|_| long.as_str()).collect();
        let out = run(&lines);
        for (t, _, _, _) in &out {
            assert!(
                t.len() <= CHUNK_MAX_BYTES + 4001,
                "chunk of {} bytes exceeds the cap",
                t.len()
            );
        }
    }

    /// FAIL-BEFORE: the first record held lines 1-2 (the byte cap stopped it
    /// at the 4000-byte line 3), then 30 lines were dropped from the window, so
    /// lines 3-30 appeared in no record, and that record claimed `end_line` 40.
    #[test]
    fn byte_cap_cut_loses_no_line_and_reports_its_real_end() {
        let long = format!("long {}", "y".repeat(4000));
        let mut lines: Vec<String> = (1..=77).map(|i| format!("line{i}")).collect();
        for i in [2usize, 3, 4, 41, 42] {
            lines[i] = format!("{long} {i}");
        }
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let out = run(&refs);
        for (i, line) in lines.iter().enumerate() {
            assert!(
                out.iter()
                    .any(|(t, _, _, _)| t.split('\n').any(|l| l == line)),
                "line {} lost",
                i + 1
            );
        }
        for (t, s, e, _) in &out {
            let got = t.split('\n').count() as u64;
            assert_eq!(e - s + 1, got, "record {s}..{e} holds {got} lines");
            assert!(
                t.split('\n').next_back() == Some(lines[*e as usize - 1].as_str()),
                "end_line {e} must be the record's last line"
            );
        }
    }

    /// Blank lines must not desynchronise the line numbering, and #3333: they
    /// stay in the text, so line `i` of a record is file line `start_line + i`.
    #[test]
    fn blank_lines_do_not_break_numbering() {
        let out = run(&["alpha", "", "beta", "", "gamma"]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, 1);
        assert_eq!(
            out[0].2, 5,
            "end_line must be the real file line of `gamma`"
        );
        assert_eq!(out[0].0, "alpha\n\nbeta\n\ngamma");
    }

    /// Runs `extract_lines` over raw `bytes`; returns (text, start, end, locator).
    fn run_bytes(bytes: &[u8]) -> Vec<(String, u64, u64, String)> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("hasync.volt");
        std::fs::write(&p, bytes).unwrap();
        let mut out = Vec::new();
        {
            let mut sink = |r: RawRecord| {
                out.push((
                    r.fields["text"].as_str().unwrap().to_string(),
                    r.fields["start_line"].as_u64().unwrap(),
                    r.fields["end_line"].as_u64().unwrap(),
                    r.locator.clone(),
                ));
                true
            };
            extract_lines(&p, false, None, false, None, &mut sink).unwrap();
        }
        out
    }

    /// #3333, FAIL-BEFORE: the blocks dropped blank lines, so a 1..=42 span
    /// stored 40 lines and `mapDataToFormUI` on file line 30 counted out to
    /// line 29. The file is the oracle: every stored line `i` of every record
    /// is file line `start_line + i` (blank and whitespace-only lines stored
    /// empty), the locator is that line's byte offset, a record neither
    /// starts nor ends on a blank line, and every non-blank line is in some
    /// record — across LF/CRLF, with and without a trailing newline, and
    /// with the byte cap cutting windows short.
    #[test]
    fn stored_lines_map_to_file_lines_3333() {
        let long = format!("long {}", "z".repeat(3000));
        let mut lines: Vec<String> = Vec::new();
        for i in 1..=180 {
            lines.push(match i {
                1 | 2 => String::new(),
                _ if i % 7 == 0 => String::new(),
                _ if i % 11 == 0 => "   \t".to_string(),
                30 => "    mapDataToFormUI(data_get_map).done(function () {".to_string(),
                _ if (90..=96).contains(&i) => format!("{long} {i}"),
                _ => format!("line {i} {{ ajaxCall(); }}"),
            });
        }
        lines.push(String::new());
        lines.push(String::new());
        for (eol, trailing) in [("\n", true), ("\r\n", true), ("\n", false), ("\r\n", false)] {
            let mut body = lines.join(eol);
            if trailing {
                body.push_str(eol);
            } else {
                body.push_str("last line");
            }
            let file: Vec<&str> = body.split('\n').collect();
            let mut line_byte = vec![0u64];
            for l in &file {
                line_byte.push(line_byte.last().unwrap() + l.len() as u64 + 1);
            }
            let want = |n: u64| -> String {
                let l = file[n as usize - 1].trim_end_matches('\r');
                if l.trim().is_empty() {
                    String::new()
                } else {
                    l.to_string()
                }
            };
            let out = run_bytes(body.as_bytes());
            assert!(out.len() >= 5, "{eol:?}: several windows");
            for (text, s, e, loc) in &out {
                let got: Vec<&str> = text.split('\n').collect();
                assert_eq!(
                    got.len() as u64,
                    e - s + 1,
                    "{eol:?} {s}..={e}: text holds every line of its span"
                );
                for (i, l) in got.iter().enumerate() {
                    assert_eq!(*l, want(s + i as u64), "{eol:?}: line {}", s + i as u64);
                }
                assert!(!got[0].is_empty() && !got[got.len() - 1].is_empty());
                assert_eq!(*loc, format!("b{}", line_byte[*s as usize - 1]));
            }
            for n in 1..=file.len() as u64 {
                if !want(n).is_empty() {
                    assert!(
                        out.iter().any(|(_, s, e, _)| *s <= n && n <= *e),
                        "{eol:?}: line {n} in no record"
                    );
                }
            }
            let first = &out[0];
            assert_eq!(first.1, 3, "two leading blank lines");
            let hit = first.0.lines().position(|l| l.contains("mapDataToFormUI"));
            assert_eq!(hit.map(|i| first.1 + i as u64), Some(30));
            if !trailing {
                assert!(out.last().unwrap().0.ends_with("last line"));
            }
        }
    }

    /// The window sizes still count non-blank lines, so blank lines do not
    /// shrink a window or move its boundaries (and its locator id).
    #[test]
    fn blank_lines_do_not_shrink_windows() {
        let mut lines = Vec::new();
        for i in 1..=100 {
            lines.push(format!("l{i}"));
            lines.push(String::new());
        }
        let out = run_bytes(format!("{}\n", lines.join("\n")).as_bytes());
        let dense: Vec<String> = (1..=100).map(|i| format!("l{i}")).collect();
        let base = run_bytes(format!("{}\n", dense.join("\n")).as_bytes());
        assert_eq!(out.len(), base.len());
        for (a, b) in out.iter().zip(&base) {
            assert_eq!(a.1, 2 * b.1 - 1, "same first line, spread out");
            assert_eq!(a.2, 2 * b.2 - 1, "same last line, spread out");
        }
    }

    /// #1941: a prose section carries the FILE line it starts on, so a hit can
    /// cite `guide.md:4`, not the record-relative `:1`. The source is the
    /// oracle — a section can start mid-line after a hard cut.
    #[test]
    fn prose_sections_carry_their_file_start_line() {
        let paragraph = "word ".repeat(700); // 3500 chars: forces section cuts
        let text = format!("\n\n\n{paragraph}\n\n{paragraph}\n\n{paragraph}\n");
        let dir = std::env::temp_dir().join(format!("xerj-prose-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("guide.md");
        std::fs::write(&p, &text).unwrap();
        let mut got: Vec<(u64, String)> = Vec::new();
        {
            let mut sink = |r: RawRecord| {
                got.push((
                    r.fields["start_line"]
                        .as_u64()
                        .expect("every prose section carries start_line"),
                    r.fields["body"].as_str().unwrap().to_string(),
                ));
                true
            };
            extract_prose(&p, false, false, &mut sink).unwrap();
        }
        let _ = std::fs::remove_file(&p);
        let lines: Vec<&str> = text.lines().collect();
        assert!(got.len() > 1, "3500-char paragraphs must split");
        assert_eq!(
            got[0].0, 4,
            "three leading blank lines put the body on line 4"
        );
        for (line, body) in &got {
            let first = body.lines().next().unwrap_or("");
            let source = lines
                .get(*line as usize - 1)
                .unwrap_or_else(|| panic!("start_line {line} is past the file"));
            assert!(
                source.ends_with(first),
                "start_line {line} does not hold the section start: {first:?} vs {source:?}"
            );
        }
    }

    /// Runs `extract_prose` over `text` and returns each record's
    /// (title, start_line, body).
    fn prose(name: &str, text: &str) -> Vec<(String, u64, String)> {
        let dir = std::env::temp_dir().join(format!("xerj-prose-title-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        let mut got = Vec::new();
        {
            let mut sink = |r: RawRecord| {
                got.push((
                    r.fields["title"].as_str().unwrap().to_string(),
                    r.fields["start_line"].as_u64().unwrap(),
                    r.fields["body"].as_str().unwrap().to_string(),
                ));
                true
            };
            extract_prose(&p, false, false, &mut sink).unwrap();
        }
        let _ = std::fs::remove_file(&p);
        got
    }

    /// #2644: [`loose_line`] reads only what a one-line YAML scalar would
    /// say. A nested key, a block scalar, a flow value and an escaped quote
    /// are refused rather than read wrong.
    #[test]
    fn loose_line_reads_only_one_line_scalars() {
        let block = "name: pdf # the short name\nlicense: x\n  description: nested\ndescription: \"Fill \\\"forms\\\".\"\nargument-hint: [a] [b]\n";
        assert_eq!(loose_line(block, "name").as_deref(), Some("pdf"));
        assert_eq!(loose_line(block, "description"), None);
        assert_eq!(
            loose_line("description: >-\n  Folded.\n", "description"),
            None
        );
        assert_eq!(loose_line("name: [a]\n", "name"), None);
        assert_eq!(
            loose_line("name: 'it''s   here'\n", "name").as_deref(),
            Some("it's here")
        );
        assert_eq!(loose_line("names: x\n", "name"), None);
        assert_eq!(loose_line("name:\n", "name"), None);
        assert_eq!(
            loose_line(
                "description: Fill PDF forms\n  and merge them.\n",
                "description"
            ),
            None,
            "a value continued on an indented line is not cut short"
        );
    }

    /// Review of #2644: a byte-order mark does not hide a skill's frontmatter,
    /// and a description is bounded like a title.
    #[test]
    fn skill_card_skips_a_bom_and_caps_the_description() {
        let long = "d".repeat(DESCRIPTION_MAX_CHARS + 50);
        let card = skill_card(&format!(
            "\u{feff}---\nname: pdf\ndescription: {long}\n---\nbody\n"
        ))
        .expect("a card");
        assert_eq!(card.name.as_deref(), Some("pdf"));
        let d = card.description.unwrap();
        assert_eq!(d.chars().count(), DESCRIPTION_MAX_CHARS + 1);
        assert!(d.ends_with('…'));
    }

    /// Review of #2644: one Latin-1 byte deep in the body does not re-decode a
    /// UTF-8 frontmatter as Windows-1252 (`café` read back as `cafÃ©`).
    #[test]
    fn a_latin1_byte_in_the_body_leaves_the_head_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("SKILL.md");
        let mut bytes = "---\nname: café\ndescription: Ünïcode\n---\n"
            .as_bytes()
            .to_vec();
        for _ in 0..500 {
            bytes.extend_from_slice(b"some body line of text here\n");
        }
        bytes.extend_from_slice(b"caf\xe9 latin-1\n");
        std::fs::write(&p, &bytes).unwrap();
        let card = skill_card_from_head(&p, false).unwrap().expect("a card");
        assert_eq!(card.name.as_deref(), Some("café"));
        assert_eq!(card.description.as_deref(), Some("Ünïcode"));
    }

    /// #2556: the sniffer routes frontmatter over a prose body here (#551), so
    /// the title must come from the frontmatter, not its opening `---` fence.
    /// The body and its start line are unchanged: the frontmatter stays
    /// searchable.
    #[test]
    fn frontmatter_title_key_titles_the_document() {
        let text = "---\ntitle: Deploy runbook\ndate: 2026-10-01\n---\n\n# Deploy runbook\n\nRoll the canary first.\n";
        let got = prose("deploy.md", text);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "Deploy runbook");
        assert_eq!(got[0].1, 1, "the body still starts at the fence");
        assert_eq!(got[0].2, text.trim(), "the frontmatter stays in the body");
    }

    #[test]
    fn quoted_frontmatter_title_is_unquoted() {
        let got = prose(
            "q.md",
            "---\ntitle: \"Deploy: the runbook\"\n---\nRoll the canary first.\n",
        );
        assert_eq!(got[0].0, "Deploy: the runbook");
        let got = prose(
            "s.md",
            "---\ntitle: 'It''s live'\n---\nRoll the canary first.\n",
        );
        assert_eq!(got[0].0, "It's live");
        let got = prose(
            "f.md",
            "---\ntitle: >\n  Deploy\n  runbook\n---\nRoll the canary first.\n",
        );
        assert_eq!(got[0].0, "Deploy runbook", "a folded title is one line");
    }

    /// No `title:` key: the first line after the closing fence, as a file
    /// without frontmatter would get.
    #[test]
    fn frontmatter_without_a_title_uses_the_first_body_line() {
        let got = prose(
            "n.md",
            "\n---\ndate: 2026-10-01\ntags: [ops]\n---\n\nRoll the canary first.\nThen promote.\n",
        );
        assert_eq!(got[0].0, "Roll the canary first.");
        let got = prose("e.md", "---\ntitle: \"\"\n---\nRoll the canary first.\n");
        assert_eq!(
            got[0].0, "Roll the canary first.",
            "an empty title is no title"
        );
    }

    #[test]
    fn crlf_frontmatter_and_a_number_title() {
        let got = prose(
            "c.md",
            "---\r\ntitle: Deploy runbook\r\n---\r\nRoll the canary first.\r\n",
        );
        assert_eq!(got[0].0, "Deploy runbook");
        let got = prose("y.md", "---\ntitle: 1984\n---\nRoll the canary first.\n");
        assert_eq!(got[0].0, "1984", "a YAML number is still a title");
    }

    /// Only a closed, bounded block that parses as a YAML mapping is
    /// frontmatter. Anything else (an unclosed fence, prose between two `---`
    /// rules, YAML the parser refuses, an oversized block) takes the first
    /// line that is not a bare `---` rule.
    #[test]
    fn a_leading_rule_that_is_not_frontmatter_never_titles_the_page() {
        let got = prose("u.md", "---\ntitle: never closed\nRoll the canary first.\n");
        assert_eq!(got[0].0, "title: never closed");
        let got = prose(
            "r.md",
            "---\nRoll the canary first, then promote.\n---\nCheck the dashboards.\n",
        );
        assert_eq!(got[0].0, "Roll the canary first, then promote.");
        let got = prose(
            "d.md",
            "---\ntitle: First\ntitle: Second\n---\nRoll the canary first.\n",
        );
        assert_eq!(got[0].0, "title: First", "duplicate keys do not parse");
        let pad = "x".repeat(FRONTMATTER_MAX_BYTES);
        let got = prose(
            "big.md",
            &format!("---\ntitle: Big\npad: {pad}\n---\nRoll the canary first.\n"),
        );
        assert_eq!(got[0].0, "title: Big", "an oversized block is not parsed");
    }

    /// The route the fix depends on: a Jekyll-shaped page sniffs as prose
    /// (#551) and then takes its frontmatter title.
    #[test]
    fn a_sniffed_frontmatter_page_takes_its_frontmatter_title() {
        let dir = std::env::temp_dir().join(format!("xerj-prose-sniff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("deploy.md");
        std::fs::write(
            &p,
            "---\ntitle: Deploy runbook\ndate: 2026-10-01\n---\n\n# Deploy runbook\n\nRoll the canary first, then promote the release.\n",
        )
        .unwrap();
        let family = crate::sniff::sniff(&p).unwrap().family;
        assert_eq!(family, crate::sniff::Family::TxtProse);
        let mut titles = Vec::new();
        {
            let mut sink = |r: RawRecord| {
                titles.push(r.fields["title"].as_str().unwrap().to_string());
                true
            };
            extract_prose(&p, false, false, &mut sink).unwrap();
        }
        let _ = std::fs::remove_file(&p);
        assert_eq!(titles, ["Deploy runbook"]);
    }

    #[test]
    fn short_markdown_frontmatter_keeps_its_title_and_complete_body() {
        let dir = tempfile::tempdir().unwrap();
        for extension in [
            "md", "MD", "markdown", "mdx", "mdown", "mkd", "mkdn", "mdwn",
        ] {
            let path = dir.path().join(format!("install.{extension}"));
            let text = "---\ntitle: Install guide\n---\n\n- npm\n- pnpm\n- yarn\n";
            std::fs::write(&path, text).unwrap();
            assert_eq!(
                crate::sniff::sniff(&path).unwrap().family,
                crate::sniff::Family::TxtProse,
                "short body must survive the YAML-looking bullets: {extension}"
            );
            let mut records = Vec::new();
            extract_prose(&path, false, false, &mut |record| {
                records.push(record);
                true
            })
            .unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].fields["title"], "Install guide");
            assert_eq!(records[0].fields["body"], text.trim());
            assert_eq!(records[0].fields["start_line"], 1);
        }
    }

    fn prose_named(logical: &str, text: &str) -> Vec<RawRecord> {
        let dir = tempfile::tempdir().unwrap();
        let blob = dir.path().join("blob");
        std::fs::write(&blob, text).unwrap();
        let mut records = Vec::new();
        extract_prose_with_name(&blob, Path::new(logical), false, false, &mut |r| {
            records.push(r);
            true
        })
        .unwrap();
        records
    }

    #[test]
    fn rst_underline_and_overline_headings_split_into_titled_sections() {
        let rst = "\
==================
Architecture Guide
==================

Overview of the retrieval stack.

Storage Engine
--------------

WAL durability and segment layout.

Compaction
~~~~~~~~~~

Tiered merge policy details.
";
        let recs = prose_named("docs/arch.rst", rst);
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].fields["title"], "Architecture Guide");
        assert_eq!(recs[0].fields["start_line"], 1);
        assert_eq!(recs[0].fields["end_line"], 5);
        assert!(recs[0].fields["body"]
            .as_str()
            .unwrap()
            .contains("Overview of the retrieval stack."));

        assert_eq!(
            recs[1].fields["title"],
            "Architecture Guide / Storage Engine"
        );
        assert_eq!(recs[1].fields["start_line"], 7);
        assert_eq!(recs[1].fields["end_line"], 10);

        assert_eq!(
            recs[2].fields["title"],
            "Architecture Guide / Storage Engine / Compaction"
        );
        assert_eq!(recs[2].fields["start_line"], 12);
        assert_eq!(recs[2].fields["end_line"], 15);
    }

    #[test]
    fn asciidoc_headings_split_sections_and_ignore_code_blocks() {
        let adoc = "\
= Getting Started
:toc:

Welcome to XERJ.

== Installation

----
== not a heading inside listing block
----

Run the installer.

=== Linux

Use curl to install.
";
        let recs = prose_named("guide.adoc", adoc);
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].fields["title"], "Getting Started");
        assert_eq!(recs[0].fields["start_line"], 1);
        assert_eq!(recs[1].fields["title"], "Getting Started / Installation");
        assert_eq!(recs[1].fields["start_line"], 6);
        assert!(recs[1].fields["body"]
            .as_str()
            .unwrap()
            .contains("not a heading inside listing block"));
        assert_eq!(
            recs[2].fields["title"],
            "Getting Started / Installation / Linux"
        );
        assert_eq!(recs[2].fields["start_line"], 14);

        let recs2 = prose_named("guide.asciidoc", adoc);
        assert_eq!(recs2.len(), 3);
    }

    #[test]
    fn org_mode_headings_split_sections_and_ignore_src_blocks() {
        let org = "\
#+TITLE: System Design

* Architecture
Core components.

#+BEGIN_SRC text
* not a heading
#+END_SRC

** Indexer
Inverted index details.

*** BM25
Scoring formula.
";
        let recs = prose_named("design.org", org);
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0].fields["title"], "System Design");
        assert_eq!(recs[0].fields["start_line"], 1);
        assert_eq!(recs[1].fields["title"], "Architecture");
        assert_eq!(recs[1].fields["start_line"], 3);
        assert_eq!(recs[2].fields["title"], "Architecture / Indexer");
        assert_eq!(recs[2].fields["start_line"], 10);
        assert_eq!(recs[3].fields["title"], "Architecture / Indexer / BM25");
        assert_eq!(recs[3].fields["start_line"], 13);
    }

    #[test]
    fn latex_headings_split_sections_and_ignore_comments_and_verbatim() {
        let tex = "\
\\documentclass{report}
\\begin{document}
\\chapter{Introduction}
Intro text.
% \\section{Commented Out}
\\begin{verbatim}
\\section{Inside Verbatim}
\\end{verbatim}

\\section[Arch]{Architecture Overview}
System details.

\\subsection{Vector \\texttt{HNSW}}
Graph parameters.
\\end{document}
";
        let recs = prose_named("paper.tex", tex);
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0].fields["start_line"], 1);
        assert_eq!(recs[1].fields["title"], "Introduction");
        assert_eq!(recs[1].fields["start_line"], 3);
        assert_eq!(
            recs[2].fields["title"],
            "Introduction / Architecture Overview"
        );
        assert_eq!(recs[2].fields["start_line"], 10);
        assert_eq!(
            recs[3].fields["title"],
            "Introduction / Architecture Overview / Vector \\texttt{HNSW}"
        );
        assert_eq!(recs[3].fields["start_line"], 13);
    }
}
