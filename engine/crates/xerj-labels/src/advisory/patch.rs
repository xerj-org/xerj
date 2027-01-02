//! Patches: unified and context diffs, also when they are indented inside an advisory.

use std::collections::HashMap;

use super::pytext::{group, is_space, re, remove_space, strip};

/// How often each changed line occurs, with its sign: `"+x=1;" -> 2`.
pub type LineCounts = HashMap<String, usize>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hunk {
    /// First line in the old and in the new file; 0 when the patch does not say.
    pub start: usize,
    pub new_start: usize,
    /// What follows the second `@@`: usually the enclosing function.
    pub context: String,
    pub old: Vec<String>,
    pub new: Vec<String>,
    /// The hunk as written.
    pub text: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilePatch {
    /// The path as written in the patch.
    pub raw_path: String,
    /// The path in the repository, once it is known.
    pub path: String,
    pub hunks: Vec<Hunk>,
}

/// A line without white space, and with RCS keywords reduced: patches carry them expanded, git does not.
pub(super) fn normalize_line(line: &str) -> String {
    let line = remove_space(line);
    if line.contains('$') {
        re!(r"\$(?:FreeBSD|Id)\b[^$]*\$")
            .replace_all(&line, "$$FreeBSD$$")
            .into_owned()
    } else {
        line
    }
}

fn normalize_all(lines: &[String]) -> Vec<String> {
    lines.iter().map(|l| normalize_line(l)).collect()
}

fn count(lines: &[String]) -> LineCounts {
    let mut out = LineCounts::new();
    for line in normalize_all(lines) {
        *out.entry(line).or_default() += 1;
    }
    out
}

pub(super) fn total(lines: &LineCounts) -> usize {
    lines.values().sum()
}

/// Number of lines two multisets have in common.
pub(super) fn common(a: &LineCounts, b: &LineCounts) -> usize {
    a.iter()
        .map(|(line, n)| b.get(line).map_or(0, |m| *n.min(m)))
        .sum()
}

impl FilePatch {
    /// Added and removed lines, white space ignored. Moved lines inside a hunk cancel out.
    pub fn changed_lines(&self) -> LineCounts {
        let mut out = LineCounts::new();
        for hunk in &self.hunks {
            let (old, new) = (count(&hunk.old), count(&hunk.new));
            for (sign, from, other) in [('-', &old, &new), ('+', &new, &old)] {
                for (line, n) in from {
                    let extra = n.saturating_sub(other.get(line).copied().unwrap_or(0));
                    if extra > 0 && !line.is_empty() {
                        *out.entry(format!("{sign}{line}")).or_default() += extra;
                    }
                }
            }
        }
        out
    }

    /// Apply the patch by content: white space is ignored and the match nearest to the stated line wins.
    /// `None` when any hunk does not fit.
    pub fn apply(&self, text: &str) -> Option<String> {
        let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        let mut keys = normalize_all(&lines);
        let mut offset = 0i64;
        for hunk in &self.hunks {
            let (mut old, mut new) = (&hunk.old[..], &hunk.new[..]);
            // Mail and advisory formatting leaves blank lines after a hunk.
            while let ([old_rest @ .., a], [new_rest @ .., b]) = (old, new) {
                if !strip(a).is_empty() || !strip(b).is_empty() {
                    break;
                }
                (old, new) = (old_rest, new_rest);
            }
            let want = normalize_all(old);
            if want.is_empty() {
                return None;
            }
            let stated = hunk.start.max(1) as i64 + offset;
            let at = (0..(keys.len() + 1).saturating_sub(want.len()))
                .filter(|&i| keys[i..].starts_with(&want))
                .min_by_key(|&i| ((i as i64 + 1 - stated).abs(), i))?;
            offset += new.len() as i64 - want.len() as i64;
            keys.splice(at..at + want.len(), normalize_all(new));
            lines.splice(at..at + want.len(), new.iter().cloned());
        }
        Some(lines.join("\n"))
    }
}

/// Remove an indent of `n` characters, but only when they are blank.
fn dedent(line: &str, n: usize) -> &str {
    let at = line.char_indices().nth(n).map_or(line.len(), |(at, _)| at);
    if line[..at].chars().all(is_space) {
        &line[at..]
    } else {
        line
    }
}

fn number(s: &str) -> usize {
    s.parse().unwrap_or(0)
}

/// The path of a file header line such as `+++ sys/a.c  date`.
fn header_path(line: &str) -> &str {
    line.split(is_space)
        .filter(|w| !w.is_empty())
        .nth(1)
        .unwrap_or("")
}

struct Parser<'t> {
    lines: Vec<&'t str>,
    at: usize,
}

impl<'t> Parser<'t> {
    fn line(&self, i: usize, indent: usize) -> Option<&'t str> {
        self.lines.get(i).map(|l| dedent(l, indent))
    }

    fn unified_hunks(&mut self, indent: usize) -> Vec<Hunk> {
        let mut hunks = Vec::new();
        while let Some(line) = self.line(self.at, indent) {
            let Some(h) = re!(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@ ?(.*)").captures(line)
            else {
                let next_is_hunk = self
                    .line(self.at + 1, indent)
                    .is_some_and(|l| l.starts_with("@@ -"));
                if strip(self.lines[self.at]).is_empty() && next_is_hunk {
                    self.at += 1;
                    continue;
                }
                break;
            };
            let length = |i| h.get(i).map_or(1, |m| number(m.as_str()));
            let (mut old_left, mut new_left) = (length(2), length(4));
            let mut hunk = Hunk {
                start: number(&h[1]),
                new_start: number(&h[3]),
                context: h[5].to_owned(),
                text: vec![line.to_owned()],
                ..Hunk::default()
            };
            self.at += 1;
            while old_left > 0 || new_left > 0 {
                let Some(s) = self.line(self.at, indent) else {
                    break;
                };
                match s.chars().next() {
                    Some('-') => {
                        hunk.old.push(s[1..].to_owned());
                        old_left = old_left.saturating_sub(1);
                    }
                    Some('+') => {
                        hunk.new.push(s[1..].to_owned());
                        new_left = new_left.saturating_sub(1);
                    }
                    // Mail software strips the leading blank of an empty or tab-indented context line.
                    None | Some(' ' | '\t') => {
                        let v = s.strip_prefix(' ').unwrap_or(s);
                        hunk.old.push(v.to_owned());
                        hunk.new.push(v.to_owned());
                        old_left = old_left.saturating_sub(1);
                        new_left = new_left.saturating_sub(1);
                    }
                    Some('\\') => {}
                    Some(_) => break,
                }
                hunk.text.push(s.to_owned());
                self.at += 1;
            }
            hunks.push(hunk);
        }
        hunks
    }

    fn context_hunks(&mut self, indent: usize) -> Vec<Hunk> {
        let mut hunks = Vec::new();
        while self
            .line(self.at, indent)
            .is_some_and(|l| l.starts_with("*******"))
        {
            self.at += 1;
            let mut hunk = Hunk::default();
            // The two sides with their two-character markers.
            let (mut old, mut new) = (Vec::new(), Vec::new());
            let mut in_old = None;
            while let Some(s) = self.line(self.at, indent) {
                if let Some(q) = re!(r"^(\*\*\*|---) (\d+)(?:,\d+)? (\*{4}|-{4})").captures(s) {
                    let is_old = &q[1] == "***";
                    in_old = Some(is_old);
                    *(if is_old {
                        &mut hunk.start
                    } else {
                        &mut hunk.new_start
                    }) = number(&q[2]);
                } else {
                    let Some(is_old) = in_old else { break };
                    let marked = match s.as_bytes() {
                        [b'!' | b'+' | b'-'] | [b'!' | b'+' | b'-', b' ', ..] => s.to_owned(),
                        _ if strip(s).is_empty() && !self.context_hunk_goes_on(indent) => break,
                        _ if !s.chars().next().is_none_or(is_space) => break,
                        _ if s.starts_with("  ") => s.to_owned(),
                        _ => format!("  {s}"),
                    };
                    (if is_old { &mut old } else { &mut new }).push(marked);
                }
                hunk.text.push(s.to_owned());
                self.at += 1;
            }
            hunk.old = context_side(&old, &new);
            hunk.new = context_side(&new, &old);
            hunks.push(hunk);
        }
        hunks
    }

    /// Does the line after the current one still belong to a context hunk?
    fn context_hunk_goes_on(&self, indent: usize) -> bool {
        let next = self.line(self.at + 1, indent).unwrap_or("");
        re!(r"^(\s|[!+-] |--- \d|\*{3})").is_match(next)
    }
}

/// One side of a context hunk. A side without changes is omitted in the patch: it equals the other side's context.
fn context_side(side: &[String], other: &[String]) -> Vec<String> {
    let text = |l: &String| l.chars().skip(2).collect();
    if side.is_empty() {
        other
            .iter()
            .filter(|l| l.starts_with(' '))
            .map(text)
            .collect()
    } else {
        side.iter().map(text).collect()
    }
}

/// Every file patched in `text`. Text around the patches is ignored.
pub fn parse_patch(text: &str) -> Vec<FilePatch> {
    let text = text.replace('\r', "");
    let mut p = Parser {
        lines: text.split('\n').collect(),
        at: 0,
    };
    let mut out = Vec::new();
    // Paths from the "Index:" and "RCS file:" lines above a file header are more complete than the header's own.
    let (mut index, mut rcs) = (String::new(), String::new());
    while let Some(&line) = p.lines.get(p.at) {
        let bare = strip(line);
        if let Some(m) = re!(r"^(?:Index:|diff --git a/)\s*(\S+)").captures(bare) {
            index = m[1].to_owned();
            rcs.clear();
        }
        if let Some(m) = re!(r"^RCS file: (\S+?),v$").captures(bare) {
            rcs = re!(r"^.*?/ncvs/(?:src/)?|^.*/cvs/(?:src/)?")
                .replace(&m[1], "")
                .into_owned();
        }
        let next = p.lines.get(p.at + 1).copied().unwrap_or("");
        let known = |fallback: &str| {
            if !rcs.is_empty() {
                rcs.clone()
            } else if index.contains('/') {
                index.clone()
            } else {
                fallback.to_owned()
            }
        };
        let unified = re!(r"^(\s*)--- (\S+)")
            .captures(line)
            .filter(|_| re!(r"^\s*\+\+\+ \S").is_match(next));
        let context = re!(r"^(\s*)\*\*\* (\S+)")
            .captures(line)
            .filter(|_| re!(r"^\s*--- \S").is_match(next));
        let (raw_path, hunks) = if let Some(m) = unified {
            let new = header_path(next);
            let raw = known(if new == "/dev/null" {
                group(&m, 2)
            } else {
                new
            });
            let raw = raw
                .strip_prefix("a/")
                .or_else(|| raw.strip_prefix("b/"))
                .unwrap_or(&raw)
                .to_owned();
            p.at += 2;
            (raw, p.unified_hunks(m[1].chars().count()))
        } else if let Some(m) = context {
            let raw = known(header_path(next));
            p.at += 2;
            (raw, p.context_hunks(m[1].chars().count()))
        } else {
            p.at += 1;
            continue;
        };
        if !hunks.is_empty() {
            out.push(FilePatch {
                raw_path,
                path: String::new(),
                hunks,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(pairs: &[(&str, usize)]) -> LineCounts {
        pairs.iter().map(|(l, n)| (l.to_string(), *n)).collect()
    }

    #[test]
    fn unified() {
        let p = parse_patch(
            "Index: sys/a.c\n--- sys/a.c.orig\n+++ sys/a.c\n@@ -1,3 +1,3 @@\n int\n-x = 1;\n+x = 2;\n y;\n",
        );
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].raw_path, "sys/a.c");
        assert_eq!(p[0].changed_lines(), counts(&[("-x=1;", 1), ("+x=2;", 1)]));
    }

    #[test]
    fn indented_context_diff() {
        let p = parse_patch(
            "  *** kern/a.c\tx\n  --- kern/a.c\ty\n  ***************\n  *** 1,2 ****\n  ! old(1);\n    keep;\n  \
             --- 1,2 ----\n  ! new(1);\n    keep;\n",
        );
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].hunks[0].old, ["old(1);", "keep;"]);
        assert_eq!(
            p[0].changed_lines(),
            counts(&[("-old(1);", 1), ("+new(1);", 1)])
        );
    }

    #[test]
    fn omitted_side_of_a_context_diff() {
        let p = parse_patch(
            "*** a/x.c\n--- a/x.c\n***************\n*** 1,2 ****\n--- 1,3 ----\n  a\n+ b\n  c\n",
        );
        assert_eq!(p[0].hunks[0].old, ["a", "c"]);
        assert_eq!(p[0].hunks[0].new, ["a", "b", "c"]);
    }

    #[test]
    fn rcs_keywords_and_space_are_ignored() {
        assert_eq!(
            normalize_line(" * $FreeBSD: src/a.c,v 1.2 $ x"),
            "*$FreeBSD$x"
        );
        assert_eq!(normalize_line("$Id$"), "$FreeBSD$");
    }

    #[test]
    fn apply_uses_content_near_the_stated_line() {
        let p = parse_patch("--- a.c\n+++ a.c\n@@ -5,2 +5,3 @@\n x;\n+y;\n z;\n");
        assert_eq!(
            p[0].apply("x;\nz;\n\n\n  x;\n  z;\n").unwrap(),
            "x;\nz;\n\n\nx;\ny;\nz;\n"
        );
        assert_eq!(p[0].apply("nothing\nhere"), None);
    }

    #[test]
    fn hostile_input_does_not_panic() {
        for t in [
            "--- a\n+++ b\n@@ -1,99999999999999999999999 +1 @@\n",
            "--- a\n+++ b\n@@ -1,2 +1,2 @@\né",
            "*** a\n--- b\n*******\n*** 1 ****\n!\n\n",
            "\u{a0}--- a\n+++ b\n@@ -0,0 +0,0 @@",
            "*** a\n--- b\n*******",
        ] {
            for p in parse_patch(t) {
                p.changed_lines();
                p.apply(t);
            }
        }
    }
}
