//! Regular expressions from a rules file.
//!
//! `regex` runs them in linear time. A look-ahead at the end of an alternative, the usual kind in a rules file, is
//! rewritten so that `regex` can run it too: over a whole source file, backtracking is slow and gives up on long
//! searches. Only other look-around goes to `fancy-regex`, which stops at its limit instead of running away.

use anyhow::{Context, Result};

/// A compiled pattern. `Never` stands for a rule that is absent, so the check that needs it is off.
#[derive(Debug, Clone, Default)]
pub enum Pat {
    #[default]
    Never,
    Linear(regex::Regex),
    /// Look-aheads turned into the named groups [`AHEAD`]`0`, `1`, ...: a match ends where such a group starts.
    Ahead(regex::Regex, usize),
    Look(Box<fancy_regex::Regex>),
}

const AHEAD: &str = "ahead";

/// `x|y(?=z)` as `x|y(?P<ahead0>z)`, and the number of groups. `None` when look-around stands anywhere else.
fn name_aheads(src: &str) -> Option<(String, usize)> {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len() + 16);
    let (mut depth, mut in_class, mut count, mut copied) = (0usize, false, 0, 0);
    // Set while inside a look-ahead, which has to end its alternative.
    let mut ahead = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b']' => in_class = false,
            _ if in_class => {}
            b'[' => {
                in_class = true;
                // A bracket that comes first is a member of the class.
                i += usize::from(b.get(i + 1) == Some(&b'^'));
                i += usize::from(b.get(i + 1) == Some(&b']'));
            }
            b'(' => {
                let rest = &src[i..];
                if ["(?!", "(?<=", "(?<!"].iter().any(|l| rest.starts_with(l)) {
                    return None;
                }
                if rest.starts_with("(?=") {
                    if depth > 0 {
                        return None;
                    }
                    ahead = true;
                    out.push_str(&src[copied..i]);
                    out.push_str(&format!("(?P<{AHEAD}{count}>"));
                    copied = i + 3;
                    count += 1;
                }
                depth += 1;
            }
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0
                    && std::mem::take(&mut ahead)
                    && !matches!(b.get(i + 1), None | Some(b'|'))
                {
                    return None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out.push_str(&src[copied..]);
    (count > 0).then_some((out, count))
}

impl Pat {
    /// Matches anywhere in the text.
    pub fn search(src: &str) -> Result<Self> {
        Self::compile(src).with_context(|| format!("bad pattern {src:?}"))
    }

    /// Matches at the start of the text.
    pub fn prefix(src: &str) -> Result<Self> {
        Self::compile(&format!(r"\A(?:{src})")).with_context(|| format!("bad pattern {src:?}"))
    }

    /// Matches the whole text.
    pub fn whole(src: &str) -> Result<Self> {
        Self::compile(&format!(r"\A(?:{src})\z")).with_context(|| format!("bad pattern {src:?}"))
    }

    fn compile(src: &str) -> Result<Self> {
        // The analysed text is ASCII (see `text::seen`), so the small ASCII classes are enough. A pattern that could
        // split a character is refused in that mode and compiles with the Unicode classes instead.
        let linear = |src: &str| {
            let ascii = regex::RegexBuilder::new(src).unicode(false).build();
            ascii.or_else(|_| regex::Regex::new(src))
        };
        if let Ok(re) = linear(src) {
            return Ok(Self::Linear(re));
        }
        if let Some((named, count)) = name_aheads(src) {
            if let Ok(re) = linear(&named) {
                return Ok(Self::Ahead(re, count));
            }
        }
        Ok(Self::Look(Box::new(fancy_regex::Regex::new(src)?)))
    }

    pub fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Never => false,
            Self::Linear(re) | Self::Ahead(re, _) => re.is_match(text),
            Self::Look(re) => re.is_match(text).unwrap_or(false),
        }
    }

    /// Bounds of every match, left to right. A pattern in `Look` that hits its limit finds nothing further.
    pub fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        match self {
            Self::Never => Vec::new(),
            Self::Linear(re) => re.find_iter(text).map(|m| (m.start(), m.end())).collect(),
            Self::Ahead(re, count) => {
                let names: Vec<String> = (0..*count).map(|i| format!("{AHEAD}{i}")).collect();
                let (mut out, mut from) = (Vec::new(), 0);
                while let Some(c) = re.captures_at(text, from) {
                    let Some(m) = c.get(0) else { break };
                    let ahead = names.iter().find_map(|n| c.name(n)).map(|g| g.start());
                    let end = ahead.unwrap_or(m.end());
                    // What was only looked at is searched again. An empty match must still move on.
                    from = if end > m.start() { end } else { end + 1 };
                    if end > m.start() {
                        out.push((m.start(), end));
                    }
                    if from > text.len() || !text.is_char_boundary(from) {
                        break;
                    }
                }
                out
            }
            Self::Look(re) => re
                .find_iter(text)
                .map_while(Result::ok)
                .map(|m| (m.start(), m.end()))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchoring_covers_every_alternative() {
        let p = Pat::prefix("ab|cd").unwrap();
        assert!(p.is_match("cdx") && !p.is_match("xcd"));
        let w = Pat::whole("a|ab").unwrap();
        assert!(w.is_match("ab") && !w.is_match("abc"));
        assert!(Pat::prefix("(?i)AB").unwrap().is_match("abc"));
    }

    #[test]
    fn look_around_and_errors() {
        let p = Pat::search("un(?=lock)").unwrap();
        assert!(matches!(p, Pat::Ahead(..)));
        assert_eq!(p.find_all("unlock ununlock"), [(0, 2), (9, 11)]);
        let p = Pat::search(r"(?i)a|b[)|](?=c+)|(d)").unwrap();
        assert!(matches!(p, Pat::Ahead(..)));
        assert_eq!(p.find_all("A b)c b|x d"), [(0, 1), (2, 4), (10, 11)]);
        for other in [r"a(?!b)", r"(?<=a)b", r"a(?=b)c", r"(a(?=b))"] {
            assert!(
                matches!(Pat::search(other).unwrap(), Pat::Look(_)),
                "{other}"
            );
        }
        assert!(Pat::search("(").is_err());
        assert!(!Pat::Never.is_match(""));
    }
}
