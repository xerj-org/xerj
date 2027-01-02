//! `xerj find`, `xerj refs`, `xerj def --brief`: one line per hit.
//!
//! The compact siblings of `xerj rg` (see `tinygrep.rs`). They exist for an
//! agent's context window: every hit is `path:line  text`, the whole output
//! stays under a character budget (default 1500 for `find` and `def --brief`,
//! 8000 for `refs`, where a dropped line is a missed use), and the last line says how
//! to get more.
//!
//! * `find` is a concept query: the ranked `xerj search` pipeline (the same
//!   process, `--json`), rendered one line per hit, the line text read from
//!   the file on disk when the file is there.
//! * `refs` is lexical and exact: an identifier-bounded, case-sensitive scan
//!   of the files on disk (the `xerj rg -w -F` engine), definition-shaped
//!   lines listed first. Not a call graph.
//! * `def --brief` merges the index's definition ranking (when a loopback
//!   node answers) with a disk scan for declaration lines of that exact name,
//!   so a constant the index never catalogued (#rc106: `HNSW_EF_FLOOR`) is
//!   still found, and a stopped node still answers from disk.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::tinygrep::{self, Flavor, Spec, DEFAULT_BUDGET};

/// `xerj find` prints a ranked list: past the first files, more adds little.
const FIND_BUDGET: usize = 1500;

const FIND_USAGE: &str = "\
xerj find — concept search, one line per hit (path:line  text)

USAGE:
    xerj find [--prefix P] [-k N] [--budget CHARS] [--url U] <words...>

Ranked by the same pipeline as `xerj search`; prints `path:line  line text`
read from disk. Exact text instead: xerj rg PATTERN. Symbols: xerj def --brief NAME.
";

const REFS_USAGE: &str = "\
xerj refs — every line that names an identifier, definitions first

USAGE:
    xerj refs [--budget CHARS] [--all] <IDENTIFIER> [PATH ...]

Identifier-bounded, case-sensitive scan of the files on disk (rg -w -F).
Lexical, not a call graph: comments and strings count, aliases do not.
";

fn node_reachable(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = u
        .host_str()
        .unwrap_or("127.0.0.1")
        .trim_matches(|c| c == '[' || c == ']')
        .to_string();
    let port = u.port_or_known_default().unwrap_or(9200);
    let Ok(addrs) = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port)) else {
        return false;
    };
    addrs.into_iter().any(|a| {
        std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_millis(120)).is_ok()
    })
}

fn node_url(given: Option<String>) -> String {
    given
        .or_else(|| std::env::var("XERJ_URL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(xerj_common::localnode::default_url)
}

/// Run this binary's own `search`/`def` with `--json`; `None` on any failure.
fn self_json(sub: &str, args: &[String], url: &str) -> Option<Value> {
    let exe = std::env::current_exe().ok()?;
    let out = Command::new(exe)
        .arg(sub)
        .arg("--json")
        .args(args)
        .env("XERJ_URL", url)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

fn one_line(s: &str, max: usize) -> String {
    let t: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= max {
        t
    } else {
        format!("{}…", t.chars().take(max).collect::<String>())
    }
}

fn disk_line(path: &str, line: u64) -> Option<String> {
    if line == 0 || !Path::new(path).is_file() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().nth(line as usize - 1).map(str::to_string)
}

fn hit_path(h: &Value) -> Option<String> {
    let src = h.get("_source")?;
    src.get("ax_path")
        .or_else(|| src.get("path"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn hit_line(h: &Value) -> u64 {
    h.get("match_line")
        .and_then(Value::as_u64)
        .or_else(|| h.pointer("/_source/line").and_then(Value::as_u64))
        .or_else(|| h.pointer("/_source/start_line").and_then(Value::as_u64))
        .unwrap_or(0)
}

/// The best line of a hit's passage when the file is not on disk here.
fn passage_line(h: &Value, line: u64) -> Option<String> {
    let p = h.pointer("/fields/_passage/0")?;
    let text = p.get("text").and_then(Value::as_str)?;
    let start = h
        .pointer("/_source/start_line")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if start > 0 && line >= start {
        if let Some(l) = text.lines().nth((line - start) as usize) {
            if !l.trim().is_empty() {
                return Some(l.to_string());
            }
        }
    }
    text.lines()
        .find(|l| !l.trim().is_empty())
        .map(str::to_string)
}

fn push_capped(out: &mut String, line: &str, cap: usize) -> bool {
    if !out.is_empty() && out.len() + line.len() + 1 > cap {
        return false;
    }
    out.push_str(line);
    out.push('\n');
    true
}

/// Render `xerj search --json` as one line per hit.
pub fn render_find(resp: &Value, query: &str, k: usize, cap: usize) -> (String, usize) {
    let hits = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = String::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut shown = 0usize;
    for h in &hits {
        let Some(path) = hit_path(h) else { continue };
        let line = hit_line(h);
        let loc = if line > 0 {
            format!("{path}:{line}")
        } else {
            path.clone()
        };
        if !seen.insert(loc.clone()) {
            continue;
        }
        let text = disk_line(&path, line)
            .or_else(|| passage_line(h, line))
            .unwrap_or_default();
        let kind = h.pointer("/_source/kind").and_then(Value::as_str);
        let name = h.pointer("/_source/name").and_then(Value::as_str);
        let tag = match (kind, name) {
            (Some(k), Some(n)) => format!(" [{k} {n}]"),
            _ => String::new(),
        };
        let row = format!("{loc}{tag}  {}", one_line(&text, 120));
        if !push_capped(&mut out, &row, cap) {
            break;
        }
        shown += 1;
        if shown >= k {
            break;
        }
    }
    let mode = resp
        .pointer("/_xerj/embed_mode")
        .and_then(Value::as_str)
        .unwrap_or("lexical");
    if shown == 0 {
        out.push_str(&format!(
            "-- no hits for {query:?}. Exact text: xerj rg -i '{}' | symbols: xerj def --brief NAME\n",
            query.split_whitespace().next().unwrap_or(query)
        ));
    } else {
        out.push_str(&format!(
            "-- {shown} hits ({mode} index; verify with Read). More: same words with -k {} | exact text: xerj rg PATTERN\n",
            (k * 2).max(10),
        ));
    }
    (out, shown)
}

/// What [`parse_common`] reads: the remaining words, `--prefix`, `--url`,
/// `-k`, `--budget` and `--all`.
type Common = (
    Vec<String>,
    Option<String>,
    Option<String>,
    usize,
    usize,
    bool,
);

fn parse_common(args: &[String], usage: &str, budget: usize) -> Result<Common, i32> {
    let mut rest = Vec::new();
    let mut prefix = None;
    let mut url = None;
    let mut k = 8usize;
    let mut budget = budget;
    let mut all = false;
    let mut it = args.iter().cloned();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{usage}");
                return Err(0);
            }
            "--prefix" => prefix = it.next(),
            "--url" => url = it.next(),
            "-k" => k = it.next().and_then(|v| v.parse().ok()).unwrap_or(k),
            "--budget" => budget = it.next().and_then(|v| v.parse().ok()).unwrap_or(budget),
            "--all" => all = true,
            "--brief" | "--disable-feedback" => {}
            _ => rest.push(a),
        }
    }
    Ok((rest, prefix, url, k, budget, all))
}

/// `xerj find <words>`.
pub fn run_find_cli() -> i32 {
    let args = xerj_common::argv::args_after_subcommand();
    let (words, prefix, url, k, budget, all) = match parse_common(&args, FIND_USAGE, FIND_BUDGET) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let query = words.join(" ");
    if query.trim().is_empty() {
        eprint!("xerj find: words are required.\n\n{FIND_USAGE}");
        return 2;
    }
    let url = node_url(url);
    let cap = if all || budget == 0 {
        usize::MAX
    } else {
        budget
    };
    if !node_reachable(&url) {
        println!(
            "-- no XERJ node at {url}; exact text instead: xerj rg -i '{}'",
            words.first().cloned().unwrap_or_default()
        );
        return 2;
    }
    let mut sargs = vec!["-k".to_string(), k.to_string()];
    if let Some(p) = prefix {
        sargs.push("--prefix".into());
        sargs.push(p);
    }
    sargs.push(query.clone());
    let Some(resp) = self_json("search", &sargs, &url) else {
        println!("-- search failed at {url}; exact text instead: xerj rg -i PATTERN");
        return 1;
    };
    let (text, shown) = render_find(&resp, &query, k, cap);
    let _ = std::io::stdout().write_all(text.as_bytes());
    if shown == 0 {
        1
    } else {
        0
    }
}

/// Regex for a declaration of exactly `name` (any common language).
pub fn declaration_regex(name: &str) -> String {
    let n = regex::escape(name);
    format!(
        r"(?:\b(?:fn|struct|enum|trait|type|impl|mod|union|const|static|let|class|def|function|interface|func|var|val|record|object|module|namespace)\s+(?:mut\s+)?{n}\b|\bmacro_rules!\s*{n}\b|^\s*(?:export\s+)?{n}\s*(?::[^=]*)?=[^=])"
    )
}

/// Declaration regex narrowed to an optional `--kind` filter when provided.
fn declaration_regex_for_kind(name: &str, kind: Option<&str>) -> String {
    let n = regex::escape(name);
    match kind.map(|k| k.trim().to_ascii_lowercase()).as_deref() {
        Some("fn" | "func" | "function" | "method") => {
            format!(r"\b(?:fn|def|function|func)\s+{n}\b")
        }
        Some("struct") => format!(r"\bstruct\s+{n}\b"),
        Some("enum") => format!(r"\benum\s+{n}\b"),
        Some("trait") => format!(r"\btrait\s+{n}\b"),
        Some("interface") => format!(r"\binterface\s+{n}\b"),
        Some("class") => format!(r"\bclass\s+{n}\b"),
        Some("type" | "typedef") => format!(r"\btype\s+{n}\b"),
        Some("const" | "constant") => format!(r"\bconst\s+{n}\b"),
        Some("static") => format!(r"\bstatic\s+(?:mut\s+)?{n}\b"),
        Some("mod" | "module") => format!(r"\b(?:mod|module|namespace)\s+{n}\b"),
        Some("macro") => format!(r"\bmacro_rules!\s*{n}\b"),
        _ => declaration_regex(name),
    }
}

/// Non-code data/doc/log extensions excluded from `xerj def --brief` disk scans
/// so JSON dumps, logs, and Markdown prose never masquerade as definitions.
const DEF_DISK_EXCLUDES: &[&str] = &[
    "!*.json",
    "!*.jsonl",
    "!*.ndjson",
    "!*.log",
    "!*.txt",
    "!*.csv",
    "!*.tsv",
    "!*.md",
    "!*.markdown",
    "!*.rst",
    "!*.lock",
    "!*.svg",
    "!*.xml",
    "!*.html",
    "!*.htm",
    "!*.yaml",
    "!*.yml",
    "!*.toml",
];

fn lang_globs(lang: &str) -> &'static [&'static str] {
    match crate::extract::code::lang_filter_value(lang).as_str() {
        "rust" => &["*.rs"],
        "python" => &["*.py", "*.pyi"],
        "javascript" => &["*.js", "*.mjs", "*.cjs", "*.jsx"],
        "typescript" => &["*.ts", "*.mts", "*.cts", "*.tsx"],
        "go" => &["*.go"],
        "java" => &["*.java"],
        "c" => &["*.c", "*.h"],
        "cpp" => &[
            "*.cc", "*.cpp", "*.cxx", "*.hpp", "*.hh", "*.hxx", "*.h", "*.cu", "*.cuh",
        ],
        "csharp" => &["*.cs"],
        "ruby" => &["*.rb"],
        "php" => &["*.php"],
        "kotlin" => &["*.kt", "*.kts"],
        "swift" => &["*.swift"],
        "scala" => &["*.scala"],
        "bash" | "shell" => &["*.sh", "*.bash", "*.zsh"],
        "sql" => &["*.sql", "*.pgsql", "*.psql", "*.plsql", "*.tsql", "*.ddl"],
        "proto" => &["*.proto"],
        "graphql" => &["*.graphql", "*.gql"],
        "prisma" => &["*.prisma"],
        "hcl" => &["*.tf", "*.tfvars", "*.hcl"],
        "dockerfile" => &[
            "Dockerfile",
            "Dockerfile.*",
            "*.dockerfile",
            "Containerfile",
            "Containerfile.*",
        ],
        "makefile" => &[
            "Makefile",
            "GNUmakefile",
            "*.mk",
            "Justfile",
            "justfile",
            "*.just",
        ],
        "cmake" => &["CMakeLists.txt", "*.cmake"],
        "starlark" => &[
            "BUILD",
            "BUILD.bazel",
            "WORKSPACE",
            "WORKSPACE.bazel",
            "*.bzl",
        ],
        "css" => &["*.css", "*.scss", "*.sass", "*.less"],
        "wgsl" => &["*.wgsl"],
        "glsl" => &["*.glsl", "*.vert", "*.frag", "*.comp"],
        "rego" => &["*.rego"],
        "cue" => &["*.cue"],
        "vue" => &["*.vue"],
        "svelte" => &["*.svelte"],
        "astro" => &["*.astro"],
        "mdx" => &["*.mdx"],
        _ => &[],
    }
}

/// Declaration lines of `name` on disk under `paths`, ranked.
fn disk_definitions(
    name: &str,
    paths: &[String],
    kind: Option<&str>,
    lang: Option<&str>,
) -> Vec<(String, usize, String)> {
    let lang_specific: &[&str] = lang.map(lang_globs).unwrap_or(&[]);
    // When `--lang` resolves to explicit file globs (e.g. `CMakeLists.txt`),
    // use those whitelist globs directly so `!*.txt` in `DEF_DISK_EXCLUDES`
    // does not suppress `CMakeLists.txt`.
    let globs: Vec<String> = if !lang_specific.is_empty() {
        lang_specific.iter().map(|g| (*g).to_string()).collect()
    } else {
        DEF_DISK_EXCLUDES.iter().map(|g| (*g).to_string()).collect()
    };
    let spec = Spec {
        patterns: vec![declaration_regex_for_kind(name, kind)],
        paths: paths.to_vec(),
        globs,
        budget: 0,
        no_index: true,
        ..Spec::default()
    };
    let Ok(mut hits) = tinygrep::search(Flavor::Rg, &spec) else {
        return Vec::new();
    };
    tinygrep::rank(
        &mut hits,
        &Default::default(),
        &tinygrep::LineScorer::new(Flavor::Rg, &spec),
    );
    let mut out = Vec::new();
    for h in hits {
        for (ln, t) in h.lines {
            out.push((h.path.clone(), ln, t));
        }
    }
    out
}

/// `xerj def --brief <symbol>` (dispatched from `def.rs` when `--brief` is given).
pub fn run_def_brief(args: &[String]) -> i32 {
    let usage = "xerj def --brief [--prefix P] [--kind K] [--lang L] [--url U] [--api-key K] [-k N] <symbol>\n";
    let mut words = Vec::new();
    let mut prefix: Option<String> = None;
    let mut url: Option<String> = None;
    let mut api_key: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut lang: Option<String> = None;
    let mut k = 8usize;
    let mut budget = FIND_BUDGET;
    let mut all = false;
    let mut it = args.iter().cloned();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{usage}");
                return 0;
            }
            "--prefix" => prefix = it.next(),
            "--url" => url = it.next(),
            "--api-key" => api_key = it.next(),
            "--kind" => kind = it.next(),
            "--lang" => lang = it.next(),
            "-k" => k = it.next().and_then(|v| v.parse().ok()).unwrap_or(k),
            "--budget" => budget = it.next().and_then(|v| v.parse().ok()).unwrap_or(budget),
            "--all" => all = true,
            "--brief" | "--disable-feedback" => {}
            _ => words.push(a),
        }
    }
    let query = words.join(" ");
    if query.trim().is_empty() {
        eprintln!("xerj def --brief: a symbol is required.");
        return 2;
    }
    let cap = if all || budget == 0 {
        usize::MAX
    } else {
        budget
    };
    let url = node_url(url);
    let mut out = String::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut shown = 0usize;
    let mut sources = Vec::new();
    if node_reachable(&url) {
        let mut dargs = vec!["-k".to_string(), k.to_string()];
        if let Some(p) = &prefix {
            dargs.push("--prefix".into());
            dargs.push(p.clone());
        }
        if let Some(kd) = &kind {
            dargs.push("--kind".into());
            dargs.push(kd.clone());
        }
        if let Some(lg) = &lang {
            dargs.push("--lang".into());
            dargs.push(lg.clone());
        }
        if let Some(key) = &api_key {
            dargs.push("--api-key".into());
            dargs.push(key.clone());
        }
        dargs.push(query.clone());
        if let Some(resp) = self_json("def", &dargs, &url) {
            sources.push("index");
            for h in resp
                .pointer("/hits/hits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(path) = hit_path(h) else { continue };
                let line = hit_line(h);
                let loc = format!("{path}:{line}");
                if !seen.insert(loc.clone()) {
                    continue;
                }
                let code = h
                    .pointer("/_source/code")
                    .and_then(Value::as_str)
                    .and_then(|c| {
                        c.lines()
                            .find(|l| {
                                let t = l.trim();
                                !t.is_empty()
                                    && !t.starts_with("#[")
                                    && !t.starts_with('@')
                                    && !t.starts_with("//")
                            })
                            .or_else(|| c.lines().find(|l| !l.trim().is_empty()))
                            .map(str::to_string)
                    })
                    .or_else(|| disk_line(&path, line))
                    .unwrap_or_default();
                let kind = h
                    .pointer("/_source/kind")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let row = format!("{loc} {kind}  {}", one_line(&code, 120)).replace("  ", " ");
                if !push_capped(&mut out, &row, cap) || {
                    shown += 1;
                    shown >= k
                } {
                    break;
                }
            }
        }
    }
    if crate::search::is_identifier(&query) && shown < k {
        sources.push("disk");
        for (path, ln, text) in disk_definitions(&query, &[], kind.as_deref(), lang.as_deref()) {
            let loc = format!("{path}:{ln}");
            // The index may cite the same declaration a line or two apart.
            if seen.iter().any(|s: &String| {
                s.starts_with(&format!("{path}:")) && {
                    let n: usize = s
                        .rsplit(':')
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    n.abs_diff(ln) <= 2
                }
            }) || !seen.insert(loc.clone())
            {
                continue;
            }
            let row = format!("{loc}  {}", one_line(&text, 120));
            if !push_capped(&mut out, &row, cap) {
                break;
            }
            shown += 1;
            if shown >= k {
                break;
            }
        }
    }
    if shown == 0 {
        out.push_str(&format!(
            "-- no definition of {query:?}. Mentions: xerj refs {q} | concepts: xerj find \"{q}\"\n",
            q = query.split_whitespace().next().unwrap_or(&query)
        ));
    } else {
        out.push_str(&format!(
            "-- {shown} definition(s) ({}). Uses: xerj refs {}\n",
            sources.join("+"),
            query.split_whitespace().next().unwrap_or(&query)
        ));
    }
    let _ = std::io::stdout().write_all(out.as_bytes());
    if shown == 0 {
        1
    } else {
        0
    }
}

/// `xerj refs <identifier> [paths]`.
pub fn run_refs_cli() -> i32 {
    let args = xerj_common::argv::args_after_subcommand();
    let (rest, _prefix, _url, _k, budget, all) =
        match parse_common(&args, REFS_USAGE, DEFAULT_BUDGET) {
            Ok(v) => v,
            Err(code) => return code,
        };
    let Some((sym, paths)) = rest.split_first() else {
        eprint!("xerj refs: an identifier is required.\n\n{REFS_USAGE}");
        return 2;
    };
    let spec = Spec {
        patterns: vec![sym.clone()],
        paths: paths.to_vec(),
        fixed: true,
        word: true,
        budget: if all { 0 } else { budget },
        refs_mode: true,
        ..Spec::default()
    };
    let decl = regex::Regex::new(&declaration_regex(sym)).ok();
    let mut hits = match tinygrep::search(Flavor::Rg, &spec) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("xerj refs: {e}");
            return 2;
        }
    };
    tinygrep::rank(
        &mut hits,
        &Default::default(),
        &tinygrep::LineScorer::new(Flavor::Rg, &spec),
    );
    let mut out = String::new();
    let mut defs = Vec::new();
    for h in &hits {
        for (ln, t) in &h.lines {
            if decl.as_ref().is_some_and(|r| r.is_match(t)) {
                defs.push(format!("def {}:{ln}  {}", h.path, one_line(t, 110)));
            }
        }
    }
    for d in defs.iter().take(5) {
        out.push_str(d);
        out.push('\n');
    }
    let mut args_for_more = vec!["-w".to_string(), "-F".to_string(), sym.clone()];
    args_for_more.extend(paths.iter().cloned());
    let mut rspec = spec.clone();
    rspec.budget = if spec.budget == 0 {
        0
    } else {
        spec.budget.saturating_sub(out.len()).max(300)
    };
    let hl = regex::bytes::Regex::new(&format!(r"\b{}\b", regex::escape(sym))).ok();
    let r = tinygrep::render(Flavor::Rg, &rspec, &hits, &args_for_more, hl.as_ref());
    out.push_str(&r.text);
    let total: usize = hits.iter().map(|h| h.count).sum();
    if hits.is_empty() {
        out.push_str(&format!(
            "-- no line names {sym:?} (identifier-bounded, case-sensitive)\n"
        ));
    } else if !out.contains("\n-- ") && !out.starts_with("-- ") {
        out.push_str(&format!(
            "-- {total} lines in {} files ({} definition-shaped)\n",
            hits.len(),
            defs.len()
        ));
    }
    let _ = std::io::stdout().write_all(out.as_bytes());
    r.exit
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn declaration_regex_matches_declarations_only() {
        let re = regex::Regex::new(&declaration_regex("HNSW_EF_FLOOR")).unwrap();
        assert!(re.is_match("pub(crate) const HNSW_EF_FLOOR: usize = 800;"));
        assert!(re.is_match("HNSW_EF_FLOOR = 800"));
        assert!(!re.is_match("    .max(HNSW_EF_FLOOR);"));
        assert!(!re.is_match("if HNSW_EF_FLOOR == 3 {"));
        let re = regex::Regex::new(&declaration_regex("run")).unwrap();
        assert!(re.is_match("    pub async fn run(&self) {"));
        assert!(re.is_match("def run(self):"));
        assert!(!re.is_match("fn runner() {"));
    }

    #[test]
    fn find_renders_one_line_per_hit_under_the_cap() {
        let resp = json!({"hits": {"hits": [
            {"_source": {"ax_path": "no/such/a.rs", "start_line": 10, "kind": "function", "name": "f"},
             "match_line": 11,
             "fields": {"_passage": [{"text": "fn f() {\n    let ef = 800;\n}"}]}},
            {"_source": {"ax_path": "no/such/a.rs", "start_line": 10}, "match_line": 11},
            {"_source": {"ax_path": "docs/b.md", "start_line": 1}, "match_line": 3,
             "fields": {"_passage": [{"text": "# T\n\nbody line"}]}}
        ]}, "_xerj": {"embed_mode": "neural"}});
        let (text, shown) = render_find(&resp, "ef floor", 8, 1500);
        assert_eq!(shown, 2, "duplicate path:line collapsed: {text}");
        assert!(
            text.starts_with("no/such/a.rs:11 [function f]  let ef = 800;"),
            "{text}"
        );
        assert!(text.contains("docs/b.md:3  body line"), "{text}");
        assert!(text.contains("neural index"), "{text}");
        let (tight, n) = render_find(&resp, "ef floor", 8, 60);
        assert_eq!(n, 1, "{tight}");
    }

    #[test]
    fn lang_globs_cover_sql_idl_iac_build_frontend_and_shader_formats() {
        for (lang, required) in [
            ("sql", "*.sql"),
            ("pgsql", "*.pgsql"),
            ("ddl", "*.ddl"),
            ("proto", "*.proto"),
            ("protobuf", "*.proto"),
            ("graphql", "*.graphql"),
            ("gql", "*.gql"),
            ("prisma", "*.prisma"),
            ("tf", "*.tf"),
            ("terraform", "*.hcl"),
            ("astro", "*.astro"),
            ("mdx", "*.mdx"),
            ("zsh", "*.zsh"),
            ("cu", "*.cu"),
            ("cuh", "*.cuh"),
            ("wgsl", "*.wgsl"),
            ("glsl", "*.glsl"),
            ("rego", "*.rego"),
            ("cue", "*.cue"),
            ("dockerfile", "*.dockerfile"),
            ("docker", "Dockerfile"),
            ("makefile", "Makefile"),
            ("make", "*.mk"),
            ("just", "Justfile"),
            ("cmake", "CMakeLists.txt"),
            ("cmake", "*.cmake"),
            ("bazel", "BUILD"),
            ("bzl", "*.bzl"),
        ] {
            let globs = lang_globs(lang);
            assert!(
                globs.contains(&required),
                "lang_globs({lang:?}) missing {required:?}: {globs:?}"
            );
        }
    }
}
