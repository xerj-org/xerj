//! Facts about a whole file that a single function cannot see.

use super::rules::{CRules, FnRule};
use super::text::{self, is_word};
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// What the rules say about a function name.
#[derive(Default)]
pub struct Callee<'r> {
    pub rule: Option<&'r FnRule>,
    /// Sink class and reason.
    pub sink: Option<(&'r str, &'r str)>,
    /// Listed as one side of a lock pair: is it the lock side, and the group.
    pub lock_pair: Option<(bool, &'r str)>,
    /// Named like a lock operation: is it the lock side, and the lock's normalised name.
    pub lock_name: Option<(bool, Vec<u8>)>,
    pub noreturn: bool,
    pub bounding: bool,
    pub transparent: bool,
    pub alloc_like: bool,
    pub mutex: bool,
    pub consumer: bool,
    pub handoff: bool,
    pub lock_context: bool,
    pub non_use: bool,
}

/// A function definition found by layout alone: `{` in column 0 after a parameter list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub brace: usize,
    pub name: usize,
    pub name_end: usize,
}

/// Where a file releases locks.
struct Unlocks {
    /// Function name to the ranges of its bodies.
    bodies: HashMap<Box<[u8]>, Vec<(usize, usize)>>,
    /// Normalised lock name to the offsets of the calls that release it, in order.
    calls: HashMap<Vec<u8>, Vec<usize>>,
}

pub struct File<'a> {
    pub raw: &'a [u8],
    pub rules: &'a CRules,
    pub heads: Vec<Head>,
    starts: Vec<u32>,
    /// Offsets of every `}` in column 0.
    closings: Vec<usize>,
    /// Macros of this file that hide a `goto` or a `return`.
    jumps: HashSet<Box<[u8]>>,
    callees: RefCell<HashMap<Box<[u8]>, Rc<Callee<'a>>>>,
    unlocks: OnceCell<Unlocks>,
}

impl<'a> File<'a> {
    pub fn new(raw: &'a [u8], rules: &'a CRules) -> Self {
        let mut closings = Vec::new();
        let mut heads = Vec::new();
        for i in memchr::memchr2_iter(b'{', b'}', raw) {
            if i > 0 && raw[i - 1] != b'\n' {
                continue;
            }
            if raw[i] == b'}' {
                closings.push(i);
            } else {
                heads.extend(head_before(raw, i));
            }
        }
        Self {
            raw,
            rules,
            heads,
            starts: text::line_starts(raw),
            closings,
            jumps: jump_macros(raw),
            callees: RefCell::default(),
            unlocks: OnceCell::new(),
        }
    }

    /// Line of an offset, from 1.
    pub fn line(&self, at: u32) -> u32 {
        self.starts.partition_point(|&s| s <= at) as u32
    }

    /// Column of an offset, from 1.
    pub fn column(&self, at: u32) -> u32 {
        at - self.starts[self.line(at) as usize - 1] + 1
    }

    /// Offset past the `}` in column 0 that closes the body opened at `brace`.
    pub fn end_of(&self, brace: usize) -> Option<usize> {
        let i = self.closings.partition_point(|&c| c < brace);
        self.closings.get(i).map(|c| c + 1)
    }

    /// What the rules say about `name`, which for a call through a pointer is `->field`.
    pub fn callee(&self, name: &[u8]) -> Rc<Callee<'a>> {
        if let Some(c) = self.callees.borrow().get(name) {
            return Rc::clone(c);
        }
        let c = Rc::new(self.describe(name));
        self.callees.borrow_mut().insert(name.into(), Rc::clone(&c));
        c
    }

    fn describe(&self, name: &[u8]) -> Callee<'a> {
        let r = self.rules;
        let seen = text::seen(name);
        let rule = r.function(name);
        let sink = match rule {
            Some(f) => Some((f.sink_class.as_str(), f.why.as_str())),
            None => std::str::from_utf8(name).ok().and_then(|n| r.sink(n)),
        };
        let through_pointer = name.starts_with(b"->");
        let lock_name = match self.normal_lock(&seen) {
            _ if through_pointer || !r.locks.lock.is_match(&seen) => None,
            (bare, _) if r.locks.not_lock.is_match(&bare) => None,
            (bare, unlocks) => Some((!unlocks, self.lock_alias(&bare))),
        };
        Callee {
            rule,
            sink,
            lock_pair: r
                .locks
                .pairs
                .get(&*seen)
                .map(|(lock, group)| (*lock, group.as_str())),
            lock_name,
            noreturn: rule.is_some_and(|f| f.roles.any(super::rules::Roles::NORETURN))
                || r.noreturn.contains(&*seen)
                || self.jumps.contains(name),
            bounding: r.bounding.is_match(&seen),
            transparent: r.transparent.is_match(&seen),
            alloc_like: sink.is_none() && r.alloc_like.is_match(&seen),
            mutex: r.locks.mutex.is_match(&seen),
            consumer: r.locks.consumers.is_match(&seen),
            handoff: r.locks.handoff.is_match(&seen),
            lock_context: r.locks.context.is_match(&seen),
            non_use: r.non_use.is_match(&seen),
        }
    }

    /// The name without its unlock marker, and whether it had one.
    fn normal_lock(&self, name: &str) -> (String, bool) {
        let mut bare = String::with_capacity(name.len());
        let mut from = 0;
        for (s, e) in self.rules.locks.unlock_marker.find_all(name) {
            bare.push_str(&name[from..s]);
            from = e;
        }
        bare.push_str(&name[from..]);
        let unlocks = bare.len() != name.len();
        (bare, unlocks)
    }

    fn lock_alias(&self, bare: &str) -> Vec<u8> {
        let bare = bare.to_ascii_lowercase();
        self.rules
            .locks
            .aliases
            .get(&bare)
            .unwrap_or(&bare)
            .clone()
            .into_bytes()
    }

    /// Does a function of this file called `name` release `lock` somewhere?
    pub fn releases(&self, name: &[u8], lock: &[u8]) -> bool {
        let u = self.unlocks.get_or_init(|| self.find_unlocks());
        let (Some(bodies), Some(calls)) = (u.bodies.get(name), u.calls.get(lock)) else {
            return false;
        };
        bodies.iter().any(|&(from, to)| {
            let i = calls.partition_point(|&c| c < from);
            calls.get(i).is_some_and(|&c| c < to)
        })
    }

    fn find_unlocks(&self) -> Unlocks {
        let mut bodies: HashMap<Box<[u8]>, Vec<_>> = HashMap::new();
        for h in &self.heads {
            if let Some(end) = self.end_of(h.brace) {
                bodies
                    .entry(self.raw[h.name..h.name_end].into())
                    .or_default()
                    .push((h.brace, end));
            }
        }
        let mut calls: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        for open in memchr::memchr_iter(b'(', self.raw) {
            let end = text::skip_blanks_back(self.raw, open);
            let start = text::word_start(self.raw, end);
            if !text::is_identifier(&self.raw[start..end]) {
                continue;
            }
            if let (bare, true) = self.normal_lock(&text::seen(&self.raw[start..end])) {
                calls.entry(self.lock_alias(&bare)).or_default().push(start);
            }
        }
        Unlocks { bodies, calls }
    }
}

/// Macros defined with arguments whose text jumps unconditionally. A call to one ends the statement list.
fn jump_macros(t: &[u8]) -> HashSet<Box<[u8]>> {
    let mut out = HashSet::new();
    let mut line = 0;
    loop {
        let mut next_from = line;
        if let Some((name, open)) = function_macro_at(t, line) {
            let end = text::logical_line_end(t, open + 1);
            let body = &t[open..end];
            let jumps = text::has_word(body, b"goto") || text::has_word(body, b"return");
            if jumps && !text::has_word(body, b"if") {
                out.insert(name.into());
            }
            next_from = end;
        }
        match memchr::memchr(b'\n', &t[next_from..]) {
            Some(i) => line = next_from + i + 1,
            None => return out,
        }
    }
}

/// `#define NAME(` at the start of a line: the name and the offset of the parenthesis.
fn function_macro_at(t: &[u8], line: usize) -> Option<(&[u8], usize)> {
    let (from, to) = text::directive_at(t, line)?;
    let name = text::skip_blanks(t, to);
    if &t[from..to] != b"define" || name == to {
        return None;
    }
    let end = name + t[name..].iter().take_while(|&&c| is_word(c)).count();
    (end > name && t.get(end) == Some(&b'(')).then(|| (&t[name..end], end))
}

/// How much text before a `{` is searched for the parameter list.
const HEAD_LIMIT: usize = 3000;

const KEYWORDS: [&[u8]; 13] = [
    b"if",
    b"else",
    b"while",
    b"for",
    b"do",
    b"switch",
    b"return",
    b"sizeof",
    b"case",
    b"default",
    b"goto",
    b"break",
    b"continue",
];

pub fn is_keyword(w: &[u8]) -> bool {
    KEYWORDS.contains(&w)
}

/// The function whose body opens at `brace`, when the code before it ends with `name(...)`.
fn head_before(t: &[u8], brace: usize) -> Option<Head> {
    let base = brace.saturating_sub(HEAD_LIMIT);
    let mut h = t[base..brace].to_vec();
    blank_comments(&mut h);
    blank_directives(&mut h);
    let end = text::trim_end(&h).len();
    if end == 0 || h[end - 1] != b')' {
        return None;
    }
    let mut depth = 0;
    let open = (0..end).rev().find(|&i| {
        match h[i] {
            b')' => depth += 1,
            b'(' => depth -= 1,
            _ => return false,
        }
        depth == 0
    })?;
    let name_end = text::trim_end(&h[..open]).len();
    let name = text::word_start(&h, name_end);
    if name == name_end || is_keyword(&h[name..name_end]) {
        return None;
    }
    Some(Head {
        brace,
        name: base + name,
        name_end: base + name_end,
    })
}

/// Comments become spaces, newlines included.
fn blank_comments(t: &mut [u8]) {
    let mut from = 0;
    while let Some(i) = memchr::memmem::find(&t[from..], b"/*") {
        let start = from + i;
        let Some(len) = memchr::memmem::find(&t[start + 2..], b"*/") else {
            return;
        };
        from = start + 2 + len + 2;
        t[start..from].fill(b' ');
    }
}

/// Preprocessor lines become spaces, except their newline.
fn blank_directives(t: &mut [u8]) {
    let mut line = 0;
    while line < t.len() {
        let end = memchr::memchr(b'\n', &t[line..]).map_or(t.len(), |i| line + i);
        if t.get(text::skip_blanks(t, line)) == Some(&b'#') {
            t[line..end].fill(b' ');
        }
        line = end + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> CRules {
        CRules::from_value(&serde_json::json!({
            "functions": [], "sink_classes": {},
            "engine": {"locks": {"lock": "(?i)lock$", "unlock_marker": "(?i)un(?=lock)", "not_lock": "try",
                                 "aliases": {"sx_lock": "sx_xlock"}}}
        }))
        .unwrap()
    }

    fn names(src: &str) -> Vec<String> {
        let r = rules();
        let f = File::new(src.as_bytes(), &r);
        f.heads
            .iter()
            .map(|h| src[h.name..h.name_end].to_owned())
            .collect()
    }

    #[test]
    fn heads_by_layout() {
        assert_eq!(names("int\nf(int a)\n{\n}\nstruct s\n{\n};\n"), ["f"]);
        assert_eq!(
            names("int\nf(int a) /* why */\n#ifdef X\n#endif\n{\n}\n"),
            ["f"]
        );
        assert_eq!(names("if (x)\n{\n}\n(x)\n{\n"), Vec::<String>::new());
    }

    #[test]
    fn locks_are_normalised() {
        let r = rules();
        let src = b"void\nf(void)\n{\n\tSX_UNLOCK(&a);\n}\n";
        let f = File::new(src, &r);
        assert_eq!(
            f.callee(b"sx_unlock").lock_name,
            Some((false, b"sx_xlock".to_vec()))
        );
        assert_eq!(f.callee(b"trylock").lock_name, None);
        assert_eq!(f.callee(b"->lock").lock_name, None);
        assert!(f.releases(b"f", b"sx_xlock") && !f.releases(b"g", b"sx_xlock"));
    }

    #[test]
    fn macros_that_jump() {
        let src = b"#define BAIL(x) do { e = (x); \\\n goto out; } while (0)\n#define T(x) if (x) return\n#define N return\n";
        let r = rules();
        let f = File::new(src, &r);
        assert!(f.callee(b"BAIL").noreturn && !f.callee(b"T").noreturn && !f.callee(b"N").noreturn);
    }

    #[test]
    fn lines_and_columns() {
        let r = rules();
        let f = File::new(b"ab\ncd", &r);
        assert_eq!((f.line(0), f.line(2), f.line(3), f.column(4)), (1, 1, 2, 2));
    }
}
