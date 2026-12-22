//! Interned source text of one function. Two expressions are the same when their text without white space is.

use super::text;
use std::collections::HashMap;
use std::rc::Rc;

pub type Sym = u32;

/// Longest expression compared; longer ones are cut.
const TEXT_LIMIT: usize = 4000;

/// Total text kept for one function. Nested expressions repeat their parts, so a hostile file could ask for the square
/// of its size.
const TOTAL_LIMIT: usize = 64 << 20;

#[derive(Clone)]
pub struct Word {
    pub raw: Rc<[u8]>,
    /// Present only when patterns must not see the bytes themselves.
    stand_in: Option<Rc<str>>,
}

impl Word {
    pub fn new(raw: &[u8]) -> Self {
        let stand_in = match text::seen(raw) {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(s) => Some(s.into()),
        };
        Self {
            raw: raw.into(),
            stand_in,
        }
    }

    /// The text as patterns see it.
    pub fn seen(&self) -> &str {
        match &self.stand_in {
            Some(s) => s,
            None => std::str::from_utf8(&self.raw).unwrap_or(""),
        }
    }
}

#[derive(Default)]
pub struct Words {
    ids: HashMap<Rc<[u8]>, Sym>,
    list: Vec<Word>,
    total: usize,
}

impl Words {
    /// The id of `text`, or `None` when the function has used up its share of memory.
    pub fn intern(&mut self, text: &[u8]) -> Option<Sym> {
        if let Some(&s) = self.ids.get(text) {
            return Some(s);
        }
        self.total += text.len();
        if self.total > TOTAL_LIMIT {
            return None;
        }
        let word = Word::new(text);
        let id = self.list.len() as Sym;
        self.ids.insert(Rc::clone(&word.raw), id);
        self.list.push(word);
        Some(id)
    }

    pub fn find(&self, text: &[u8]) -> Option<Sym> {
        self.ids.get(text).copied()
    }

    pub fn get(&self, s: Sym) -> &Word {
        &self.list[s as usize]
    }
}

/// Source text without white space.
pub fn squeeze(b: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if b.len() >= TEXT_LIMIT {
        return b[..TEXT_LIMIT].into();
    }
    if b.iter().any(|c| matches!(c, b' ' | b'\n' | b'\t')) {
        return b
            .iter()
            .copied()
            .filter(|&c| !text::is_space(c))
            .collect::<Vec<_>>()
            .into();
    }
    b.into()
}

/// The variable a path starts from: `*(a->b)` gives `a`. Text that does not start with one is returned whole.
pub fn root(path: &[u8]) -> &[u8] {
    let from = path.iter().take_while(|c| b"&*(".contains(c)).count();
    let len = path[from..]
        .iter()
        .take_while(|&&c| text::is_word(c))
        .count();
    if len == 0 {
        path
    } else {
        &path[from..from + len]
    }
}

/// `a[i].x` and `a[j].x` count as one path: the innermost brackets are emptied.
pub fn drop_indices(path: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !path.contains(&b'[') {
        return path.into();
    }
    let mut out = Vec::with_capacity(path.len());
    let mut open = None; // where the last unmatched '[' went in `out`
    for &c in path {
        match (c, open) {
            (b'[', _) => open = Some(out.len()),
            (b']', Some(at)) => {
                out.truncate(at + 1);
                open = None;
            }
            _ => {}
        }
        out.push(c);
    }
    out.into()
}

/// Text after any leading `(type)` casts. With `stars_inside`, a star may stand anywhere in the parentheses.
pub fn after_casts(mut t: &[u8], stars_inside: bool) -> &[u8] {
    while let Some(rest) = t.strip_prefix(b"(") {
        let words = rest.iter().take_while(|&&c| text::is_word(c)).count();
        let len = if stars_inside {
            rest.iter()
                .take_while(|&&c| text::is_word(c) || c == b'*')
                .count()
        } else if words > 0 {
            words + rest[words..].iter().take_while(|&&c| c == b'*').count()
        } else {
            0
        };
        match rest[len..].strip_prefix(b")") {
            Some(next) if len > 0 => t = next,
            _ => break,
        }
    }
    t
}

/// `^[\w.\->]+$`: a variable or a chain of members.
pub fn is_path(b: &[u8]) -> bool {
    !b.is_empty() && b.iter().all(|&c| text::is_word(c) || b".->".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_helpers() {
        assert_eq!(&*squeeze(b"a + \n b"), b"a+b");
        assert_eq!(root(b"&(*foo)->x"), b"foo");
        assert_eq!(root(b"!x"), b"!x");
        assert_eq!(&*drop_indices(b"a[b[i]].c[2]"), b"a[b[]].c[]");
        assert_eq!(after_casts(b"(char*)(x)p", false), b"p");
        assert_eq!(after_casts(b"(f(x))", false), b"(f(x))");
        assert_eq!(after_casts(b"(*)p", true), b"p");
        assert_eq!(after_casts(b"(*)p", false), b"(*)p");
    }
}
