//! Line-based definition extractors for languages with no registered
//! tree-sitter grammar (#3270 assembly, #3271 GDScript, plus IDL, IaC, build,
//! stylesheet, shader and policy formats).
//!
//! No grammar dependency is added. Each scanner strips comments cleanly while
//! keeping 1-based line numbers exact and emitting the same [`LineSym`] shape
//! consumed by `extract::code`.

use std::collections::HashSet;

/// One definition found by a line scan. `line` and `end_line` are 1-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineSym {
    pub name: String,
    pub kind: &'static str,
    pub line: usize,
    pub end_line: usize,
    pub code: String,
}

/// Cap on the definitions one file yields, the same as the AST path.
const MAX_SYMS: usize = 5000;
/// Longest name kept. Anything longer is not a hand-written identifier.
const MAX_NAME: usize = 200;
/// Longest declaration line kept in `code`.
const MAX_CODE: usize = 400;

fn ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn asm_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$' | '@' | '?')
}

/// Leading assembler identifier of `s`: `[A-Za-z_.$][\w.$@?]*`.
fn asm_ident(s: &str) -> Option<&str> {
    let first = s.chars().next()?;
    if !(ident_start(first) || first == '.' || first == '$') {
        return None;
    }
    let end = s
        .char_indices()
        .find(|(_, c)| !asm_ident_char(*c))
        .map_or(s.len(), |(i, _)| i);
    let name = &s[..end];
    (!name.is_empty() && name.len() <= MAX_NAME).then_some(name)
}

fn word(s: &str) -> Option<&str> {
    let first = s.chars().next()?;
    if !ident_start(first) {
        return None;
    }
    let end = s
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map_or(s.len(), |(i, _)| i);
    Some(&s[..end]).filter(|n| n.len() <= MAX_NAME)
}

fn clip(line: &str) -> String {
    line.trim().chars().take(MAX_CODE).collect()
}

/// A local label the assembler does not export: GNU `.L…`, numeric `1:`,
/// and MASM `@@:`. These are jump targets inside a routine, not definitions.
fn asm_local(name: &str) -> bool {
    name.starts_with(".L") || name.starts_with("L$") || name.starts_with("@@")
}

/// Directives that make a name global. GNU `.globl` / `.global`, NASM
/// `global`, MASM `PUBLIC`, and `.type name, @function`.
fn asm_exported(lines: &[&str]) -> HashSet<String> {
    let mut out = HashSet::new();
    for raw in lines {
        let line = raw.trim();
        let lower = line.to_ascii_lowercase();
        let rest = [".globl", ".global", "global", "public"]
            .iter()
            .find_map(|kw| {
                lower
                    .strip_prefix(kw)
                    .filter(|r| r.starts_with([' ', '\t']))
                    .map(|_| line[kw.len()..].trim())
            });
        if let Some(rest) = rest {
            for part in rest.split([',', ' ', '\t']) {
                let part = part.trim().trim_end_matches(":function").trim();
                if let Some(name) = asm_ident(part) {
                    out.insert(name.to_string());
                }
            }
            continue;
        }
        if let Some(rest) = lower.strip_prefix(".type") {
            if rest.contains("function") {
                let rest = line[5..].trim();
                if let Some(name) = asm_ident(rest.split(',').next().unwrap_or("").trim()) {
                    out.insert(name.to_string());
                }
            }
        }
    }
    out
}

/// Assembly: GNU as (`.s`, `.S`), NASM/YASM and MASM (`.asm`).
///
/// - a label at column 0 (`name:`) is a definition; exported names
///   (`.globl`, `global`, `PUBLIC`, `.type name, @function`) are `function`,
///   the rest `label`. Local labels (`.L…`, numeric) are skipped.
/// - MASM `name PROC` is a `function`, `name MACRO` a `macro`.
/// - `.macro name` and NASM `%macro name` are `macro`.
/// - `.equ name, v`, `.set name, v`, `name EQU v`, `%define name`,
///   `#define name` and a column-0 `name = v` are `const`.
///
/// A routine runs from its label to the line before the next column-0
/// definition, which is what `end_line` reports.
pub(crate) fn asm_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let exported = asm_exported(&lines);
    let mut out: Vec<LineSym> = Vec::new();
    for (row, raw) in lines.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let line_no = row + 1;
        let trimmed = raw.trim_start();
        let at_col0 = trimmed.len() == raw.len();
        let lower = trimmed.to_ascii_lowercase();
        let mut push = |name: &str, kind: &'static str| {
            out.push(LineSym {
                name: name.to_string(),
                kind,
                line: line_no,
                end_line: line_no,
                code: clip(raw),
            });
        };
        // Directive forms, at any indentation.
        let directive = [
            (".macro", "macro"),
            ("%macro", "macro"),
            ("%imacro", "macro"),
            (".equ", "const"),
            (".set", "const"),
            ("%define", "const"),
            ("%xdefine", "const"),
            ("%assign", "const"),
            ("#define", "const"),
        ]
        .iter()
        .find_map(|(kw, kind)| {
            lower
                .strip_prefix(kw)
                .filter(|r| r.starts_with([' ', '\t']))
                .map(|_| (trimmed[kw.len()..].trim_start(), *kind))
        });
        if let Some((rest, kind)) = directive {
            if let Some(name) = asm_ident(rest) {
                push(name, kind);
            }
            continue;
        }
        if !at_col0 {
            continue;
        }
        let Some(name) = asm_ident(trimmed) else {
            continue;
        };
        if asm_local(name) {
            continue;
        }
        let after = &trimmed[name.len()..];
        if after.starts_with(':') && !after.starts_with("::=") {
            let kind = if exported.contains(name) {
                "function"
            } else {
                "label"
            };
            push(name, kind);
            continue;
        }
        let after_trim = after.trim_start();
        let after_lower = after_trim.to_ascii_lowercase();
        let keyword = after_lower
            .split(|c: char| c.is_whitespace() || c == ';')
            .next()
            .unwrap_or("");
        match keyword {
            "proc" => push(name, "function"),
            "macro" => push(name, "macro"),
            "equ" | "textequ" => push(name, "const"),
            _ if after_trim.starts_with('=') && !after_trim.starts_with("==") => {
                push(name, "const")
            }
            _ => {}
        }
    }
    // A routine ends where the next column-0 label or proc starts.
    let starts: Vec<usize> = out
        .iter()
        .filter(|s| matches!(s.kind, "function" | "label"))
        .map(|s| s.line)
        .collect();
    let total = lines.len().max(1);
    for sym in &mut out {
        if matches!(sym.kind, "function" | "label") {
            let next = starts.iter().find(|&&l| l > sym.line).copied();
            sym.end_line = next.map_or(total, |n| n - 1).max(sym.line);
        }
    }
    out
}

fn indent_of(line: &str) -> usize {
    line.chars()
        .take_while(|c| c.is_whitespace())
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

/// GDScript (`.gd`, Godot).
///
/// - `func name(` and `static func name(` are `function` at the top level and
///   `method` inside an inner `class`;
/// - `class_name Name` and `class Name:` are `class`;
/// - `signal name` is `signal`, `enum Name` is `enum`, `const NAME` is
///   `const`;
/// - a top-level `var name` (after any `@export…` / `@onready` annotations)
///   is `field`: a member of the script's own class.
pub(crate) fn gdscript_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<LineSym> = Vec::new();
    // The open inner class: its own indent, and the indent of its members
    // once the first member line is seen.
    let mut class_indent: Option<usize> = None;
    let mut member_indent: Option<usize> = None;
    for (row, raw) in lines.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = indent_of(raw);
        match class_indent {
            Some(ci) if indent <= ci => {
                class_indent = None;
                member_indent = None;
            }
            Some(_) if member_indent.is_none() => member_indent = Some(indent),
            _ => {}
        }
        // Annotations may share the line: `@export var speed := 10.0`.
        let mut rest = trimmed;
        while let Some(stripped) = rest.strip_prefix('@') {
            let end = stripped
                .find(|c: char| c.is_whitespace())
                .unwrap_or(stripped.len());
            // `@export_range(0, 10)` carries parenthesised arguments.
            let mut cut = end;
            if let Some(open) = stripped[..end].find('(') {
                cut = stripped[open..]
                    .find(')')
                    .map_or(stripped.len(), |c| open + c + 1);
            }
            rest = stripped[cut..].trim_start();
        }
        let top = indent == 0;
        let in_class = class_indent.is_some() && member_indent == Some(indent);
        let (kw, after) = match rest.split_once(|c: char| c.is_whitespace()) {
            Some((kw, after)) => (kw, after.trim_start()),
            None => (rest, ""),
        };
        let (kind, after): (&'static str, &str) = match kw {
            "static" => match after.strip_prefix("func") {
                Some(r) if r.starts_with([' ', '\t']) => {
                    (if in_class { "method" } else { "function" }, r.trim_start())
                }
                _ => continue,
            },
            "func" => (if in_class { "method" } else { "function" }, after),
            "class_name" => ("class", after),
            "class" => ("class", after),
            "signal" if top || in_class => ("signal", after),
            "enum" if top || in_class => ("enum", after),
            "const" if top || in_class => ("const", after),
            "var" if top || in_class => ("field", after),
            _ => continue,
        };
        // A `func` nested deeper than the script or a class body is a lambda
        // or a local; only top level and inner-class members are definitions.
        if matches!(kind, "function" | "method") && !(top || in_class) {
            continue;
        }
        let Some(name) = word(after) else {
            continue;
        };
        if kw == "class" {
            class_indent = Some(indent);
            member_indent = None;
        }
        out.push(LineSym {
            name: name.to_string(),
            kind,
            line: row + 1,
            end_line: row + 1,
            code: clip(raw),
        });
    }
    // A function or class body is every following line indented deeper.
    for sym in &mut out {
        if !matches!(sym.kind, "function" | "method" | "class")
            || sym.code.starts_with("class_name")
        {
            continue;
        }
        let own = indent_of(lines[sym.line - 1]);
        let mut end = sym.line;
        for (row, raw) in lines.iter().enumerate().skip(sym.line) {
            if raw.trim().is_empty() {
                continue;
            }
            if indent_of(raw) <= own {
                break;
            }
            end = row + 1;
        }
        sym.end_line = end;
    }
    out
}

// ── Shared comment-stripping and span helpers ────────────────────────────────

#[derive(Clone, Copy, Default)]
struct StripOpts {
    slash_slash: bool,
    hash: bool,
    dash_dash: bool,
    html_comment: bool,
    block_c: bool,
    nested_block_c: bool,
    triple_quotes: bool,
    single_quotes: bool,
    backtick_strings: bool,
    raw_rust_strings: bool,
    heredoc: bool,
    cmake_bracket: bool,
}

/// Strip comments (and block descriptions/heredocs where enabled) from every
/// line while preserving 1-to-1 line indexing with `lines`. Quoted strings
/// remain intact so string-labelled definitions (HCL, Starlark) can be parsed.
fn strip_comments(lines: &[&str], opts: StripOpts) -> Vec<String> {
    let mut cleaned = Vec::with_capacity(lines.len());
    let mut block_depth: usize = 0;
    let mut in_html_comment = false;
    let mut raw_rust_hashes: Option<usize> = None;
    let mut triple: Option<&'static str> = None;
    let mut heredoc_end: Option<String> = None;
    let mut cmake_eq: Option<usize> = None;

    for &line in lines {
        if let Some(ref marker) = heredoc_end {
            if line.trim() == marker.as_str() {
                heredoc_end = None;
            }
            cleaned.push(String::new());
            continue;
        }
        let mut out = String::with_capacity(line.len());
        let mut in_quote: Option<char> = None;
        let mut i = 0usize;
        while i < line.len() {
            let rest = &line[i..];
            if let Some(hashes) = raw_rust_hashes {
                let Some(c) = rest.chars().next() else {
                    break;
                };
                out.push(c);
                i += c.len_utf8();
                if c == '"' {
                    let tail = &line[i..];
                    let count = tail.bytes().take_while(|&b| b == b'#').count();
                    if count >= hashes {
                        for _ in 0..hashes {
                            out.push('#');
                        }
                        i += hashes;
                        raw_rust_hashes = None;
                    }
                }
                continue;
            }
            if in_html_comment {
                if rest.starts_with("-->") {
                    in_html_comment = false;
                    out.push(' ');
                    i += 3;
                    continue;
                }
                let Some(c) = rest.chars().next() else {
                    break;
                };
                i += c.len_utf8();
                continue;
            }
            if let Some(eqs) = cmake_eq {
                if let Some(close_rest) = rest.strip_prefix(']') {
                    let count = close_rest.bytes().take_while(|&b| b == b'=').count();
                    if count == eqs && close_rest[count..].starts_with(']') {
                        cmake_eq = None;
                        out.push(' ');
                        i += 2 + count;
                        continue;
                    }
                }
                let c = rest.chars().next().unwrap();
                i += c.len_utf8();
                continue;
            }
            if block_depth > 0 {
                if opts.nested_block_c && rest.starts_with("/*") {
                    block_depth += 1;
                    i += 2;
                    continue;
                }
                if rest.starts_with("*/") {
                    block_depth -= 1;
                    out.push(' ');
                    i += 2;
                    continue;
                }
                let c = rest.chars().next().unwrap();
                i += c.len_utf8();
                continue;
            }
            if let Some(delim) = triple {
                if rest.starts_with(delim) {
                    triple = None;
                    out.push(' ');
                    i += 3;
                    continue;
                }
                if rest.starts_with('\\') {
                    let mut it = rest.chars();
                    it.next();
                    let skip = 1 + it.next().map_or(0, char::len_utf8);
                    i += skip;
                    continue;
                }
                let c = rest.chars().next().unwrap();
                i += c.len_utf8();
                continue;
            }
            if let Some(q) = in_quote {
                let c = rest.chars().next().unwrap();
                out.push(c);
                i += c.len_utf8();
                if c == '\\' {
                    if let Some(next) = line[i..].chars().next() {
                        out.push(next);
                        i += next.len_utf8();
                    }
                    continue;
                }
                if c == q {
                    in_quote = None;
                }
                continue;
            }
            if opts.triple_quotes {
                if rest.starts_with("\"\"\"") {
                    triple = Some("\"\"\"");
                    out.push(' ');
                    i += 3;
                    continue;
                }
                if opts.single_quotes && rest.starts_with("'''") {
                    triple = Some("'''");
                    out.push(' ');
                    i += 3;
                    continue;
                }
            }
            if opts.html_comment && rest.starts_with("<!--") {
                in_html_comment = true;
                out.push(' ');
                i += 4;
                continue;
            }
            if opts.block_c && rest.starts_with("/*") {
                block_depth = 1;
                out.push(' ');
                i += 2;
                continue;
            }
            if opts.slash_slash && rest.starts_with("//") {
                break;
            }
            if opts.dash_dash && rest.starts_with("--") {
                break;
            }
            if opts.cmake_bracket && rest.starts_with("#[") {
                let after = &rest[2..];
                let eqs = after.bytes().take_while(|&b| b == b'=').count();
                if after[eqs..].starts_with('[') {
                    cmake_eq = Some(eqs);
                    out.push(' ');
                    i += 3 + eqs;
                    continue;
                }
            }
            if opts.hash && rest.starts_with('#') {
                break;
            }
            if opts.raw_rust_strings {
                let raw_prefix = if rest.starts_with("br") || rest.starts_with("cr") {
                    Some(2usize)
                } else if rest.starts_with('r') {
                    Some(1usize)
                } else {
                    None
                };
                if let Some(plen) = raw_prefix {
                    let prev_ident = i > 0 && {
                        let pb = line.as_bytes()[i - 1];
                        pb.is_ascii_alphanumeric() || pb == b'_'
                    };
                    if !prev_ident {
                        let after_r = &rest[plen..];
                        let hashes = after_r.bytes().take_while(|&b| b == b'#').count();
                        if after_r[hashes..].starts_with('"') {
                            out.push_str(&rest[..plen + hashes + 1]);
                            i += plen + hashes + 1;
                            raw_rust_hashes = Some(hashes);
                            continue;
                        }
                    }
                }
            }
            if opts.heredoc && rest.starts_with("<<") {
                let after = rest[2..].strip_prefix('-').unwrap_or(&rest[2..]);
                if let Some(tag) = word(after) {
                    if after[tag.len()..].trim().is_empty() {
                        heredoc_end = Some(tag.to_string());
                        out.push_str(rest);
                        break;
                    }
                }
            }
            let c = rest.chars().next().unwrap();
            if c == '"' || (opts.single_quotes && c == '\'') || (opts.backtick_strings && c == '`')
            {
                in_quote = Some(c);
            }
            out.push(c);
            i += c.len_utf8();
        }
        cleaned.push(out);
    }
    cleaned
}

/// Whether `path` (or its detected `language`) is Markdown or plain-text docs.
pub fn is_doc_or_markdown_path(path: &str, language: Option<&str>) -> bool {
    if matches!(
        language.map(|l| l.to_ascii_lowercase()).as_deref(),
        Some("markdown" | "mdx" | "rst" | "text" | "plaintext" | "asciidoc")
    ) {
        return true;
    }
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some(
            "md" | "markdown"
                | "mdx"
                | "mdown"
                | "mkd"
                | "mkdn"
                | "mdwn"
                | "rst"
                | "txt"
                | "adoc"
                | "asciidoc"
                | "org"
                | "tex"
        )
    )
}

fn strip_opts_for_path(path: &str, language: Option<&str>, body: &str) -> StripOpts {
    let lang = language.map(str::to_ascii_lowercase).or_else(|| {
        super::code::language_for_path(std::path::Path::new(path), body).map(str::to_string)
    });
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match lang.as_deref().or(ext.as_deref()) {
        Some("rust" | "rs") => StripOpts {
            slash_slash: true,
            block_c: true,
            nested_block_c: true,
            raw_rust_strings: true,
            ..Default::default()
        },
        Some(
            "javascript" | "js" | "mjs" | "cjs" | "jsx" | "typescript" | "ts" | "mts" | "cts"
            | "tsx" | "go",
        ) => StripOpts {
            slash_slash: true,
            block_c: true,
            single_quotes: true,
            backtick_strings: true,
            ..Default::default()
        },
        Some(
            "c" | "cpp" | "cc" | "cxx" | "h" | "hpp" | "hh" | "hxx" | "java" | "csharp" | "cs"
            | "dart" | "solidity" | "sol",
        ) => StripOpts {
            slash_slash: true,
            block_c: true,
            single_quotes: true,
            ..Default::default()
        },
        Some("swift" | "kotlin" | "kt" | "kts" | "scala" | "zig") => StripOpts {
            slash_slash: true,
            block_c: true,
            nested_block_c: true,
            ..Default::default()
        },
        Some("php") => StripOpts {
            slash_slash: true,
            hash: true,
            block_c: true,
            single_quotes: true,
            ..Default::default()
        },
        Some("python" | "py" | "pyi" | "elixir" | "ex" | "exs") => StripOpts {
            hash: true,
            triple_quotes: true,
            single_quotes: true,
            ..Default::default()
        },
        Some(
            "bash" | "shell" | "sh" | "zsh" | "ruby" | "rb" | "perl" | "pl" | "r" | "yaml" | "yml"
            | "toml" | "dockerfile" | "makefile" | "mk" | "just" | "starlark" | "bzl" | "nim"
            | "nix" | "julia" | "jl" | "graphql" | "gql",
        ) => StripOpts {
            hash: true,
            single_quotes: true,
            ..Default::default()
        },
        Some("cmake") => StripOpts {
            hash: true,
            cmake_bracket: true,
            ..Default::default()
        },
        Some(
            "hcl" | "tf" | "tfvars" | "prisma" | "proto" | "protobuf" | "cue" | "rego" | "wgsl"
            | "glsl" | "css" | "scss" | "sass" | "less",
        ) => StripOpts {
            slash_slash: true,
            hash: matches!(
                lang.as_deref().or(ext.as_deref()),
                Some("hcl" | "tf" | "tfvars" | "rego")
            ),
            block_c: true,
            single_quotes: true,
            ..Default::default()
        },
        Some("sql" | "pgsql" | "psql" | "plsql" | "tsql" | "ddl" | "lua" | "haskell" | "hs") => {
            StripOpts {
                dash_dash: true,
                block_c: matches!(
                    lang.as_deref().or(ext.as_deref()),
                    Some("sql" | "pgsql" | "psql" | "plsql" | "tsql" | "ddl")
                ),
                single_quotes: true,
                ..Default::default()
            }
        }
        Some("html" | "htm" | "xml" | "svg" | "vue" | "svelte" | "astro") => StripOpts {
            html_comment: true,
            slash_slash: matches!(
                lang.as_deref().or(ext.as_deref()),
                Some("vue" | "svelte" | "astro")
            ),
            block_c: matches!(
                lang.as_deref().or(ext.as_deref()),
                Some("vue" | "svelte" | "astro")
            ),
            single_quotes: true,
            ..Default::default()
        },
        _ => StripOpts {
            slash_slash: true,
            block_c: true,
            hash: true,
            ..Default::default()
        },
    }
}

/// Strip comments and doc comments from `body` according to `path`/`language`,
/// preserving 1-to-1 line count with `body.lines()`.
pub fn strip_comments_for_path(path: &str, language: Option<&str>, body: &str) -> Vec<String> {
    let lines: Vec<&str> = body.lines().collect();
    let opts = strip_opts_for_path(path, language, body);
    strip_comments(&lines, opts)
}

fn brace_delta(line: &str, single_quotes: bool) -> i32 {
    let mut delta = 0i32;
    let mut in_quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if let Some(q) = in_quote {
            if c == '\\' {
                chars.next();
            } else if c == q {
                in_quote = None;
            }
            continue;
        }
        if c == '"' || (single_quotes && c == '\'') {
            in_quote = Some(c);
        } else if c == '{' {
            delta += 1;
        } else if c == '}' {
            delta -= 1;
        }
    }
    delta
}

/// 1-based closing line of a `{ ... }` block starting at `start_row` (0-based).
/// Returns `start_row + 1` if a `;` closes a one-line declaration before `{` or
/// if no `{` opens within three lines.
fn brace_end_line(cleaned: &[String], start_row: usize, single_quotes: bool) -> usize {
    let mut depth = 0i32;
    let mut saw_open = false;
    for (row, line) in cleaned.iter().enumerate().skip(start_row) {
        let mut in_quote: Option<char> = None;
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            if let Some(q) = in_quote {
                if c == '\\' {
                    chars.next();
                } else if c == q {
                    in_quote = None;
                }
                continue;
            }
            if c == '"' || (single_quotes && c == '\'') {
                in_quote = Some(c);
            } else if c == '{' {
                depth += 1;
                saw_open = true;
            } else if c == '}' {
                depth -= 1;
                if saw_open && depth <= 0 {
                    return row + 1;
                }
            } else if c == ';' && !saw_open {
                return start_row + 1;
            }
        }
        if !saw_open && row >= start_row + 3 {
            return start_row + 1;
        }
    }
    start_row + 1
}

/// Leading dotted identifier (`foo.bar.v1`).
fn dotted_ident(s: &str) -> Option<&str> {
    let first = s.chars().next()?;
    if !ident_start(first) {
        return None;
    }
    let end = s
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(*c, '_' | '.')))
        .map_or(s.len(), |(i, _)| i);
    let name = s[..end].trim_end_matches('.');
    (!name.is_empty() && name.len() <= MAX_NAME).then_some(name)
}

/// Leading CSS / hyphenated identifier (`[A-Za-z0-9_-]+`).
fn css_ident(s: &str) -> Option<&str> {
    let end = s
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(*c, '_' | '-')))
        .map_or(s.len(), |(i, _)| i);
    let name = &s[..end];
    (!name.is_empty() && name.len() <= MAX_NAME).then_some(name)
}

fn split_kw(s: &str) -> (&str, &str) {
    match s.split_once(|c: char| c.is_whitespace()) {
        Some((kw, rest)) => (kw, rest.trim_start()),
        None => (s, ""),
    }
}

/// Strip leading `@attr` or `@attr(...)` annotations from a single line
/// (shared by WGSL and similar attribute-prefixed declarations).
fn strip_leading_at_attrs(mut rest: &str) -> &str {
    while let Some(stripped) = rest.strip_prefix('@') {
        let end = stripped
            .find(|c: char| c.is_whitespace() || c == '(')
            .unwrap_or(stripped.len());
        let mut cut = end;
        if stripped[end..].starts_with('(') {
            let mut depth = 0i32;
            let mut closed = None;
            for (idx, c) in stripped[end..].char_indices() {
                if c == '(' {
                    depth += 1;
                } else if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        closed = Some(end + idx + 1);
                        break;
                    }
                }
            }
            cut = closed.unwrap_or(stripped.len());
        }
        rest = stripped[cut..].trim_start();
    }
    rest
}

// ── Protobuf (.proto) ────────────────────────────────────────────────────────

/// Protobuf (`.proto`): `package`, `message`, `service`, `rpc`, `enum`, `oneof`.
pub(crate) fn proto_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            slash_slash: true,
            block_c: true,
            single_quotes: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (kw, after) = split_kw(trimmed);
        let line_no = row + 1;
        match kw {
            "package" => {
                if let Some(name) = dotted_ident(after) {
                    out.push(LineSym {
                        name: name.to_string(),
                        kind: "package",
                        line: line_no,
                        end_line: line_no,
                        code: clip(lines[row]),
                    });
                }
            }
            "message" | "service" | "enum" | "oneof" => {
                if let Some(name) = word(after) {
                    let tail = after[name.len()..].trim_start();
                    if tail.is_empty() || tail.starts_with('{') {
                        let kind = match kw {
                            "message" => "message",
                            "service" => "service",
                            "enum" => "enum",
                            _ => "oneof",
                        };
                        out.push(LineSym {
                            name: name.to_string(),
                            kind,
                            line: line_no,
                            end_line: brace_end_line(&cleaned, row, true),
                            code: clip(lines[row]),
                        });
                    }
                }
            }
            "rpc" => {
                if let Some(name) = word(after) {
                    let tail = after[name.len()..].trim_start();
                    if tail.starts_with('(') {
                        out.push(LineSym {
                            name: name.to_string(),
                            kind: "rpc",
                            line: line_no,
                            end_line: brace_end_line(&cleaned, row, true),
                            code: clip(lines[row]),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

// ── GraphQL (.graphql, .gql) ─────────────────────────────────────────────────

/// GraphQL (`.graphql`, `.gql`): `type`, `interface`, `input`, `enum`, `union`,
/// `scalar`, `query`, `mutation`, `subscription`, `fragment`, `directive`.
pub(crate) fn graphql_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            hash: true,
            triple_quotes: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        let at_top = brace_depth == 0;
        brace_depth = (brace_depth + brace_delta(clean, false)).max(0);
        if !at_top || trimmed.is_empty() {
            continue;
        }
        let rest = trimmed
            .strip_prefix("extend")
            .filter(|r| r.starts_with([' ', '\t']))
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let (kw, after) = split_kw(rest);
        let (kind, name_src, has_block): (&'static str, &str, bool) = match kw {
            "type" => ("type", after, true),
            "interface" => ("interface", after, true),
            "input" => ("input", after, true),
            "enum" => ("enum", after, true),
            "union" => ("union", after, false),
            "scalar" => ("scalar", after, false),
            "query" => ("query", after, true),
            "mutation" => ("mutation", after, true),
            "subscription" => ("subscription", after, true),
            "fragment" => ("fragment", after, true),
            "directive" => ("directive", after.strip_prefix('@').unwrap_or(after), false),
            _ => continue,
        };
        let Some(name) = word(name_src) else {
            continue;
        };
        let line_no = row + 1;
        let end_line = if has_block {
            brace_end_line(&cleaned, row, false)
        } else {
            line_no
        };
        out.push(LineSym {
            name: name.to_string(),
            kind,
            line: line_no,
            end_line,
            code: clip(lines[row]),
        });
    }
    out
}

// ── Prisma (.prisma) ─────────────────────────────────────────────────────────

/// Prisma schema (`.prisma`): `model`, `enum`, `type`, `view`, `datasource`,
/// `generator`.
pub(crate) fn prisma_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            slash_slash: true,
            block_c: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        let at_top = brace_depth == 0;
        brace_depth = (brace_depth + brace_delta(clean, false)).max(0);
        if !at_top || trimmed.is_empty() {
            continue;
        }
        let (kw, after) = split_kw(trimmed);
        let kind = match kw {
            "model" => "model",
            "enum" => "enum",
            "type" => "type",
            "view" => "view",
            "datasource" => "datasource",
            "generator" => "generator",
            _ => continue,
        };
        let Some(name) = word(after) else {
            continue;
        };
        let tail = after[name.len()..].trim_start();
        if !tail.is_empty() && !tail.starts_with('{') {
            continue;
        }
        out.push(LineSym {
            name: name.to_string(),
            kind,
            line: row + 1,
            end_line: brace_end_line(&cleaned, row, false),
            code: clip(lines[row]),
        });
    }
    out
}

// ── Terraform / HCL (.tf, .tfvars, .hcl) ─────────────────────────────────────

fn hcl_labels(mut s: &str) -> Vec<&str> {
    let mut labels = Vec::new();
    loop {
        s = s.trim_start();
        if s.is_empty() || s.starts_with('{') {
            break;
        }
        if let Some(rest) = s.strip_prefix('"') {
            let Some(end) = rest.find('"') else {
                break;
            };
            labels.push(&rest[..end]);
            s = &rest[end + 1..];
        } else {
            let end = s
                .char_indices()
                .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(*c, '_' | '-')))
                .map_or(s.len(), |(i, _)| i);
            if end == 0 {
                break;
            }
            labels.push(&s[..end]);
            s = &s[end..];
        }
    }
    labels
}

/// Terraform / HCL (`.tf`, `.tfvars`, `.hcl`): `resource`, `data`, `module`,
/// `variable`, `output`, `locals`, `provider` (plus top-level `.tfvars`
/// variable assignments).
pub(crate) fn hcl_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            slash_slash: true,
            hash: true,
            block_c: true,
            heredoc: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        let at_top = brace_depth == 0;
        brace_depth = (brace_depth + brace_delta(clean, false)).max(0);
        if !at_top || trimmed.is_empty() {
            continue;
        }
        let line_no = row + 1;
        let (kw, after) = split_kw(trimmed);
        match kw {
            "resource" | "data" => {
                let labels = hcl_labels(after);
                if labels.len() >= 2 && !labels[0].is_empty() && !labels[1].is_empty() {
                    let name = format!("{}.{}", labels[0], labels[1]);
                    if name.len() <= MAX_NAME {
                        out.push(LineSym {
                            name,
                            kind: if kw == "resource" { "resource" } else { "data" },
                            line: line_no,
                            end_line: brace_end_line(&cleaned, row, false),
                            code: clip(lines[row]),
                        });
                    }
                }
            }
            "module" | "variable" | "output" | "provider" => {
                let labels = hcl_labels(after);
                if let Some(&label) = labels.first() {
                    if !label.is_empty() && label.len() <= MAX_NAME {
                        let kind = match kw {
                            "module" => "module",
                            "variable" => "variable",
                            "output" => "output",
                            _ => "provider",
                        };
                        out.push(LineSym {
                            name: label.to_string(),
                            kind,
                            line: line_no,
                            end_line: brace_end_line(&cleaned, row, false),
                            code: clip(lines[row]),
                        });
                    }
                }
            }
            "locals" if after.is_empty() || after.starts_with('{') => {
                out.push(LineSym {
                    name: "locals".to_string(),
                    kind: "locals",
                    line: line_no,
                    end_line: brace_end_line(&cleaned, row, false),
                    code: clip(lines[row]),
                });
            }
            _ if kw.starts_with("locals{") => {
                out.push(LineSym {
                    name: "locals".to_string(),
                    kind: "locals",
                    line: line_no,
                    end_line: brace_end_line(&cleaned, row, false),
                    code: clip(lines[row]),
                });
            }
            _ => {
                // Top-level `.tfvars` assignment (`region = "us-east-1"`).
                if let Some(name) = word(trimmed) {
                    let tail = trimmed[name.len()..].trim_start();
                    if tail.starts_with('=') && !tail.starts_with("==") {
                        out.push(LineSym {
                            name: name.to_string(),
                            kind: "variable",
                            line: line_no,
                            end_line: line_no,
                            code: clip(lines[row]),
                        });
                    }
                }
            }
        }
    }
    out
}

// ── Dockerfile / Containerfile ───────────────────────────────────────────────

fn split_docker_env_keys(rest: &str) -> Vec<&str> {
    // Modern form: `ENV KEY=VALUE KEY2="a b"`
    // Legacy form: `ENV KEY VALUE`
    let first_tok = rest.split_whitespace().next().unwrap_or("");
    if !first_tok.contains('=') {
        return word(first_tok).into_iter().collect();
    }
    let mut keys = Vec::new();
    let mut i = 0usize;
    let bytes = rest.as_bytes();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'\\' {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            let key = &rest[start..i];
            if let Some(valid) = word(key) {
                if valid.len() == key.len() {
                    keys.push(valid);
                }
            }
            i += 1; // skip '='
                    // Skip value (respecting quotes and escapes).
            let mut in_q: Option<u8> = None;
            while i < bytes.len() {
                let b = bytes[i];
                if let Some(q) = in_q {
                    if b == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if b == q {
                        in_q = None;
                    }
                    i += 1;
                } else if b == b'"' || b == b'\'' {
                    in_q = Some(b);
                    i += 1;
                } else if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if b.is_ascii_whitespace() {
                    break;
                } else {
                    i += 1;
                }
            }
        } else {
            // Bare token without '='; skip to next whitespace.
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
    }
    keys
}

/// Dockerfile / Containerfile: `stage` (`FROM ... AS name`), `arg`, `env`,
/// `expose`.
pub(crate) fn dockerfile_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<LineSym> = Vec::new();
    let mut from_lines: Vec<usize> = Vec::new();
    let mut continued = false;
    for (row, &raw) in lines.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_cont = continued;
        continued = trimmed.ends_with('\\');
        if is_cont {
            continue;
        }
        let line_no = row + 1;
        let body = trimmed.trim_end_matches('\\').trim_end();
        let (kw, after) = split_kw(body);
        match kw.to_ascii_uppercase().as_str() {
            "FROM" => {
                from_lines.push(line_no);
                let tokens: Vec<&str> = after.split_whitespace().collect();
                for pair in tokens.windows(2) {
                    if pair[0].eq_ignore_ascii_case("AS") {
                        let stage = pair[1];
                        if !stage.is_empty()
                            && stage.len() <= MAX_NAME
                            && stage
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                        {
                            out.push(LineSym {
                                name: stage.to_string(),
                                kind: "stage",
                                line: line_no,
                                end_line: line_no,
                                code: clip(raw),
                            });
                        }
                        break;
                    }
                }
            }
            "ARG" => {
                if let Some(tok) = after.split_whitespace().next() {
                    let key = tok.split('=').next().unwrap_or("");
                    if let Some(name) = word(key) {
                        if name.len() == key.len() {
                            out.push(LineSym {
                                name: name.to_string(),
                                kind: "arg",
                                line: line_no,
                                end_line: line_no,
                                code: clip(raw),
                            });
                        }
                    }
                }
            }
            "ENV" => {
                for name in split_docker_env_keys(after) {
                    out.push(LineSym {
                        name: name.to_string(),
                        kind: "env",
                        line: line_no,
                        end_line: line_no,
                        code: clip(raw),
                    });
                }
            }
            "EXPOSE" => {
                for tok in after.split_whitespace() {
                    if !tok.is_empty()
                        && tok.len() <= MAX_NAME
                        && tok.chars().all(|c| {
                            c.is_ascii_alphanumeric()
                                || matches!(c, '/' | '-' | '_' | '$' | '{' | '}')
                        })
                    {
                        out.push(LineSym {
                            name: tok.to_string(),
                            kind: "expose",
                            line: line_no,
                            end_line: line_no,
                            code: clip(raw),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    let total = lines.len().max(1);
    for sym in &mut out {
        if sym.kind == "stage" {
            let next = from_lines.iter().find(|&&l| l > sym.line).copied();
            sym.end_line = next.map_or(total, |n| n - 1).max(sym.line);
        }
    }
    out
}

// ── Makefile & Justfile ──────────────────────────────────────────────────────

fn is_make_target_name(s: &str) -> bool {
    let Some(first) = s.chars().next() else {
        return false;
    };
    if first == '.' || first == '-' || s.len() > MAX_NAME {
        return false;
    }
    if s.contains('%') || s.contains('$') {
        return false;
    }
    (first.is_ascii_alphanumeric() || first == '_')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
}

/// Makefile & Justfile (`Makefile`, `GNUmakefile`, `*.mk`, `Justfile`,
/// `justfile`, `*.just`): `target` rules, skipping `.PHONY`/`.DEFAULT`,
/// variable assignments (`=` / `:=` / `?=` / `+=`), directives and indented
/// recipe lines.
pub(crate) fn makefile_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<LineSym> = Vec::new();
    let mut continued = false;
    for (row, &raw) in lines.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let is_cont = continued;
        continued = raw.trim_end().ends_with('\\');
        if is_cont {
            continue;
        }
        // Recipe lines are indented (tab in Make, spaces/tab in Just).
        if raw.starts_with(['\t', ' ']) {
            continue;
        }
        // Strip `#` comment outside quotes.
        let clean = strip_comments(
            &[raw],
            StripOpts {
                hash: true,
                single_quotes: true,
                ..Default::default()
            },
        );
        let line = clean[0].trim_end();
        if line.is_empty() {
            continue;
        }
        // Optional Justfile quiet-recipe prefix `@target:`.
        let head = line.strip_prefix('@').unwrap_or(line);
        let Some(colon) = head.find(':') else {
            continue;
        };
        let lhs = head[..colon].trim();
        let rhs = &head[colon + 1..];
        // Reject variable assignments (`:=`, `::=`) and `VAR = a:b`.
        if rhs.starts_with('=') || rhs.starts_with(":=") {
            continue;
        }
        if lhs.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = lhs.split_whitespace().collect();
        let Some(&first) = tokens.first() else {
            continue;
        };
        // Reject `export FOO := ...`, `ifeq ...`, `set ...`, `alias ...`, etc.
        if tokens.len() > 1
            && matches!(
                first,
                "export"
                    | "unexport"
                    | "override"
                    | "private"
                    | "define"
                    | "undefine"
                    | "include"
                    | "-include"
                    | "sinclude"
                    | "vpath"
                    | "ifeq"
                    | "ifneq"
                    | "ifdef"
                    | "ifndef"
                    | "else"
                    | "set"
                    | "alias"
                    | "import"
                    | "mod"
            )
        {
            continue;
        }
        // Reject Makefile variable assignment where `=` appears on the LHS,
        // unless it is a Justfile recipe parameter after the recipe name
        // (`build mode="release":`).
        if first.contains('=') {
            continue;
        }
        let is_just_params = tokens.len() > 1
            && tokens[1..]
                .iter()
                .any(|t| t.contains('=') || t.starts_with(['*', '+', '$', '\'', '"']));
        // Reject `FOO = a:b` (second token is `=`, `?=`, `+=`, `!=`).
        if tokens
            .get(1)
            .is_some_and(|t| matches!(*t, "=" | "?=" | "+=" | "!=" | ":=" | "::="))
        {
            continue;
        }
        let targets: &[&str] = if is_just_params {
            &tokens[..1]
        } else {
            &tokens
        };
        let line_no = row + 1;
        for &target in targets {
            if !is_make_target_name(target) {
                continue;
            }
            out.push(LineSym {
                name: target.to_string(),
                kind: "target",
                line: line_no,
                end_line: line_no,
                code: clip(raw),
            });
        }
    }
    // A target's body spans its indented recipe lines.
    for sym in &mut out {
        let mut end = sym.line;
        for (row, &raw) in lines.iter().enumerate().skip(sym.line) {
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                continue;
            }
            if raw.starts_with(['\t', ' ']) {
                end = row + 1;
            } else {
                break;
            }
        }
        sym.end_line = end;
    }
    out
}

// ── CMake (CMakeLists.txt, *.cmake) ──────────────────────────────────────────

fn cmake_first_arg(cleaned: &[String], row: usize, open_paren: usize) -> Option<String> {
    let check_rest = |s: &str| -> Option<String> {
        let t = s.trim_start();
        if t.is_empty() || t.starts_with(')') {
            return None;
        }
        let tok = if let Some(quoted) = t.strip_prefix('"') {
            quoted.split('"').next().unwrap_or("")
        } else {
            t.split(|c: char| c.is_whitespace() || c == ')' || c == '(')
                .next()
                .unwrap_or("")
        };
        if tok.is_empty()
            || tok.len() > MAX_NAME
            || tok.starts_with('$')
            || !tok
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return None;
        }
        Some(tok.to_string())
    };
    let rest_on_line = cleaned[row][open_paren + 1..].trim_start();
    if !rest_on_line.is_empty() {
        return check_rest(rest_on_line);
    }
    for next in cleaned.iter().skip(row + 1).take(3) {
        let t = next.trim_start();
        if t.is_empty() {
            continue;
        }
        return check_rest(t);
    }
    None
}

fn cmake_block_end(cleaned: &[String], start_row: usize, end_cmd: &str) -> usize {
    for (row, line) in cleaned.iter().enumerate().skip(start_row + 1) {
        let t = line.trim_start();
        if let Some(open) = t.find('(') {
            if t[..open].trim().eq_ignore_ascii_case(end_cmd) {
                return row + 1;
            }
        }
    }
    start_row + 1
}

/// CMake (`CMakeLists.txt`, `*.cmake`): `function`, `macro`, `target`
/// (`add_library`, `add_executable`, `project`).
pub(crate) fn cmake_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            hash: true,
            cmake_bracket: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let Some(open) = clean.find('(') else {
            continue;
        };
        let cmd = clean[..open].trim();
        if cmd.is_empty() || cmd.contains(char::is_whitespace) {
            continue;
        }
        let lower = cmd.to_ascii_lowercase();
        let (kind, end_cmd): (&'static str, Option<&'static str>) = match lower.as_str() {
            "function" => ("function", Some("endfunction")),
            "macro" => ("macro", Some("endmacro")),
            "add_library" | "add_executable" | "project" => ("target", None),
            _ => continue,
        };
        let Some(name) = cmake_first_arg(&cleaned, row, open) else {
            continue;
        };
        let line_no = row + 1;
        let end_line = match end_cmd {
            Some(ec) => cmake_block_end(&cleaned, row, ec),
            None => line_no,
        };
        out.push(LineSym {
            name,
            kind,
            line: line_no,
            end_line,
            code: clip(lines[row]),
        });
    }
    out
}

// ── Bazel / Starlark (BUILD, BUILD.bazel, WORKSPACE, WORKSPACE.bazel, *.bzl) ─

fn starlark_rule_names(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(q) = in_quote {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            in_quote = Some(bytes[i]);
            i += 1;
            continue;
        }
        let boundary_before = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'(' | b',');
        if boundary_before && line[i..].starts_with("name") {
            let after_name = &line[i + 4..];
            let trimmed_eq = after_name.trim_start();
            if let Some(after_eq) = trimmed_eq.strip_prefix('=') {
                if !after_eq.starts_with('=') {
                    let val = after_eq.trim_start();
                    let quote = val.as_bytes().first().copied();
                    if matches!(quote, Some(b'"' | b'\'')) {
                        let q = quote.unwrap() as char;
                        if let Some(end) = val[1..].find(q) {
                            let target = &val[1..1 + end];
                            if !target.is_empty() && target.len() <= MAX_NAME {
                                found.push(target.to_string());
                            }
                            let consumed = (line.len() - val.len()) + 1 + end + 1;
                            i = consumed;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    found
}

/// Bazel / Starlark (`BUILD`, `BUILD.bazel`, `WORKSPACE`, `WORKSPACE.bazel`,
/// `*.bzl`): `function` (`def foo(`) and rule `target` (`name = "..."`).
pub(crate) fn starlark_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            hash: true,
            triple_quotes: true,
            single_quotes: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_no = row + 1;
        if let Some(after) = trimmed
            .strip_prefix("def")
            .filter(|r| r.starts_with([' ', '\t']))
            .map(str::trim_start)
        {
            if let Some(name) = word(after) {
                if after[name.len()..].trim_start().starts_with('(') {
                    out.push(LineSym {
                        name: name.to_string(),
                        kind: "function",
                        line: line_no,
                        end_line: line_no,
                        code: clip(lines[row]),
                    });
                }
            }
            continue;
        }
        for target in starlark_rule_names(clean) {
            out.push(LineSym {
                name: target,
                kind: "target",
                line: line_no,
                end_line: line_no,
                code: clip(lines[row]),
            });
        }
    }
    // Starlark function bodies end where indentation returns to the `def` level.
    for sym in &mut out {
        if sym.kind != "function" {
            continue;
        }
        let own = indent_of(lines[sym.line - 1]);
        let mut end = sym.line;
        for (row, clean) in cleaned.iter().enumerate().skip(sym.line) {
            if clean.trim().is_empty() {
                continue;
            }
            if indent_of(lines[row]) <= own {
                break;
            }
            end = row + 1;
        }
        sym.end_line = end;
    }
    out
}

// ── CSS / SCSS / Sass / Less ─────────────────────────────────────────────────

/// CSS / SCSS / Sass / Less: custom properties (`--color-primary`), `@mixin`,
/// `@keyframes`, `@function`.
pub(crate) fn css_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            slash_slash: true,
            block_c: true,
            single_quotes: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_no = row + 1;
        if trimmed.starts_with('@') {
            let (kw, after) = split_kw(trimmed);
            let kind = match kw.to_ascii_lowercase().as_str() {
                "@mixin" => Some("mixin"),
                "@keyframes" | "@-webkit-keyframes" | "@-moz-keyframes" => Some("keyframes"),
                "@function" => Some("function"),
                _ => None,
            };
            if let Some(kind) = kind {
                if let Some(name) = css_ident(after) {
                    let end_line = if clean.contains('{') {
                        brace_end_line(&cleaned, row, true)
                    } else {
                        line_no
                    };
                    out.push(LineSym {
                        name: name.to_string(),
                        kind,
                        line: line_no,
                        end_line,
                        code: clip(lines[row]),
                    });
                    continue;
                }
            }
        }
        // Custom property declarations (`--color-primary: #3366ff;`), including
        // inline `:root { --a: 1; --b: 2; }`. Never matches `var(--a)`.
        for seg in clean.split(['{', ';', '}']) {
            let s = seg.trim_start();
            if s.starts_with("--") {
                if let Some(name) = css_ident(s) {
                    if name.len() > 2 && s[name.len()..].trim_start().starts_with(':') {
                        out.push(LineSym {
                            name: name.to_string(),
                            kind: "property",
                            line: line_no,
                            end_line: line_no,
                            code: clip(lines[row]),
                        });
                    }
                }
            }
        }
    }
    out
}

// ── Shaders: WGSL (.wgsl) & GLSL (.glsl, .vert, .frag, .comp) ────────────────

/// WGSL (`.wgsl`): `fn`, `struct`, `const`.
pub(crate) fn wgsl_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            slash_slash: true,
            block_c: true,
            nested_block_c: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        let at_top = brace_depth == 0;
        brace_depth = (brace_depth + brace_delta(clean, false)).max(0);
        if !at_top || trimmed.is_empty() {
            continue;
        }
        let rest = strip_leading_at_attrs(trimmed);
        let (kw, after) = split_kw(rest);
        let (kind, has_block) = match kw {
            "fn" => ("function", true),
            "struct" => ("struct", true),
            "const" => ("const", false),
            _ => continue,
        };
        let Some(name) = word(after) else {
            continue;
        };
        let line_no = row + 1;
        out.push(LineSym {
            name: name.to_string(),
            kind,
            line: line_no,
            end_line: if has_block {
                brace_end_line(&cleaned, row, false)
            } else {
                line_no
            },
            code: clip(lines[row]),
        });
    }
    out
}

/// Does a top-level GLSL signature starting at `(row, open_paren)` open a `{`
/// function body after its matching `)` (rather than ending in `;`)?
fn glsl_has_body(cleaned: &[String], start_row: usize, open_paren: usize) -> bool {
    let mut paren_depth = 0i32;
    let mut closed = false;
    for (offset, line) in cleaned.iter().enumerate().skip(start_row).take(8) {
        let slice = if offset == start_row {
            &line[open_paren..]
        } else {
            line.as_str()
        };
        for c in slice.chars() {
            if !closed {
                if c == '(' {
                    paren_depth += 1;
                } else if c == ')' {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        closed = true;
                    }
                }
            } else if !c.is_whitespace() {
                return c == '{';
            }
        }
    }
    false
}

/// GLSL (`.glsl`, `.vert`, `.frag`, `.comp`): `struct` and function definitions.
pub(crate) fn glsl_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            slash_slash: true,
            block_c: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        let at_top = brace_depth == 0;
        brace_depth = (brace_depth + brace_delta(clean, false)).max(0);
        if !at_top || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line_no = row + 1;
        let (kw, after) = split_kw(trimmed);
        if kw == "struct" {
            if let Some(name) = word(after) {
                let tail = after[name.len()..].trim_start();
                if tail.is_empty() || tail.starts_with('{') {
                    out.push(LineSym {
                        name: name.to_string(),
                        kind: "struct",
                        line: line_no,
                        end_line: brace_end_line(&cleaned, row, false),
                        code: clip(lines[row]),
                    });
                }
            }
            continue;
        }
        let Some(open_rel) = clean.find('(') else {
            continue;
        };
        let before = clean[..open_rel].trim();
        if before.is_empty() || before.contains('=') || before.contains(';') {
            continue;
        }
        let tokens: Vec<&str> = before.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        if matches!(
            tokens[0],
            "if" | "for"
                | "while"
                | "switch"
                | "return"
                | "else"
                | "case"
                | "layout"
                | "uniform"
                | "in"
                | "out"
                | "inout"
                | "attribute"
                | "varying"
                | "buffer"
                | "shared"
                | "precision"
                | "struct"
        ) {
            continue;
        }
        let candidate = *tokens.last().unwrap();
        let Some(name) = word(candidate) else {
            continue;
        };
        if name.len() != candidate.len()
            || matches!(name, "if" | "for" | "while" | "switch" | "return")
        {
            continue;
        }
        if glsl_has_body(&cleaned, row, open_rel) {
            out.push(LineSym {
                name: name.to_string(),
                kind: "function",
                line: line_no,
                end_line: brace_end_line(&cleaned, row, false),
                code: clip(lines[row]),
            });
        }
    }
    out
}

// ── Policy DSLs: Rego (.rego) & CUE (.cue) ───────────────────────────────────

/// Rego (`.rego`, Open Policy Agent): `package` and rule definitions (v0 & v1).
pub(crate) fn rego_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            hash: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        let at_top = brace_depth == 0;
        brace_depth = (brace_depth + brace_delta(clean, false)).max(0);
        if !at_top || trimmed.is_empty() || lines[row].starts_with([' ', '\t']) {
            continue;
        }
        let line_no = row + 1;
        let (kw, after) = split_kw(trimmed);
        if kw == "package" {
            if let Some(name) = dotted_ident(after) {
                out.push(LineSym {
                    name: name.to_string(),
                    kind: "package",
                    line: line_no,
                    end_line: line_no,
                    code: clip(lines[row]),
                });
            }
            continue;
        }
        if matches!(
            kw,
            "import" | "else" | "some" | "every" | "not" | "with" | "if" | "in" | "contains"
        ) {
            continue;
        }
        if kw == "default" {
            if let Some(name) = word(after) {
                let tail = after[name.len()..].trim_start();
                if tail.starts_with('=') || tail.starts_with(":=") {
                    out.push(LineSym {
                        name: name.to_string(),
                        kind: "rule",
                        line: line_no,
                        end_line: line_no,
                        code: clip(lines[row]),
                    });
                }
            }
            continue;
        }
        let Some(name) = word(trimmed) else {
            continue;
        };
        let tail = trimmed[name.len()..].trim_start();
        let is_rule = tail.starts_with(['(', '[', '{'])
            || tail.starts_with(":=")
            || (tail.starts_with('=') && !tail.starts_with("=="))
            || tail
                .strip_prefix("if")
                .is_some_and(|r| r.is_empty() || r.starts_with([' ', '\t', '{']))
            || tail
                .strip_prefix("contains")
                .is_some_and(|r| r.starts_with([' ', '\t']));
        if is_rule {
            let end_line = if clean.contains('{') {
                brace_end_line(&cleaned, row, false)
            } else {
                line_no
            };
            out.push(LineSym {
                name: name.to_string(),
                kind: "rule",
                line: line_no,
                end_line,
                code: clip(lines[row]),
            });
        }
    }
    out
}

/// CUE (`.cue`): `package` and `#Definition` / `_#HiddenDef` declarations.
pub(crate) fn cue_symbols(text: &str) -> Vec<LineSym> {
    let lines: Vec<&str> = text.lines().collect();
    let cleaned = strip_comments(
        &lines,
        StripOpts {
            slash_slash: true,
            single_quotes: true,
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for (row, clean) in cleaned.iter().enumerate() {
        if out.len() >= MAX_SYMS {
            break;
        }
        let trimmed = clean.trim();
        let at_top = brace_depth == 0;
        brace_depth = (brace_depth + brace_delta(clean, true)).max(0);
        if trimmed.is_empty() {
            continue;
        }
        let line_no = row + 1;
        if at_top {
            let (kw, after) = split_kw(trimmed);
            if kw == "package" {
                if let Some(name) = word(after) {
                    out.push(LineSym {
                        name: name.to_string(),
                        kind: "package",
                        line: line_no,
                        end_line: line_no,
                        code: clip(lines[row]),
                    });
                }
                continue;
            }
        }
        let def_prefix = if trimmed.starts_with("_#") {
            Some(2usize)
        } else if trimmed.starts_with('#') {
            Some(1usize)
        } else {
            None
        };
        if let Some(plen) = def_prefix {
            if let Some(ident) = word(&trimmed[plen..]) {
                let full_len = plen + ident.len();
                let name = &trimmed[..full_len];
                let tail = trimmed[full_len..].trim_start();
                let tail = tail.strip_prefix('?').map_or(tail, str::trim_start);
                if name.len() <= MAX_NAME && tail.starts_with(':') {
                    let end_line = if clean.contains('{') {
                        brace_end_line(&cleaned, row, true)
                    } else {
                        line_no
                    };
                    out.push(LineSym {
                        name: name.to_string(),
                        kind: "definition",
                        line: line_no,
                        end_line,
                        code: clip(lines[row]),
                    });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(syms: &[LineSym]) -> Vec<(&str, &str, usize)> {
        syms.iter()
            .map(|s| (s.name.as_str(), s.kind, s.line))
            .collect()
    }

    #[test]
    fn gnu_as_labels_and_directives() {
        let src = "\
\t.text
\t.globl\tfoo
\t.type\tfoo, @function
foo:
\tpushq\t%rbp
.L2:
\tret
bar:\t# helper
1:\tjmp 1b
\t.macro SAVE_REGS
\t.endm
\t.equ STACK_SIZE, 64
# comment: not a label
";
        let syms = asm_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("foo", "function", 4),
                ("bar", "label", 8),
                ("SAVE_REGS", "macro", 10),
                ("STACK_SIZE", "const", 12),
            ]
        );
        assert_eq!(syms[0].end_line, 7, "foo runs to the line before bar");
        assert_eq!(syms[0].code, "foo:");
    }

    #[test]
    fn nasm_and_masm_forms() {
        let src = "\
global start
section .text
start:
    mov eax, 1
%define BUF_LEN 256
%macro PROLOGUE 0
%endmacro
Delay PROC NEAR
    ret
Delay ENDP
PUBLIC Delay
COUNT EQU 10
LIMIT = 4
";
        let syms = asm_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("start", "function", 3),
                ("BUF_LEN", "const", 5),
                ("PROLOGUE", "macro", 6),
                ("Delay", "function", 8),
                ("COUNT", "const", 12),
                ("LIMIT", "const", 13),
            ]
        );
    }

    #[test]
    fn gdscript_members() {
        let src = "\
extends CharacterBody2D
class_name Player

signal died(reason)
enum State { IDLE, RUN }
const MAX_SPEED := 300.0
@export var speed := 10.0
@export_range(0, 10) var jumps: int = 2
var _hp = 3

func _ready() -> void:
\tvar local = 1
\tpass

static func make() -> Player:
\treturn Player.new()

func jump():
\tvelocity.y = -400
\tvar f = func(x): return x

class Inventory:
\tvar items = []
\tfunc add(item):
\t\tvar n = 1
\t\titems.append(item)
";
        let syms = gdscript_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("Player", "class", 2),
                ("died", "signal", 4),
                ("State", "enum", 5),
                ("MAX_SPEED", "const", 6),
                ("speed", "field", 7),
                ("jumps", "field", 8),
                ("_hp", "field", 9),
                ("_ready", "function", 11),
                ("make", "function", 15),
                ("jump", "function", 18),
                ("Inventory", "class", 22),
                ("items", "field", 23),
                ("add", "method", 24),
            ]
        );
        let jump = syms.iter().find(|s| s.name == "jump").unwrap();
        assert_eq!(jump.end_line, 20);
        let inv = syms.iter().find(|s| s.name == "Inventory").unwrap();
        assert_eq!(inv.end_line, 26);
    }

    #[test]
    fn proto_extracts_definitions_and_skips_comments() {
        let src = "\
syntax = \"proto3\";
// package fake.pkg;
/* message CommentedOut {
   rpc Ghost(A) returns (B);
} */
package acme.users.v1;

enum Role {
  ROLE_UNSPECIFIED = 0;
  ROLE_ADMIN = 1;
}

message User {
  string message = 1;
  oneof contact {
    string email = 2;
    string phone = 3;
  }
}

service UserService {
  rpc GetUser(GetUserRequest) returns (User);
  rpc StreamUsers(StreamReq) returns (stream User) {
    option deprecated = true;
  }
}
";
        let syms = proto_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("acme.users.v1", "package", 6),
                ("Role", "enum", 8),
                ("User", "message", 13),
                ("contact", "oneof", 15),
                ("UserService", "service", 21),
                ("GetUser", "rpc", 22),
                ("StreamUsers", "rpc", 23),
            ]
        );
        assert_eq!(syms[1].end_line, 11);
        assert_eq!(syms[2].end_line, 19);
        assert_eq!(syms[5].end_line, 22);
        assert_eq!(syms[6].end_line, 25);
    }

    #[test]
    fn graphql_extracts_sdl_and_operations() {
        let src = "\
# type Commented { id: ID! }
\"\"\"
type InsideBlockDesc { id: ID! }
\"\"\"
scalar DateTime

interface Node {
  id: ID!
  type: String!
}

type User implements Node {
  id: ID!
  name: String!
}

extend type Query {
  user(id: ID!): User
}

input CreateUserInput {
  name: String!
}

enum Status {
  ACTIVE
  DISABLED
}

union SearchResult = User | Post

directive @auth(requires: Status = ACTIVE) on FIELD_DEFINITION

query GetUser($id: ID!) {
  user(id: $id) { ...UserFields }
}

mutation CreateUser($in: CreateUserInput!) {
  createUser(input: $in) { id }
}

subscription OnUserCreated {
  userCreated { id }
}

fragment UserFields on User {
  id
  name
}
";
        let syms = graphql_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("DateTime", "scalar", 5),
                ("Node", "interface", 7),
                ("User", "type", 12),
                ("Query", "type", 17),
                ("CreateUserInput", "input", 21),
                ("Status", "enum", 25),
                ("SearchResult", "union", 30),
                ("auth", "directive", 32),
                ("GetUser", "query", 34),
                ("CreateUser", "mutation", 38),
                ("OnUserCreated", "subscription", 42),
                ("UserFields", "fragment", 46),
            ]
        );
        assert_eq!(syms[1].end_line, 10);
        assert_eq!(syms[2].end_line, 15);
    }

    #[test]
    fn prisma_extracts_blocks_and_skips_comments() {
        let src = "\
// model CommentedOut { id Int }
/*
view IgnoredView { id Int }
*/
datasource db {
  provider = \"postgresql\"
}

generator client {
  provider = \"prisma-client-js\"
}

model User {
  id   Int    @id
  type String
}

enum Role {
  USER
  ADMIN
}

type Address {
  street String
}

view ActiveUser {
  id Int @unique
}
";
        let syms = prisma_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("db", "datasource", 5),
                ("client", "generator", 9),
                ("User", "model", 13),
                ("Role", "enum", 18),
                ("Address", "type", 23),
                ("ActiveUser", "view", 27),
            ]
        );
        assert_eq!(syms[2].end_line, 16);
    }

    #[test]
    fn hcl_extracts_terraform_blocks_and_tfvars() {
        let src = "\
# resource \"fake\" \"ignored\" {}
// variable \"ignored\" {}
/* output \"ignored\" {} */
provider \"aws\" {
  region = var.region
}

variable \"region\" {
  default = \"us-east-1\"
}

locals {
  script = <<-EOF
resource \"not_real\" \"inside_heredoc\" {}
EOF
}

data \"aws_ami\" \"ubuntu\" {
  most_recent = true
}

resource \"aws_s3_bucket\" \"logs\" {
  bucket = \"acme-logs\"
}

module \"vpc\" {
  source = \"./modules/vpc\"
}

output \"bucket_arn\" {
  value = aws_s3_bucket.logs.arn
}
";
        let syms = hcl_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("aws", "provider", 4),
                ("region", "variable", 8),
                ("locals", "locals", 12),
                ("aws_ami.ubuntu", "data", 18),
                ("aws_s3_bucket.logs", "resource", 22),
                ("vpc", "module", 26),
                ("bucket_arn", "output", 30),
            ]
        );
        assert_eq!(syms[2].end_line, 16);
        assert_eq!(syms[4].end_line, 24);

        let tfvars = "# comment\nregion = \"eu-west-1\"\ninstance_count = 3\n";
        assert_eq!(
            names(&hcl_symbols(tfvars)),
            vec![("region", "variable", 2), ("instance_count", "variable", 3)]
        );
    }

    #[test]
    fn dockerfile_extracts_stages_args_envs_and_expose() {
        let src = "\
# FROM fake AS commented
ARG BASE_TAG=1.80
FROM --platform=$BUILDPLATFORM rust:${BASE_TAG} AS builder
ENV CARGO_TERM_COLOR=always RUST_LOG=\"info debug\"
RUN echo hello \\
    && ENV NOT_A_REAL_ENV=1

FROM debian:bookworm-slim AS runtime
ENV APP_HOME /app
EXPOSE 8080 8443/tcp
";
        let syms = dockerfile_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("BASE_TAG", "arg", 2),
                ("builder", "stage", 3),
                ("CARGO_TERM_COLOR", "env", 4),
                ("RUST_LOG", "env", 4),
                ("runtime", "stage", 8),
                ("APP_HOME", "env", 9),
                ("8080", "expose", 10),
                ("8443/tcp", "expose", 10),
            ]
        );
        assert_eq!(syms[1].end_line, 7);
        assert_eq!(syms[4].end_line, 10);
    }

    #[test]
    fn makefile_and_justfile_extract_targets_only() {
        let mk = "\
# comment: not_a_target
CC := gcc
CFLAGS = -O2 -I/foo:bar
.PHONY: build test
.DEFAULT: build

build: main.o
\t$(CC) $(CFLAGS) -o app main.o

test: build
\t./app --test

%.o: %.c
\t$(CC) -c $<
";
        let syms = makefile_symbols(mk);
        assert_eq!(
            names(&syms),
            vec![("build", "target", 7), ("test", "target", 10)]
        );
        assert_eq!(syms[0].end_line, 8);
        assert_eq!(syms[1].end_line, 11);

        let just = "\
set shell := [\"bash\", \"-cu\"]
version := \"1.0\"

@clean:
    rm -rf dist

deploy env=\"staging\": clean
    echo deploying {{env}}
";
        assert_eq!(
            names(&makefile_symbols(just)),
            vec![("clean", "target", 4), ("deploy", "target", 7)]
        );
    }

    #[test]
    fn cmake_extracts_functions_macros_and_targets() {
        let src = "\
# function(commented_out)
#[[
add_library(bracket_commented STATIC x.cpp)
]]
cmake_minimum_required(VERSION 3.24)
project(XerjDemo VERSION 1.0 LANGUAGES CXX)

function(configure_warnings target)
  target_compile_options(${target} PRIVATE -Wall)
endfunction()

macro(register_bench name)
  add_executable(${name} bench.cpp)
endmacro()

add_library(
  core_engine
  STATIC
  src/engine.cpp
)

add_executable(cli_app src/main.cpp)
";
        let syms = cmake_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("XerjDemo", "target", 6),
                ("configure_warnings", "function", 8),
                ("register_bench", "macro", 12),
                ("core_engine", "target", 16),
                ("cli_app", "target", 22),
            ]
        );
        assert_eq!(syms[1].end_line, 10);
        assert_eq!(syms[2].end_line, 14);
    }

    #[test]
    fn starlark_extracts_functions_and_rule_targets() {
        let src = "\
# def commented(ctx):
\"\"\"
def inside_docstring():
    pass
name = \"not_a_target\"
\"\"\"
load(\"@rules_cc//cc:defs.bzl\", \"cc_library\")

def my_macro(name = \"default\"):
    pass

cc_library(
    name = \"engine_lib\",
    srcs = [\"engine.cc\"],
)

rust_binary(name = 'cli_tool', srcs = ['main.rs'])
";
        let syms = starlark_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("my_macro", "function", 9),
                ("engine_lib", "target", 13),
                ("cli_tool", "target", 17),
            ]
        );
        assert_eq!(syms[0].end_line, 10);
    }

    #[test]
    fn css_extracts_custom_properties_mixins_keyframes_and_functions() {
        let src = "\
/* --commented-var: red;
   @mixin ignored-mixin {} */
// @function ignored-fn() {}
:root {
  --color-primary: #3366ff;
  --spacing-sm: 4px;
}

.btn {
  color: var(--color-primary);
}

@mixin flex-center($dir: row) {
  display: flex;
}

@keyframes fade-in {
  from { opacity: 0; }
  to { opacity: 1; }
}

@function rem($px) {
  @return $px / 16px * 1rem;
}
";
        let syms = css_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("--color-primary", "property", 5),
                ("--spacing-sm", "property", 6),
                ("flex-center", "mixin", 13),
                ("fade-in", "keyframes", 17),
                ("rem", "function", 22),
            ]
        );
        assert_eq!(syms[2].end_line, 15);
        assert_eq!(syms[3].end_line, 20);
        assert_eq!(syms[4].end_line, 24);
    }

    #[test]
    fn wgsl_extracts_fn_struct_const_with_nested_comments() {
        let src = "\
// fn commented() {}
/* outer /* nested */ fn still_commented() {} */
const PI: f32 = 3.14159;

struct Uniforms {
  mvp: mat4x4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
  const local_k: f32 = 1.0;
  return vec4<f32>(local_k);
}

@compute @workgroup_size(64, 1, 1) fn cs_step() {
}
";
        let syms = wgsl_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("PI", "const", 3),
                ("Uniforms", "struct", 5),
                ("vs_main", "function", 10),
                ("cs_step", "function", 15),
            ]
        );
        assert_eq!(syms[1].end_line, 7);
        assert_eq!(syms[2].end_line, 13);
    }

    #[test]
    fn glsl_extracts_structs_and_function_definitions() {
        let src = "\
#version 450
// void commented() {}
/* struct CommentedStruct {}; */
layout(location = 0) in vec3 inPos;
uniform mat4 uMvp;

struct Light {
  vec3 pos;
  vec3 color;
};

vec4 forwardDecl(vec3 p);

highp vec3 computeLight(vec3 normal, Light l) {
  return normal * l.color;
}

void main()
{
  gl_Position = uMvp * vec4(inPos, 1.0);
}
";
        let syms = glsl_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("Light", "struct", 7),
                ("computeLight", "function", 14),
                ("main", "function", 18),
            ]
        );
        assert_eq!(syms[0].end_line, 10);
        assert_eq!(syms[1].end_line, 16);
        assert_eq!(syms[2].end_line, 21);
    }

    #[test]
    fn rego_extracts_package_and_rules() {
        let src = "\
# allow if { true }
package authz.rbac

import rego.v1

default allow := false

allow if {
  is_admin(input.user)
}

is_admin(user) if {
  user.role == \"admin\"
}

deny contains msg if {
  not allow
  msg := \"denied\"
}
";
        let syms = rego_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("authz.rbac", "package", 2),
                ("allow", "rule", 6),
                ("allow", "rule", 8),
                ("is_admin", "rule", 12),
                ("deny", "rule", 16),
            ]
        );
        assert_eq!(syms[2].end_line, 10);
        assert_eq!(syms[4].end_line, 19);
    }

    #[test]
    fn cue_extracts_package_and_definitions() {
        let src = "\
// #Commented: {}
package config

#Port: int & >0 & <65536

#Server: {
  host: string | *\"localhost\"
  port: #Port
  _#Internal: {
    debug: bool
  }
}
";
        let syms = cue_symbols(src);
        assert_eq!(
            names(&syms),
            vec![
                ("config", "package", 2),
                ("#Port", "definition", 4),
                ("#Server", "definition", 6),
                ("_#Internal", "definition", 9),
            ]
        );
        assert_eq!(syms[1].end_line, 4);
        assert_eq!(syms[2].end_line, 12);
        assert_eq!(syms[3].end_line, 11);
    }

    #[test]
    fn strip_comments_for_path_drops_comments_and_keeps_code_and_raw_strings() {
        let rust = "\
/// doc max_batch
fn f() {
    let s = r#\"https://example.com\"#; max_batch();
    let x = 1; // trailing max_batch
    /* block
       max_batch */
}
";
        let cleaned = strip_comments_for_path("src/lib.rs", None, rust);
        assert_eq!(cleaned.len(), 7);
        assert!(!cleaned[0].contains("max_batch"));
        assert!(cleaned[2].contains("max_batch()"));
        assert!(!cleaned[3].contains("max_batch"));
        assert!(!cleaned[5].contains("max_batch"));

        let py = "def g():\n    \"\"\"doc max_batch\"\"\"\n    # comment max_batch\n    return max_batch()\n";
        let py_clean = strip_comments_for_path("app.py", None, py);
        assert!(!py_clean[1].contains("max_batch"));
        assert!(!py_clean[2].contains("max_batch"));
        assert!(py_clean[3].contains("max_batch()"));

        let sql = "-- max_batch comment\nSELECT max_batch FROM t;\n";
        let sql_clean = strip_comments_for_path("q.sql", None, sql);
        assert!(!sql_clean[0].contains("max_batch"));
        assert!(sql_clean[1].contains("max_batch"));

        assert!(is_doc_or_markdown_path("docs/guide.md", None));
        assert!(!is_doc_or_markdown_path("src/lib.rs", Some("rust")));

        // Quoted strings and JS/TS template interpolations stay intact while comments drop.
        let lit = "let s = \"max_batch\";\n";
        let lit_clean = strip_comments_for_path("src/lib.rs", None, lit);
        assert!(lit_clean[0].contains("max_batch"));

        let ts = "const msg = `val=${max_batch}`; // max_batch\n// max_batch comment\n";
        let ts_clean = strip_comments_for_path("src/app.ts", None, ts);
        assert!(ts_clean[0].contains("${max_batch}"));
        assert!(!ts_clean[0].contains("//"));
        assert!(!ts_clean[1].contains("max_batch"));
    }
}
