//! The definitions of names the shown code uses: `path:line: text`.
//!
//! A shown line such as `timeout(DEADLINE_MS)` leaves the question it was
//! asked for open. An agent then searches for the constant, one more call.
//! These lines answer that before it is asked.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::{words, Sym};

/// Lines printed.
const MOST: usize = 14;
/// Longest printed text, in characters.
const MAX_TEXT_CHARS: usize = 200;
/// A name defined in more places than this says nothing without its scope.
const MAX_DEFINITIONS: usize = 6;
/// Names looked up.
pub const MAX_WANTED: usize = 80;

/// Where a name is defined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    pub path: String,
    pub sym: Sym,
}

/// A name of the shown code: how much the lines using it matter, and the
/// file that uses it first.
#[derive(Debug, Clone, PartialEq)]
pub struct Wanted {
    pub name: String,
    pub weight: f64,
    pub path: String,
}

/// The search for where `names` are defined.
pub fn query(names: &[String]) -> Value {
    json!({
        "size": 400,
        "_source": ["ax_path", "name", "kind", "start_line", "end_line"],
        "query": {"bool": {"filter": [
            {"terms": {"name": names}},
            {"exists": {"field": "code"}}
        ]}}
    })
}

/// The definitions in the answer to [`query`]. `shown` gives an indexed path
/// as the page prints it.
pub fn defs_of(response: &Value, shown: impl Fn(&str) -> String) -> HashMap<String, Vec<Def>> {
    let mut out: HashMap<String, Vec<Def>> = HashMap::new();
    let hits = response.pointer("/hits/hits").and_then(Value::as_array);
    for s in hits.into_iter().flatten().filter_map(|h| h.get("_source")) {
        let text = |k: &str| s.get(k).and_then(Value::as_str);
        let line = |k: &str| s.get(k).and_then(Value::as_u64).map(|n| n as usize);
        let (Some(path), Some(name), Some(start)) =
            (text("ax_path"), text("name"), line("start_line"))
        else {
            continue;
        };
        out.entry(name.to_string()).or_default().push(Def {
            path: shown(path),
            sym: Sym {
                name: name.to_string(),
                kind: text("kind").unwrap_or_default().to_string(),
                start,
                end: line("end_line").unwrap_or(start),
            },
        });
    }
    out
}

fn is_constant(name: &str) -> bool {
    name.len() >= 4
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// `snake_case`, `camelCase` or `UPPER_CASE`: a name, not a word.
fn is_name(w: &str) -> bool {
    let b = w.as_bytes();
    let low = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    is_constant(w)
        || b.windows(3).any(|t| low(t[0]) && t[1] == b'_' && low(t[2]))
        || b.windows(2)
            .any(|t| t[0].is_ascii_lowercase() && t[1].is_ascii_uppercase())
}

/// The names on a line of code. String contents are not names; of a comment
/// only what stands in backticks is.
fn names_on(line: &str) -> Vec<&str> {
    let comment = words::is_comment(line);
    let mut out = Vec::new();
    // Odd pieces are inside the quotes.
    let quote = if comment { '`' } else { '"' };
    for (i, piece) in line.split(quote).enumerate() {
        if (i % 2 == 1) != comment {
            continue;
        }
        for w in piece.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if w.len() >= 3 && !w.as_bytes()[0].is_ascii_digit() && is_name(w) && !out.contains(&w)
            {
                out.push(w);
            }
        }
    }
    out
}

/// The names of `lines` (`path`, `text`, weight), heaviest first.
pub fn wanted<'a>(lines: impl Iterator<Item = (&'a str, &'a str, f64)>) -> Vec<Wanted> {
    let mut at: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<Wanted> = Vec::new();
    for (path, text, weight) in lines {
        for name in names_on(text) {
            let i = *at.entry(name).or_insert_with(|| {
                out.push(Wanted {
                    name: name.to_string(),
                    weight: 0.0,
                    path: path.to_string(),
                });
                out.len() - 1
            });
            out[i].weight += weight;
        }
    }
    let first = |w: &Wanted| w.weight * if is_constant(&w.name) { 2.2 } else { 1.0 };
    out.sort_by(|a, b| {
        first(b)
            .total_cmp(&first(a))
            .then_with(|| a.name.cmp(&b.name))
    });
    out.truncate(MAX_WANTED);
    out
}

/// Path components two files share from the root.
fn shared(a: &str, b: &str) -> usize {
    let n = a.split('/').zip(b.split('/')).take_while(|(x, y)| x == y);
    n.count()
}

/// The definition a name in `path` means, when that is clear.
fn meant<'d>(defs: &'d [Def], path: &str) -> Option<&'d Def> {
    let kept: Vec<&Def> = defs
        .iter()
        .filter(|d| !matches!(d.sym.kind.as_str(), "module" | "variant") && d.sym.start > 0)
        .collect();
    if kept.is_empty() || kept.len() > MAX_DEFINITIONS {
        return None;
    }
    let best = kept.iter().copied().min_by_key(|d| {
        (
            d.path != path,
            usize::MAX - shared(&d.path, path),
            d.sym.start,
        )
    })?;
    // Two packages that both define it: only the one this file is in.
    (kept.len() == 1 || best.path == path || shared(&best.path, path) >= 3).then_some(best)
}

/// The text of a definition: its first line, and what a constant, a
/// signature or a list of fields says in the lines after it, without their
/// comments.
fn text_of(lines: &[&str], sym: &Sym) -> Option<String> {
    let first = lines.get(sym.start - 1)?;
    if !first.contains(sym.name.as_str()) {
        return None; // the file changed since it was indexed
    }
    let constant = matches!(sym.kind.as_str(), "const" | "static") || is_constant(&sym.name);
    let open = first.trim_end().ends_with(['(', '=', '{', '[', ',']) && !first.contains(") {");
    let more = if constant || open { 3 } else { 0 };
    let last = sym.end.min(lines.len()).max(sym.start);
    let rest = lines[sym.start..last]
        .iter()
        .filter(|l| !words::is_comment(l) && !words::is_attribute(l) && !l.trim().is_empty());
    let mut out = String::new();
    for l in std::iter::once(first).chain(rest.take(more)) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(l.trim());
        if out.chars().count() >= MAX_TEXT_CHARS {
            break;
        }
    }
    if let Some((cut, _)) = out.char_indices().nth(MAX_TEXT_CHARS) {
        out.truncate(cut);
        out.push('…');
    }
    Some(out)
}

/// `path:line: text` of what `wanted` names, at most `room` bytes. `shown`:
/// a line that is on the page already. `read`: a file's text.
pub fn lines(
    wanted: &[Wanted],
    defs: &HashMap<String, Vec<Def>>,
    read: &dyn Fn(&str) -> Option<String>,
    shown: &dyn Fn(&str, usize) -> bool,
    room: usize,
) -> Vec<String> {
    let mut found: Vec<(f64, &Def)> = Vec::new();
    for w in wanted {
        let Some(all) = defs.get(&w.name) else {
            continue;
        };
        let Some(d) = meant(all, &w.path).filter(|d| !shown(&d.path, d.sym.start)) else {
            continue;
        };
        let kind = match d.sym.kind.as_str() {
            "const" | "static" => 2.2,
            _ if is_constant(&w.name) => 2.2,
            "function" | "method" => 1.0,
            _ => 0.5,
        };
        found.push((w.weight * kind / (all.len() as f64).sqrt(), d));
    }
    found.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| (&a.1.path, a.1.sym.start).cmp(&(&b.1.path, b.1.sym.start)))
    });
    let mut texts: HashMap<&str, Option<String>> = HashMap::new();
    let mut seen: HashSet<(&str, usize)> = HashSet::new();
    let mut out = Vec::new();
    let mut used = 0;
    for (_, d) in found {
        if out.len() == MOST {
            break;
        }
        if !seen.insert((&d.path, d.sym.start)) {
            continue;
        }
        let text = texts.entry(&d.path).or_insert_with(|| read(&d.path));
        let Some(text) = text else { continue };
        let all: Vec<&str> = text.lines().collect();
        let Some(t) = text_of(&all, &d.sym) else {
            continue;
        };
        let line = format!("{}:{}: {t}\n", d.path, d.sym.start);
        if used + line.len() > room {
            continue;
        }
        used += line.len();
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(path: &str, name: &str, kind: &str, start: usize, end: usize) -> (String, Def) {
        let sym = Sym {
            name: name.into(),
            kind: kind.into(),
            start,
            end,
        };
        (
            name.into(),
            Def {
                path: path.into(),
                sym,
            },
        )
    }
    fn table(defs: Vec<(String, Def)>) -> HashMap<String, Vec<Def>> {
        let mut out: HashMap<String, Vec<Def>> = HashMap::new();
        for (n, d) in defs {
            out.entry(n).or_default().push(d);
        }
        out
    }

    #[test]
    fn names_are_read_from_code_and_from_backticks_in_comments() {
        assert_eq!(
            names_on(r#"  wait(DEADLINE_MS, "NOT_THIS", max_wait, Cache, openFile);"#),
            ["DEADLINE_MS", "max_wait", "openFile"]
        );
        assert_eq!(names_on("// see `MAX_WAIT` and OTHER_NAME"), ["MAX_WAIT"]);
        assert!(names_on("let x = a + b;").is_empty());
    }

    #[test]
    fn a_constant_comes_with_its_value_and_before_a_function() {
        let text = "const DEADLINE_MS: u64 =\n    1500;\nfn wait_for(x: u8) {\n}\n";
        let defs = table(vec![
            def("a.rs", "DEADLINE_MS", "const", 1, 2),
            def("a.rs", "wait_for", "function", 3, 4),
        ]);
        let used = [("b.rs", "wait_for(DEADLINE_MS)", 0.5)];
        let w = wanted(used.into_iter());
        let read = |_: &str| Some(text.to_string());
        let got = lines(&w, &defs, &read, &|_, _| false, 1000);
        assert_eq!(
            got,
            [
                "a.rs:1: const DEADLINE_MS: u64 = 1500;\n",
                "a.rs:3: fn wait_for(x: u8) {\n"
            ]
        );
        // On the page already, or over the room: not printed.
        assert_eq!(lines(&w, &defs, &read, &|_, n| n == 1, 1000).len(), 1);
        assert!(lines(&w, &defs, &read, &|_, _| false, 10).is_empty());
        // The file changed: the line no longer names it.
        assert!(lines(&w, &defs, &|_| Some("x\n".into()), &|_, _| false, 1000).is_empty());
    }

    #[test]
    fn a_type_comes_with_its_first_fields_and_without_their_comments() {
        let text = "pub struct WalConfig {\n    /// Bytes.\n    #[serde(default)]\n    pub max_size: u64,\n\n    /// Sync.\n    pub sync: bool,\n}\n";
        let lines: Vec<&str> = text.lines().collect();
        let (_, d) = def("a.rs", "WalConfig", "struct", 1, 8);
        assert_eq!(
            text_of(&lines, &d.sym).as_deref(),
            Some("pub struct WalConfig { pub max_size: u64, pub sync: bool, }")
        );
    }

    #[test]
    fn a_name_defined_in_two_packages_means_the_one_the_file_is_in() {
        let (_, a) = def("engine/crates/a/src/x.rs", "MAX_SIZE", "const", 1, 1);
        let (_, b) = def("engine/crates/b/src/y.rs", "MAX_SIZE", "const", 1, 1);
        let both = [a.clone(), b.clone()];
        assert_eq!(meant(&both, "engine/crates/b/src/z.rs"), Some(&b));
        assert_eq!(meant(&both, "tools/z.py"), None);
        assert_eq!(meant(&both[..1], "tools/z.py"), Some(&a));
        let many: Vec<Def> = (0..7).map(|_| a.clone()).collect();
        assert_eq!(meant(&many, "engine/crates/a/src/x.rs"), None);
    }
}
