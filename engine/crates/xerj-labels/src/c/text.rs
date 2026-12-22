//! Source text as bytes.
//!
//! The analysis works on raw bytes, one per column, so tree-sitter offsets index the text directly and any input is
//! valid. Character classes are those of Unicode applied to Latin-1, which is how the reference implementation reads a
//! file. Regular expressions need a `str`; they run on a *stand-in* of the same length, where each non-ASCII byte is
//! replaced by an ASCII byte of the same class. Offsets found in the stand-in are therefore offsets in the source.

use std::borrow::Cow;

/// `\w` on a Latin-1 character.
pub fn is_word(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'_'
        | 0xaa | 0xb2 | 0xb3 | 0xb5 | 0xb9 | 0xba | 0xbc..=0xbe | 0xc0..=0xd6 | 0xd8..=0xf6 | 0xf8..=0xff)
}

/// `\s` on a Latin-1 character.
pub fn is_space(b: u8) -> bool {
    matches!(b, b'\t'..=b'\r' | 0x1c..=0x1f | b' ' | 0x85 | 0xa0)
}

pub fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// The first byte of an identifier (`[A-Za-z_]`).
pub fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// `^\w+$`
pub fn all_word(b: &[u8]) -> bool {
    !b.is_empty() && b.iter().all(|&c| is_word(c))
}

/// `^[A-Za-z_]\w*$`
pub fn is_identifier(b: &[u8]) -> bool {
    b.first().is_some_and(|&c| is_ident_start(c)) && all_word(b)
}

/// `^_*[A-Z][A-Z0-9_]*$`: by convention a macro or a constant.
pub fn is_caps(b: &[u8]) -> bool {
    let head = b.iter().find(|&&c| c != b'_');
    head.is_some_and(u8::is_ascii_uppercase)
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

pub fn trim(b: &[u8]) -> &[u8] {
    trim_end(trim_start(b))
}

pub fn trim_start(b: &[u8]) -> &[u8] {
    let n = b.iter().take_while(|&&c| is_space(c)).count();
    &b[n..]
}

pub fn trim_end(b: &[u8]) -> &[u8] {
    let n = b.iter().rev().take_while(|&&c| is_space(c)).count();
    &b[..b.len() - n]
}

/// Bytes as text; anything that is not UTF-8 becomes U+FFFD.
pub fn decode(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Runs of white space become one space, both ends trimmed.
pub fn collapse(b: &[u8]) -> Vec<u8> {
    collapse_until(b, usize::MAX).0
}

/// [`collapse`], cut to `cap` characters with a trailing `...`. Reads no further than it has to: arguments nest, and
/// reading each one whole would be quadratic.
pub fn collapse_capped(b: &[u8], cap: usize) -> Vec<u8> {
    let (mut out, cut) = collapse_until(b, cap);
    if cut {
        out.truncate(cap.saturating_sub(3));
        out.extend_from_slice(b"...");
    }
    out
}

/// Collapsed text and whether it is longer than `cap`.
fn collapse_until(b: &[u8], cap: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(b.len().min(cap).min(4096));
    let mut gap = false;
    for &c in b {
        if is_space(c) {
            gap = !out.is_empty();
            continue;
        }
        if gap {
            out.push(b' ');
            gap = false;
        }
        out.push(c);
        if out.len() > cap {
            return (out, true);
        }
    }
    (out, false)
}

fn stand_in(b: u8) -> u8 {
    match b {
        0x1c..=0x1f | 0x80..=0xff if is_space(b) => 0x0b,
        0x80..=0xff if is_word(b) => b'0',
        0x80..=0xff => 0x01,
        _ => b,
    }
}

/// The text regular expressions see: same length, same character classes, always ASCII.
pub fn seen(b: &[u8]) -> Cow<'_, str> {
    let plain = b.iter().all(|&c| c < 0x80 && !matches!(c, 0x1c..=0x1f));
    match std::str::from_utf8(b) {
        Ok(s) if plain => Cow::Borrowed(s),
        _ => Cow::Owned(b.iter().map(|&c| stand_in(c) as char).collect()),
    }
}

/// How far a parenthesis is followed before giving up on it.
const CLOSE_LIMIT: usize = 2000;

/// Offset just past the parenthesis opened at `open`.
pub fn close_paren(b: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let end = b.len().min(open.saturating_add(CLOSE_LIMIT));
    for (i, &c) in b.iter().enumerate().take(end).skip(open) {
        match c {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Macro arguments: split at commas outside brackets, each part trimmed.
pub fn split_args(b: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let (mut depth, mut from) = (0i32, 0);
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                out.push(trim(&b[from..i]));
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(trim(&b[from..]));
    out
}

/// Does `word` occur in `b` between word boundaries?
pub fn has_word(b: &[u8], word: &[u8]) -> bool {
    memchr::memmem::find_iter(b, word).any(|i| is_whole_word(b, i, i + word.len()))
}

pub fn is_whole_word(b: &[u8], start: usize, end: usize) -> bool {
    (start == 0 || !is_word(b[start - 1])) && b.get(end).is_none_or(|&c| !is_word(c))
}

/// Start of the word that ends at `end`.
pub fn word_start(b: &[u8], end: usize) -> usize {
    end - b[..end].iter().rev().take_while(|&&c| is_word(c)).count()
}

/// Offset of the first byte at or after `i` that is not a space or a tab.
pub fn skip_blanks(b: &[u8], i: usize) -> usize {
    i + b[i.min(b.len())..]
        .iter()
        .take_while(|&&c| is_blank(c))
        .count()
}

/// Offset just past the last byte before `end` that is not a space or a tab.
pub fn skip_blanks_back(b: &[u8], end: usize) -> usize {
    end - b[..end].iter().rev().take_while(|&&c| is_blank(c)).count()
}

/// Start of the line that contains `at`.
pub fn line_start(b: &[u8], at: usize) -> usize {
    memchr::memrchr(b'\n', &b[..at]).map_or(0, |i| i + 1)
}

/// Every line start in order.
pub fn line_starts(b: &[u8]) -> Vec<u32> {
    std::iter::once(0)
        .chain(memchr::memchr_iter(b'\n', b).map(|i| i as u32 + 1))
        .collect()
}

/// End of a preprocessor line that starts at or before `i`: the next newline that no backslash escapes.
pub fn logical_line_end(b: &[u8], mut i: usize) -> usize {
    while let Some(off) = memchr::memchr2(b'\n', b'\\', &b[i..]) {
        let at = i + off;
        if b[at] == b'\n' || at + 1 >= b.len() {
            return at;
        }
        i = at + 2;
    }
    b.len()
}

/// A preprocessor line `# word`: the bounds of the word, when `at` starts such a line.
pub fn directive_at(b: &[u8], at: usize) -> Option<(usize, usize)> {
    let hash = skip_blanks(b, at);
    if b.get(hash) != Some(&b'#') {
        return None;
    }
    let from = skip_blanks(b, hash + 1);
    let len = b[from..].iter().take_while(|&&c| is_word(c)).count();
    Some((from, from + len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsing_trims_and_cuts() {
        assert_eq!(collapse(b" a \n\t b  "), b"a b");
        assert_eq!(collapse_capped(b"abcdef", 6), b"abcdef");
        assert_eq!(collapse_capped(b"abcdef   ", 6), b"abcdef");
        assert_eq!(collapse_capped(b"abcdefg", 6), b"abc...");
    }

    #[test]
    fn stand_in_keeps_length_and_classes() {
        for b in 0..=255u8 {
            let one = [b];
            let s = seen(&one).into_owned();
            assert_eq!(s.len(), 1);
            let c = s.as_bytes()[0];
            assert_eq!(
                (is_word(b), is_space(b)),
                (is_word(c), is_space(c)),
                "byte {b:#x}"
            );
        }
    }

    #[test]
    fn words_and_constants() {
        assert!(is_caps(b"__M_WAITOK2") && !is_caps(b"_") && !is_caps(b"Foo") && !is_caps(b"2A"));
        assert!(has_word(b"a static b", b"static") && !has_word(b"nonstatic", b"static"));
        assert!(is_identifier(b"_a1") && !is_identifier(b"1a") && !is_identifier(b""));
    }

    #[test]
    fn logical_lines_follow_backslashes() {
        assert_eq!(logical_line_end(b"a \\\n b\nc", 0), 6);
        assert_eq!(logical_line_end(b"a \\", 0), 2);
        assert_eq!(logical_line_end(b"abc", 0), 3);
    }

    #[test]
    fn splitting_respects_brackets() {
        assert_eq!(
            split_args(b" a, f(b, c) ,{d,e}"),
            [&b"a"[..], b"f(b, c)", b"{d,e}"]
        );
    }
}
