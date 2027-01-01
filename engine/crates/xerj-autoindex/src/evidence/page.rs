//! The page `xerj prefetch` prints: the blocks of the files a search found
//! that answer the request.
//!
//! A search returns sections of files, up to a few hundred lines each. They
//! are cut into blocks of 3 to 14 lines at declarations and blank lines, each
//! block is scored, and the best fill the page. The score is a logistic
//! regression over what the searches and the lines themselves say
//! ([`Block::features`]); its weights were fitted on questions with known
//! answer lines (`scripts/bench/evidence-page/`). A function's blocks share
//! their best score, so a function is shown whole rather than in pieces.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::names::{self, Def, Wanted};
use super::words::{self, Rarity, Stems};
use super::{doc_start, numbered_lines, Sym, MAX_LINE_CHARS};

/// Longest block, in lines.
const BLOCK_LINES: usize = 14;
/// A blank line ends a block of at least this many.
const BLOCK_SPLIT: usize = 4;
/// Longest function whose blocks share their score, in lines.
const WHOLE_FUNCTION: usize = 60;
/// How many blocks away a score still reaches inside a function.
const REACH: usize = 6;
/// Longest section cut whole. Of a longer one (a file indexed as one
/// document) the lines around its passages are used.
const LONG_SECTION: usize = 3000;
/// Bytes of the page kept for the other functions of the shown files.
const OUTLINE_BYTES: usize = 1100;
/// Bytes of the page kept for the definitions of names.
const NAMES_BYTES: usize = 1300;
/// Less room than this is left empty rather than filled with a lesser block.
const ENOUGH: usize = 250;

/// Numbers the score is made of.
pub const FEATURES: usize = 14;

/// Weights with passage similarities (a trained embedding model).
const WITH_PASSAGES: [f64; FEATURES] = [
    -3.2218, // 1
    3.3244,  // g
    2.1482,  // gnb
    4.5220,  // gpath
    1.0853,  // sec
    2.0507,  // 1/sec
    1.2816,  // pas
    2.5827,  // pas2
    -0.8985, // fmass
    -1.4354, // test
    0.3961,  // num
    -1.1811, // md
    -1.7229, // data
    -1.8857, // cfg
];
/// Weights without them: keyword search alone.
const KEYWORDS_ONLY: [f64; FEATURES] = [
    -4.0462, // 1
    4.0508,  // g
    5.0015,  // gnb
    2.6711,  // gpath
    2.8089,  // sec
    1.8291,  // 1/sec
    0.0000,  // pas
    0.0000,  // pas2
    -1.5247, // fmass
    -1.6005, // test
    0.3716,  // num
    -0.7264, // md
    -2.3187, // data
    -1.9360, // cfg
];

/// A stretch of a file a search returned.
#[derive(Debug, Clone, Default)]
pub struct Region {
    pub path: String,
    /// 1-based first line.
    pub start: usize,
    /// Last line; `None` is the end of the file.
    pub end: Option<usize>,
    /// The keyword score; 0 when only the semantic search found it.
    pub score: f64,
    pub symbols: Vec<Sym>,
    /// Its passages: first line, last line, similarity to the request.
    pub passages: Vec<(usize, usize, f64)>,
}

/// A candidate for the page.
#[derive(Debug, Clone)]
pub struct Block {
    file: usize,
    pub start: usize,
    pub end: usize,
    /// The declaration it is in, as an index into its file's.
    unit: Option<usize>,
    pub features: [f64; FEATURES],
    score: f64,
}

struct File {
    path: String,
    text: String,
    units: Vec<Sym>,
}

/// What goes on the page, before the names are looked up.
pub struct Selection {
    /// Best first.
    files: Vec<Shown>,
    outline: Vec<String>,
    wanted: Vec<Wanted>,
}

struct Shown {
    path: String,
    text: String,
    /// 1-based lines, each with the rank of the block that brought it.
    lines: BTreeMap<usize, usize>,
}

/// Lines `a..=b` in blocks. A declaration starts one, with its comment.
fn blocks_of(lines: &[&str], a: usize, b: usize, units: &[Sym]) -> Vec<(usize, usize)> {
    let mut cuts: HashSet<usize> = HashSet::new();
    for s in units.iter().filter(|s| s.start >= a && s.start <= b) {
        cuts.insert(doc_start(lines, s.start, a, usize::MAX));
    }
    cuts.extend(units.iter().map(|s| s.end + 1));
    let blank = |n: usize| lines[n - 1].trim().is_empty();
    let mut out = Vec::new();
    let mut start = a;
    for i in a..=b + 1 {
        let n = i - start;
        if i == b + 1 || cuts.contains(&i) || (n >= BLOCK_SPLIT && blank(i)) || n >= BLOCK_LINES {
            if i > start && (start..i).any(|n| !blank(n)) {
                out.push((start, i - 1));
            }
            start = i;
        }
    }
    out
}

/// The parts of a section worth cutting into blocks.
fn spans(r: &Region, total: usize) -> Vec<(usize, usize)> {
    let start = r.start.max(1);
    let end = r.end.unwrap_or(total).min(total);
    if start > end {
        return Vec::new();
    }
    if end - start < LONG_SECTION {
        return vec![(start, end)];
    }
    let mut around: Vec<(usize, usize)> = r
        .passages
        .iter()
        .map(|p| (p.0.saturating_sub(40).max(start), (p.1 + 40).min(end)))
        .chain([(start, start + 199)])
        .filter(|(a, b)| a <= b)
        .collect();
    around.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (a, b) in around {
        match out.last_mut() {
            Some(l) if a <= l.1 + 1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The smallest declaration with a body that `a..=b` touches.
fn unit_at(units: &[Sym], a: usize, b: usize) -> Option<usize> {
    units
        .iter()
        .enumerate()
        .filter(|(_, u)| u.start <= b && u.end >= a && u.kind != "module")
        .min_by_key(|(_, u)| (u.lines(), u.start))
        .map(|(i, _)| i)
}

/// The blocks of `regions` with their features. `regions`: the keyword
/// search's sections in order, then those only the semantic search found.
fn candidates(stems: &Stems, regions: &[Region], files: &mut [File]) -> Vec<Block> {
    let mut at: HashMap<String, usize> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        at.insert(f.path.clone(), i);
    }
    // The declarations of a file, from all its sections.
    for r in regions {
        let Some(&f) = at.get(&r.path) else { continue };
        for s in &r.symbols {
            if s.start > 0 && !matches!(s.kind.as_str(), "field" | "variant") {
                files[f].units.push(s.clone());
            }
        }
    }
    for f in files.iter_mut() {
        f.units
            .sort_by(|a, b| (a.start, a.end, &a.name).cmp(&(b.start, b.end, &b.name)));
        f.units.dedup();
    }

    struct Part {
        region: usize,
        file: usize,
        /// First line, last line, words of the request.
        blocks: Vec<(usize, usize, u64)>,
    }
    let lines: Vec<Vec<&str>> = files.iter().map(|f| f.text.lines().collect()).collect();
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let mut parts: Vec<Part> = Vec::new();
    for (region, r) in regions.iter().enumerate() {
        let Some(&file) = at.get(&r.path) else {
            continue;
        };
        let l = &lines[file];
        for (a, b) in spans(r, l.len()) {
            let blocks: Vec<(usize, usize, u64)> = blocks_of(l, a, b, &files[file].units)
                .into_iter()
                .map(|(x, y)| (x, y, stems.mask(&l[x - 1..y].join("\n"))))
                .collect();
            if !blocks.is_empty() {
                parts.push(Part {
                    region,
                    file,
                    blocks,
                });
            }
        }
    }
    let of_part = |p: &Part| p.blocks.iter().fold(0, |m, b| m | b.2);
    let rarity = Rarity::over(stems, parts.iter().map(of_part));
    let fine = Rarity::over(
        stems,
        parts.iter().flat_map(|p| p.blocks.iter().map(|b| b.2)),
    );
    let mut file_words = vec![0u64; files.len()];
    for p in &parts {
        file_words[p.file] |= of_part(p);
    }

    let top = regions.iter().map(|r| r.score).fold(0.0, f64::max);
    let mut similar: Vec<f64> = regions
        .iter()
        .flat_map(|r| r.passages.iter().map(|p| p.2))
        .collect();
    similar.sort_by(|a, b| b.total_cmp(a));
    let best = similar.first().copied().unwrap_or(1.0);
    let base = similar
        .get(250.min(similar.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0.0);
    let similarity = |r: &Region, a: usize, b: usize| {
        r.passages
            .iter()
            .filter(|p| p.0 <= b && p.1 >= a)
            .map(|p| p.2)
            .max_by(f64::total_cmp)
            .map_or(0.0, |s| (s - base) / (best - base + 1e-9))
    };

    let mut out = Vec::new();
    for p in &parts {
        let r = &regions[p.region];
        let f = &files[p.file];
        let path = f.path.as_str();
        let is = |yes: bool| f64::from(u8::from(yes));
        let test_path = words::is_test_path(path);
        let in_path = rarity.part(stems.mask(path));
        let in_file = fine.part(file_words[p.file]);
        for (i, &(a, b, mask)) in p.blocks.iter().enumerate() {
            if !seen.insert((p.file, a)) {
                continue;
            }
            let mut near = mask;
            if i > 0 {
                near |= p.blocks[i - 1].2;
            }
            if let Some(n) = p.blocks.get(i + 1) {
                near |= n.2;
            }
            let test_module = f.units.iter().any(|u| {
                u.kind == "module" && u.name.contains("test") && u.start <= a && a <= u.end
            });
            out.push(Block {
                file: p.file,
                start: a,
                end: b,
                unit: unit_at(&f.units, a, b),
                features: [
                    1.0,
                    rarity.part(mask),
                    rarity.part(near),
                    in_path,
                    if top > 0.0 { r.score / top } else { 0.0 },
                    if r.score > 0.0 {
                        1.0 / (1 + p.region) as f64
                    } else {
                        0.0
                    },
                    similarity(r, a, b),
                    similarity(r, a.saturating_sub(25), b + 25),
                    in_file,
                    is(test_path || test_module),
                    is(lines[p.file][a - 1..b]
                        .iter()
                        .any(|l| l.bytes().any(|c| c.is_ascii_digit()))),
                    is(words::is_doc_path(path)),
                    is(words::is_data_path(path)),
                    is(words::is_config_path(path)),
                ],
                score: 0.0,
            });
        }
    }
    out.sort_by_key(|b| (b.file, b.start));
    out
}

/// Score every block; inside a short function the best score carries over.
fn score(blocks: &mut [Block], files: &[File], weights: &[f64; FEATURES]) {
    let own: Vec<f64> = blocks
        .iter()
        .map(|b| b.features.iter().zip(weights).map(|(x, w)| x * w).sum())
        .collect();
    for i in 0..blocks.len() {
        let mut best = own[i];
        let from = i.saturating_sub(REACH);
        let to = (i + REACH + 1).min(blocks.len());
        for (k, &other) in own.iter().enumerate().take(to).skip(from) {
            if k == i || blocks[k].file != blocks[i].file {
                continue;
            }
            let away = k.abs_diff(i) as f64;
            let same = blocks[i].unit.is_some() && blocks[i].unit == blocks[k].unit;
            let short = |u: usize| files[blocks[i].file].units[u].lines() <= WHOLE_FUNCTION;
            if same && blocks[i].unit.is_some_and(short) {
                best = best.max(other - 1.0);
            } else if away <= 2.0 {
                best = best.max(other - 1.0 - away);
            }
        }
        blocks[i].score = best;
    }
}

fn header(path: &str, total: usize) -> String {
    format!("\nok {path} (of {total} lines)\n")
}

/// The bytes line `n` takes on the page.
fn line_bytes(lines: &[&str], n: usize) -> usize {
    let l = lines[n - 1].trim();
    if l.is_empty() {
        return 0;
    }
    // The number, `: `, the newline and what is left of the indentation.
    l.len().min(MAX_LINE_CHARS) + 10
}

/// Choose the page's lines: at most `room` bytes of them. `read` gives a
/// file's text from disk, `None` when it is not there. `None`: nothing to
/// show, or the answer is records rather than files.
pub fn select(
    query: &str,
    regions: &[Region],
    read: &(dyn Fn(&str) -> Option<String> + Sync),
    passages: bool,
    budget: usize,
    watch: &mut dyn FnMut(&str, &Block, Option<&Sym>),
) -> Option<Selection> {
    let stems = Stems::of(query);
    let first: Vec<&Region> = regions.iter().take(10).collect();
    let data = first
        .iter()
        .filter(|r| words::is_data_path(&r.path))
        .count();
    if first.is_empty() || data * 2 > first.len() {
        return None;
    }
    let mut paths: Vec<&str> = Vec::new();
    for r in regions {
        if !paths.contains(&r.path.as_str()) {
            paths.push(&r.path);
        }
    }
    let texts = xerj_common::thread_spawn::map_on_threads("xerj-page", &paths, |p| read(p));
    let mut files: Vec<File> = paths
        .iter()
        .zip(texts)
        .filter_map(|(p, t)| {
            Some(File {
                path: p.to_string(),
                text: t.ok()??,
                units: Vec::new(),
            })
        })
        .collect();
    // The files are on another machine, or the folder moved.
    if files.len() * 2 < paths.len() {
        return None;
    }
    let mut blocks = candidates(&stems, regions, &mut files);
    for b in &blocks {
        let f = &files[b.file];
        watch(&f.path, b, b.unit.map(|u| &f.units[u]));
    }
    let weights = if passages {
        &WITH_PASSAGES
    } else {
        &KEYWORDS_ONLY
    };
    score(&mut blocks, &files, weights);
    let mut order: Vec<usize> = (0..blocks.len()).collect();
    order.sort_by(|&a, &b| blocks[b].score.total_cmp(&blocks[a].score).then(a.cmp(&b)));

    let lines: Vec<Vec<&str>> = files.iter().map(|f| f.text.lines().collect()).collect();
    let room = budget.saturating_sub(OUTLINE_BYTES + NAMES_BYTES);
    let mut used = 0;
    let mut shown: Vec<(usize, BTreeMap<usize, usize>)> = Vec::new();
    let mut copies: HashSet<String> = HashSet::new();
    for (rank, &i) in order.iter().enumerate() {
        let b = &blocks[i];
        let l = &lines[b.file];
        let place = shown.iter().position(|(f, _)| *f == b.file);
        let has = |n: usize| place.is_some_and(|p| shown[p].1.contains_key(&n));
        // The function's first line comes with any part of it.
        let head = b.unit.map(|u| files[b.file].units[u].start);
        let add: Vec<usize> = head
            .into_iter()
            .chain(b.start..=b.end)
            .filter(|&n| n <= l.len() && !has(n))
            .collect();
        let cost: usize = add.iter().map(|&n| line_bytes(l, n)).sum::<usize>()
            + match place {
                Some(_) => 0,
                None => header(&files[b.file].path, l.len()).len(),
            };
        if used + cost > room {
            if room - used < ENOUGH {
                break;
            }
            continue;
        }
        // A copy of a passage (a mirrored page) is shown once.
        let body: String = (b.start..=b.end)
            .flat_map(|n| l[n - 1].split_whitespace())
            .collect();
        if body.len() > 80 && !copies.insert(body) {
            continue;
        }
        used += cost;
        let p = place.unwrap_or_else(|| {
            shown.push((b.file, BTreeMap::new()));
            shown.len() - 1
        });
        for n in add {
            shown[p].1.entry(n).or_insert(rank);
        }
    }
    if shown.is_empty() {
        return None;
    }

    let outline = outline(&files, &blocks, &shown);
    let chance = |rank: usize| 1.0 / (1.0 + (-blocks[order[rank]].score).exp());
    let wanted = names::wanted(shown.iter().flat_map(|(f, on)| {
        let path = files[*f].path.as_str();
        let l = &lines[*f];
        on.iter()
            .map(move |(&n, &rank)| (path, l[n - 1], chance(rank)))
    }));
    let files = shown
        .into_iter()
        .map(|(f, lines)| Shown {
            path: files[f].path.clone(),
            text: std::mem::take(&mut files[f].text),
            lines,
        })
        .collect();
    Some(Selection {
        files,
        outline,
        wanted,
    })
}

/// `path: name:line, …`: functions of the best code files that the page
/// does not show, so the agent opens the right lines at once.
fn outline(
    files: &[File],
    blocks: &[Block],
    shown: &[(usize, BTreeMap<usize, usize>)],
) -> Vec<String> {
    const FILES: usize = 3;
    let mut out = Vec::new();
    let code = shown.iter().filter(|(f, _)| {
        let p = &files[*f].path;
        !words::is_doc_path(p) && !words::is_data_path(p) && !words::is_config_path(p)
    });
    for (f, on) in code.take(FILES) {
        let mut best: HashMap<usize, f64> = HashMap::new();
        for b in blocks.iter().filter(|b| b.file == *f) {
            if let Some(u) = b.unit {
                let s = best.entry(u).or_insert(f64::MIN);
                *s = s.max(b.score);
            }
        }
        let mut units: Vec<(f64, &Sym)> = best
            .into_iter()
            .map(|(u, s)| (s, &files[*f].units[u]))
            .filter(|(_, u)| u.is_unit() && !on.contains_key(&u.start))
            .collect();
        units.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.start.cmp(&b.1.start)));
        let mut line = format!("{}: ", files[*f].path);
        let mut left = (OUTLINE_BYTES / FILES).saturating_sub(line.len() + 1);
        let mut kept: Vec<&Sym> = Vec::new();
        for (_, u) in units {
            let cost = u.name.len() + 8;
            if cost > left {
                break;
            }
            left -= cost;
            kept.push(u);
        }
        if kept.is_empty() {
            continue;
        }
        kept.sort_by_key(|u| u.start);
        let names: Vec<String> = kept
            .iter()
            .map(|u| format!("{}:{}", u.name, u.start))
            .collect();
        line.push_str(&names.join(", "));
        line.push('\n');
        out.push(line);
    }
    out
}

impl Selection {
    /// The names whose definitions the page has room for.
    pub fn names(&self) -> Vec<String> {
        self.wanted.iter().map(|w| w.name.clone()).collect()
    }

    /// The page under `head`, at most `budget` bytes. `defs`: where the
    /// names are defined. `read`: as for [`select`].
    pub fn render(
        &self,
        head: &str,
        defs: &HashMap<String, Vec<Def>>,
        read: &dyn Fn(&str) -> Option<String>,
        budget: usize,
    ) -> String {
        let mut last = usize::MAX;
        loop {
            let text = self.text(head, defs, read, budget, last);
            // The lines' sizes were estimated; drop the least block until
            // they fit.
            let worst = self
                .files
                .iter()
                .flat_map(|f| f.lines.values().copied())
                .filter(|&r| r < last)
                .max();
            match worst {
                Some(w) if text.len() > budget && w > 0 => last = w,
                _ => return text,
            }
        }
    }

    fn text(
        &self,
        head: &str,
        defs: &HashMap<String, Vec<Def>>,
        read: &dyn Fn(&str) -> Option<String>,
        budget: usize,
        last: usize,
    ) -> String {
        let mut out = format!("{head}\n");
        for f in &self.files {
            let lines: Vec<&str> = f.text.lines().collect();
            let on = f.lines.iter().filter(|(_, &r)| r < last).map(|(&n, _)| n);
            let body = numbered_lines(&lines, on);
            if !body.is_empty() {
                out.push_str(&header(&f.path, lines.len()));
                out.push_str(&body);
            }
        }
        if !self.outline.is_empty() {
            out.push_str("\nOther functions in these files (name:line):\n");
            self.outline.iter().for_each(|l| out.push_str(l));
        }
        const TITLE: &str = "\nDefinitions of names used above (path:line: text):\n";
        let room = budget.saturating_sub(out.len() + TITLE.len());
        let text_of = |p: &str| match self.files.iter().find(|f| f.path == p) {
            Some(f) => Some(f.text.clone()),
            None => read(p),
        };
        let shown = |p: &str, n: usize| {
            self.files
                .iter()
                .any(|f| f.path == p && f.lines.get(&n).is_some_and(|&r| r < last))
        };
        let names = names::lines(&self.wanted, defs, &text_of, &shown, room);
        if !names.is_empty() {
            out.push_str(TITLE);
            names.iter().for_each(|l| out.push_str(l));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(name: &str, kind: &str, start: usize, end: usize) -> Sym {
        Sym {
            name: name.into(),
            kind: kind.into(),
            start,
            end,
        }
    }

    /// `count` functions of `size` lines, each with a comment and a blank
    /// line after it. Function `i` starts at line `1 + i * (size + 2)`.
    fn source(count: usize, size: usize, line: impl Fn(usize, usize) -> String) -> String {
        let mut out = String::new();
        for f in 0..count {
            out.push_str(&format!("/// Function {f}.\nfn name_{f}() {{\n"));
            (2..size).for_each(|n| out.push_str(&format!("    {}\n", line(f, n))));
            out.push_str("}\n\n");
        }
        out
    }

    fn region(path: &str, count: usize, size: usize, score: f64) -> Region {
        Region {
            path: path.into(),
            start: 1,
            end: None,
            score,
            symbols: (0..count)
                .map(|f| {
                    let start = 2 + f * (size + 2);
                    sym(&format!("name_{f}"), "function", start, start + size - 1)
                })
                .collect(),
            passages: Vec::new(),
        }
    }

    fn page(
        query: &str,
        regions: &[Region],
        files: &HashMap<&str, String>,
        budget: usize,
    ) -> Option<String> {
        let read = |p: &str| files.get(p).cloned();
        let s = select(query, regions, &read, false, budget, &mut |_, _, _| {})?;
        Some(s.render("HEAD", &HashMap::new(), &read, budget))
    }

    #[test]
    fn blocks_start_at_a_declaration_with_its_comment_and_end_at_blank_lines() {
        let text = "use a;\n\n/// Doc.\nfn f() {\n    1\n}\n\nfn g() {\n    a();\n    b();\n    c();\n\n    d();\n}\n";
        let lines: Vec<&str> = text.lines().collect();
        let units = [sym("f", "function", 4, 6), sym("g", "function", 8, 14)];
        assert_eq!(
            blocks_of(&lines, 1, 14, &units),
            [(1, 2), (3, 6), (8, 11), (12, 14)]
        );
        // A long run without either is cut every fourteen lines.
        let long = vec!["x"; 30];
        assert_eq!(blocks_of(&long, 1, 30, &[]), [(1, 14), (15, 28), (29, 30)]);
    }

    #[test]
    fn a_section_of_a_whole_file_is_read_around_its_passages() {
        let mut r = Region {
            start: 1,
            passages: vec![(5000, 5010, 0.9), (5060, 5070, 0.8), (9995, 9999, 0.7)],
            ..Region::default()
        };
        assert_eq!(spans(&r, 10_000), [(1, 200), (4960, 5110), (9955, 10_000)]);
        assert_eq!(spans(&r, 900), [(1, 900)]);
        r.start = 901;
        assert_eq!(spans(&r, 900), []);
    }

    #[test]
    fn the_function_that_answers_is_shown_whole_and_the_page_keeps_its_budget() {
        let text = source(30, 20, |f, n| match (f, n) {
            (17, 9) => "let deadline = flush_interval * retries;".into(),
            _ => format!("step_{n}();"),
        });
        let files = HashMap::from([("src/wal.rs", text.clone())]);
        let regions = [region("src/wal.rs", 30, 20, 5.0)];
        for budget in [3000, 4000, 6000, 9700] {
            let q = "how is the flush deadline computed from the interval and retries?";
            let page = page(q, &regions, &files, budget).unwrap();
            assert!(page.len() <= budget, "{} > {budget}", page.len());
            assert!(page.starts_with("HEAD\n\nok src/wal.rs (of 660 lines)\n"));
            // Function 17 starts at line 376: its comment is line 375.
            for want in ["375: /// Function 17.", "376: fn name_17() {", "395: }"] {
                assert!(page.contains(want), "{want} missing at {budget}:\n{page}");
            }
            // Every numbered line is that line of the file.
            let lines: Vec<&str> = text.lines().collect();
            for (n, t) in page.lines().filter_map(|l| l.split_once(": ")) {
                if let Ok(n) = n.parse::<usize>() {
                    assert_eq!(lines[n - 1].trim(), t.trim());
                }
            }
        }
    }

    #[test]
    fn functions_not_shown_are_listed_with_their_lines() {
        let text = source(12, 40, |f, n| format!("call_{f}_{n}(flush);"));
        let files = HashMap::from([("src/a.rs", text)]);
        let page = page("flush", &[region("src/a.rs", 12, 40, 1.0)], &files, 5000).unwrap();
        let (_, rest) = page.split_once("Other functions in these files").unwrap();
        let listed = rest.matches("name_").count();
        assert!(listed >= 3, "{page}");
        for f in 0..12 {
            let at = 2 + f * 42;
            let shown = page.contains(&format!("\n{at}: fn name_{f}() {{"));
            let named = rest.contains(&format!("name_{f}:{at}"));
            assert!(!(shown && named), "name_{f} is both shown and listed");
        }
    }

    #[test]
    fn a_copy_of_a_passage_is_shown_once() {
        let text = source(2, 12, |_, n| format!("the_flush_interval_of_step({n});"));
        let files = HashMap::from([("a/x.rs", text.clone()), ("b/x.rs", text)]);
        let regions = [region("a/x.rs", 2, 12, 2.0), region("b/x.rs", 2, 12, 1.9)];
        let page = page("flush interval", &regions, &files, 9000).unwrap();
        assert_eq!(page.matches("ok ").count(), 1, "{page}");
    }

    #[test]
    fn there_is_no_page_for_records_or_for_files_that_are_not_here() {
        let some = |p: &str| Region {
            path: p.into(),
            start: 1,
            score: 1.0,
            ..Region::default()
        };
        let files = HashMap::from([
            ("log.jsonl", "{\"flush\": 1}\n".to_string()),
            ("a.rs", "fn flush() {}\n".to_string()),
        ]);
        assert!(page("flush", &[some("log.jsonl")], &files, 5000).is_none());
        let gone = [some("gone.rs"), some("too.rs"), some("a.rs")];
        assert!(page("flush", &gone, &files, 5000).is_none());
        assert!(page("flush", &[], &files, 5000).is_none());
        assert!(page("flush", &[some("a.rs")], &files, 5000).is_some());
    }

    #[test]
    fn a_short_functions_blocks_share_their_best_score() {
        let files = [File {
            path: "a.rs".into(),
            text: String::new(),
            units: vec![sym("f", "function", 1, 40), sym("g", "function", 41, 200)],
        }];
        let block = |start: usize, unit: usize, x: f64| {
            let mut features = [0.0; FEATURES];
            features[0] = x;
            Block {
                file: 0,
                start,
                end: start + 9,
                unit: Some(unit),
                features,
                score: 0.0,
            }
        };
        let mut weights = [0.0; FEATURES];
        weights[0] = 1.0;
        let mut b: Vec<Block> = [(1, 0, 0.0), (11, 0, 0.0), (21, 0, 0.0), (31, 0, 9.0)]
            .into_iter()
            .chain([(41, 1, 0.0), (51, 1, 0.0), (61, 1, 0.0)])
            .map(|(s, u, x)| block(s, u, x))
            .collect();
        score(&mut b, &files, &weights);
        let got: Vec<f64> = b.iter().map(|b| b.score).collect();
        // All of f; of the long function g only what is next to it.
        assert_eq!(got, [8.0, 8.0, 8.0, 9.0, 7.0, 6.0, 0.0]);
    }
}
