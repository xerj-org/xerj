//! Entry points, and how far control flows from them.
//!
//! The call graph goes by name: static functions resolve to their own file first, same-named functions are merged, and
//! calls through pointers are not followed. So reach is an over-approximation with known blind spots.

use super::extract::{FileFacts, Initialiser};
use super::pattern::Pat;
use super::rules::{CRules, EntryPoints};
use super::text;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

/// What the graph needs to know about one function.
pub struct FunctionNode {
    pub file: u32,
    pub name: String,
    /// Visible only in its own file.
    pub is_local: bool,
    pub calls: Vec<String>,
    pub has_check: bool,
    /// Takes the argument block of a system call.
    pub syscall_param: bool,
    /// Kinds of entry point its own signature shows.
    pub kinds: Vec<String>,
}

/// Functions registered as entry points in one file: name and kind.
pub type Registrations = BTreeSet<(String, String)>;

/// How one function can be reached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reach {
    pub entry_kinds: Vec<String>,
    /// `<kind>-reachable`
    pub reach: Vec<String>,
    /// The shortest way in: number of calls and the chain of names.
    pub shortest: Option<(u32, String)>,
    /// An entry point that should check the caller, with no check in it or close below it.
    pub check_absent: bool,
}

/// The function a registration names: `(cast)&name`.
fn registered_name(arg: &str) -> Option<&str> {
    let mut s = arg.trim();
    if let Some(inner) = s.strip_prefix('(') {
        if let Some(i) = inner
            .find(['(', ')'])
            .filter(|&i| inner[i..].starts_with(')'))
        {
            s = inner[i + 1..].trim_start();
        }
    }
    let s = s.strip_prefix('&').unwrap_or(s).trim_start();
    (text::is_identifier(s.as_bytes()) && s != "NULL").then_some(s)
}

/// The graph's view of one parsed file.
pub fn summarise(
    facts: &FileFacts,
    file: u32,
    path: &str,
    rules: &CRules,
) -> (Vec<FunctionNode>, Registrations) {
    let e = &rules.entry;
    let mut out = Registrations::new();
    let add_field = |out: &mut Registrations, field: &str, value: &str| {
        for f in e
            .fields
            .iter()
            .filter(|f| f.field.is_match(field) && f.file.is_match(path))
        {
            out.insert((value.to_owned(), f.kind.clone()));
        }
    };
    for i in &facts.initialisers {
        match i {
            Initialiser::Field { field, value } => add_field(&mut out, field, value),
            Initialiser::Macro { name, args } => {
                for m in e.macros.iter().filter(|m| m.name.is_match(name)) {
                    let target = args.get(m.arg).and_then(|a| registered_name(a));
                    let labelled = args.first().is_some_and(|a| m.name_match.is_match(a));
                    if let Some(t) = target.filter(|_| labelled) {
                        out.insert((t.to_owned(), m.kind.clone()));
                    }
                }
            }
        }
    }
    let mut nodes = Vec::with_capacity(facts.functions.len());
    for f in &facts.functions {
        for (field, value) in f
            .fnptrs
            .iter()
            .filter(|(_, v)| text::all_word(v.as_bytes()))
        {
            add_field(&mut out, field, value);
        }
        for c in &f.call_sites {
            for (arg, kind) in e.calls.get(&c.callee).into_iter().flatten() {
                if let Some(t) = c.args.get(*arg).and_then(|a| registered_name(a)) {
                    out.insert((t.to_owned(), kind.clone()));
                }
            }
        }
        let takes = |p: &Pat| f.params.iter().any(|q| p.is_match(q));
        let syscall_param = takes(&e.syscall_param);
        let mut kinds: Vec<String> = e
            .params
            .iter()
            .filter(|(p, _)| takes(p))
            .map(|(_, k)| k.clone())
            .collect();
        if syscall_param && e.syscall_names.iter().any(|p| p.is_match(&f.name)) {
            kinds.push("syscall".to_owned());
        }
        let is_check = |c: &String| rules.function(c.as_bytes()).is_some_and(|r| r.is_check);
        nodes.push(FunctionNode {
            file,
            name: f.name.clone(),
            is_local: f.is_static && !path.ends_with(".h"),
            has_check: f.calls.iter().any(is_check),
            calls: f
                .calls
                .iter()
                .filter(|c| !c.starts_with('-'))
                .cloned()
                .collect(),
            syscall_param,
            kinds,
        });
    }
    (nodes, out)
}

/// Names of the functions behind the system call tables, and the tables that are not in the tree.
pub fn syscall_names(root: &Path, e: &EntryPoints) -> (HashSet<String>, Vec<String>) {
    static ROW: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(r"(?ms)^\d+(?:-\d+)?\s+\w+\s+([\w|]+)\s*\{(.*?)\}").ok()
    });
    static FUNCTION: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"(\w+)\s*\(").ok());
    let (mut names, mut missing) = (HashSet::new(), Vec::new());
    let (Some(row), Some(function)) = (ROW.as_ref(), FUNCTION.as_ref()) else {
        return (names, missing);
    };
    for table in &e.syscall_tables {
        let Ok(bytes) = std::fs::read(root.join(&table.path)) else {
            missing.push(table.path.clone());
            continue;
        };
        let source = String::from_utf8_lossy(&bytes);
        for m in row.captures_iter(&source) {
            let flags: Vec<&str> = m[1].split('|').collect();
            let Some(f) = function
                .captures(&m[2])
                .filter(|_| !flags.contains(&"NOPROTO"))
            else {
                continue;
            };
            let compat: Vec<&str> = flags
                .iter()
                .filter_map(|f| e.compat_prefixes.get(*f))
                .map(String::as_str)
                .collect();
            let own = || {
                table
                    .prefixes
                    .iter()
                    .map(String::as_str)
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
            };
            let prefixes = Some(compat).filter(|c| !c.is_empty()).unwrap_or_else(own);
            let prefixes = if prefixes.is_empty() {
                vec![""]
            } else {
                prefixes
            };
            let abis: &[String] = if table.prefixes.iter().any(|p| !p.is_empty()) {
                &e.abi_prefixes
            } else {
                &[]
            };
            for base in [&f[1], f[1].trim_start_matches('_')] {
                for prefix in &prefixes {
                    names.insert(format!("{prefix}{base}"));
                    for abi in abis {
                        names.insert(format!("{abi}{base}"));
                        names.insert(format!("{prefix}{abi}{base}"));
                    }
                }
            }
        }
    }
    (names, missing)
}

struct Graph<'a> {
    nodes: &'a [FunctionNode],
    by_file: HashMap<(u32, &'a str), Vec<u32>>,
    by_name: HashMap<&'a str, Vec<u32>>,
    /// Names with more definitions than this resolve to nothing.
    max_definitions: usize,
    edges: Vec<Option<Vec<u32>>>,
}

impl<'a> Graph<'a> {
    fn new(nodes: &'a [FunctionNode], max_definitions: usize) -> Self {
        let mut by_file: HashMap<_, Vec<u32>> = HashMap::new();
        let mut by_name: HashMap<_, Vec<u32>> = HashMap::new();
        for (i, n) in nodes.iter().enumerate() {
            by_file
                .entry((n.file, n.name.as_str()))
                .or_default()
                .push(i as u32);
            if !n.is_local {
                by_name.entry(n.name.as_str()).or_default().push(i as u32);
            }
        }
        Self {
            nodes,
            by_file,
            by_name,
            max_definitions,
            edges: vec![None; nodes.len()],
        }
    }

    fn resolve(&self, file: u32, name: &'a str) -> &[u32] {
        if let Some(own) = self.by_file.get(&(file, name)) {
            return own;
        }
        self.by_name
            .get(name)
            .filter(|d| d.len() <= self.max_definitions)
            .map_or(&[], Vec::as_slice)
    }

    /// The functions that `i` calls, in order.
    fn callees(&mut self, i: u32) -> &[u32] {
        let at = i as usize;
        if self.edges[at].is_none() {
            let nodes: &'a [FunctionNode] = self.nodes;
            let n = &nodes[at];
            let mut to: Vec<u32> = n
                .calls
                .iter()
                .flat_map(|c| self.resolve(n.file, c))
                .copied()
                .collect();
            to.sort_unstable();
            to.dedup();
            self.edges[at] = Some(to);
        }
        self.edges[at].as_deref().unwrap_or(&[])
    }
}

/// Entry kinds and reach of every function. `registered` holds the registrations of each file, `syscalls` the names in
/// the system call tables. Also returns how many of those names were found.
pub fn reach<'a>(
    nodes: &'a [FunctionNode],
    registered: &'a [Registrations],
    e: &EntryPoints,
    syscalls: &HashSet<String>,
) -> (Vec<Reach>, usize) {
    let mut graph = Graph::new(nodes, e.max_definitions);
    let mut kinds: Vec<BTreeSet<&str>> = vec![BTreeSet::new(); nodes.len()];
    for (file, entries) in registered.iter().enumerate() {
        for (name, kind) in entries {
            for &t in graph.resolve(file as u32, name) {
                kinds[t as usize].insert(kind);
            }
        }
    }
    let mut in_table = HashSet::new();
    for (n, kinds) in nodes.iter().zip(&mut kinds) {
        if n.syscall_param && syscalls.contains(&n.name) {
            kinds.insert("syscall");
            in_table.insert(&n.name);
        }
        kinds.extend(n.kinds.iter().map(String::as_str));
    }

    let mut out = vec![Reach::default(); nodes.len()];
    let all: BTreeSet<&str> = kinds.iter().flatten().copied().collect();
    for kind in all {
        spread(&mut graph, kind, &kinds, e.reach_depth, &mut out);
    }
    for (i, r) in out.iter_mut().enumerate() {
        r.check_absent = kinds[i].iter().any(|k| e.check_kinds.contains(*k))
            && !check_nearby(&mut graph, i as u32, e.check_depth);
        r.entry_kinds = kinds[i].iter().map(|k| (*k).to_owned()).collect();
        r.reach.sort_unstable();
    }
    (out, in_table.len())
}

/// Breadth-first from every entry point of one kind.
fn spread(
    graph: &mut Graph,
    kind: &str,
    kinds: &[BTreeSet<&str>],
    max_depth: u32,
    out: &mut [Reach],
) {
    let label = format!("{kind}-reachable");
    let mut front: Vec<u32> = (0..kinds.len() as u32)
        .filter(|&i| kinds[i as usize].contains(kind))
        .collect();
    // The caller through which each function was first reached; entry points have none.
    let mut from: HashMap<u32, Option<u32>> = front.iter().map(|&i| (i, None)).collect();
    for depth in 0..=max_depth {
        let mut next = Vec::new();
        for &i in &front {
            let r = &mut out[i as usize];
            r.reach.push(label.clone());
            if r.shortest.as_ref().is_none_or(|(d, _)| depth < *d) {
                let up = |&j: &u32| from.get(&j).copied().flatten();
                let mut chain: Vec<&str> = std::iter::successors(Some(i), up)
                    .map(|j| graph.nodes[j as usize].name.as_str())
                    .collect();
                chain.reverse();
                r.shortest = Some((depth, format!("{kind}: {}", chain.join(" > "))));
            }
            if depth < max_depth {
                for &t in graph.callees(i) {
                    from.entry(t).or_insert_with(|| {
                        next.push(t);
                        Some(i)
                    });
                }
            }
        }
        next.sort_unstable();
        front = next;
    }
}

/// Is there an access check in `start` or at most `depth` calls below it?
fn check_nearby(graph: &mut Graph, start: u32, depth: u32) -> bool {
    let mut seen = HashSet::from([start]);
    let mut level = vec![start];
    for _ in 0..=depth {
        if level.iter().any(|&i| graph.nodes[i as usize].has_check) {
            return true;
        }
        let mut next = Vec::new();
        for i in level {
            next.extend(graph.callees(i).iter().copied().filter(|&t| seen.insert(t)));
        }
        level = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_registrations() {
        assert_eq!(registered_name(" (void *)&foo "), Some("foo"));
        assert_eq!(registered_name("foo"), Some("foo"));
        assert_eq!(registered_name("NULL"), None);
        assert_eq!(registered_name("a + b"), None);
        assert_eq!(registered_name("(f(x))g"), None);
    }

    fn node(file: u32, name: &str, calls: &[&str]) -> FunctionNode {
        FunctionNode {
            file,
            name: name.into(),
            is_local: false,
            calls: calls.iter().map(|c| (*c).to_owned()).collect(),
            has_check: name == "priv_check",
            syscall_param: false,
            kinds: if name.starts_with("sys_") {
                vec!["syscall".into()]
            } else {
                vec![]
            },
        }
    }

    fn entry_points() -> EntryPoints {
        let rules = CRules::from_value(&serde_json::json!({
            "functions": [], "sink_classes": {},
            "entry_points": {"reach_depth": 2, "check_kinds": ["syscall"], "check_depth": 1}
        }));
        rules.unwrap().entry
    }

    #[test]
    fn reach_is_bounded_and_names_the_shortest_way() {
        let nodes = [
            node(0, "sys_a", &["b"]),
            node(0, "b", &["c", "priv_check"]),
            node(1, "c", &["d", "b"]),
            node(1, "d", &[]),
            node(1, "priv_check", &[]),
        ];
        let (r, _) = reach(&nodes, &[], &entry_points(), &HashSet::new());
        assert_eq!(r[0].entry_kinds, ["syscall"]);
        assert_eq!(r[2].shortest, Some((2, "syscall: sys_a > b > c".into())));
        assert_eq!(r[2].reach, ["syscall-reachable"]);
        assert!(r[3].reach.is_empty());
        // The check is two calls away, one more than is searched.
        assert!(r[0].check_absent && !r[1].check_absent);
    }

    #[test]
    fn a_static_function_hides_others_of_its_name() {
        let mut own = node(0, "helper", &[]);
        own.is_local = true;
        let nodes = [node(0, "sys_a", &["helper"]), own, node(1, "helper", &[])];
        let (r, _) = reach(&nodes, &[], &entry_points(), &HashSet::new());
        assert!(!r[1].reach.is_empty() && r[2].reach.is_empty());
    }
}
