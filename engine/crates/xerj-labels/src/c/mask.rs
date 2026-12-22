//! Same-length text that tree-sitter-c parses better.
//!
//! Kernel C is full of macros that are not C until the preprocessor has run: loops without a keyword, attributes, types
//! and operators as arguments. They are overwritten in place, so offsets still index the original source, and all
//! reported code comes from the original.

use super::rules::Masks;
use super::text::{self, is_blank, is_space, is_word};
use memchr::memmem;

/// Source being rewritten: the bytes for the parser and, when they differ, the stand-in the patterns see.
struct Buffer {
    raw: Vec<u8>,
    stand_in: Option<Vec<u8>>,
}

impl Buffer {
    fn new(raw: &[u8]) -> Self {
        let stand_in = match text::seen(raw) {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(s) => Some(s.into_bytes()),
        };
        Self {
            raw: raw.to_vec(),
            stand_in,
        }
    }

    fn seen(&self) -> &[u8] {
        self.stand_in.as_deref().unwrap_or(&self.raw)
    }

    fn seen_str(&self) -> &str {
        // Always ASCII: the stand-in is, and `raw` is used only when it is too.
        std::str::from_utf8(self.seen()).unwrap_or("")
    }

    fn put(&mut self, at: usize, new: &[u8]) {
        self.raw[at..at + new.len()].copy_from_slice(new);
        if let Some(s) = &mut self.stand_in {
            s[at..at + new.len()].copy_from_slice(new);
        }
    }

    fn fill(&mut self, from: usize, to: usize, with: u8) {
        self.raw[from..to].fill(with);
        if let Some(s) = &mut self.stand_in {
            s[from..to].fill(with);
        }
    }

    /// Overwrite with spaces, keeping newlines.
    fn blank(&mut self, from: usize, to: usize) {
        blank(&mut self.raw[from..to]);
        if let Some(s) = &mut self.stand_in {
            blank(&mut s[from..to]);
        }
    }
}

fn blank(b: &mut [u8]) {
    for c in b {
        if *c != b'\n' {
            *c = b' ';
        }
    }
}

pub fn mask(source: &[u8], rules: &Masks) -> Vec<u8> {
    let mut b = Buffer::new(source);
    for pattern in [&rules.attribute_functions, &rules.attributes] {
        for (from, to) in pattern.find_all(b.seen_str()) {
            b.blank(from, to);
        }
    }
    loop_macros(&mut b, rules);
    type_arguments(&mut b);
    operator_arguments(&mut b);
    empty_arguments(&mut b);
    case_ranges(&mut b);
    volatile_asm(&mut b);
    switch_macros(&mut b);
    b.raw
}

/// `FOREACH(x, list) {` becomes `while  (x, list) {`.
fn loop_macros(b: &mut Buffer, rules: &Masks) {
    if matches!(rules.loop_macros, super::pattern::Pat::Never) {
        return;
    }
    let t = b.seen();
    let name_of = |s: &[u8]| {
        rules
            .loop_macros
            .is_match(std::str::from_utf8(s).unwrap_or(""))
    };
    let mut edits = Vec::new();
    // Start of the current line, how far newlines were looked for, and the first visible byte of the line. Kept while
    // scanning: lines can be very long.
    let (mut line, mut scanned, mut first) = (0, 0, None);
    for open in memchr::memchr_iter(b'(', t) {
        let name_end = text::skip_blanks_back(t, open);
        let start = text::word_start(t, name_end);
        // The shortest name that still has room for "while".
        if open - start < 5 || start == name_end || (start > 0 && t[start - 1] == b'#') {
            continue;
        }
        if !name_of(&t[start..name_end]) {
            continue;
        }
        if let Some(i) = memchr::memrchr(b'\n', &t[scanned..start]) {
            line = scanned + i + 1;
            first = None;
        }
        scanned = start;
        if first.is_none() {
            first = t[line..start].iter().copied().find(|&c| !is_space(c));
        }
        if let Some(c) = first {
            let before = text::trim_end(&t[line..start]);
            if c == b'#' || !before.last().is_some_and(|l| b"){};:e".contains(l)) {
                continue;
            }
        }
        let Some(end) = text::close_paren(t, open) else {
            continue;
        };
        if t[open..end].iter().all(|c| b"() \t\n".contains(c)) {
            continue;
        }
        let next = text::trim_start(&t[end..t.len().min(end + 40)]).first();
        if !next.is_some_and(|c| b";,)\\".contains(c)) {
            edits.push((start, open));
        }
    }
    for (start, open) in edits {
        b.put(start, b"while");
        b.fill(start + 5, open, b' ');
    }
}

/// Every position just after a comma or an opening parenthesis.
fn argument_starts(t: &[u8]) -> impl Iterator<Item = usize> + '_ {
    memchr::memchr2_iter(b',', b'(', t).map(|i| i + 1)
}

/// `MACRO(struct foo *, x)`: the type becomes one identifier.
fn type_arguments(b: &mut Buffer) {
    let t = b.seen();
    let mut edits = Vec::new();
    for at in argument_starts(t) {
        let from = at + t[at..].iter().take_while(|&&c| is_space(c)).count();
        if !t.get(from).is_some_and(|&c| is_word(c)) {
            continue;
        }
        let run = |c: &&u8| is_word(**c) || is_space(**c) || **c == b'*';
        let stop = from + t[from..].iter().take_while(run).count();
        if !matches!(t.get(stop), Some(b',' | b')')) {
            continue;
        }
        let to = from + text::trim_end(&t[from..stop]).len();
        if is_type(&t[from..to]) && (t[at - 1] == b',' || first_argument_of_macro(t, at, to)) {
            edits.push((from, to));
        }
    }
    for (from, to) in edits {
        for i in from..to {
            if !is_word(b.seen()[i]) {
                b.put(i, b"_");
            }
        }
    }
}

/// `sizeof(T)`, casts and parameter lists are legal C: only `MACRO(type, ...` needs help.
fn first_argument_of_macro(t: &[u8], at: usize, to: usize) -> bool {
    let next = to + t[to..].iter().take_while(|c| b" \t\n".contains(c)).count();
    if t.get(next) != Some(&b',') {
        return false;
    }
    let near = &t[at.saturating_sub(60)..at - 1];
    let near = near.strip_suffix(b"\n").unwrap_or(near);
    let end = text::skip_blanks_back(near, near.len());
    let word = &near[text::word_start(near, end)..end];
    const NOT_MACROS: [&[u8]; 7] = [
        b"sizeof",
        b"offsetof",
        b"__offsetof",
        b"if",
        b"while",
        b"return",
        b"typeof",
    ];
    !word.is_empty() && !NOT_MACROS.contains(&word)
}

/// A pointer to anything, `struct x`, or a built-in integer type.
fn is_type(t: &[u8]) -> bool {
    let stars = t.iter().rev().take_while(|&&c| c == b'*').count();
    let words = &t[..t.len() - stars];
    let words = if stars > 0 {
        &words[..text::skip_blanks_back(words, words.len())]
    } else {
        words
    };
    if words.iter().any(|&c| !is_word(c) && !is_blank(c)) {
        return false;
    }
    let tokens: Vec<&[u8]> = words
        .split(|&c| is_blank(c))
        .filter(|w| !w.is_empty())
        .collect();
    let Some((last, before)) = tokens.split_last() else {
        return false;
    };
    let is_cv = |w: &&[u8]| matches!(*w, b"const" | b"volatile");
    let is_tag = |w: &&[u8]| matches!(*w, b"struct" | b"union" | b"enum");
    let is_sign = |w: &&[u8]| matches!(*w, b"unsigned" | b"signed");
    if stars > 0 {
        return before.iter().all(|w| is_cv(w) || is_tag(w) || is_sign(w));
    }
    if let Some((tag, cv)) = before.split_last() {
        if is_tag(tag) && cv.iter().all(is_cv) {
            return true;
        }
    }
    let unsigned = before.first().is_some_and(is_sign);
    match &before[usize::from(unsigned)..] {
        [] => is_builtin(last),
        [b"long"] => *last == b"long" && words.ends_with(b"long long"),
        _ => false,
    }
}

fn is_builtin(w: &[u8]) -> bool {
    matches!(
        w,
        b"int" | b"char" | b"long" | b"short" | b"unsigned" | b"bool" | b"size_t"
    ) || matches!(w, b"uint8_t" | b"uint16_t" | b"uint32_t" | b"uint64_t")
        || matches!(w, b"int8_t" | b"int16_t" | b"int32_t" | b"int64_t")
}

/// `ASSERT3U(a, ==, b)`: the operator becomes a number.
fn operator_arguments(b: &mut Buffer) {
    let t = b.seen();
    let mut edits = Vec::new();
    for at in argument_starts(t) {
        let from = text::skip_blanks(t, at);
        let len = match &t[from..t.len().min(from + 2)] {
            b"==" | b"!=" | b"<=" | b">=" | b"&&" | b"||" => 2,
            [b'<' | b'>' | b'&', ..] => 1,
            _ => continue,
        };
        if matches!(t.get(text::skip_blanks(t, from + len)), Some(b',' | b')')) {
            edits.push((from, from + len));
        }
    }
    for (from, to) in edits {
        b.fill(from, to, b'0');
    }
}

/// `M(a, , b)` gets a value; the comma of `M(, b)` goes away.
fn empty_arguments(b: &mut Buffer) {
    let t = b.seen();
    let mut edits = Vec::new();
    for at in argument_starts(t) {
        let next = text::skip_blanks(t, at);
        if t.get(next) != Some(&b',') {
            continue;
        }
        if next > at {
            edits.push((at, next, b'0'));
        } else if t[at - 1] == b'('
            && t.get(text::skip_blanks(t, at + 1))
                .is_some_and(|&c| is_word(c))
        {
            edits.push((at, at + 1, b' '));
        }
    }
    for (from, to, first) in edits {
        b.fill(from, to, b' ');
        b.put(from, &[first]);
    }
}

/// `case 1 ... 5:` becomes a sum.
fn case_ranges(b: &mut Buffer) {
    let t = b.seen();
    let mut edits = Vec::new();
    let mut from = 0;
    while let Some(i) = memmem::find(&t[from..], b"case") {
        let start = from + i;
        from = start + 4;
        if !text::is_whole_word(t, start, from) {
            continue;
        }
        while from < t.len() && !b":;\n{}".contains(&t[from]) {
            if t[from..].starts_with(b"...") {
                edits.push(from);
                from += 3;
                break;
            }
            from += 1;
        }
    }
    for at in edits {
        b.put(at, b" + ");
    }
}

/// `asm __volatile` is not in the grammar; `asm volatile` is.
fn volatile_asm(b: &mut Buffer) {
    const WORD: &[u8] = b"__volatile";
    let t = b.seen();
    let mut edits = Vec::new();
    for at in memmem::find_iter(t, WORD) {
        let before = text::trim_end(&t[..at]);
        let word = &before[text::word_start(before, before.len())..];
        let is_asm = matches!(word, b"asm" | b"__asm" | b"asm__" | b"__asm__");
        if is_asm && before.len() < at && text::is_whole_word(t, at, at + WORD.len()) {
            edits.push(at);
        }
    }
    for at in edits {
        b.put(at, b"volatile  ");
    }
}

/// `switch MACRO(x)`: the macro name goes away.
fn switch_macros(b: &mut Buffer) {
    let t = b.seen();
    let mut edits = Vec::new();
    for at in memmem::find_iter(t, b"switch") {
        let name = text::skip_blanks(t, at + 6);
        if name == at + 6 || (at > 0 && is_word(t[at - 1])) {
            continue;
        }
        let end = name + t[name..].iter().take_while(|&&c| is_word(c)).count();
        if text::is_identifier(&t[name..end]) && t.get(end) == Some(&b'(') {
            edits.push((name, end));
        }
    }
    for (from, to) in edits {
        b.fill(from, to, b' ');
    }
}

/// Blank conditional directives and every `#else`, `#elif` and `#if 0` branch, keeping one consistent configuration.
pub fn blank_else(t: &[u8]) -> Vec<u8> {
    #[derive(Clone, Copy, PartialEq)]
    enum Branch {
        Kept,
        /// The body of `#if 0`: its `#else` is the branch to keep.
        IfZero,
        Dropped,
    }
    let mut out = t.to_vec();
    let mut stack: Vec<Branch> = Vec::new();
    let mut dropped = 0usize; // levels that are not `Kept`
    let mut pos = 0;
    let mut line = 0;
    while line < t.len() {
        let word = text::directive_at(t, line).map(|(from, to)| (&t[from..to], to));
        let Some((word @ (b"if" | b"ifdef" | b"ifndef" | b"elif" | b"else" | b"endif"), to)) = word
        else {
            match memchr::memchr(b'\n', &t[line..]) {
                Some(i) => line += i + 1,
                None => break,
            }
            continue;
        };
        let end = text::logical_line_end(t, to);
        blank(&mut out[line..end]);
        if dropped > 0 {
            blank(&mut out[pos..line]);
        }
        let is_dropped = |b: Option<&Branch>| usize::from(b.is_some_and(|b| *b != Branch::Kept));
        match word {
            b"elif" | b"else" => {
                if let Some(top) = stack.last_mut() {
                    dropped -= is_dropped(Some(top));
                    let keep = *top == Branch::IfZero && word == b"else";
                    *top = if keep { Branch::Kept } else { Branch::Dropped };
                    dropped += is_dropped(Some(top));
                }
            }
            b"endif" => dropped -= is_dropped(stack.pop().as_ref()),
            _ => {
                let zero = word == b"if" && text::trim(&t[to..end]) == b"0";
                stack.push(if zero { Branch::IfZero } else { Branch::Kept });
                dropped += usize::from(zero);
            }
        }
        pos = end;
        match memchr::memchr(b'\n', &t[end..]) {
            Some(i) => line = end + i + 1,
            None => break,
        }
    }
    if dropped > 0 {
        blank(&mut out[pos..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c::rules::CRules;

    fn masked(src: &str) -> String {
        let rules = CRules::from_value(&serde_json::json!({
            "functions": [], "sink_classes": {},
            "parser": {
                "attributes": r"__(?:unused|packed)\b|\b_Nonnull\b(?=[ \t\n])",
                "attribute_functions": r"\b__aligned",
                "loop_macros": r"\w*FOREACH\w*"
            }
        }))
        .unwrap();
        let out = mask(src.as_bytes(), &rules.masks);
        assert_eq!(out.len(), src.len());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn attributes_are_blanked() {
        assert_eq!(masked("int x __unused;"), "int x         ;");
        assert_eq!(masked("a _Nonnull b"), "a          b");
        assert_eq!(masked("int x __aligned(f(8));"), "int x                ;");
    }

    #[test]
    fn loops_become_while() {
        assert_eq!(
            masked("\tTAILQ_FOREACH(f, &h, l) {"),
            "\twhile        (f, &h, l) {"
        );
        for same in [
            "#define FOREACH(x) for (;;)",
            "x = FOREACH(a, b) {",
            "FOREACH(a, b);",
            "FOREACH() {",
        ] {
            assert_eq!(masked(same), same);
        }
    }

    #[test]
    fn arguments_that_are_not_expressions() {
        assert_eq!(masked("M(struct a *, b)"), "M(struct_a__, b)");
        assert_eq!(masked("sizeof(struct a *)"), "sizeof(struct a *)");
        assert_eq!(masked("f(x, unsigned int)"), "f(x, unsigned_int)");
        assert_eq!(masked("f(x, y z)"), "f(x, y z)");
        assert_eq!(masked("A(a, ==, b)"), "A(a, 00, b)");
        assert_eq!(masked("A(a, , b)"), "A(a,0, b)");
        assert_eq!(masked("A(, b)"), "A(  b)");
    }

    #[test]
    fn case_ranges_asm_and_switch() {
        assert_eq!(masked("case 1 ... 5:"), "case 1  +  5:");
        assert_eq!(masked("f(a, ...)"), "f(a, ...)");
        assert_eq!(masked("__asm __volatile(\"x\")"), "__asm volatile  (\"x\")");
        assert_eq!(masked("switch SCARG(x)"), "switch      (x)");
    }

    #[test]
    fn one_branch_of_each_conditional_survives() {
        let f = |s: &str| String::from_utf8(blank_else(s.as_bytes())).unwrap();
        assert_eq!(
            f("#if A\na\n#else\nb\n#endif\nc"),
            "     \na\n     \n \n      \nc"
        );
        assert_eq!(
            f("#if 0\na\n#else\nb\n#endif"),
            "     \n \n     \nb\n      "
        );
        assert_eq!(f("#endif\n#else\nx"), "      \n     \nx");
    }
}
