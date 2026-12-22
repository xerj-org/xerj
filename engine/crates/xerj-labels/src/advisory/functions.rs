//! Which functions a fix changed: both versions of a file are split into functions, and those that differ in more than
//! comments and white space become records.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

use crate::c::{self, CRules};

use super::difflib::unified;
use super::guards::{added_guards, calls_of};
use super::patch::FilePatch;
use super::pytext::{collapse, longer_than, prefix, re, remove_space, rstrip, strip};

/// Longest code or diff kept in a record, in characters.
const CODE_MAX: usize = 32_000;
/// A file that is new or gone and holds more functions than this was moved, not fixed.
const WHOLE_FILE_FUNCTIONS: usize = 60;
/// Name of a record that holds changes outside functions.
const FILE_SCOPE: &str = "(file scope)";

/// The part of the C analysis that advisories need.
pub trait CAnalyzer: Sync {
    /// The functions of a file, in file order.
    fn functions(&self, text: &str, path: &str) -> Vec<CFunction>;

    /// Same-length text in which macros the C grammar cannot parse are replaced.
    fn mask(&self, text: &str) -> String;
}

/// The analysis of [`crate::c`] behind the interface used here.
pub(super) struct RulesAnalyzer(CRules);

impl RulesAnalyzer {
    pub fn new(rules: &Value) -> Result<Self> {
        Ok(RulesAnalyzer(CRules::from_value(rules)?))
    }
}

impl CAnalyzer for RulesAnalyzer {
    fn functions(&self, text: &str, path: &str) -> Vec<CFunction> {
        let facts = c::parse_file(text.as_bytes(), path, &self.0, false);
        facts
            .functions
            .into_iter()
            .map(|f| CFunction {
                name: f.name,
                line: f.line as usize,
                signature: f.signature,
                code: f.code,
                calls: f.calls,
                features: f.features,
                sink_classes: f.sink_classes,
                shape: f.shape.iter().map(|h| format!("{h:08x}")).collect(),
            })
            .collect()
    }

    fn mask(&self, text: &str) -> String {
        String::from_utf8_lossy(&c::mask(text.as_bytes(), &self.0)).into_owned()
    }
}

/// One function, as found by a [`CAnalyzer`].
#[derive(Debug, Clone, Default)]
pub struct CFunction {
    pub name: String,
    /// 1-based line of its first character.
    pub line: usize,
    pub signature: String,
    pub code: String,
    pub calls: Vec<String>,
    pub features: Vec<String>,
    pub sink_classes: Vec<String>,
    /// Fingerprint used to find similar functions; passed through as it is.
    pub shape: Vec<String>,
}

/// One function changed by a fix: the body of a bug record.
#[derive(Debug, Clone, Serialize)]
pub struct FunctionChange {
    pub path: String,
    pub name: String,
    pub line: usize,
    /// `modified`, `added`, `removed`, `file-scope` or `hunk`.
    pub change: &'static str,
    /// The record holds part of a function, or no function.
    pub partial: bool,
    /// How the code was found: `ast`, `text` (by layout) or `hunk`.
    pub parse: &'static str,
    pub fix_commit: String,
    /// How the commit was found.
    pub source: String,
    pub signature: String,
    pub code_before: String,
    pub code_after: String,
    pub diff: String,
    pub truncated: bool,
    pub calls_before: Vec<String>,
    pub calls_after: Vec<String>,
    pub calls_added: Vec<String>,
    pub added_guards: Vec<String>,
    pub guard_kinds: Vec<String>,
    pub features_before: Vec<String>,
    pub features_after: Vec<String>,
    pub sink_classes_before: Vec<String>,
    pub shape_before: Vec<String>,
}

/// A function of one version of a file.
struct Found {
    function: CFunction,
    /// Found by layout because the parser failed on it.
    by_layout: bool,
}

/// Functions by (name, how many of that name came before): `#ifdef` branches repeat names.
struct Table {
    entries: Vec<((String, usize), Found)>,
    index: HashMap<(String, usize), usize>,
}

impl Table {
    fn new(text: &str, path: &str, c: &dyn CAnalyzer) -> Table {
        let mut table = Table {
            entries: Vec::new(),
            index: HashMap::new(),
        };
        if text.is_empty() {
            return table;
        }
        let parsed = c.functions(text, path);
        let known: HashSet<String> = parsed.iter().map(|f| f.name.clone()).collect();
        let rest = by_layout(text, &known, c);
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (function, by_layout) in parsed
            .into_iter()
            .map(|f| (f, false))
            .chain(rest.into_iter().map(|f| (f, true)))
        {
            let n = seen.entry(function.name.clone()).or_default();
            let key = (function.name.clone(), *n);
            *n += 1;
            table.index.insert(key.clone(), table.entries.len());
            table.entries.push((
                key,
                Found {
                    function,
                    by_layout,
                },
            ));
        }
        table
    }

    fn get(&self, key: &(String, usize)) -> Option<&Found> {
        self.index.get(key).map(|&i| &self.entries[i].1)
    }
}

/// Code without comments and white space: equal means "nothing changed".
fn bare(code: &str) -> String {
    remove_space(&re!(r"(?s)/\*.*?\*/|//[^\n]*").replace_all(code, ""))
}

/// Functions the parser could not find, mostly in macro-heavy old code. BSD style puts the name and both braces in
/// column 0, which is enough to cut them out.
fn by_layout(text: &str, known: &HashSet<String>, c: &dyn CAnalyzer) -> Vec<CFunction> {
    let lines: Vec<&str> = text.split('\n').collect();
    // For each line, the next one that starts with "}".
    let mut close = vec![None; lines.len() + 1];
    for i in (0..lines.len()).rev() {
        close[i] = if lines[i].starts_with('}') {
            Some(i)
        } else {
            close[i + 1]
        };
    }
    let mut out = Vec::new();
    for (open, line) in lines.iter().enumerate() {
        if rstrip(line) != "{" {
            continue;
        }
        let Some((name, mut start)) = function_name_above(&lines, open) else {
            continue;
        };
        let is_macro =
            name.chars().any(char::is_uppercase) && !name.chars().any(char::is_lowercase);
        let Some(end) = close[open + 1].filter(|_| !is_macro && !known.contains(name)) else {
            continue;
        };
        // The return type stands on the lines above the name.
        while start > 0 {
            let above = lines[start - 1];
            let ended = rstrip(above).ends_with([';']) || rstrip(above).ends_with("*/");
            if strip(above).is_empty() || above.starts_with(['#', '}', '/', ' ', '\t']) || ended {
                break;
            }
            start -= 1;
        }
        let code = lines[start..=end].join("\n");
        out.push(CFunction {
            name: name.to_owned(),
            line: start + 1,
            signature: prefix(strip(&collapse(&lines[start..open].join(" "))), 500).to_owned(),
            calls: calls_of(&code, c),
            code,
            ..CFunction::default()
        });
    }
    out
}

/// The function name in the lines above an opening brace, and its line.
fn function_name_above<'t>(lines: &[&'t str], open: usize) -> Option<(&'t str, usize)> {
    let re = re!(
        r"^(?:(?:static|inline|int|void|struct|const|u_\w+|unsigned|\w+_t)\b[\w\s*]*?[\s*])?(\w+)\s*\("
    );
    for at in (open.saturating_sub(39)..open).rev() {
        if lines[at].starts_with(['{', '}']) {
            return None;
        }
        let name = re
            .captures(lines[at])
            .and_then(|m| m.get(1))
            .map(|m| m.as_str());
        if let Some(name) =
            name.filter(|n| !matches!(*n, "if" | "for" | "while" | "switch" | "return" | "sizeof"))
        {
            return Some((name, at));
        }
    }
    None
}

/// RCS keywords are expanded differently in each branch: `$Id: a.c,v 1.2 $` -> `$Id$`.
fn collapse_keywords(text: &str) -> String {
    re!(r"\$(Id|FreeBSD|NetBSD|OpenBSD|KAME)\b:[^$\n]*\$")
        .replace_all(text, "$$$1$$")
        .into_owned()
}

/// Where a change comes from.
#[derive(Clone, Copy)]
pub(super) struct Origin<'a> {
    pub path: &'a str,
    pub commit: &'a str,
    pub source: &'a str,
}

fn sorted(list: Option<&Vec<String>>) -> Vec<String> {
    let mut out = list.cloned().unwrap_or_default();
    out.sort();
    out
}

impl FunctionChange {
    /// A record without analysis, for code that is not a whole function.
    fn partial(
        origin: Origin,
        name: String,
        line: usize,
        change: &'static str,
        code: [String; 3],
    ) -> FunctionChange {
        let [before, after, diff] = code;
        FunctionChange {
            path: origin.path.to_owned(),
            name,
            line,
            change,
            partial: true,
            parse: "hunk",
            fix_commit: origin.commit.to_owned(),
            source: origin.source.to_owned(),
            signature: String::new(),
            truncated: [&before, &after, &diff]
                .iter()
                .any(|t| longer_than(t, CODE_MAX)),
            code_before: prefix(&before, CODE_MAX).to_owned(),
            code_after: prefix(&after, CODE_MAX).to_owned(),
            diff: prefix(&diff, CODE_MAX).to_owned(),
            calls_before: Vec::new(),
            calls_after: Vec::new(),
            calls_added: Vec::new(),
            added_guards: Vec::new(),
            guard_kinds: Vec::new(),
            features_before: Vec::new(),
            features_after: Vec::new(),
            sink_classes_before: Vec::new(),
            shape_before: Vec::new(),
        }
    }

    /// The record of one function. `moved_from` is the old code a new function may have been cut out of.
    fn whole(
        origin: Origin,
        before: Option<&Found>,
        after: Option<&Found>,
        moved_from: &str,
        c: &dyn CAnalyzer,
    ) -> Option<FunctionChange> {
        // The name, place and signature are those a reader finds in the vulnerable version.
        let shown = before.or(after)?;
        let (old, new) = (before.map(|f| &f.function), after.map(|f| &f.function));
        let code = |f: Option<&CFunction>| f.map_or(String::new(), |f| f.code.clone());
        let (code_before, code_after) = (code(old), code(new));
        let diff = unified(&code_before, &code_after, origin.path, 3);
        let guards_before = if old.is_some() {
            &code_before
        } else {
            moved_from
        };
        let guards = added_guards(guards_before, &code_after, &diff, c);
        let kinds: BTreeSet<&str> = guards.iter().filter_map(|g| g.split(": ").next()).collect();
        let calls_added = match (old, new) {
            (Some(old), Some(new)) => {
                let old: HashSet<&String> = old.calls.iter().collect();
                let added: BTreeSet<&String> =
                    new.calls.iter().filter(|c| !old.contains(c)).collect();
                added.into_iter().cloned().collect()
            }
            _ => Vec::new(),
        };
        let line = shown.function.line;
        let change = match (old, new) {
            (Some(_), Some(_)) => "modified",
            (None, _) => "added",
            _ => "removed",
        };
        let name = shown.function.name.clone();
        Some(FunctionChange {
            partial: false,
            parse: if shown.by_layout { "text" } else { "ast" },
            signature: shown.function.signature.clone(),
            calls_before: sorted(old.map(|f| &f.calls)),
            calls_after: sorted(new.map(|f| &f.calls)),
            calls_added,
            guard_kinds: kinds.into_iter().map(str::to_owned).collect(),
            added_guards: guards,
            features_before: sorted(old.map(|f| &f.features)),
            features_after: sorted(new.map(|f| &f.features)),
            sink_classes_before: sorted(old.map(|f| &f.sink_classes)),
            shape_before: old.map_or(Vec::new(), |f| f.shape.clone()),
            ..FunctionChange::partial(origin, name, line, change, [code_before, code_after, diff])
        })
    }
}

/// The functions that differ between two versions of a file. When only macros, structures or tables differ, or the
/// file is not C, one `(file scope)` record holds the hunks.
pub fn compare_file(
    before: &str,
    after: &str,
    path: &str,
    commit: &str,
    source: &str,
    c: &dyn CAnalyzer,
) -> Vec<FunctionChange> {
    compare(
        before,
        after,
        Origin {
            path,
            commit,
            source,
        },
        c,
    )
}

pub(super) fn compare(
    before: &str,
    after: &str,
    origin: Origin,
    c: &dyn CAnalyzer,
) -> Vec<FunctionChange> {
    let (before, after) = (collapse_keywords(before), collapse_keywords(after));
    let extension = origin.path.rsplit_once('.').map_or("", |(_, e)| e);
    if matches!(extension, "c" | "h" | "m" | "cc" | "cpp" | "y" | "l") {
        let out = changed_functions(&before, &after, origin, c);
        let whole_file = before.is_empty() || after.is_empty();
        if !out.is_empty() && !(whole_file && out.len() > WHOLE_FILE_FUNCTIONS) {
            return out;
        }
    }
    file_scope(&before, &after, origin).into_iter().collect()
}

fn changed_functions(
    before: &str,
    after: &str,
    origin: Origin,
    c: &dyn CAnalyzer,
) -> Vec<FunctionChange> {
    let (old, new) = (
        Table::new(before, origin.path, c),
        Table::new(after, origin.path, c),
    );
    let differs = |a: Option<&Found>, b: Option<&Found>| {
        let code = |f: Option<&Found>| f.map_or(String::new(), |f| bare(&f.function.code));
        code(a) != code(b)
    };
    // A new function is often code moved out of another one: a guard that was already there is not an added guard.
    let moved_from: Vec<&str> = old
        .entries
        .iter()
        .filter(|(key, f)| new.get(key).is_none_or(|g| differs(Some(f), Some(g))))
        .map(|(_, f)| f.function.code.as_str())
        .collect();
    let moved_from = moved_from.join("\n");

    let mut keys: Vec<&(String, usize)> = old
        .entries
        .iter()
        .chain(&new.entries)
        .map(|(k, _)| k)
        .collect();
    keys.sort_by_key(|&k| (new.get(k).or(old.get(k)).map(|f| f.function.line), k));
    keys.dedup();
    keys.into_iter()
        .map(|k| (old.get(k), new.get(k)))
        .filter(|(a, b)| differs(*a, *b))
        .filter_map(|(a, b)| FunctionChange::whole(origin, a, b, &moved_from, c))
        .collect()
}

fn file_scope(before: &str, after: &str, origin: Origin) -> Option<FunctionChange> {
    let diff = unified(before, after, origin.path, 8);
    if diff.is_empty() || longer_than(&diff, 4 * CODE_MAX) || bare(before) == bare(after) {
        return None;
    }
    let line = re!(r"(?m)^@@ -(\d+)")
        .captures(&diff)
        .and_then(|m| m[1].parse().ok())
        .unwrap_or(1);
    let side = |other: char| {
        let is_code =
            |l: &&str| !l.starts_with("---") && !l.starts_with("+++") && !l.starts_with("@@");
        let lines = diff
            .split('\n')
            .filter(is_code)
            .filter(|l| !l.starts_with(other));
        lines
            .map(|l| l.get(1..).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let code = [side('+'), side('-'), diff.clone()];
    Some(FunctionChange::partial(
        origin,
        FILE_SCOPE.into(),
        line,
        "file-scope",
        code,
    ))
}

/// Records from a patch alone, when no version of the file fits it. The function name comes from the hunk's text or
/// from its header.
pub(super) fn from_hunks(patch: &FilePatch, source: &str) -> Vec<FunctionChange> {
    let origin = Origin {
        path: &patch.path,
        commit: "",
        source,
    };
    patch
        .hunks
        .iter()
        .map(|h| {
            let mut lines = h.old.iter().chain([&h.context]);
            let name = lines
                .find_map(|l| re!(r"^(\w+)\(").captures(l))
                .or_else(|| re!(r"(\w+)\s*\(").captures(&h.context))
                .map_or("(unknown)".to_owned(), |m| m[1].to_owned());
            let code = [h.old.join("\n"), h.new.join("\n"), h.text.join("\n")];
            FunctionChange::partial(origin, name, h.start, "hunk", code)
        })
        .collect()
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;

    /// A stand-in for the C analyzer that knows no macros and finds no functions: the layout rules do the work.
    pub struct PlainC;

    impl CAnalyzer for PlainC {
        fn functions(&self, _: &str, _: &str) -> Vec<CFunction> {
            Vec::new()
        }

        fn mask(&self, text: &str) -> String {
            text.to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::PlainC;
    use super::*;

    const OLD: &str = "/* $Id: a.c,v 1.1 x $ */\n#define N 4\nstatic int\nget(int i)\n{\n\treturn (tab[i]);\n}\n\nvoid\nput(void)\n{\n\tx();\n}\n";

    fn compare(before: &str, after: &str, path: &str) -> Vec<FunctionChange> {
        compare_file(before, after, path, "c0", "git", &PlainC)
    }

    #[test]
    fn only_changed_functions() {
        let new = OLD
            .replace("1.1 x", "1.2 y")
            .replace("\treturn", "\tif (i >= N)\n\t\treturn (fail(i));\n\treturn");
        let out = compare(OLD, &new, "sys/a.c");
        assert_eq!(out.len(), 1);
        let f = &out[0];
        assert_eq!(
            (f.name.as_str(), f.line, f.change, f.parse),
            ("get", 3, "modified", "text")
        );
        assert_eq!(f.signature, "static int get(int i)");
        assert_eq!(
            (f.calls_added.as_slice(), f.added_guards.as_slice()),
            (&["fail".into()][..], &["bounds-check: i >= N".into()][..])
        );
        assert!(compare(OLD, &OLD.replace("\tx();", "\tx();  // why"), "sys/a.c").is_empty());
    }

    #[test]
    fn moved_code_adds_no_guard() {
        let old = "void\nf(int i)\n{\n\tif (i > N)\n\t\treturn;\n\tg();\n}\n";
        let new = "void\ncheck(int i)\n{\n\tif (i > N)\n\t\treturn;\n}\n\nvoid\nf(int i)\n{\n\tcheck(i);\n\tg();\n}\n";
        let out = compare(old, new, "sys/a.c");
        assert_eq!(
            out.iter()
                .map(|f| (f.name.as_str(), f.change))
                .collect::<Vec<_>>(),
            [("check", "added"), ("f", "modified")]
        );
        assert!(out[0].added_guards.is_empty());
    }

    #[test]
    fn changes_outside_functions() {
        let out = compare(OLD, &OLD.replace("N 4", "N 8"), "sys/a.c");
        assert_eq!(
            (out[0].name.as_str(), out[0].line, out[0].change),
            (FILE_SCOPE, 1, "file-scope")
        );
        assert!(out[0].code_after.contains("#define N 8") && !out[0].code_after.contains("N 4"));
        assert_eq!(
            compare("a: b\n", "a: c\n", "sys/Makefile")[0].code_before,
            "a: b\n"
        );
    }

    #[test]
    fn hunk_names() {
        let p = super::super::patch::parse_patch(
            "--- a.c\n+++ a.c\n@@ -5,2 +5,2 @@ static int foo (int x)\n-a;\n+b;\n c;\n@@ -9 +9 @@\n-bar(int y)\n+bar(long y)\n",
        );
        let names: Vec<String> = from_hunks(&p[0], "patch")
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["foo", "bar"]);
    }

    #[test]
    fn odd_text_does_not_panic() {
        for t in ["{\n{\n{", "é(\n{\n}\n", "{", "}\n{", "f(\n{\né}\n}"] {
            compare(t, "x", "a.c");
            compare("", t, "a.c");
        }
    }
}
