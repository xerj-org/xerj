//! The passages of an `xerj prefetch` page, read from the files on disk.
//!
//! The ranked search says which files answer a prompt; its stored passages
//! are cut by chunk and carry no line numbers, so an agent opened the files
//! again to cite them. This module takes the ranked files and prints the
//! windows of a few lines that hold most of the prompt's rarest words, with
//! the real line number in front of every line. It abstains (`None`, the
//! stored passages are printed) when the files are not on this machine or
//! the ranking is mostly data files.
//!
//! The constants were chosen on 80 held-out code questions; a third set of
//! 40 was kept aside as the check.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::OnceLock;

/// Lines in a window.
const WINDOW: usize = 7;
/// Windows printed from one file.
const PER_FILE: usize = 4;
/// Bytes of numbered lines on the page.
const WINDOW_BYTES: usize = 4200;
/// Longest printed line, in characters.
const MAX_LINE_CHARS: usize = 200;
/// A larger file is named, not read.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// How much a lower-ranked file's windows count for less, per rank.
const RANK_WEIGHT: f64 = 0.12;
/// Extra weight of a window on a line the ranked search cited.
const CITED_WEIGHT: f64 = 0.5;
/// Extra weight of a window with a declaration.
const DECLARATION_WEIGHT: f64 = 0.1;

const STOP: &[&str] = &[
    "a", "about", "actually", "after", "against", "all", "also", "an", "and", "any", "are", "as",
    "at", "back", "be", "because", "been", "before", "being", "between", "but", "by", "can",
    "code", "could", "did", "do", "does", "doing", "done", "down", "during", "each", "end", "even",
    "every", "exact", "exactly", "file", "files", "for", "from", "get", "gets", "give", "given",
    "had", "happen", "happens", "has", "have", "how", "if", "in", "instead", "into", "is", "it",
    "its", "just", "kind", "line", "lines", "made", "make", "makes", "many", "may", "me", "more",
    "most", "much", "my", "need", "needs", "new", "no", "not", "now", "of", "off", "on", "once",
    "one", "only", "onto", "or", "other", "our", "out", "over", "own", "per", "rather", "really",
    "same", "say", "says", "see", "sees", "set", "should", "so", "some", "still", "such", "take",
    "takes", "than", "that", "the", "their", "them", "then", "there", "these", "they", "this",
    "those", "through", "to", "too", "two", "under", "until", "up", "upon", "us", "use", "used",
    "uses", "using", "value", "very", "via", "want", "was", "way", "we", "what", "when", "where",
    "whether", "which", "while", "who", "whose", "why", "will", "with", "within", "without",
    "would", "yet", "you", "your",
];

/// One ranked file of the answer: its path and the lines the search cited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ranked {
    pub path: String,
    pub cited: Vec<usize>,
}

/// The files a LEANE page names, in order (`in <dir>/`, `ok path:line,…`).
pub(crate) fn ranked_files(text: &str) -> Vec<Ranked> {
    let mut dir = String::new();
    let mut out: Vec<Ranked> = Vec::new();
    for line in text.lines() {
        if let Some(d) = line.strip_prefix("in ") {
            dir = d.trim().trim_end_matches('/').to_string();
            if dir == "." {
                dir.clear();
            }
            continue;
        }
        let Some(rest) = line.strip_prefix("ok ") else {
            continue;
        };
        // ` : kind`, ` | on disk` and ` (of N lines)` follow the locator.
        let end = [" : ", " | ", " ("]
            .iter()
            .filter_map(|s| rest.find(s))
            .min()
            .unwrap_or(rest.len());
        let loc = rest[..end].trim();
        let loc = loc.split('#').next().unwrap_or(loc);
        let (path, cited) = match loc.rsplit_once(':') {
            Some((p, n)) if !p.is_empty() => {
                match n.split(',').map(str::parse).collect::<Result<Vec<_>, _>>() {
                    Ok(v) => (p, v),
                    Err(_) => (loc, Vec::new()),
                }
            }
            _ => (loc, Vec::new()),
        };
        if path.is_empty() {
            continue;
        }
        let path = if dir.is_empty() || path.contains('/') {
            path.to_string()
        } else {
            format!("{dir}/{path}")
        };
        if !out.iter().any(|r| r.path == path) {
            out.push(Ranked { path, cited });
        }
    }
    out
}

/// Records and dumps: named on the page, never a passage.
fn is_data(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    [".json", ".csv", ".tsv", ".sql"]
        .iter()
        .any(|e| low.ends_with(e))
        || crate::floor::is_record_file(path)
        || crate::answer::path_is_noise_sponge(path)
}

/// `w` without a common English ending, so `spends` finds `spend`.
fn stem(w: &str) -> &str {
    if w.is_ascii() {
        for s in [
            "ations", "ation", "ingly", "ings", "ing", "ions", "ion", "ies", "ied", "ers", "er",
            "es", "ed", "ly", "s", "e",
        ] {
            if w.len() >= s.len() + 4 && w.ends_with(s) {
                return &w[..w.len() - s.len()];
            }
        }
    }
    w
}

/// Call `f` with every lower-cased word part of `text`: `maxOpen_files2` is
/// `max`, `open`, `files`, `2`.
fn for_parts(text: &str, mut f: impl FnMut(&str)) {
    fn emit(word: &mut String, f: &mut impl FnMut(&str)) {
        if word.chars().nth(1).is_some() {
            f(word);
        }
        word.clear();
    }
    let mut word = String::new();
    let mut prev = ' ';
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_alphanumeric() {
            emit(&mut word, &mut f);
            prev = ' ';
            continue;
        }
        let next_lower = chars.peek().is_some_and(|n| n.is_lowercase());
        let camel =
            c.is_uppercase() && (prev.is_lowercase() || (prev.is_uppercase() && next_lower));
        if !word.is_empty() && (camel || c.is_numeric() != prev.is_numeric()) {
            emit(&mut word, &mut f);
        }
        word.extend(c.to_lowercase());
        prev = c;
    }
    emit(&mut word, &mut f);
}

/// The distinct stems of the prompt's content words.
fn query_stems(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for_parts(query, |p| {
        if !STOP.contains(&p) {
            let s = stem(p).to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    });
    out
}

fn is_declaration(line: &str) -> bool {
    let mut t = line.trim_start();
    if let Some(r) = t.strip_prefix("pub") {
        t = r.trim_start();
        if t.starts_with('(') {
            t = t.split_once(')').map_or(t, |(_, r)| r).trim_start();
        }
    }
    for p in ["export ", "default ", "async "] {
        t = t.strip_prefix(p).unwrap_or(t);
    }
    [
        "const ",
        "static ",
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "def ",
        "class ",
        "function ",
        "func ",
        "interface ",
    ]
    .iter()
    .any(|k| t.starts_with(k))
}

struct Loaded {
    rank: usize,
    lines: Vec<String>,
    /// Matching lines: `(line, stems on it)`, in order.
    hits: Vec<(usize, Vec<usize>)>,
}

/// A catalogued path under the first root that holds it as a text file.
/// `..` and absolute paths are never followed.
fn read(roots: &[String], path: &str) -> Option<String> {
    let rel = Path::new(path);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    roots.iter().find_map(|r| {
        let full = Path::new(r).join(rel);
        let meta = std::fs::metadata(&full).ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return None;
        }
        std::fs::read_to_string(&full).ok()
    })
}

fn load(rank: usize, text: &str, stems: &HashMap<&str, usize>) -> Loaded {
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut hits = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let mut on: Vec<usize> = Vec::new();
        for_parts(l, |p| {
            if let Some(&t) = stems.get(stem(p)) {
                if !on.contains(&t) {
                    on.push(t);
                }
            }
        });
        if !on.is_empty() {
            hits.push((i, on));
        }
    }
    Loaded { rank, lines, hits }
}

/// The numbered lines of the window at `at`, common indentation removed.
fn window_text(lines: &[String], at: usize) -> String {
    let part = &lines[at..(at + WINDOW).min(lines.len())];
    let indent = part
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for (i, l) in part.iter().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        let l = l[indent..].trim_end();
        out.push_str(&format!("{}: ", at + i + 1));
        match l.char_indices().nth(MAX_LINE_CHARS) {
            Some((cut, _)) => {
                out.push_str(&l[..cut]);
                out.push('…');
            }
            None => out.push_str(l),
        }
        out.push('\n');
    }
    out
}

/// The page: ranked files with their windows, then the files that matched
/// and show no lines, at most `room` bytes. `None` when the stored passages
/// are the better page (see the module doc).
pub(crate) fn page(
    ranked: &[Ranked],
    roots: &[String],
    query: &str,
    room: usize,
    linked: &[String],
) -> Option<String> {
    let first = ranked.first()?;
    let data = ranked.iter().filter(|r| is_data(&r.path)).count();
    if is_data(&first.path) || data * 2 > ranked.len() {
        return None;
    }
    let words = query_stems(query);
    if words.is_empty() {
        return None;
    }
    let stems: HashMap<&str, usize> = words
        .iter()
        .enumerate()
        .map(|(i, w)| (w.as_str(), i))
        .collect();
    let wanted: Vec<&Ranked> = ranked.iter().filter(|r| !is_data(&r.path)).collect();
    let slots: Vec<OnceLock<Loaded>> = wanted.iter().map(|_| OnceLock::new()).collect();
    let fill = |rank: usize| {
        read(roots, &wanted[rank].path)
            .map(|t| load(rank, &t, &stems))
            .unwrap_or(Loaded {
                rank,
                lines: Vec::new(),
                hits: Vec::new(),
            })
    };
    xerj_common::thread_spawn::scope(|scope| {
        for (rank, slot) in slots.iter().enumerate() {
            let fill = &fill;
            // A thread that does not start leaves its slot to the loop below.
            let _ = scope.spawn("xerj-windows", move || {
                let _ = slot.set(fill(rank));
            });
        }
    });
    let files: Vec<Loaded> = slots
        .into_iter()
        .enumerate()
        .map(|(rank, slot)| slot.into_inner().unwrap_or_else(|| fill(rank)))
        .collect();
    let order = wanted;
    // The best file must be here: otherwise its stored passage is worth more
    // than windows of the files below it.
    if files.first().is_none_or(|f| f.lines.is_empty()) {
        return None;
    }

    let total: usize = files.iter().map(|f| f.lines.len()).sum();
    let mut df = vec![1usize; words.len()];
    for (_, on) in files.iter().flat_map(|f| &f.hits) {
        for &t in on {
            df[t] += 1;
        }
    }
    let idf: Vec<f64> = df
        .iter()
        .map(|&d| (1.0 + total as f64 / d as f64).ln())
        .collect();
    let mass: f64 = idf.iter().sum();

    let mut windows: Vec<(f64, usize, usize)> = Vec::new();
    for f in &files {
        let cited = &order[f.rank].cited;
        let mut count = vec![0usize; words.len()];
        let mut end = 0;
        for (k, (at, on)) in f.hits.iter().enumerate() {
            while end < f.hits.len() && f.hits[end].0 < at + WINDOW {
                for &t in &f.hits[end].1 {
                    count[t] += 1;
                }
                end += 1;
            }
            debug_assert!(end > k);
            let mut score = 0.0;
            for (t, &n) in count.iter().enumerate() {
                if n > 0 {
                    score += idf[t] * (1.0 + 0.03 * (n - 1).min(2) as f64);
                }
            }
            score /= mass * (1.0 + RANK_WEIGHT * f.rank as f64);
            let span = *at..*at + WINDOW;
            if f.lines[*at..span.end.min(f.lines.len())]
                .iter()
                .any(|l| is_declaration(l))
            {
                score *= 1.0 + DECLARATION_WEIGHT;
            }
            if let Some(n) = cited
                .iter()
                .position(|c| c.checked_sub(1).is_some_and(|c| span.contains(&c)))
            {
                score *= 1.0 + CITED_WEIGHT / (1.0 + 0.5 * n as f64);
            }
            windows.push((score, f.rank, *at));
            for &t in on {
                count[t] -= 1;
            }
        }
    }
    windows.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    let header = |i: usize| format!("ok {} (of {} lines)\n", order[i].path, files[i].lines.len());
    let links = if linked.is_empty() {
        String::new()
    } else {
        format!("linked: {}\n", linked.join(", "))
    };
    // What is always printed: every file once, then the links.
    let fixed: usize = (0..files.len()).map(|i| header(i).len()).sum::<usize>()
        + ranked
            .iter()
            .filter(|r| is_data(&r.path))
            .map(|r| r.path.len() + 4)
            .sum::<usize>()
        + links.len();
    let mut left = room.saturating_sub(fixed).min(WINDOW_BYTES);
    let mut chosen: Vec<Vec<(usize, String)>> = vec![Vec::new(); files.len()];
    let mut seen: HashSet<String> = HashSet::new();
    for (_, i, at) in windows {
        if chosen[i].len() >= PER_FILE || chosen[i].iter().any(|(a, _)| a.abs_diff(at) < WINDOW) {
            continue;
        }
        let text = window_text(&files[i].lines, at);
        if text.len() > left {
            continue;
        }
        // Copies of a passage (a mirrored doc) are shown once.
        let body: String = text
            .lines()
            .filter_map(|l| l.split_once(": ").map(|(_, t)| t.trim()))
            .collect();
        if !seen.insert(body) {
            continue;
        }
        left -= text.len();
        chosen[i].push((at, text));
    }
    if chosen.iter().all(Vec::is_empty) {
        return None;
    }
    let mut out = String::new();
    for (i, w) in chosen.iter_mut().enumerate() {
        if !w.is_empty() {
            out.push_str(&header(i));
            w.sort_by_key(|(at, _)| *at);
            for (_, t) in w.iter() {
                out.push_str(t);
            }
        }
    }
    out.push_str(&links);
    for (i, _) in chosen.iter().enumerate().filter(|(_, w)| w.is_empty()) {
        out.push_str(&format!("ok {}\n", order[i].path));
    }
    for r in ranked.iter().filter(|r| is_data(&r.path)) {
        out.push_str(&format!("ok {}\n", r.path));
    }
    Some(out.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranked(paths: &[&str]) -> Vec<Ranked> {
        paths
            .iter()
            .map(|p| Ranked {
                path: p.to_string(),
                cited: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn a_leane_page_gives_its_files_and_cited_lines_in_order() {
        let text = "in src/\nok a.rs:12,40 (of 90 lines)\n fn a() {}\nok b.rs:3 : function\n x\n\
                    in ./\nok docs/my notes.md:7 | on disk\nok data/r.json#rows:e75 : text\nok src/a.rs:99";
        let got = ranked_files(text);
        let want = [
            ("src/a.rs", vec![12, 40]),
            ("src/b.rs", vec![3]),
            ("docs/my notes.md", vec![7]),
            ("data/r.json", vec![]),
        ];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (g, (p, c)) in got.iter().zip(want) {
            assert_eq!((g.path.as_str(), &g.cited), (p, &c));
        }
    }

    #[test]
    fn words_split_at_case_digits_and_underscores_and_lose_endings() {
        assert_eq!(
            query_stems("How does maxOpenFiles limit HTTPServer retries_2x flushing?"),
            ["max", "open", "limit", "http", "serv", "retr", "flush"]
        );
        assert_eq!(stem("spends"), "spend");
        assert_eq!(stem("used"), "used");
    }

    #[test]
    fn the_window_with_the_rare_words_is_numbered_and_every_file_named() {
        let d = tempfile::tempdir().unwrap();
        let mut body: Vec<String> = (1..=400)
            .map(|i| format!("let filler_{i} = cache;"))
            .collect();
        body[299] = "    /// Longest wait for the cache lease, in seconds.".into();
        body[300] = "    const LEASE_WAIT_SECS: u64 = 42;".into();
        std::fs::create_dir(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/a.rs"), body.join("\n")).unwrap();
        std::fs::write(d.path().join("src/b.rs"), "fn unrelated() {}\n").unwrap();
        let roots = [d.path().to_string_lossy().to_string()];
        let files = ranked(&["src/a.rs", "src/b.rs", "rows.jsonl"]);
        let q = "How long is the cache lease wait?";
        let p = page(&files, &roots, q, 5000, &["docs/lease.md".into()]).unwrap();
        assert!(p.starts_with("ok src/a.rs (of 400 lines)\n"), "{p}");
        assert!(p.contains("\n301: "), "{p}");
        assert!(p.contains("const LEASE_WAIT_SECS: u64 = 42;"), "{p}");
        assert!(
            p.ends_with("linked: docs/lease.md\nok src/b.rs\nok rows.jsonl"),
            "{p}"
        );
        // Every numbered line is that line of the file.
        for l in p.lines() {
            if let Some((n, t)) = l.split_once(": ") {
                if let Ok(n) = n.parse::<usize>() {
                    assert_eq!(t.trim(), body[n - 1].trim());
                }
            }
        }
        assert!(page(&files, &roots, q, 700, &[]).unwrap().len() <= 700);
    }

    #[test]
    fn it_abstains_without_the_files_or_when_data_leads() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.rs"), "fn lease() {}\n").unwrap();
        std::fs::write(d.path().join("r.json"), "{\"lease\": 1}\n").unwrap();
        let roots = [d.path().to_string_lossy().to_string()];
        assert!(page(&ranked(&["gone.rs", "a.rs"]), &roots, "lease", 5000, &[]).is_none());
        assert!(page(&ranked(&["r.json", "a.rs"]), &roots, "lease", 5000, &[]).is_none());
        assert!(page(&ranked(&["../a.rs"]), &roots, "lease", 5000, &[]).is_none());
        assert!(page(&ranked(&["a.rs"]), &roots, "why is it so", 5000, &[]).is_none());
        assert!(page(&ranked(&["a.rs"]), &roots, "lease", 5000, &[]).is_some());
    }
}
