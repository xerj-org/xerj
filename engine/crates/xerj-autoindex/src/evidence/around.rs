//! The code around the best matches of a search, so the files need not be
//! opened for it (`xerj rg --code`).
//!
//! Every match belongs to the smallest declaration round it: a short
//! function is shown whole with its comment, of a long one the lines near
//! the match. These spots are ranked by the words of the user's question they
//! hold, by whether the match declares the name searched for, and by how many
//! of the pattern's alternatives, above all the rare ones, they cover. Test
//! code comes last. The boundaries come from parsing the file as it is now,
//! not from the index.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

use regex::bytes::Regex;

use super::names::{self, Def};
use super::words::{self, Rarity, Stems};
use super::{doc_start, numbered_lines, Sym, MAX_LINE_CHARS};

/// Longest function shown whole, in lines, its comment included.
const WHOLE: usize = 60;
/// Lines of a comment above a declaration that come with it.
const COMMENT: usize = 14;
/// Lines before and after a match in a longer function.
const BEFORE: usize = 12;
const AFTER: usize = 18;
/// Lines before and after a match outside any declaration.
const LOOSE_BEFORE: usize = 3;
const LOOSE_AFTER: usize = 5;
/// Files parsed.
const MAX_FILES: usize = 24;
const MAX_FILE_BYTES: usize = 4 << 20;
/// Threads that parse them.
const THREADS: usize = 6;
/// Bytes of the definitions under the code.
const NAMES_BYTES: usize = 900;

/// How the added part starts: tells a result with code from one without.
pub(crate) const MARK: &str = "\nXERJ added the code around the best matches";
const TITLE: &str = "\nXERJ added the code around the best matches, read from the files just \
                     now, so there is no need to open them for it:\n";

/// A file of the search result: its path as printed and its matching lines.
#[derive(Debug, Clone)]
pub struct Matched {
    pub path: String,
    pub lines: Vec<usize>,
}

struct Parsed {
    /// Index into the matched files.
    file: usize,
    text: String,
    units: Vec<Sym>,
}

struct Spot {
    /// Index into the parsed files.
    file: usize,
    start: usize,
    end: usize,
    matches: BTreeSet<usize>,
    alternatives: u32,
    declares: bool,
    words: u64,
    score: f64,
}

/// The stretch shown for a match on line `n`.
fn stretch(lines: &[&str], units: &[Sym], n: usize) -> (usize, usize, Option<usize>) {
    let unit = units
        .iter()
        .enumerate()
        .filter(|(_, u)| u.is_unit() && u.start <= n && n <= u.end)
        .min_by_key(|(_, u)| (u.lines(), u.start));
    let last = lines.len();
    let Some((i, u)) = unit else {
        // In the comment of the declaration below it: that declaration.
        let below = units
            .iter()
            .enumerate()
            .filter(|(_, u)| u.is_unit() && u.start > n && u.start - n <= COMMENT)
            .min_by_key(|(_, u)| (u.start, u.lines()));
        if let Some((i, u)) = below {
            if doc_start(lines, u.start, 1, COMMENT) <= n {
                let (a, b, _) = stretch(lines, std::slice::from_ref(u), u.start);
                return (a, b, Some(i));
            }
        }
        return (
            n.saturating_sub(LOOSE_BEFORE).max(1),
            (n + LOOSE_AFTER).min(last),
            None,
        );
    };
    let from = doc_start(lines, u.start, 1, COMMENT);
    let to = u.end.min(last);
    if to - from < WHOLE {
        (from, to, Some(i))
    } else {
        (
            from.max(n.saturating_sub(BEFORE)),
            to.min(n + AFTER),
            Some(i),
        )
    }
}

/// Which files to parse: those whose matching lines and path hold most of
/// the question first, then in the order of the result.
fn worth_parsing(matched: &[Matched], texts: &dyn Fn(usize) -> u64, rarity: &Rarity) -> Vec<usize> {
    let mut keyed: Vec<(f64, usize)> = matched
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let test = f64::from(u8::from(words::is_test_path(&m.path)));
            (rarity.part(texts(i)) + 0.5 / (1 + i) as f64 - test, i)
        })
        .collect();
    keyed.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    keyed.into_iter().take(MAX_FILES).map(|(_, i)| i).collect()
}

/// The code around the best of `matched`, at most `budget` bytes with its
/// title, or an empty string. `line`: the text of a matching line. `read`: a
/// file's text now. `lookup`: where names are defined. Files not parsed by
/// `until` are left out.
#[allow(clippy::too_many_arguments)]
pub fn text(
    matched: &[Matched],
    line: &dyn Fn(usize) -> String,
    alternatives: &[Regex],
    question: &str,
    read: &(dyn Fn(&str) -> Option<String> + Sync),
    lookup: &dyn Fn(&[String]) -> HashMap<String, Vec<Def>>,
    budget: usize,
    until: Instant,
) -> String {
    let Some(room) = budget.checked_sub(TITLE.len()) else {
        return String::new();
    };
    let stems = Stems::of(question);
    let held: Vec<u64> = matched
        .iter()
        .enumerate()
        .map(|(i, m)| stems.mask(&m.path) | stems.mask(&line(i)))
        .collect();
    let rarity = Rarity::over(&stems, held.iter().copied());
    let chosen = worth_parsing(matched, &|i| held[i], &rarity);

    let queues: Vec<Vec<usize>> = (0..THREADS.min(chosen.len()))
        .map(|t| chosen.iter().copied().skip(t).step_by(THREADS).collect())
        .collect();
    let parse = |queue: &Vec<usize>| -> Vec<Parsed> {
        let mut out = Vec::new();
        for &file in queue {
            if Instant::now() >= until {
                break;
            }
            let path = &matched[file].path;
            let Some(text) = read(path).filter(|t| t.len() <= MAX_FILE_BYTES) else {
                continue;
            };
            let units = crate::extract::code::symbol_spans(Path::new(path), &text)
                .into_iter()
                .map(|(name, kind, start, end)| Sym {
                    name,
                    kind,
                    start,
                    end,
                })
                .collect();
            out.push(Parsed { file, text, units });
        }
        out
    };
    let mut parsed: Vec<Parsed> =
        xerj_common::thread_spawn::map_on_threads("xerj-around", &queues, parse)
            .into_iter()
            .flatten()
            .flatten()
            .collect();
    parsed.sort_by_key(|p| p.file);

    let lines: Vec<Vec<&str>> = parsed.iter().map(|p| p.text.lines().collect()).collect();
    let mut spots: Vec<Spot> = Vec::new();
    for (f, p) in parsed.iter().enumerate() {
        let l = &lines[f];
        for &n in &matched[p.file].lines {
            let Some(t) = l.get(n - 1) else { continue };
            let (start, end, unit) = stretch(l, &p.units, n);
            let i = match spots
                .iter()
                .position(|s| (s.file, s.start, s.end) == (f, start, end))
            {
                Some(i) => i,
                None => {
                    spots.push(Spot {
                        file: f,
                        start,
                        end,
                        matches: BTreeSet::new(),
                        alternatives: 0,
                        declares: false,
                        words: stems.mask(&l[start - 1..end].join("\n")),
                        score: 0.0,
                    });
                    spots.len() - 1
                }
            };
            spots[i].matches.insert(n);
            for (k, a) in alternatives.iter().enumerate().take(32) {
                if a.is_match(t.as_bytes()) {
                    spots[i].alternatives |= 1 << k;
                }
            }
            let named = unit.map(|u| &p.units[u]).filter(|u| u.start == n);
            let name = named.map_or(*t, |u| u.name.as_str());
            if (named.is_some() || words::is_declaration(t))
                && alternatives.iter().any(|a| a.is_match(name.as_bytes()))
            {
                spots[i].declares = true;
            }
        }
    }
    if spots.is_empty() {
        return String::new();
    }

    let rarity = Rarity::over(&stems, spots.iter().map(|s| s.words));
    let uses: Vec<usize> = (0..32)
        .map(|k| {
            spots
                .iter()
                .filter(|s| s.alternatives >> k & 1 == 1)
                .count()
        })
        .collect();
    let scores: Vec<f64> = spots
        .iter()
        .map(|s| {
            let p = &parsed[s.file];
            let path = matched[p.file].path.as_str();
            let rare: f64 = (0..32)
                .filter(|&k| s.alternatives >> k & 1 == 1)
                .map(|k| 1.0 / uses[k] as f64)
                .sum();
            let test = words::is_test_path(path)
                || p.units.iter().any(|u| {
                    u.kind == "module"
                        && u.name.contains("test")
                        && u.start <= s.start
                        && s.start <= u.end
                });
            let side = words::is_data_path(path)
                || (words::is_doc_path(path) && !path.split('/').any(|d| d == "docs"));
            2.0 * rarity.part(s.words)
                + f64::from(u8::from(s.declares))
                + 0.5 * f64::from(s.alternatives.count_ones().min(3))
                + 0.6 * rare.min(1.5)
                + 0.15 * (1.0 + s.matches.len() as f64).ln()
                - if test { 1.2 } else { 0.0 }
                - if side { 0.6 } else { 0.0 }
        })
        .collect();
    for (s, score) in spots.iter_mut().zip(scores) {
        s.score = score;
    }
    spots.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then((a.file, a.start).cmp(&(b.file, b.start)))
    });

    // Best first until the room is full; a spot that does not fit is passed
    // over while there is still much of it left.
    let mut used = 0;
    let mut shown: Vec<(usize, BTreeSet<usize>)> = Vec::new();
    let mut weights: HashMap<(usize, usize), f64> = HashMap::new();
    for s in &spots {
        let l = &lines[s.file];
        let place = shown.iter().position(|(f, _)| *f == s.file);
        let cost: usize = (s.start..=s.end)
            .filter(|n| place.is_none_or(|p| !shown[p].1.contains(n)))
            .map(|n| match l[n - 1].trim().len() {
                0 => 0,
                len => len.min(MAX_LINE_CHARS) + 10,
            })
            .sum::<usize>()
            + match place {
                Some(_) => 4,
                None => matched[parsed[s.file].file].path.len() + 22,
            };
        if used + cost > room {
            if used * 10 > room * 7 {
                break;
            }
            continue;
        }
        used += cost;
        let p = place.unwrap_or_else(|| {
            shown.push((s.file, BTreeSet::new()));
            shown.len() - 1
        });
        for n in s.start..=s.end {
            shown[p].1.insert(n);
            weights.entry((s.file, n)).or_insert(s.score.max(0.1));
        }
    }
    if shown.is_empty() {
        return String::new();
    }

    let path_of = |f: usize| matched[parsed[f].file].path.as_str();
    let mut out = String::from(TITLE);
    for (f, on) in &shown {
        out.push_str(&format!(
            "\n{} (of {} lines)\n",
            path_of(*f),
            lines[*f].len()
        ));
        out.push_str(&numbered_lines(&lines[*f], on.iter().copied()));
    }

    let wanted = names::wanted(shown.iter().flat_map(|(f, on)| {
        let (l, w) = (&lines[*f], &weights);
        on.iter().map(move |&n| {
            (
                path_of(*f),
                l[n - 1],
                w.get(&(*f, n)).copied().unwrap_or(0.1),
            )
        })
    }));
    // The files parsed here define most of the names; the rest are asked for.
    let mut defs: HashMap<String, Vec<Def>> = HashMap::new();
    let missing: Vec<String> = wanted
        .iter()
        .filter(|w| {
            let here: Vec<Def> = parsed
                .iter()
                .enumerate()
                .flat_map(|(f, p)| p.units.iter().map(move |u| (f, u)))
                .filter(|(_, u)| u.name == w.name)
                .map(|(f, u)| Def {
                    path: path_of(f).to_string(),
                    sym: u.clone(),
                })
                .collect();
            let found = !here.is_empty();
            if found {
                defs.insert(w.name.clone(), here);
            }
            !found
        })
        .map(|w| w.name.clone())
        .collect();
    if !missing.is_empty() && Instant::now() < until {
        defs.extend(lookup(&missing));
    }
    let listed = |p: &str, n: usize| {
        shown
            .iter()
            .any(|(f, on)| path_of(*f) == p && on.contains(&n))
            || matched
                .iter()
                .any(|m| m.path == p && m.lines.binary_search(&n).is_ok())
    };
    let text_of = |p: &str| match parsed.iter().find(|x| matched[x.file].path == p) {
        Some(x) => Some(x.text.clone()),
        None => read(p),
    };
    let names = names::lines(&wanted, &defs, &text_of, &listed, NAMES_BYTES);
    if !names.is_empty() {
        out.push_str("\nDefinitions of names used above (path:line: text):\n");
        names.iter().for_each(|l| out.push_str(l));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "\
use std::time::Duration;

/// How long a lease may be held.
const LEASE_MS: u64 = 1500;

/// Take the lease.
/// It waits for the holder.
fn take_lease(q: &Queue) -> bool {
    q.wait(Duration::from_millis(LEASE_MS))
}

fn unrelated() {
    take_lease(&q);
}

#[cfg(test)]
mod tests {
    fn a_lease_is_taken() {
        assert!(take_lease(&q));
    }
}
";

    fn run(pattern: &[&str], question: &str, budget: usize) -> String {
        let alternatives: Vec<Regex> = pattern.iter().map(|p| Regex::new(p).unwrap()).collect();
        let lines: Vec<usize> = SRC
            .lines()
            .enumerate()
            .filter(|(_, l)| alternatives.iter().any(|a| a.is_match(l.as_bytes())))
            .map(|(i, _)| i + 1)
            .collect();
        text(
            &[Matched {
                path: "src/a.rs".into(),
                lines,
            }],
            &|_| "take_lease".into(),
            &alternatives,
            question,
            &|_| Some(SRC.to_string()),
            &|_| HashMap::new(),
            budget,
            Instant::now() + std::time::Duration::from_secs(20),
        )
    }

    #[test]
    fn a_function_is_shown_whole_with_its_comment_and_the_constant_it_uses() {
        let got = run(&["take_lease"], "How long does taking the lease wait?", 460);
        assert!(got.starts_with(TITLE), "{got}");
        assert!(
            got.contains("\nsrc/a.rs (of 21 lines)\n6: /// Take the lease.\n7: "),
            "{got}"
        );
        assert!(got.contains("\n10: }\n"), "{got}");
        // The declaration and the question's words beat the caller and the test.
        assert!(!got.contains("a_lease_is_taken"), "{got}");
        assert!(
            got.contains("src/a.rs:4: const LEASE_MS: u64 = 1500;"),
            "{got}"
        );
    }

    #[test]
    fn every_line_is_the_files_own_and_nothing_is_printed_without_room() {
        let got = run(&["take_lease", "LEASE_MS"], "", 4000);
        let src: Vec<&str> = SRC.lines().collect();
        let mut n_lines = 0;
        for l in got.lines() {
            if let Some((n, t)) = l.split_once(": ") {
                if let Ok(n) = n.parse::<usize>() {
                    assert_eq!(t.trim(), src[n - 1].trim());
                    n_lines += 1;
                }
            }
        }
        assert!(n_lines > 10, "{got}");
        assert_eq!(run(&["take_lease"], "", 20), "");
        assert_eq!(run(&["not there"], "", 4000), "");
    }

    #[test]
    fn a_match_in_a_long_function_gets_the_lines_near_it() {
        let body: Vec<String> = (0..200).map(|i| format!("    step({i});")).collect();
        let src = format!("fn long() {{\n{}\n}}\n", body.join("\n"));
        let lines: Vec<&str> = src.lines().collect();
        let units = [Sym {
            name: "long".into(),
            kind: "function".into(),
            start: 1,
            end: 202,
        }];
        assert_eq!(stretch(&lines, &units, 100), (88, 118, Some(0)));
        assert_eq!(stretch(&lines, &units, 3), (1, 21, Some(0)));
        assert_eq!(stretch(&lines, &[], 100), (97, 105, None));
    }

    #[test]
    fn a_match_in_a_comment_shows_what_the_comment_is_about() {
        let lines: Vec<&str> = SRC.lines().collect();
        let units: Vec<Sym> = crate::extract::code::symbol_spans(Path::new("a.rs"), SRC)
            .into_iter()
            .map(|(name, kind, start, end)| Sym {
                name,
                kind,
                start,
                end,
            })
            .collect();
        let (a, b, unit) = stretch(&lines, &units, 7);
        assert_eq!((a, b), (6, 10));
        assert_eq!(units[unit.unwrap()].name, "take_lease");
    }
}
