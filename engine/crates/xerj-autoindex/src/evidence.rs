//! The lines an agent would open files for, chosen from the files on disk.
//!
//! Two surfaces use it. [`page`] is what `xerj prefetch` prints before an
//! agent's first turn: the blocks of the ranked files that answer the
//! request, numbered. [`around`] is what `xerj rg --code` adds under a list
//! of matches: the functions around the best ones. Both read the lines from
//! disk at the moment of the call and end with the definitions of names the
//! shown code uses ([`names`]).
//!
//! Why: with an agent, a call costs the whole conversation again. Measured
//! on 48 code questions with Claude Code, a page of ranked passages was
//! followed by opening the function around them and by a search for a
//! constant's value; a list of matches was followed by a read of the lines
//! around one of them in 102 of 176 cases.

pub mod around;
pub mod names;
pub mod page;
pub mod words;

/// Longest printed line, in characters.
pub(crate) const MAX_LINE_CHARS: usize = 200;

/// A declaration of a file: 1-based first and last line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sym {
    pub name: String,
    pub kind: String,
    pub start: usize,
    pub end: usize,
}

impl Sym {
    fn lines(&self) -> usize {
        self.end.saturating_sub(self.start) + 1
    }
    /// A declaration with a body worth showing whole, not a member of one or
    /// a container of many.
    fn is_unit(&self) -> bool {
        !matches!(
            self.kind.as_str(),
            "module" | "field" | "variant" | "impl" | "namespace"
        )
    }
}

/// `N: text`, cut at [`MAX_LINE_CHARS`], `indent` leading bytes removed.
pub(crate) fn numbered(n: usize, line: &str, indent: usize) -> String {
    let line = line.get(indent..).unwrap_or(line.trim_start()).trim_end();
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((cut, _)) => format!("{n}: {}…\n", &line[..cut]),
        None => format!("{n}: {line}\n"),
    }
}

/// The lines `shown` (1-based, ascending) of a file, `…` where a line with
/// text is left out, and the indentation common to a run removed.
pub(crate) fn numbered_lines(lines: &[&str], shown: impl IntoIterator<Item = usize>) -> String {
    let blank = |n: usize| lines.get(n - 1).is_none_or(|l| l.trim().is_empty());
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for n in shown.into_iter().filter(|&n| n >= 1 && !blank(n)) {
        match runs.last_mut() {
            Some(run) if run.last().is_some_and(|&p| (p + 1..n).all(blank)) => run.push(n),
            _ => runs.push(vec![n]),
        }
    }
    let mut out = String::new();
    for (i, run) in runs.iter().enumerate() {
        if i > 0 {
            out.push_str("…\n");
        }
        let indent = run
            .iter()
            .map(|&n| lines[n - 1].len() - lines[n - 1].trim_start_matches([' ', '\t']).len())
            .min()
            .unwrap_or(0);
        for &n in run {
            out.push_str(&numbered(n, lines[n - 1], indent));
        }
    }
    out
}

/// The first line of the comment and attribute lines directly above line
/// `at` (1-based), at most `most` lines up and not above `floor`.
pub(crate) fn doc_start(lines: &[&str], at: usize, floor: usize, most: usize) -> usize {
    let mut t = at;
    while t > floor.max(1)
        && at - t < most
        && lines
            .get(t - 2)
            .is_some_and(|l| words::is_comment(l) || words::is_attribute(l))
    {
        t -= 1;
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_loses_its_common_indentation_and_a_gap_is_marked() {
        let text = "fn a() {\n    if x {\n        y();\n    }\n\n    z();\n}\nfn b() {}";
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            numbered_lines(&lines, [2, 3, 4, 6, 8]),
            "2: if x {\n3:     y();\n4: }\n6: z();\n…\n8: fn b() {}\n"
        );
        assert_eq!(numbered_lines(&lines, [5]), "");
        assert_eq!(numbered_lines(&lines, [0, 99]), "");
    }

    #[test]
    fn a_long_line_is_cut_on_a_character() {
        let line = "é".repeat(MAX_LINE_CHARS + 5);
        let got = numbered(7, &line, 0);
        assert_eq!(got, format!("7: {}…\n", "é".repeat(MAX_LINE_CHARS)));
    }

    #[test]
    fn a_doc_comment_and_attributes_belong_to_the_declaration() {
        let text = "x\n/// Doc.\n#[inline]\nfn a() {}";
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(doc_start(&lines, 4, 1, 14), 2);
        assert_eq!(doc_start(&lines, 4, 3, 14), 3);
        assert_eq!(doc_start(&lines, 4, 1, 1), 3);
        assert_eq!(doc_start(&lines, 1, 1, 14), 1);
    }
}
