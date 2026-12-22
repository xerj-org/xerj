//! Function extraction: from the bytes of one file to its functions.
//!
//! The parser sees masked text (see `mask`). A function that still does not parse is tried again with one branch of
//! each conditional, then on its own. What the layout shows but no attempt could read is counted as lost.

use super::file::{is_keyword, File, Head};
use super::func::Func;
use super::mask::{blank_else, mask};
use super::rules::CRules;
use super::text;
use super::tree::{self, NodeId, Tree, F, K, ROOT};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::LazyLock;
use tree_sitter::StreamingIterator;

/// Larger files are generated data; reading one could take gigabytes.
const FILE_LIMIT: usize = 256 << 20;

/// Longest snippet of the statement around a call, in bytes of source.
const SNIPPET_LIMIT: usize = 600;

/// How a function was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Parse {
    Ok,
    /// The parser skipped or invented something inside it.
    Error,
    /// Found only by parsing it on its own.
    Recovered,
}

/// One call. The fields from `why` on are set only when the callee is a sink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSite {
    /// The name called, or `->field` for a call through a pointer.
    pub callee: String,
    pub line: u32,
    pub args: Vec<String>,
    pub sink_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub features: Option<Vec<String>>,
    /// The statement around the call, or only its head when the call is in a condition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionFacts {
    pub name: String,
    pub line: u32,
    pub end_line: u32,
    pub signature: String,
    pub params: Vec<String>,
    pub code: String,
    /// Every name called, sorted.
    pub calls: Vec<String>,
    /// Dangerous names called, in source order.
    pub sinks: Vec<String>,
    pub sink_classes: Vec<String>,
    pub features: Vec<String>,
    /// `feature:line`
    pub feature_at: Vec<String>,
    /// Sorted hashes; written as eight hexadecimal digits each.
    #[serde(with = "hex_hashes")]
    pub shape: Vec<u32>,
    pub call_sites: Vec<CallSite>,
    pub parse: Parse,
    /// (field, function) of assignments that may install a handler.
    pub fnptrs: Vec<(String, String)>,
    #[serde(rename = "static")]
    pub is_static: bool,
    /// The syntax tree as an S-expression, when asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ast: Option<String>,
    /// Byte range in the file.
    #[serde(rename = "_s")]
    pub start: u32,
    #[serde(rename = "_e")]
    pub end: u32,
}

/// Something that registers a function outside any call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Initialiser {
    /// `.field = value`
    Field { field: String, value: String },
    /// A registration macro at the start of a line.
    Macro { name: String, args: Vec<String> },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStats {
    /// Functions the layout shows.
    pub expected: u32,
    /// Functions read with parse errors.
    pub error: u32,
    pub recovered: u32,
    /// Functions the layout shows that could not be read: name and line.
    pub lost: Vec<(String, u32)>,
    /// Functions whose checks were cut short because they took too much work.
    pub over_budget: Vec<(String, u32)>,
    /// The file is too large or the parser gave up; it has no functions.
    pub skipped: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFacts {
    pub functions: Vec<FunctionFacts>,
    pub initialisers: Vec<Initialiser>,
    pub stats: FileStats,
}

/// Shape hashes as strings of eight hexadecimal digits.
pub(crate) mod hex_hashes {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u32], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().map(|h| format!("{h:08x}")))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u32>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        v.iter()
            .map(|h| u32::from_str_radix(h, 16).map_err(D::Error::custom))
            .collect()
    }
}

thread_local! {
    static PARSER: RefCell<tree_sitter::Parser> = RefCell::new(tree_sitter::Parser::new());
}

/// Parse, giving up on input that takes far more steps than its size explains: error recovery can be very slow.
fn parse(source: &[u8]) -> Option<tree_sitter::Tree> {
    // The parser asks every hundred steps. Kernel sources need less than three steps per byte; this
    // allows 25.
    let mut left = 10_000 + source.len() / 4;
    let mut progress = |_: &tree_sitter::ParseState| {
        left = left.saturating_sub(1);
        if left == 0 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    PARSER.with_borrow_mut(|p| {
        p.set_language(tree::language()).ok()?;
        p.reset();
        let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
        p.parse_with_options(
            &mut |at, _| source.get(at..).unwrap_or(&[]),
            None,
            Some(options),
        )
    })
}

/// A function in one of the trees of the file.
struct Found<'t> {
    node: tree_sitter::Node<'t>,
    name: &'t [u8],
    end: usize,
    has_error: bool,
}

/// A function parsed on its own.
struct Recovered {
    tree: Tree,
    name: Vec<u8>,
}

/// Function definitions, looking through preprocessor and error containers.
fn definitions(root: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut out = Vec::new();
    let mut todo = vec![root];
    let mut cursor = root.walk();
    while let Some(n) = todo.pop() {
        match tree::kind_of(&n) {
            K::FunctionDefinition => out.push(n),
            K::TranslationUnit
            | K::Error
            | K::Linkage
            | K::DeclarationList
            | K::PreprocIf
            | K::PreprocIfdef
            | K::PreprocElse
            | K::PreprocElif
            | K::PreprocElifdef => todo.extend(n.children(&mut cursor)),
            _ => {}
        }
    }
    out
}

/// The name a definition declares; for `int (*f(void))(int)` the innermost one.
fn definition_name<'t>(source: &'t [u8], node: tree_sitter::Node) -> Option<&'t [u8]> {
    let mut d = node.child_by_field_name("declarator");
    while let Some(x) = d.filter(|x| tree::kind_of(x) != K::FunctionDeclarator) {
        d = next_declarator(x, false);
    }
    while let Some(x) = d.filter(|x| tree::kind_of(x) != K::Identifier) {
        d = next_declarator(x, true);
    }
    let name = d.and_then(|x| source.get(x.byte_range()))?;
    (text::all_word(name) && !is_keyword(name)).then_some(name)
}

fn next_declarator(
    d: tree_sitter::Node<'_>,
    stop_at_identifier: bool,
) -> Option<tree_sitter::Node<'_>> {
    d.child_by_field_name("declarator").or_else(|| {
        let mut cursor = d.walk();
        let found = d.named_children(&mut cursor).find(|c| {
            tree::is_declarator(c) || stop_at_identifier && tree::kind_of(c) == K::Identifier
        });
        found
    })
}

/// Is there any `)` followed closely by `{`? Without one a file has no function, and most headers do not.
fn may_have_functions(t: &[u8]) -> bool {
    let mut close = None;
    for (i, &c) in t.iter().enumerate() {
        match c {
            b'{' if close.is_some_and(|at| i - at <= 401) => return true,
            b')' => close = Some(i),
            b';' | b'{' | b'}' | b'(' => close = None,
            _ => {}
        }
    }
    false
}

/// Functions, registrations and statistics of one file. Never fails: any bytes are valid input. No rule depends on the
/// path yet; callers pass it so that one can.
pub fn parse_file(source: &[u8], _path: &str, rules: &CRules, want_ast: bool) -> FileFacts {
    let mut facts = FileFacts::default();
    if !may_have_functions(source) {
        return facts;
    }
    facts.stats.skipped = true;
    if source.len() > FILE_LIMIT {
        return facts;
    }
    let masked = mask(source, &rules.masks);
    let Some(tree) = parse(&masked) else {
        return facts;
    };
    facts.stats.skipped = false;
    let file = File::new(source, rules);
    facts.stats.expected = file.heads.len() as u32;

    let mut found: BTreeMap<usize, Found> = BTreeMap::new();
    for node in definitions(tree.root_node()) {
        if let Some(name) = definition_name(source, node) {
            let f = Found {
                node,
                name,
                end: node.end_byte(),
                has_error: node.has_error(),
            };
            found.insert(node.start_byte(), f);
        }
    }
    let one_branch = (tree.root_node().has_error() && source.contains(&b'#'))
        .then(|| blank_else(&masked))
        .filter(|b| *b != masked);
    let second = one_branch.as_deref().and_then(parse);
    if let Some(second) = &second {
        add_clean(source, second, &mut found);
    }
    // A definition that swallowed several others is no definition.
    found.retain(|&start, f| {
        let from = file.heads.partition_point(|h| h.brace < start);
        let to = file.heads.partition_point(|h| h.brace < f.end);
        to.saturating_sub(from) <= 1
    });

    let recovered = recover(
        &file,
        &masked,
        one_branch.as_deref(),
        &mut found,
        &mut facts.stats,
    );
    for f in found.into_values() {
        let tree = Tree::new(f.node, 0, 0);
        let parse = if tree.has_error {
            Parse::Error
        } else {
            Parse::Ok
        };
        facts.functions.push(describe(
            &file,
            tree,
            f.name,
            parse,
            want_ast,
            &mut facts.stats,
        ));
    }
    for r in recovered {
        facts.stats.recovered += 1;
        facts.functions.push(describe(
            &file,
            r.tree,
            &r.name,
            Parse::Recovered,
            want_ast,
            &mut facts.stats,
        ));
    }
    facts.stats.error = facts
        .functions
        .iter()
        .filter(|f| f.parse == Parse::Error)
        .count() as u32;
    facts.functions.sort_by_key(|f| f.start);
    facts.initialisers = field_initialisers(source, &tree);
    facts
        .initialisers
        .extend(registration_macros(source, rules));
    facts
}

/// Take functions from the one-branch parse where the first parse has none, or only broken ones.
fn add_clean<'t>(
    source: &'t [u8],
    tree: &'t tree_sitter::Tree,
    found: &mut BTreeMap<usize, Found<'t>>,
) {
    for node in definitions(tree.root_node()) {
        let Some(name) = definition_name(source, node).filter(|_| !node.has_error()) else {
            continue;
        };
        let (start, end) = (node.start_byte(), node.end_byte());
        // What is found never overlaps, so the ones in the way are neighbours in the map.
        let in_the_way: Vec<usize> = found
            .range(..end)
            .rev()
            .take_while(|(_, f)| f.end > start)
            .map(|(&s, _)| s)
            .collect();
        if in_the_way.iter().all(|s| found[s].has_error) {
            for s in in_the_way {
                found.remove(&s);
            }
            found.insert(
                start,
                Found {
                    node,
                    name,
                    end,
                    has_error: false,
                },
            );
        }
    }
}

/// Text parsed again per file, as a multiple of its size. Bodies that never close all run to the end of the file.
const RECOVER_FACTOR: usize = 16;

/// Parse on their own the functions that the layout shows and the trees lack.
fn recover(
    file: &File,
    masked: &[u8],
    one_branch: Option<&[u8]>,
    found: &mut BTreeMap<usize, Found>,
    stats: &mut FileStats,
) -> Vec<Recovered> {
    let mut out = Vec::new();
    let mut budget = file.raw.len().saturating_mul(RECOVER_FACTOR);
    for head in &file.heads {
        let around = found
            .range(..=head.brace)
            .next_back()
            .filter(|(_, f)| head.brace < f.end);
        let around = around.map(|(&s, f)| (s, f.has_error));
        if matches!(around, Some((_, false))) {
            continue;
        }
        let name = &file.raw[head.name..head.name_end];
        let end = file.end_of(head.brace);
        let start = definition_start(file.raw, head.name);
        let cost = end.map_or(0, |e| 2 * (e - start.min(e)));
        let Some(end) = end.filter(|_| cost <= budget) else {
            stats
                .lost
                .push((text::decode(name), file.line(head.brace as u32)));
            continue;
        };
        budget -= cost;
        match parse_alone(masked, one_branch, head, start, end) {
            None if around.is_none() => stats
                .lost
                .push((text::decode(name), file.line(head.brace as u32))),
            None => {}
            Some((_, true)) if around.is_some() => {}
            Some((tree, _)) => {
                if let Some((s, _)) = around {
                    found.remove(&s);
                }
                out.push(Recovered {
                    tree,
                    name: real_name(file, start, name),
                });
            }
        }
    }
    out
}

/// Where the definition of the function named at `name` starts: its line, or the one before with the return type.
fn definition_start(t: &[u8], name: usize) -> usize {
    static RETURN_TYPE: LazyLock<Option<regex::bytes::Regex>> = LazyLock::new(|| {
        regex::bytes::Regex::new(
            r"(?-u)\A[A-Za-z_][0-9A-Za-z_ \t*]*(?:/\*[^\n]*\*/)?[\t-\r\x1c-\x20\x85\xa0]*\z",
        )
        .ok()
    });
    let line = text::line_start(t, name);
    if line != name || name <= 1 {
        return line;
    }
    let before = text::line_start(t, line - 1);
    let is_type = RETURN_TYPE
        .as_ref()
        .is_some_and(|r| r.is_match(&t[before..line - 1]));
    if is_type {
        before
    } else {
        line
    }
}

/// The best parse of one function: its tree, with offsets in the file, and whether it has errors.
fn parse_alone(
    masked: &[u8],
    one_branch: Option<&[u8]>,
    head: &Head,
    start: usize,
    end: usize,
) -> Option<(Tree, bool)> {
    let second = match one_branch {
        Some(b) => b[start..end].to_vec(),
        None => blank_else(&masked[start..end]),
    };
    // A definition much smaller than the text is some inner fragment.
    let least = 0.8 * (end as f64 - start.max(head.name) as f64);
    let mut best: Option<(Tree, bool)> = None;
    let first = &masked[start..end];
    let sources = if second == first {
        vec![first]
    } else {
        vec![first, &second]
    };
    for source in sources {
        for prefix in [&b""[..], b"int "] {
            let Some(tree) = parse(&[prefix, source].concat()) else {
                continue;
            };
            let all = definitions(tree.root_node());
            let Some(node) = all
                .into_iter()
                .find(|n| (n.end_byte() - n.start_byte()) as f64 > least)
            else {
                continue;
            };
            if best.as_ref().is_none_or(|b| b.1 && !node.has_error()) {
                let shift = start as i64 - prefix.len() as i64;
                best = Some((Tree::new(node, shift, start as u32), node.has_error()));
            }
            if best.as_ref().is_some_and(|b| !b.1) {
                return best;
            }
        }
    }
    best
}

/// `DB_COMMAND(show, db_show)` defines `db_show`.
fn real_name(file: &File, start: usize, name: &[u8]) -> Vec<u8> {
    let macros = &file.rules.masks.function_macros;
    for (_, arg) in macros.iter().filter(|(p, _)| p.is_match(&text::seen(name))) {
        let open = memchr::memchr(b'(', &file.raw[start..]).map(|i| start + i);
        let Some((open, close)) = open.and_then(|o| Some((o, text::close_paren(file.raw, o)?)))
        else {
            continue;
        };
        if let Some(real) = text::split_args(&file.raw[open + 1..close - 1]).get(*arg) {
            if text::all_word(real) {
                return real.to_vec();
            }
        }
    }
    name.to_vec()
}

/// `.field = function` in any initialiser of the file.
fn field_initialisers(source: &[u8], tree: &tree_sitter::Tree) -> Vec<Initialiser> {
    static PAIRS: LazyLock<Option<tree_sitter::Query>> = LazyLock::new(|| {
        let q =
            "(initializer_pair designator: (field_designator (field_identifier) @f) value: (_) @v)";
        tree_sitter::Query::new(tree::language(), q).ok()
    });
    let Some(query) = PAIRS.as_ref() else {
        return Vec::new();
    };
    let (Some(field), Some(value)) = (
        query.capture_index_for_name("f"),
        query.capture_index_for_name("v"),
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), source);
    while let Some(m) = matches.next() {
        let node = |i| {
            m.captures
                .iter()
                .find(|c| c.index == i)
                .and_then(|c| source.get(c.node.byte_range()))
        };
        let (Some(f), Some(v)) = (node(field), node(value)) else {
            continue;
        };
        let v = bare_function(v);
        if v.len() < 100 && text::is_identifier(v) && !text::is_caps(v) {
            out.push(Initialiser::Field {
                field: text::decode(f),
                value: text::decode(v),
            });
        }
    }
    out
}

/// A value without one leading cast and `&`.
fn bare_function(v: &[u8]) -> &[u8] {
    if v.len() >= 100 {
        return v;
    }
    let mut rest = v;
    if let Some(inner) = v.strip_prefix(b"(") {
        let len = inner
            .iter()
            .take_while(|c| !matches!(c, b'(' | b')'))
            .count();
        rest = inner[len..].strip_prefix(b")").unwrap_or(v);
    }
    let rest = text::trim_start(rest);
    text::trim_start(rest.strip_prefix(b"&").unwrap_or(rest))
}

fn registration_macros(source: &[u8], rules: &CRules) -> Vec<Initialiser> {
    let Some(re) = &rules.top_macros else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for m in re.captures_iter(source) {
        let (Some(whole), Some(name)) = (m.get(0), m.get(1)) else {
            continue;
        };
        if let Some(end) = text::close_paren(source, whole.end() - 1) {
            let args = text::split_args(&source[whole.end()..end - 1]);
            let args = args.into_iter().map(text::decode).collect();
            out.push(Initialiser::Macro {
                name: text::decode(name.as_bytes()),
                args,
            });
        }
    }
    out
}

/// Run the checks on one function and write down everything about it.
fn describe(
    file: &File,
    tree: Tree,
    name: &[u8],
    parse: Parse,
    want_ast: bool,
    stats: &mut FileStats,
) -> FunctionFacts {
    let mut f = Func::new(file, tree, name.to_vec());
    let root = f.tree.at(ROOT);
    let (start, end) = (root.s, root.e);
    let line = file.line(start);
    if f.check().is_err() || f.over_budget() {
        stats.over_budget.push((text::decode(name), line));
    }
    let head = match f.body {
        ROOT => &[][..],
        body => file
            .raw
            .get(start as usize..f.tree.at(body).s as usize)
            .unwrap_or(&[]),
    };

    let mut by_name: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    for &(check, line) in &f.found {
        if let Some(name) = file.rules.feature(check) {
            by_name.entry(name).or_default().push(line);
        }
    }
    let call_sites: Vec<CallSite> = f.calls.iter().map(|c| call_site(&f, c)).collect();
    let mut calls: BTreeSet<&str> = BTreeSet::new();
    let (mut sinks, mut sink_classes): (Vec<String>, Vec<String>) = Default::default();
    for c in &call_sites {
        let first = calls.insert(&c.callee);
        if let (true, Some(class)) = (first, &c.sink_class) {
            sinks.push(c.callee.clone());
            if !sink_classes.contains(class) {
                sink_classes.push(class.clone());
            }
        }
    }
    FunctionFacts {
        name: text::decode(name),
        line,
        end_line: file.line(start.max(end.saturating_sub(1))),
        signature: text::decode(&text::collapse(head)),
        params: f
            .params
            .iter()
            .filter(|p| *p != b"void")
            .map(|p| text::decode(p))
            .collect(),
        code: text::decode(f.source(ROOT)),
        calls: calls.into_iter().map(str::to_owned).collect(),
        features: by_name.keys().map(|k| (*k).to_owned()).collect(),
        feature_at: by_name
            .iter()
            .flat_map(|(k, v)| v.iter().map(move |l| format!("{k}:{l}")))
            .collect(),
        shape: f.shape(),
        parse,
        fnptrs: f
            .fn_pointers
            .iter()
            .map(|(a, b)| (text::decode(a), text::decode(b)))
            .collect(),
        is_static: text::has_word(head, b"static"),
        ast: want_ast.then(|| f.tree.s_expression(file.raw, |at| file.line(at))),
        start,
        end,
        sinks,
        sink_classes,
        call_sites,
    }
}

fn call_site(f: &Func, c: &super::func::Call) -> CallSite {
    let sink = c.callee.sink;
    let mut features: Vec<String> = Vec::new();
    if let Some(checks) = f.at_call.get(&c.node) {
        features.extend(
            checks
                .iter()
                .filter_map(|&k| f.file.rules.feature(k))
                .map(str::to_owned),
        );
        features.sort_unstable();
    }
    CallSite {
        callee: text::decode(&f.word(c.name).raw),
        line: f.file.line(c.pos),
        args: f
            .args(c)
            .iter()
            .map(|&a| text::decode(&f.show(a)))
            .collect(),
        sink_class: sink.map(|s| s.0.to_owned()),
        why: sink.map(|s| s.1.to_owned()),
        col: sink.map(|_| f.file.column(c.pos)),
        features: sink.map(|_| features),
        snippet: sink.map(|_| snippet(f, c.node)),
    }
}

/// The statement around a call, or only its head when the call is in a condition.
fn snippet(f: &Func, call: NodeId) -> String {
    let t = &f.tree;
    let n = t.at(call).line_of_code;
    let start = t.at(n).s;
    let mut end = t.at(n).e;
    if matches!(t.k(n), K::If | K::While | K::For | K::Switch | K::Do) {
        let body = t.field(n, F::Consequence).or_else(|| t.field(n, F::Body));
        if let Some(b) = body.map(|b| t.at(b).s).filter(|&b| b > t.at(call).s) {
            end = b;
        }
    }
    let end = (end as usize).min(start as usize + SNIPPET_LIMIT);
    text::decode(&text::collapse(
        f.file.raw.get(start as usize..end).unwrap_or(&[]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_without_functions_are_left_alone() {
        assert!(!may_have_functions(b"int f(void);\nstruct s { int x; };"));
        assert!(may_have_functions(b"int f(void)\n{"));
        assert!(!may_have_functions(
            &[b"f()".to_vec(), vec![b' '; 401], b"{".to_vec()].concat()
        ));
        assert!(may_have_functions(
            &[b"f()".to_vec(), vec![b' '; 400], b"{".to_vec()].concat()
        ));
    }

    #[test]
    fn initialiser_values() {
        assert_eq!(bare_function(b"(d_t *)&foo"), b"foo");
        assert_eq!(bare_function(b"foo"), b"foo");
        assert!(!text::is_identifier(bare_function(b"(f)(x)")));
    }

    #[test]
    fn definitions_start_at_the_return_type() {
        assert_eq!(definition_start(b"x;\nstatic int /* a */\nf(", 22), 3);
        assert_eq!(definition_start(b"x;\nint f(", 7), 3);
        assert_eq!(definition_start(b"x;\nf(", 3), 3);
    }
}
