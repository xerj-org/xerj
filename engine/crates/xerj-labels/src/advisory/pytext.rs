//! Text rules of the reference implementation.
//!
//! The records were first produced by a Python program, and packs must not change when the tool that builds them does.
//! Python and Rust disagree on a few definitions (white space, word characters, rounding, slicing by character); the
//! versions used by the advisory code live here so every caller gets the same ones.

use anyhow::{Context, Result};
use regex::Regex;

/// Python's `str.isspace`: Unicode white space plus the four ASCII separators.
pub(super) fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub(super) fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

pub(super) fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// The first `n` characters (not bytes).
pub(super) fn prefix(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((at, _)) => &s[..at],
        None => s,
    }
}

/// Is `s` longer than `n` characters? Stops counting early.
pub(super) fn longer_than(s: &str, n: usize) -> bool {
    s.len() > n && s.chars().nth(n).is_some()
}

/// `re.sub(r'\s+', ' ', s)`
pub(super) fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_space = false;
    for c in s.chars() {
        if is_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// `re.sub(r'\s+', '', s)`
pub(super) fn remove_space(s: &str) -> String {
    s.chars().filter(|c| !is_space(*c)).collect()
}

/// Decode a text file the way Python's text mode does: bad UTF-8 is replaced and every line ending becomes `\n`.
pub(super) fn decode_text_file(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.into_owned()
    }
}

/// Decode a git blob: UTF-8, or Latin-1 for the many old files that are not.
pub(super) fn decode_blob(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// `round(x, digits)`. Formatting rounds the exact binary value, half to even, as Python does.
pub(super) fn round(x: f64, digits: usize) -> f64 {
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// `format(x, 'g')` for the magnitudes scores can have.
pub(super) fn format_g(x: f64) -> String {
    if x == 0.0 || !(1e-4..1e6).contains(&x.abs()) {
        return format!("{x}");
    }
    let before_point = x.abs().log10().floor() as i32 + 1;
    let digits = (6 - before_point).max(0) as usize;
    let s = format!("{x:.digits$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// Rewrite a Python pattern for the Rust engines: `\w` and `\s` cover different characters there, and some
/// punctuation inside `[...]` is an operator. `\b` keeps Rust's definition, which differs only next to combining marks
/// and digits such as `²`.
pub(super) fn translate(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 32);
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('w') => out.push_str(r"[\p{L}\p{N}_]"),
                Some('W') => out.push_str(r"[^\p{L}\p{N}_]"),
                Some('s') => out.push_str(r"[\s\x1c-\x1f]"),
                Some('S') => out.push_str(r"[^\s\x1c-\x1f]"),
                Some('Z') => out.push_str(r"\z"),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            '[' if !in_class => {
                in_class = true;
                out.push('[');
                if chars.peek() == Some(&'^') {
                    out.extend(chars.next());
                }
                // A `]` in first position is a literal.
                if chars.peek() == Some(&']') {
                    chars.next();
                    out.push_str(r"\]");
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Compile a pattern written for Python, for the linear-time engine.
pub(super) fn compile(pattern: &str) -> Result<Regex> {
    Regex::new(&translate(pattern)).with_context(|| format!("pattern {pattern:?}"))
}

/// A lazily compiled regular expression in Python syntax.
macro_rules! re {
    ($pattern:expr) => {{
        static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            $crate::advisory::pytext::compile($pattern).expect("built-in pattern")
        });
        &*RE
    }};
}
pub(super) use re;

/// The text of a capture group, or "" when it took no part in the match.
pub(super) fn group<'t>(caps: &regex::Captures<'t>, i: usize) -> &'t str {
    caps.get(i).map_or("", |m| m.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_follows_python() {
        assert_eq!(round(0.0625, 3), 0.062);
        assert_eq!(round(0.1875, 3), 0.188);
        assert_eq!(round(2.675, 2), 2.67);
        assert_eq!(round(38.5, 1), 38.5);
    }

    #[test]
    fn general_format() {
        for (x, s) in [
            (3.0, "3"),
            (2.4000000000000004, "2.4"),
            (1.5, "1.5"),
            (0.4, "0.4"),
            (120.0, "120"),
            (0.0, "0"),
        ] {
            assert_eq!(format_g(x), s);
        }
    }

    #[test]
    fn slices_count_characters() {
        assert_eq!(prefix("aéb", 2), "aé");
        assert_eq!(prefix("ab", 5), "ab");
        assert!(longer_than("ééé", 2));
        assert!(!longer_than("ééé", 3));
    }

    #[test]
    fn translated_classes() {
        let re = compile(r"^[\w.[&-]+\s\S$").unwrap();
        assert!(re.is_match("a²[&.-\u{1f}x"));
        assert!(!re.is_match("a!\u{1f}x"));
        assert!(compile(r"^[]a]+$").unwrap().is_match("]a"));
        assert!(compile("(").is_err());
    }

    #[test]
    fn line_endings_become_newlines() {
        assert_eq!(decode_text_file(b"a\r\nb\rc\xff"), "a\nb\nc\u{fffd}");
        assert_eq!(decode_blob(b"\xe9\r\n"), "é\r\n");
    }
}
