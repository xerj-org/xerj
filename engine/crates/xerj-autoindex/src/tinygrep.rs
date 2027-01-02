//! `xerj rg` / `xerj grep`: the grep an agent already types, with output
//! sized for a context window.
//!
//! Why this exists (benchmarks/rc106-agent-vs-grep-2026-12): coding agents
//! reach for `rg`/`grep` because those tools are already loaded, and their
//! raw output is the larger part of what a search costs in tokens. This
//! command keeps the agent's habit and the exact match semantics, and
//! changes only the rendering:
//!
//! * **Truth from disk.** Every printed line is read from the file on disk
//!   at the moment of the call and matched with the same regex engine
//!   ripgrep uses (`regex` crate, Unicode on). The walk uses ripgrep's own
//!   `ignore` crate with its default file types, `-g` override and
//!   `.gitignore`/`.ignore`/`.rgignore` handling, so the set of matching
//!   `path:line` pairs equals what `rg -n` prints (checked by
//!   `scripts/token-cli/rg_parity.py`). The index is never the source of a
//!   line: an index can lag the folder, and a token index cannot answer a
//!   substring regex.
//! * **Index for order only.** When a node that indexed this folder answers
//!   within a few hundred milliseconds, its BM25 order of the pattern's words
//!   is one input to the file ranking. A down node changes nothing but order.
//! * **Compact rendering.** Files ranked (a file with a definition-shaped
//!   matching line first; source before docs before tests before data), the
//!   path printed once, line numbers, indentation dropped, long lines cut
//!   around the match. Every match is printed when the output fits the
//!   budget (default 8000 chars). Only a longer result gets a per-file cap
//!   with "+N more" and one closing line that says how many matches were not
//!   shown and the exact flags that show them.
//! * **Fail open.** A flag this module does not implement, a pattern the
//!   `regex` crate cannot compile (PCRE look-around, back-references), or
//!   grep reading stdin runs the real `rg`/`grep` with the original
//!   arguments and passes its output through untouched.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use regex::bytes::{Regex, RegexBuilder};

/// Default output budget in characters (≈ 2,000 tokens at 4 chars/token).
///
/// Every match is printed when they all fit. The budget was 1,500 through
/// rc.107, which printed 17 of 45 matches on a "how many" question; agents
/// saw the cut and spent three to six more calls on the rest, and one more
/// call sends the whole conversation again (15,000+ tokens), many times what
/// the cut had saved.
pub const DEFAULT_BUDGET: usize = 8000;
/// The budget the default per-file caps below are sized for.
const PER_FILE_BUDGET: usize = 1500;
/// Longest rendered line, in characters, before it is cut around the match.
const MAX_LINE_CHARS: usize = 240;
/// Files named in the closing "more files:" list.
const MORE_FILES_LISTED: usize = 6;
/// Characters kept free for the closing line when the output is capped.
const FOOTER_RESERVE: usize = 320;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flavor {
    Rg,
    Grep,
}

impl Flavor {
    fn name(self) -> &'static str {
        match self {
            Flavor::Rg => "rg",
            Flavor::Grep => "grep",
        }
    }
}

/// One parsed invocation. Field names follow ripgrep's flags.
#[derive(Debug, Clone, Default)]
pub struct Spec {
    pub patterns: Vec<String>,
    pub paths: Vec<String>,
    pub ignore_case: bool,
    pub smart_case: bool,
    pub word: bool,
    pub line_regexp: bool,
    pub fixed: bool,
    pub invert: bool,
    /// grep -E (ERE). grep without -E/-F is BRE.
    pub ere: bool,
    pub files_with_matches: bool,
    pub files_without_match: bool,
    pub count: bool,
    pub only_matching: bool,
    pub quiet: bool,
    pub no_filename: bool,
    pub after: usize,
    pub before: usize,
    pub max_count: Option<usize>,
    pub globs: Vec<String>,
    pub iglobs: Vec<String>,
    pub types: Vec<String>,
    pub types_not: Vec<String>,
    pub hidden: bool,
    pub no_ignore: bool,
    pub follow: bool,
    pub max_depth: Option<usize>,
    pub search_binary: bool,
    /// grep -r / -R.
    pub recursive: bool,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub exclude_dirs: Vec<String>,
    // --- xerj's own flags ---
    pub budget: usize,
    pub raw: bool,
    pub per_file: Option<usize>,
    /// `--keep-top N`: the first N ranked files show every matching line
    /// (no per-file cap, outside the budget); only their context lines and
    /// the files after them are trimmed. For the Grep-output hook, which
    /// keeps the original result unless the compact one is smaller.
    pub keep_top: usize,
    pub no_index: bool,
    pub prefix: Option<String>,
    pub url: Option<String>,
    /// `xerj refs`: list definition-shaped lines apart.
    pub refs_mode: bool,
    /// `--code N`: add the code around the best matches, at most N bytes
    /// ([`crate::evidence::around`]). Not given: [`run_cli`] decides.
    pub code: Option<usize>,
    /// `--lines N`: print at most N matching lines, the best files first.
    pub most_lines: Option<usize>,
    /// `--question TEXT`: what the user asked; it ranks that code.
    pub question: Option<String>,
    /// `--session ID`: the hook session whose last question that is.
    pub session: Option<String>,
}

#[derive(Debug)]
pub enum Parsed {
    Spec(Box<Spec>),
    /// Run the real tool with the original arguments; the string says why.
    Fallback(String),
    Help,
}

const USAGE: &str = "\
xerj rg | xerj grep — rg/grep with compact, ranked output (same matches, fewer tokens)

USAGE:
    xerj rg [rg flags] PATTERN [PATH ...]
    xerj grep [grep flags] PATTERN [PATH ...]

Matches are read from the files on disk with ripgrep's regex engine and file
walker, so every path:line rg would print is found. Output is grouped by file
(path once), ranked (definitions and source first), trimmed and capped.

Supported: -n -i -S -s -w -x -F -v -o -l -c -q -m N -A/-B/-C N -e PAT
           -g/--glob --iglob -t/--type -T/--type-not --hidden --no-ignore -u -L
           --max-depth; grep: -r -R -E -G -h -H -L --include --exclude --exclude-dir
Anything else runs the real rg/grep unchanged.

XERJ FLAGS:
    --budget N     output budget in characters (default 8000; 0 = no cap)
    --all          every match: no budget, no per-file cap (still grouped and trimmed)
    --raw          exact rg -n style lines (path:line:text), no ranking or cap
    --per-file N   matching lines shown per file before \"+N more\"
    --keep-top N   the first N ranked files show every matching line (not
                   capped; context lines and later files are what gets trimmed)
    --no-index     do not ask a running node for file order
    --code N       after the matches, the code around the best of them (whole
                   functions, numbered) and the definitions it uses, at most N
                   bytes (default 6000 when the output is not a terminal, so
                   that an agent need not open the files; 0 = none; also with -l)
    --question S   what that code is wanted for: it is ranked by these words
    --lines N      print at most N matching lines (what `| head -N` is for)
";

fn is_rg_value_short(c: char) -> bool {
    matches!(
        c,
        'e' | 'A' | 'B' | 'C' | 'm' | 'g' | 't' | 'T' | 'M' | 'j' | 'd' | 'E' | 'f' | 'r'
    )
}
fn is_grep_value_short(c: char) -> bool {
    matches!(c, 'e' | 'A' | 'B' | 'C' | 'm' | 'f' | 'd' | 'D')
}

fn parse_usize(flag: &str, v: Option<String>) -> Result<usize, String> {
    let v = v.ok_or_else(|| format!("{flag} needs a value"))?;
    v.trim()
        .parse::<usize>()
        .map_err(|_| format!("{flag} needs a number, got {v}"))
}

/// Parse rg/grep arguments. Anything not understood is a [`Parsed::Fallback`].
pub fn parse_args(flavor: Flavor, args: &[String]) -> Parsed {
    let mut s = Spec {
        budget: DEFAULT_BUDGET,
        ..Spec::default()
    };
    let mut positional: Vec<String> = Vec::new();
    let mut explicit_pattern = false;
    let mut unrestricted = 0usize;
    let mut i = 0usize;
    // Expand `--flag=value` into two tokens and `-abc` clusters into flags.
    let mut queue: Vec<String> = Vec::new();
    let mut after_dashdash = false;
    for a in args {
        if after_dashdash {
            queue.push(format!("\u{0}{a}"));
            continue;
        }
        if a == "--" {
            after_dashdash = true;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--") {
            if let Some((k, v)) = rest.split_once('=') {
                queue.push(format!("--{k}"));
                queue.push(format!("\u{1}{v}"));
            } else {
                queue.push(a.clone());
            }
        } else if a.len() > 1
            && a.starts_with('-')
            && !a[1..].starts_with(|c: char| c.is_ascii_digit())
        {
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                let c = chars[j];
                queue.push(format!("-{c}"));
                let takes = match flavor {
                    Flavor::Rg => is_rg_value_short(c),
                    Flavor::Grep => is_grep_value_short(c),
                };
                if takes && j + 1 < chars.len() {
                    let v: String = chars[j + 1..].iter().collect();
                    queue.push(format!("\u{1}{v}"));
                    break;
                }
                j += 1;
            }
        } else {
            queue.push(a.clone());
        }
    }
    let strip = |v: String| -> String {
        v.strip_prefix('\u{1}')
            .or_else(|| v.strip_prefix('\u{0}'))
            .map(str::to_string)
            .unwrap_or(v)
    };
    macro_rules! val {
        () => {{
            i += 1;
            queue.get(i).cloned().map(strip)
        }};
    }
    macro_rules! num {
        ($f:expr) => {
            match parse_usize($f, val!()) {
                Ok(n) => n,
                Err(e) => return Parsed::Fallback(e),
            }
        };
    }
    while i < queue.len() {
        let a = queue[i].clone();
        if let Some(p) = a.strip_prefix('\u{0}') {
            positional.push(p.to_string());
            i += 1;
            continue;
        }
        let a = strip(a);
        if !queue[i].starts_with('-') || a == "-" {
            positional.push(a);
            i += 1;
            continue;
        }
        let both = |x: &str| x == a;
        match (flavor, a.as_str()) {
            (_, "--help") => return Parsed::Help,
            (Flavor::Rg, "-h") => return Parsed::Help,
            (_, "-n" | "--line-number") => {}
            (_, "-i" | "--ignore-case") => s.ignore_case = true,
            (Flavor::Grep, "-y") => s.ignore_case = true,
            (Flavor::Rg, "-S" | "--smart-case") => s.smart_case = true,
            (Flavor::Rg, "-s" | "--case-sensitive") => {
                s.ignore_case = false;
                s.smart_case = false
            }
            (Flavor::Grep, "--no-ignore-case") => s.ignore_case = false,
            (_, "-w" | "--word-regexp") => s.word = true,
            (_, "-x" | "--line-regexp") => s.line_regexp = true,
            (_, "-F" | "--fixed-strings") => s.fixed = true,
            (Flavor::Grep, "-E" | "--extended-regexp") => s.ere = true,
            (Flavor::Grep, "-G" | "--basic-regexp") => s.ere = false,
            (_, "-v" | "--invert-match") => s.invert = true,
            (_, "-o" | "--only-matching") => s.only_matching = true,
            (_, "-l" | "--files-with-matches") => s.files_with_matches = true,
            (Flavor::Grep, "-L" | "--files-without-match") => s.files_without_match = true,
            (Flavor::Rg, "--files-without-match") => s.files_without_match = true,
            (_, "-c" | "--count") => s.count = true,
            (_, "-q" | "--quiet") => s.quiet = true,
            (_, "-H" | "--with-filename") => s.no_filename = false,
            (Flavor::Grep, "-h" | "--no-filename") => s.no_filename = true,
            (Flavor::Rg, "-I" | "--no-filename") => s.no_filename = true,
            (Flavor::Rg, "-N" | "--no-line-number") => {}
            (_, "-e" | "--regexp") => match val!() {
                Some(p) => {
                    s.patterns.push(p);
                    explicit_pattern = true;
                }
                None => return Parsed::Fallback("-e needs a value".into()),
            },
            (_, "-A" | "--after-context") => s.after = num!("-A"),
            (_, "-B" | "--before-context") => s.before = num!("-B"),
            (_, "-C" | "--context") => {
                let n = num!("-C");
                s.after = n;
                s.before = n;
            }
            (_, "-m" | "--max-count") => s.max_count = Some(num!("-m")),
            (Flavor::Rg, "-g" | "--glob") => match val!() {
                Some(g) => s.globs.push(g),
                None => return Parsed::Fallback("-g needs a value".into()),
            },
            (Flavor::Rg, "--iglob") => match val!() {
                Some(g) => s.iglobs.push(g),
                None => return Parsed::Fallback("--iglob needs a value".into()),
            },
            (Flavor::Rg, "-t" | "--type") => match val!() {
                Some(t) => s.types.push(t),
                None => return Parsed::Fallback("-t needs a value".into()),
            },
            (Flavor::Rg, "-T" | "--type-not") => match val!() {
                Some(t) => s.types_not.push(t),
                None => return Parsed::Fallback("-T needs a value".into()),
            },
            (Flavor::Rg, "-.") | (Flavor::Rg, "--hidden") => s.hidden = true,
            (Flavor::Rg, "--no-ignore") => s.no_ignore = true,
            (Flavor::Rg, "-u" | "--unrestricted") => unrestricted += 1,
            (Flavor::Rg, "-L" | "--follow") => s.follow = true,
            (Flavor::Rg, "-d" | "--max-depth" | "--maxdepth") => {
                s.max_depth = Some(num!("--max-depth"))
            }
            (Flavor::Rg, "-a" | "--text") => s.search_binary = true,
            (Flavor::Grep, "-a" | "--text") => s.search_binary = true,
            (Flavor::Grep, "-I") => {}
            // Display-only flags that change nothing about the match set.
            (
                Flavor::Rg,
                "--no-heading"
                | "--heading"
                | "--no-messages"
                | "--no-config"
                | "--trim"
                | "--column"
                | "--no-column"
                | "-p"
                | "--pretty"
                | "--vimgrep"
                | "--line-buffered"
                | "--block-buffered"
                | "--no-ignore-messages"
                | "--sort-files",
            ) => {}
            (
                Flavor::Rg,
                "--color"
                | "--colors"
                | "--sort"
                | "--sortr"
                | "-M"
                | "--max-columns"
                | "-j"
                | "--threads"
                | "--max-columns-preview",
            ) => {
                let _ = val!();
            }
            (Flavor::Grep, "-r" | "--recursive") => s.recursive = true,
            (Flavor::Grep, "-R" | "--dereference-recursive") => {
                s.recursive = true;
                s.follow = true
            }
            (
                Flavor::Grep,
                "-s" | "--no-messages" | "--line-buffered" | "-T" | "--initial-tab" | "-U"
                | "--binary",
            ) => {}
            (Flavor::Grep, "--color" | "--colour") => {
                // `--color` alone, or `--color=WHEN` (already split).
                if queue.get(i + 1).is_some_and(|v| v.starts_with('\u{1}')) {
                    i += 1;
                }
            }
            (Flavor::Grep, "--include") => match val!() {
                Some(g) => s.includes.push(g),
                None => return Parsed::Fallback("--include needs a value".into()),
            },
            (Flavor::Grep, "--exclude") => match val!() {
                Some(g) => s.excludes.push(g),
                None => return Parsed::Fallback("--exclude needs a value".into()),
            },
            (Flavor::Grep, "--exclude-dir") => match val!() {
                Some(g) => s.exclude_dirs.push(g),
                None => return Parsed::Fallback("--exclude-dir needs a value".into()),
            },
            // xerj's own flags.
            (_, "--budget") => s.budget = num!("--budget"),
            (_, "--all") => s.budget = 0,
            (_, "--raw") => s.raw = true,
            (_, "--per-file") => s.per_file = Some(num!("--per-file")),
            (_, "--keep-top") => s.keep_top = num!("--keep-top"),
            (_, "--no-index") => s.no_index = true,
            (_, "--prefix") => s.prefix = val!(),
            (_, "--url") => s.url = val!(),
            (_, "--code") => s.code = Some(num!("--code")),
            (_, "--lines") => s.most_lines = Some(num!("--lines")),
            (_, "--question") => s.question = val!(),
            (_, "--session") => s.session = val!(),
            _ => {
                let _ = both;
                return Parsed::Fallback(format!("{} flag {a} is not implemented", flavor.name()));
            }
        }
        i += 1;
    }
    if unrestricted >= 1 {
        s.no_ignore = true;
    }
    if unrestricted >= 2 {
        s.hidden = true;
    }
    if unrestricted >= 3 {
        s.search_binary = true;
    }
    if !explicit_pattern {
        if positional.is_empty() {
            return Parsed::Fallback("no pattern given".into());
        }
        s.patterns.push(positional.remove(0));
    }
    s.paths = positional;
    if s.patterns.iter().any(|p| p.contains('\n')) {
        return Parsed::Fallback("pattern with a newline".into());
    }
    if flavor == Flavor::Grep && s.paths.is_empty() && !s.recursive {
        return Parsed::Fallback("grep without a path reads stdin".into());
    }
    if s.paths.iter().any(|p| p == "-") {
        return Parsed::Fallback("stdin as a path".into());
    }
    // rg with no path searches stdin when stdin is a pipe or a file
    // (`cmd | rg foo`); only the real tool reads stdin.
    if flavor == Flavor::Rg && s.paths.is_empty() && stdin_is_data() {
        return Parsed::Fallback("rg without a path reads piped stdin".into());
    }
    Parsed::Spec(Box::new(s))
}

/// True when fd 0 is a FIFO or a regular file: ripgrep's rule for searching
/// stdin instead of the current directory.
fn stdin_is_data() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: fstat on fd 0 with a zeroed, correctly sized stat buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(0, &mut st) } != 0 {
            return false;
        }
        let fmt = st.st_mode & libc::S_IFMT;
        if fmt == libc::S_IFREG {
            return st.st_size > 0;
        }
        if fmt == libc::S_IFIFO {
            // Agent harnesses spawn subprocesses with an empty piped stdin;
            // only treat a FIFO as piped input when bytes are actually queued.
            let mut avail: libc::c_int = 0;
            if unsafe { libc::ioctl(0, libc::FIONREAD, &mut avail) } == 0 {
                return avail > 0;
            }
        }
        false
    }
    #[cfg(not(unix))]
    {
        false
    }
}

// ---------------------------------------------------------------------------
// Patterns

/// Translate a POSIX BRE/ERE (GNU flavour) into `regex` syntax. `None` when
/// the pattern uses something the `regex` crate cannot express
/// (back-references), so the caller falls back to the real grep.
pub fn posix_to_rust(p: &str, ere: bool) -> Option<String> {
    let chars: Vec<char> = p.chars().collect();
    let mut out = String::with_capacity(p.len() + 8);
    // True where a following `*` would be literal (start of pattern/group/alternative).
    let mut at_start = true;
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        let c = chars[i];
        match c {
            '[' => {
                // Bracket expression: copied with POSIX rules (backslash is literal).
                let mut j = i + 1;
                let mut cls = String::from("[");
                if j < n && chars[j] == '^' {
                    cls.push('^');
                    j += 1;
                }
                if j < n && chars[j] == ']' {
                    cls.push_str("\\]");
                    j += 1;
                }
                let mut closed = false;
                while j < n {
                    let d = chars[j];
                    if d == ']' {
                        cls.push(']');
                        closed = true;
                        break;
                    }
                    if d == '[' && j + 1 < n && matches!(chars[j + 1], ':' | '=' | '.') {
                        let kind = chars[j + 1];
                        // Copy through the matching `:]`.
                        let mut k = j + 2;
                        while k + 1 < n && !(chars[k] == kind && chars[k + 1] == ']') {
                            k += 1;
                        }
                        if k + 1 >= n {
                            return None;
                        }
                        if kind != ':' {
                            return None;
                        }
                        cls.extend(&chars[j..=k + 1]);
                        j = k + 2;
                        continue;
                    }
                    match d {
                        '\\' | '[' | '&' | '~' => {
                            cls.push('\\');
                            cls.push(d);
                        }
                        _ => cls.push(d),
                    }
                    j += 1;
                }
                if !closed {
                    return None;
                }
                out.push_str(&cls);
                i = j + 1;
                at_start = false;
                continue;
            }
            '\\' => {
                if i + 1 >= n {
                    out.push_str("\\\\");
                    i += 1;
                    continue;
                }
                let d = chars[i + 1];
                i += 2;
                match d {
                    '1'..='9' => return None,
                    '(' | ')' | '|' | '{' | '}' | '+' | '?' if !ere => {
                        out.push(d);
                        at_start = matches!(d, '(' | '|');
                        continue;
                    }
                    '<' => out.push_str(r"\b{start}"),
                    '>' => out.push_str(r"\b{end}"),
                    'b' | 'B' | 'w' | 'W' | 's' | 'S' => {
                        out.push('\\');
                        out.push(d);
                    }
                    '`' => out.push_str(r"\A"),
                    '\'' => out.push_str(r"\z"),
                    _ => {
                        // Any other escaped char is that char, literally.
                        let mut buf = [0u8; 4];
                        out.push_str(&regex::escape(d.encode_utf8(&mut buf)));
                    }
                }
                at_start = false;
                continue;
            }
            '*' if at_start => out.push_str("\\*"),
            '^' => {
                if ere || at_start {
                    out.push('^');
                    i += 1;
                    continue; // `^*` keeps `*` literal
                } else {
                    out.push_str("\\^");
                }
            }
            '$' => {
                let at_end = i + 1 == n
                    || (!ere
                        && i + 2 < n + 1
                        && chars.get(i + 1) == Some(&'\\')
                        && matches!(chars.get(i + 2), Some(')') | Some('|')));
                if ere || at_end {
                    out.push('$');
                } else {
                    out.push_str("\\$");
                }
            }
            '(' | ')' | '|' | '{' | '}' | '+' | '?' => {
                if ere {
                    out.push(c);
                    if matches!(c, '(' | '|') {
                        i += 1;
                        at_start = true;
                        continue;
                    }
                } else {
                    out.push('\\');
                    out.push(c);
                }
            }
            '*' | '.' => out.push(c),
            _ => {
                let mut buf = [0u8; 4];
                out.push_str(&regex::escape(c.encode_utf8(&mut buf)));
            }
        }
        at_start = false;
        i += 1;
    }
    Some(out)
}

fn has_uppercase_literal(p: &str) -> bool {
    // ripgrep's smart case: an uppercase character that is a literal (not
    // part of an escape such as `\S`, `\W`, `\D`, `\p{Lu}`).
    let mut chars = p.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&d) = chars.peek() {
                chars.next();
                if (d == 'p' || d == 'P') && chars.peek() == Some(&'{') {
                    for e in chars.by_ref() {
                        if e == '}' {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        if c.is_uppercase() {
            return true;
        }
    }
    false
}

/// The single regex a [`Spec`] matches lines with, or an error string.
pub fn build_pattern(flavor: Flavor, s: &Spec) -> Result<String, String> {
    let mut alts = Vec::new();
    for p in &s.patterns {
        let body = if s.fixed {
            regex::escape(p)
        } else if flavor == Flavor::Grep {
            posix_to_rust(p, s.ere).ok_or_else(|| format!("pattern {p:?} needs the real grep"))?
        } else {
            p.clone()
        };
        alts.push(body);
    }
    let mut joined = if alts.len() == 1 {
        alts.remove(0)
    } else {
        alts.iter()
            .map(|a| format!("(?:{a})"))
            .collect::<Vec<_>>()
            .join("|")
    };
    if s.line_regexp {
        joined = format!("^(?:{joined})$");
    } else if s.word {
        joined = format!(r"\b{{start-half}}(?:{joined})\b{{end-half}}");
    }
    Ok(joined)
}

fn case_insensitive(s: &Spec) -> bool {
    s.ignore_case || (s.smart_case && !s.patterns.iter().any(|p| has_uppercase_literal(p)))
}

fn compile(pattern: &str, ci: bool, multi_line: bool) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(ci)
        .multi_line(multi_line)
        .unicode(true)
        .size_limit(64 << 20)
        .dfa_size_limit(64 << 20)
        .build()
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Search

/// Matches in one file.
#[derive(Debug, Clone, Default)]
pub struct FileHits {
    pub path: String,
    /// Count of matching lines (or non-matching with -v), before -m.
    pub count: usize,
    /// (1-based line number, line text) of every matching line kept.
    pub lines: Vec<(usize, String)>,
    /// All lines of the file when context was asked for.
    pub context: Option<Vec<String>>,
    pub binary: bool,
    /// First line of a Rust `#[cfg(test)]` region, when the file has one:
    /// matches from there on are test code even in a source file.
    pub test_from: Option<usize>,
}

fn display_path(p: &Path, strip_dot: bool) -> String {
    let s = p.to_string_lossy().to_string();
    if strip_dot {
        if let Some(rest) = s.strip_prefix("./") {
            return rest.to_string();
        }
    }
    s
}

fn split_lines(buf: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut parts = buf.split(|b| *b == b'\n').collect::<Vec<_>>();
    if buf.last() == Some(&b'\n') {
        parts.pop();
    }
    parts.into_iter()
}

fn scan_file(
    path: &Path,
    shown: String,
    line_re: &Regex,
    buf_re: Option<&Regex>,
    s: &Spec,
    flavor: Flavor,
) -> Option<FileHits> {
    let buf = std::fs::read(path).ok()?;
    let nul = memchr::memchr(0, &buf);
    let mut binary = false;
    let body: &[u8] = match nul {
        Some(at) if !s.search_binary => {
            if flavor == Flavor::Grep {
                // GNU grep prints no lines of a binary file on stdout.
                return None;
            }
            binary = true;
            // ripgrep stops at the first NUL; lines before it may print.
            match buf[..at].iter().rposition(|b| *b == b'\n') {
                Some(nl) => &buf[..nl + 1],
                None => &[],
            }
        }
        _ => &buf,
    };
    if !s.invert && !s.files_without_match {
        if let Some(pre) = buf_re {
            if !pre.is_match(body) {
                return None;
            }
        }
    }
    let want_context = (s.after > 0 || s.before > 0) && !s.count && !s.files_with_matches;
    let mut lines = Vec::new();
    let mut all = Vec::new();
    let mut count = 0usize;
    for (idx, line) in split_lines(body).enumerate() {
        if want_context {
            all.push(String::from_utf8_lossy(line).into_owned());
        }
        if line_re.is_match(line) != s.invert {
            if s.max_count.is_some_and(|m| count >= m) {
                if !want_context {
                    break;
                }
                continue;
            }
            count += 1;
            // -l/-c print no lines, but the first few still rank the file.
            if (!s.count && !s.files_with_matches && !s.files_without_match) || lines.len() < 16 {
                lines.push((idx + 1, String::from_utf8_lossy(line).into_owned()));
            }
        }
    }
    if s.files_without_match {
        return if count == 0 {
            Some(FileHits {
                path: shown,
                count: 0,
                lines,
                context: None,
                binary,
                test_from: None,
            })
        } else {
            None
        };
    }
    if count == 0 {
        return None;
    }
    let test_from = if shown.ends_with(".rs") {
        memchr::memmem::find(body, b"#[cfg(test)]")
            .map(|at| body[..at].iter().filter(|b| **b == b'\n').count() + 1)
    } else {
        None
    };
    Some(FileHits {
        path: shown,
        count,
        lines,
        context: want_context.then_some(all),
        binary,
        test_from,
    })
}

/// Walk the paths and collect every file with a match.
pub fn search(flavor: Flavor, s: &Spec) -> Result<Vec<FileHits>, String> {
    search_until(flavor, s, None).map(|walk| walk.hits)
}

/// What a [`search_until`] walk found and how far it got.
#[derive(Debug, Default)]
pub struct Walk {
    /// Every file with a match among the files the walk reached.
    pub hits: Vec<FileHits>,
    /// Files the walk opened (matched or not): the corpus size a rarity
    /// weight is computed against.
    pub files_scanned: usize,
    /// The deadline passed before the walk finished: `hits` is a subset.
    pub truncated: bool,
}

/// [`search`] that stops starting new files once `deadline` has passed.
///
/// The literal leg of `xerj_search` (the "rg floor", xerj-mcp `floor.rs`)
/// runs this beside the ranked search with a few hundred milliseconds to
/// spare; on a folder too large for that budget it gets the files it
/// reached, says so in `truncated`, and every line it does return is still
/// the line on disk.
pub fn search_until(
    flavor: Flavor,
    s: &Spec,
    deadline: Option<std::time::Instant>,
) -> Result<Walk, String> {
    let pattern = build_pattern(flavor, s)?;
    let ci = case_insensitive(s);
    let line_re = compile(&pattern, ci, false)?;
    let buf_re = compile(&pattern, ci, true).ok();
    let no_paths = s.paths.is_empty();
    let roots: Vec<String> = if no_paths {
        vec![".".into()]
    } else {
        s.paths.clone()
    };
    let mut out = Vec::new();
    let mut scanned = 0usize;

    // Explicit files are searched as given; directories are walked.
    let mut dirs: Vec<&str> = Vec::new();
    for r in &roots {
        let p = Path::new(r);
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => {
                if flavor == Flavor::Grep && !s.recursive {
                    eprintln!("grep: {r}: Is a directory");
                    continue;
                }
                dirs.push(r);
            }
            Ok(_) => {
                if let Some(h) = scan_file(
                    p,
                    display_path(p, false),
                    &line_re,
                    buf_re.as_ref(),
                    s,
                    flavor,
                ) {
                    out.push(h);
                }
                scanned += 1;
            }
            Err(e) => eprintln!("{}: {r}: {e}", flavor.name()),
        }
    }
    if dirs.is_empty() {
        return Ok(Walk {
            hits: out,
            files_scanned: scanned,
            truncated: false,
        });
    }
    let mut wb = ignore::WalkBuilder::new(dirs[0]);
    for d in &dirs[1..] {
        wb.add(d);
    }
    wb.follow_links(s.follow).max_depth(s.max_depth);
    match flavor {
        Flavor::Rg => {
            wb.standard_filters(!s.no_ignore).hidden(!s.hidden);
            if !s.no_ignore {
                wb.add_custom_ignore_filename(".rgignore");
            }
            if !s.types.is_empty() || !s.types_not.is_empty() {
                let mut tb = ignore::types::TypesBuilder::new();
                tb.add_defaults();
                for t in &s.types {
                    tb.select(t);
                }
                for t in &s.types_not {
                    tb.negate(t);
                }
                wb.types(tb.build().map_err(|e| e.to_string())?);
            }
            if !s.globs.is_empty() || !s.iglobs.is_empty() {
                // Anchor overrides at the searched directory when walking one
                // explicit root so `-g '!sub/**'` works on paths outside cwd.
                let base = if dirs.len() == 1 {
                    Path::new(dirs[0]).to_path_buf()
                } else {
                    std::env::current_dir().map_err(|e| e.to_string())?
                };
                let mut ob = ignore::overrides::OverrideBuilder::new(base);
                for g in &s.globs {
                    ob.add(g).map_err(|e| e.to_string())?;
                }
                ob.case_insensitive(true).map_err(|e| e.to_string())?;
                for g in &s.iglobs {
                    ob.add(g).map_err(|e| e.to_string())?;
                }
                wb.overrides(ob.build().map_err(|e| e.to_string())?);
            }
        }
        Flavor::Grep => {
            wb.standard_filters(false).hidden(false);
            let inc = globset_of(&s.includes)?;
            let exc = globset_of(&s.excludes)?;
            let exd = globset_of(&s.exclude_dirs)?;
            wb.filter_entry(move |e| {
                let name = e.file_name();
                let is_dir = e.file_type().is_some_and(|t| t.is_dir());
                if e.depth() == 0 {
                    return true;
                }
                if is_dir {
                    return !exd.as_ref().is_some_and(|g| g.is_match(name));
                }
                if exc.as_ref().is_some_and(|g| g.is_match(name)) {
                    return false;
                }
                inc.as_ref().is_none_or(|g| g.is_match(name))
            });
        }
    }
    let found = Mutex::new(Vec::<FileHits>::new());
    let line_re_ref = &line_re;
    let buf_re_ref = buf_re.as_ref();
    let files_seen = std::sync::atomic::AtomicUsize::new(0);
    let late = std::sync::atomic::AtomicBool::new(false);
    wb.build_parallel().run(|| {
        let found = &found;
        let files_seen = &files_seen;
        let late = &late;
        Box::new(move |entry| {
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                late.store(true, std::sync::atomic::Ordering::Relaxed);
                return ignore::WalkState::Quit;
            }
            let Ok(e) = entry else {
                return ignore::WalkState::Continue;
            };
            if !e.file_type().is_some_and(|t| t.is_file() || t.is_symlink()) {
                return ignore::WalkState::Continue;
            }
            if e.file_type().is_some_and(|t| t.is_symlink())
                && !std::fs::metadata(e.path()).is_ok_and(|m| m.is_file())
            {
                return ignore::WalkState::Continue;
            }
            let shown = display_path(e.path(), no_paths);
            files_seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = scan_file(e.path(), shown, line_re_ref, buf_re_ref, s, flavor) {
                found.lock().unwrap().push(h);
            }
            ignore::WalkState::Continue
        })
    });
    out.extend(found.into_inner().unwrap_or_default());
    Ok(Walk {
        hits: out,
        files_scanned: scanned + files_seen.into_inner(),
        truncated: late.into_inner(),
    })
}

fn globset_of(globs: &[String]) -> Result<Option<globset::GlobSet>, String> {
    if globs.is_empty() {
        return Ok(None);
    }
    let mut b = globset::GlobSetBuilder::new();
    for g in globs {
        b.add(
            globset::GlobBuilder::new(g)
                .literal_separator(false)
                .build()
                .map_err(|e| e.to_string())?,
        );
    }
    b.build().map(Some).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Ranking

/// A matching line that looks like a declaration (any common language) or a
/// Markdown heading.
pub fn is_definition_line(line: &str) -> bool {
    static DEF: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = DEF.get_or_init(|| {
        regex::Regex::new(
            r"^\s*(?:(?:pub(?:\([^)]*\))?|export|default|async|unsafe|extern|static|final|abstract|private|public|protected|internal|override|inline|virtual|open)\s+)*(?:fn|struct|enum|trait|type|impl|mod|union|const|static|class|def|function|interface|func|macro_rules!|module|namespace|record|object)\b|^#{1,6}\s|^\s*[A-Z][A-Z0-9_]{2,}\s*[:=]",
        )
        .expect("definition regex")
    });
    re.is_match(line)
}

/// Coarse class of a path: higher is more likely what an agent wants.
pub fn path_class(path: &str) -> i64 {
    let p = path.to_ascii_lowercase();
    let file = p.rsplit('/').next().unwrap_or(&p);
    let ext = file.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let noise = [
        "/target/",
        "node_modules/",
        "/vendor/",
        "/fixtures/",
        "/testdata/",
        ".min.js",
        "/dist/",
    ];
    if noise.iter().any(|n| p.contains(n))
        || matches!(ext, "lock" | "jsonl" | "csv" | "svg" | "map")
    {
        return 0;
    }
    let tests = p.contains("/tests/")
        || p.starts_with("tests/")
        || p.contains("/test/")
        || file.starts_with("test_")
        || file.ends_with("_test.go")
        || file.ends_with("_tests.rs")
        || file == "tests.rs"
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.contains("_test.");
    if tests {
        return 10;
    }
    let code = matches!(
        ext,
        "rs" | "py"
            | "go"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "cjs"
            | "mjs"
            | "java"
            | "kt"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "cs"
            | "rb"
            | "php"
            | "swift"
            | "scala"
            | "zig"
            | "sh"
            | "toml"
            | "yaml"
            | "yml"
            | "sql"
            | "proto"
    );
    let side = [
        "docs/",
        "doc/",
        "demo/",
        "examples/",
        "example/",
        "benchmarks/",
        "bench/",
        "user-feedback/",
        "scripts/",
        "tools/",
        "landing/",
    ];
    let in_side = side
        .iter()
        .any(|d| p.starts_with(d) || p.contains(&format!("/{d}")));
    if code {
        return if in_side { 22 } else { 30 };
    }
    if matches!(ext, "md" | "txt" | "rst" | "html" | "adoc") {
        return 20;
    }
    15
}

/// What makes one matching line worth more than another.
#[derive(Default)]
pub struct LineScorer {
    /// The whole pattern, for "does the declared name match".
    pub hl: Option<Regex>,
    /// Each top-level alternative (`a|b|c`, or each `-e`), for coverage.
    pub alts: Vec<Regex>,
}

impl LineScorer {
    pub fn new(flavor: Flavor, s: &Spec) -> Self {
        let ci = case_insensitive(s);
        let hl = build_pattern(flavor, s)
            .ok()
            .and_then(|p| compile(&p, ci, false).ok());
        let mut alts = Vec::new();
        if !s.invert {
            for p in &s.patterns {
                let body = if s.fixed {
                    vec![regex::escape(p)]
                } else if flavor == Flavor::Grep {
                    posix_to_rust(p, s.ere)
                        .map(|r| split_alternation(&r))
                        .unwrap_or_default()
                } else {
                    split_alternation(p)
                };
                alts.extend(body.into_iter().filter_map(|a| compile(&a, ci, false).ok()));
            }
        }
        if alts.len() > 16 {
            alts.clear();
        }
        LineScorer { hl, alts }
    }

    /// True when the line declares a name that the pattern matches.
    pub fn declares_match(&self, line: &str) -> bool {
        if !is_definition_line(line) {
            return false;
        }
        let Some(hl) = &self.hl else { return true };
        static NAME: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = NAME.get_or_init(|| {
            regex::Regex::new(
                r"(?:\b(?:fn|struct|enum|trait|type|impl|mod|union|const|static|class|def|function|interface|func|module|namespace|record|object)\s+(?:mut\s+)?|macro_rules!\s*|^\s*)([A-Za-z_$][\w$]*)|^#{1,6}\s+(.+)$",
            )
            .expect("name regex")
        });
        re.captures_iter(line).any(|c| {
            c.get(1)
                .or_else(|| c.get(2))
                .is_some_and(|m| hl.is_match(m.as_str().as_bytes()))
        })
    }

    fn line_score(&self, h: &FileHits, ln: usize, text: &str) -> i64 {
        let mut score = 0i64;
        if self.declares_match(text) {
            score += 6;
        }
        if self.alts.len() > 1 {
            score += self
                .alts
                .iter()
                .filter(|r| r.is_match(text.as_bytes()))
                .count() as i64;
        }
        if h.test_from.is_some_and(|t| ln >= t) {
            score -= 4;
        }
        score
    }
}

/// Split a regex at its top-level `|` (outside groups, classes and escapes).
pub fn split_alternation(p: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut depth, mut in_class) = (0i32, false);
    let mut chars = p.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                cur.push(c);
                if let Some(d) = chars.next() {
                    cur.push(d);
                }
                continue;
            }
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => depth += 1,
            ')' if !in_class => depth -= 1,
            '|' if !in_class && depth == 0 => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    out.push(cur);
    // An inline flag group at the front (`(?i)a|b`) applies to every branch.
    if let Some(flags) = out.first().and_then(|f| {
        f.strip_prefix("(?")
            .and_then(|r| r.split_once(')'))
            .filter(|(fl, _)| fl.chars().all(|c| c.is_ascii_alphabetic()))
            .map(|(fl, _)| format!("(?{fl})"))
    }) {
        for o in out.iter_mut().skip(1) {
            o.insert_str(0, &flags);
        }
    }
    out.into_iter().filter(|a| !a.is_empty()).collect()
}

fn rank_score(h: &FileHits, index_rank: Option<usize>, sc: &LineScorer) -> i64 {
    let def = h
        .lines
        .iter()
        .any(|(ln, l)| !h.test_from.is_some_and(|t| *ln >= t) && sc.declares_match(l));
    let mut score = path_class(&h.path) * 2;
    if def {
        score += 100;
    }
    if let Some(r) = index_rank {
        score += 40i64.saturating_sub(r as i64 * 4).max(0);
    }
    if sc.alts.len() > 1 {
        // Files that match more of the alternatives the agent asked for.
        let covered = sc
            .alts
            .iter()
            .filter(|r| h.lines.iter().any(|(_, l)| r.is_match(l.as_bytes())))
            .count();
        score += (covered as i64) * 6;
    }
    score += (h.count.min(8)) as i64;
    score
}

/// Order files: score descending, then shallower path, then path.
pub fn rank(hits: &mut [FileHits], index_order: &HashMap<String, usize>, sc: &LineScorer) {
    let mut keyed: Vec<(i64, usize)> = hits
        .iter()
        .enumerate()
        .map(|(i, h)| (rank_score(h, index_order.get(&h.path).copied(), sc), i))
        .collect();
    keyed.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(
                hits[a.1]
                    .path
                    .matches('/')
                    .count()
                    .cmp(&hits[b.1].path.matches('/').count()),
            )
            .then(hits[a.1].path.cmp(&hits[b.1].path))
    });
    let order: Vec<usize> = keyed.into_iter().map(|(_, i)| i).collect();
    let sorted: Vec<FileHits> = order.iter().map(|&i| hits[i].clone()).collect();
    hits.clone_from_slice(&sorted);
}

// ---------------------------------------------------------------------------
// Rendering

/// Cut a line to [`MAX_LINE_CHARS`], keeping the first match in view.
pub fn trim_line(line: &str, re: Option<&Regex>) -> String {
    let t = line.trim_start().trim_end_matches('\r').trim_end();
    if t.chars().count() <= MAX_LINE_CHARS {
        return t.to_string();
    }
    let start_byte = re
        .and_then(|r| r.find(t.as_bytes()))
        .map(|m| m.start())
        .unwrap_or(0);
    let start_char = t[..floor_char(t, start_byte)].chars().count();
    let from = start_char.saturating_sub(40);
    let s: String = t.chars().skip(from).take(MAX_LINE_CHARS).collect();
    let more = t.chars().count() > from + MAX_LINE_CHARS;
    format!(
        "{}{}{}",
        if from > 0 { "…" } else { "" },
        s,
        if more { "…" } else { "" }
    )
}

fn floor_char(s: &str, mut b: usize) -> usize {
    b = b.min(s.len());
    while !s.is_char_boundary(b) {
        b -= 1;
    }
    b
}

/// What to print and the exit code.
pub struct Rendered {
    pub text: String,
    pub exit: i32,
}

fn quote_arg(a: &str) -> String {
    if !a.is_empty()
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        a.to_string()
    } else {
        format!("'{}'", a.replace('\'', r"'\''"))
    }
}

/// The command line that shows more, for the closing line.
fn more_command(flavor: Flavor, args: &[String], budget: usize) -> String {
    let mut parts = vec![format!("xerj {}", flavor.name())];
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a == "--budget" {
            skip = true;
            continue;
        }
        if a.starts_with("--budget=") || a == "--all" {
            continue;
        }
        parts.push(quote_arg(a));
    }
    parts.push(format!("--budget {}", (budget.max(DEFAULT_BUDGET)) * 4));
    parts.join(" ")
}

/// The rendered lines of one file's `chosen` matches (indices into
/// `h.lines`, in file order), with `-A/-B/-C` context when `with_context`
/// and the file was read with context.
fn file_body_lines(
    h: &FileHits,
    chosen: &[usize],
    s: &Spec,
    hl: Option<&Regex>,
    with_context: bool,
) -> Vec<String> {
    let mut body_lines: Vec<String> = Vec::new();
    let mut last_printed = 0usize;
    for &ci in chosen {
        let (ln, text) = &h.lines[ci];
        match &h.context {
            Some(ctx) if with_context => {
                let lo = ln.saturating_sub(s.before).max(1).max(last_printed + 1);
                let hi = (ln + s.after).min(ctx.len());
                if last_printed > 0 && lo > last_printed + 1 {
                    body_lines.push(" --".into());
                }
                for k in lo..=hi {
                    let t = &ctx[k - 1];
                    let is_match = h.lines.iter().any(|(m, _)| *m == k);
                    let sep = if is_match { ':' } else { '-' };
                    body_lines.push(format!(" {k}{sep} {}", trim_line(t, hl)));
                }
                last_printed = hi;
            }
            _ if s.only_matching => {
                if let Some(re) = hl {
                    for m in re.find_iter(text.as_bytes()) {
                        body_lines
                            .push(format!(" {ln}: {}", String::from_utf8_lossy(m.as_bytes())));
                    }
                }
            }
            _ => body_lines.push(format!(" {ln}: {}", trim_line(text, hl))),
        }
    }
    body_lines
}

/// Render ranked hits: all of them when they fit the budget, else the best.
pub fn render(
    flavor: Flavor,
    s: &Spec,
    hits: &[FileHits],
    args: &[String],
    hl: Option<&Regex>,
) -> Rendered {
    if s.budget > 0 && s.per_file.is_none() && !s.quiet && !s.raw {
        // Cheap bound first: a huge match list is not rendered to be thrown away.
        let lines: usize = hits.iter().map(|h| h.lines.len()).sum();
        if lines <= s.budget / 4 {
            let whole = Spec {
                budget: 0,
                ..s.clone()
            };
            let whole = render_budgeted(flavor, &whole, hits, args, hl);
            if whole.text.len() <= s.budget {
                return whole;
            }
        }
    }
    render_budgeted(flavor, s, hits, args, hl)
}

fn render_budgeted(
    flavor: Flavor,
    s: &Spec,
    hits: &[FileHits],
    args: &[String],
    hl: Option<&Regex>,
) -> Rendered {
    let sc = LineScorer::new(flavor, s);
    let exit = if hits.is_empty() { 1 } else { 0 };
    if s.quiet {
        return Rendered {
            text: String::new(),
            exit,
        };
    }
    if s.raw {
        return Rendered {
            text: render_raw(s, hits),
            exit,
        };
    }
    // The closing "-- N/M shown … More: …" line is part of the budget: the
    // body stops early enough to leave room for it.
    let cap = if s.budget == 0 {
        usize::MAX
    } else {
        s.budget.saturating_sub(FOOTER_RESERVE).max(s.budget / 2)
    };
    let total_matches: usize = hits.iter().map(|h| h.count).sum();
    let total_files = hits.len();
    let single = hits.len() == 1 && s.paths.len() == 1 && Path::new(&s.paths[0]).is_file();
    let mut out = String::new();
    let mut shown_files = 0usize;
    let mut shown_matches = 0usize;

    if s.files_with_matches || s.files_without_match || s.count {
        for h in hits {
            let line = if s.count {
                format!("{}:{}\n", h.path, h.count)
            } else {
                format!("{}\n", h.path)
            };
            if !out.is_empty() && out.len() + line.len() > cap {
                break;
            }
            out.push_str(&line);
            shown_files += 1;
        }
        if shown_files < total_files {
            let rest = &hits[shown_files..];
            out.push_str(&format!(
                "-- {shown_files}/{total_files} files shown ({} more). More: {}\n",
                rest.len(),
                more_command(flavor, args, s.budget)
            ));
        }
        return Rendered { text: out, exit };
    }

    let per_file = s.per_file.unwrap_or_else(|| {
        if s.budget == 0 {
            usize::MAX
        } else {
            let base: usize = match total_files {
                0..=1 => 20,
                2..=3 => 8,
                4..=8 => 4,
                _ => 3,
            };
            // The per-file cap grows with the budget; `cap` bounds the output.
            let scale = (s.budget / PER_FILE_BUDGET).max(1);
            base.saturating_mul(scale)
        }
    });
    let mut binary_files = 0usize;
    let mut text_files = 0usize;
    let mut lines_left = s.most_lines.unwrap_or(usize::MAX);
    'files: for h in hits {
        if lines_left == 0 {
            break;
        }
        if h.binary && h.lines.is_empty() {
            binary_files += 1;
            continue;
        }
        // `--keep-top`: a top file keeps every matching line.
        let keep_all = text_files < s.keep_top;
        text_files += 1;
        let mut block = String::new();
        if !single && !s.no_filename {
            block.push_str(&h.path);
            block.push('\n');
        }
        // Lines to show: the best-scoring (declares a matching name, covers
        // more alternatives, not test code), ties in file order.
        let mut idx: Vec<usize> = (0..h.lines.len()).collect();
        idx.sort_by_key(|&i| (-sc.line_score(h, h.lines[i].0, &h.lines[i].1), i));
        let take = if keep_all { usize::MAX } else { per_file }.min(lines_left);
        let mut chosen: Vec<usize> = idx.into_iter().take(take).collect();
        chosen.sort_unstable();
        let body = |with_context: bool| -> Vec<String> {
            file_body_lines(h, &chosen, s, hl, with_context)
        };
        let mut body_lines = body(true);
        if keep_all
            && h.context.is_some()
            && out.len() + body_lines.iter().map(|l| l.len() + 1).sum::<usize>() > cap
        {
            // Over budget: drop this top file's context, never its matches.
            body_lines = body(false);
        }
        let hidden = h.count.saturating_sub(chosen.len());
        for l in &body_lines {
            block.push_str(l);
            block.push('\n');
        }
        if hidden > 0 {
            block.push_str(&format!(" +{hidden} more\n"));
        }
        if keep_all {
            out.push_str(&block);
            shown_matches += chosen.len();
        } else if !out.is_empty() && out.len() + block.len() > cap {
            // Try the file with just its first line before giving up on it.
            let mut short = String::new();
            if !single && !s.no_filename {
                short.push_str(&h.path);
                short.push('\n');
            }
            if let Some(first) = body_lines.first() {
                short.push_str(first);
                short.push('\n');
                if h.count > 1 {
                    short.push_str(&format!(" +{} more\n", h.count - 1));
                }
            }
            if out.len() + short.len() > cap {
                break 'files;
            }
            out.push_str(&short);
            shown_matches += 1;
        } else {
            out.push_str(&block);
            shown_matches += chosen.len();
        }
        lines_left = lines_left.saturating_sub(chosen.len());
        shown_files += 1;
    }
    if binary_files > 0 {
        out.push_str(&format!(
            "({binary_files} binary file(s) matched, not shown; -a to search them as text)\n"
        ));
    }
    let rest = &hits[shown_files.min(hits.len())..];
    let rest_files: Vec<&FileHits> = rest
        .iter()
        .filter(|h| !(h.binary && h.lines.is_empty()))
        .collect();
    if shown_matches < total_matches {
        let mut line = format!(
            "-- {shown_matches}/{total_matches} matches, {shown_files}/{total_files} files shown."
        );
        let more = more_command(flavor, args, s.budget);
        if !rest_files.is_empty() {
            // Name as many unshown files as fit in the reserved footer space.
            let mut names: Vec<String> = Vec::new();
            let mut used = line.len() + more.len() + 50;
            for h in rest_files.iter().take(MORE_FILES_LISTED) {
                let n = format!("{}({})", h.path, h.count);
                if used + n.len() + 1 > FOOTER_RESERVE {
                    break;
                }
                used += n.len() + 1;
                names.push(n);
            }
            if !names.is_empty() {
                line.push_str(&format!(" Not shown: {}", names.join(" ")));
            }
            if rest_files.len() > names.len() {
                line.push_str(&format!(" +{} files", rest_files.len() - names.len()));
            }
            line.push('.');
        }
        line.push_str(&format!(" More: {more} | narrow with a path, -t/-g, -w"));
        out.push_str(&line);
        out.push('\n');
    }
    Rendered { text: out, exit }
}

/// `rg -n --no-heading` lines (or `-l` / `-c` forms), sorted by path.
pub fn render_raw(s: &Spec, hits: &[FileHits]) -> String {
    // rg and grep print no file name when the only path given is a file.
    let bare = s.no_filename || (s.paths.len() == 1 && Path::new(&s.paths[0]).is_file());
    let mut sorted: Vec<&FileHits> = hits.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = String::new();
    for h in sorted {
        if s.files_with_matches || s.files_without_match {
            out.push_str(&h.path);
            out.push('\n');
        } else if s.count {
            if bare {
                out.push_str(&format!("{}\n", h.count));
            } else {
                out.push_str(&format!("{}:{}\n", h.path, h.count));
            }
        } else {
            for (ln, t) in &h.lines {
                if bare {
                    out.push_str(&format!("{ln}:{t}\n"));
                } else {
                    out.push_str(&format!("{}:{}:{}\n", h.path, ln, t));
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Index order (optional)

/// Words of a pattern worth asking the index for.
pub fn pattern_words(patterns: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in patterns {
        for w in p.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if w.len() >= 3 && !out.iter().any(|o| o.eq_ignore_ascii_case(w)) {
                out.push(w.to_string());
            }
        }
    }
    out.truncate(8);
    out
}

/// The loopback node that indexed the folder of a search.
struct Node {
    client: reqwest::blocking::Client,
    url: String,
    key: Option<String>,
    prefix: String,
    /// The indexed folder.
    root: PathBuf,
    cwd: PathBuf,
}

impl Node {
    /// The node of `s`, when it has the folder that holds `roots`. Any
    /// failure, slowness or ambiguity is `None`.
    fn find(s: &Spec, roots: &[String]) -> Option<Node> {
        if s.no_index || std::env::var("XERJ_RG_NO_INDEX").is_ok_and(|v| !v.is_empty() && v != "0")
        {
            return None;
        }
        let url = s
            .url
            .clone()
            .or_else(|| std::env::var("XERJ_URL").ok().filter(|u| !u.is_empty()))
            .unwrap_or_else(|| "http://127.0.0.1:9200".to_string());
        if !xerj_common::localauth::url_is_loopback(&url) {
            return None;
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_millis(350))
            .connect_timeout(std::time::Duration::from_millis(80))
            .no_proxy()
            .build()
            .ok()?;
        let mut node = Node {
            client,
            url: url.trim_end_matches('/').to_string(),
            key: std::env::var("XERJ_API_KEY").ok().filter(|k| !k.is_empty()),
            prefix: String::new(),
            root: PathBuf::new(),
            cwd: std::env::current_dir().ok()?.canonicalize().ok()?,
        };
        // Which prefix's root covers the search? Longest covering root wins.
        let catalog = node.post(
            "/autoindex-catalog/_search",
            serde_json::json!({"size": 200, "query": {"term": {"doc_kind": "run"}}, "_source": ["prefix", "root"]}),
        )?;
        let first_root = roots
            .first()
            .map(|r| node.cwd.join(r))
            .and_then(|p| p.canonicalize().ok())
            .unwrap_or_else(|| node.cwd.clone());
        let mut best: Option<(String, PathBuf)> = None;
        for h in hits_of(&catalog) {
            let (Some(prefix), Some(root)) = (
                h.pointer("/_source/prefix").and_then(|v| v.as_str()),
                h.pointer("/_source/root").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            if s.prefix.as_deref().is_some_and(|p| p != prefix) {
                continue;
            }
            let root = PathBuf::from(root);
            if first_root.starts_with(&root)
                && best
                    .as_ref()
                    .is_none_or(|(_, r)| root.as_os_str().len() > r.as_os_str().len())
            {
                best = Some((prefix.to_string(), root));
            }
        }
        (node.prefix, node.root) = best?;
        Some(node)
    }

    fn post(&self, path: &str, body: serde_json::Value) -> Option<serde_json::Value> {
        let mut request = self.client.post(format!("{}{path}", self.url)).json(&body);
        if let Some(k) = &self.key {
            request = request.header("authorization", format!("ApiKey {k}"));
        }
        let response = request.send().ok()?;
        response
            .status()
            .is_success()
            .then(|| response.json().ok())?
    }

    /// An indexed path as rg prints it from here.
    fn shown(&self, ax_path: &str) -> String {
        let abs = self.root.join(ax_path);
        abs.strip_prefix(&self.cwd)
            .unwrap_or(&abs)
            .to_string_lossy()
            .to_string()
    }

    /// The node's BM25 order of the files that hold the words.
    fn order(&self, words: &[String]) -> HashMap<String, usize> {
        let mut order = HashMap::new();
        if words.is_empty() {
            return order;
        }
        let found = self.post(
            &format!("/{}-*/_search", self.prefix),
            serde_json::json!({
                "size": 50,
                "query": {"simple_query_string": {"query": words.join(" "), "default_operator": "or"}},
                "_source": ["ax_path"]
            }),
        );
        let found = found.unwrap_or_default();
        let paths = hits_of(&found).filter_map(|h| h.pointer("/_source/ax_path")?.as_str());
        for (rank, ax) in paths.enumerate() {
            let shown = self.shown(ax);
            for key in [shown.clone(), format!("./{shown}")] {
                order.entry(key).or_insert(rank);
            }
        }
        order
    }

    /// Where the index says `names` are defined.
    fn definitions(&self, names: &[String]) -> HashMap<String, Vec<crate::evidence::names::Def>> {
        let found = self.post(
            &format!("/{}-*/_search", self.prefix),
            crate::evidence::names::query(names),
        );
        crate::evidence::names::defs_of(&found.unwrap_or_default(), |p| self.shown(p))
    }
}

fn hits_of(response: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    response
        .pointer("/hits/hits")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
}

// ---------------------------------------------------------------------------
// Entry points

/// The real tool for a fallback, never this binary: `$XERJ_RG_BIN` /
/// `$XERJ_GREP_BIN`, else the first `rg`/`grep` on `PATH`, else (rg only)
/// the ripgrep Claude Code bundles in its own executable, which its shell
/// exposes as a function rather than a file on `PATH` (`exec -a rg claude`).
/// Returns the program and the argv[0] to run it under.
fn real_tool(flavor: Flavor) -> Option<(PathBuf, String)> {
    let name = flavor.name().to_string();
    let env = match flavor {
        Flavor::Rg => "XERJ_RG_BIN",
        Flavor::Grep => "XERJ_GREP_BIN",
    };
    if let Some(p) = std::env::var_os(env).filter(|p| !p.is_empty()) {
        return Some((PathBuf::from(p), name));
    }
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok());
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(&name);
            if cand.is_file() && cand.canonicalize().ok() != me {
                return Some((cand, name));
            }
        }
    }
    if flavor == Flavor::Rg {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        let claude = home.join(".local/bin/claude").canonicalize().ok()?;
        if claude.is_file() {
            return Some((claude, name));
        }
    }
    None
}

fn run_fallback(flavor: Flavor, args: &[String], why: &str) -> i32 {
    if std::env::var("XERJ_RG_DEBUG").is_ok() {
        eprintln!(
            "xerj {}: running the real {} ({why})",
            flavor.name(),
            flavor.name()
        );
    }
    let Some((bin, argv0)) = real_tool(flavor) else {
        eprintln!(
            "xerj {}: {why}, and no real {} was found on PATH",
            flavor.name(),
            flavor.name()
        );
        return 2;
    };
    let mut cmd = std::process::Command::new(bin);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.arg0(argv0);
    }
    #[cfg(not(unix))]
    let _ = argv0;
    // Our own flags mean nothing to the real tool.
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if matches!(
            a.as_str(),
            "--budget"
                | "--per-file"
                | "--keep-top"
                | "--prefix"
                | "--url"
                | "--code"
                | "--lines"
                | "--question"
                | "--session"
        ) {
            skip = true;
            continue;
        }
        if matches!(a.as_str(), "--all" | "--raw" | "--no-index") || a.starts_with("--budget=") {
            continue;
        }
        cmd.arg(a);
    }
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(2),
        Err(e) => {
            eprintln!(
                "xerj {}: could not run {}: {e}",
                flavor.name(),
                flavor.name()
            );
            2
        }
    }
}

/// Run one invocation and return (text, exit) without printing; `None`
/// means the caller must fall back to the real tool.
///
/// `code`: what `--code` is when it is not given and the output is lines to
/// read, not a list, a count or a script's input.
pub fn run_to_string(flavor: Flavor, args: &[String], code: usize) -> Result<Rendered, String> {
    let spec = match parse_args(flavor, args) {
        Parsed::Spec(mut s) => {
            let lines = !(s.files_with_matches || s.only_matching || s.raw || s.budget == 0);
            if lines {
                s.code.get_or_insert(code);
            }
            s
        }
        Parsed::Help => {
            return Ok(Rendered {
                text: USAGE.to_string(),
                exit: 0,
            })
        }
        Parsed::Fallback(why) => return Err(why),
    };
    run_spec(flavor, &spec, args)
}

pub fn run_spec(flavor: Flavor, spec: &Spec, args: &[String]) -> Result<Rendered, String> {
    let started = std::time::Instant::now();
    let roots = spec.paths.clone();
    let want_index = !spec.raw && !spec.quiet;
    let s2 = spec.clone();
    let node_job = move || {
        let node = want_index.then(|| Node::find(&s2, &roots)).flatten();
        let order = node
            .as_ref()
            .map(|n| n.order(&pattern_words(&s2.patterns)))
            .unwrap_or_default();
        (node, order)
    };
    // The node's file order is asked beside the disk walk. A thread that
    // cannot start (#1122) runs the job after the walk instead.
    let idx = xerj_common::thread_spawn::try_spawn_returning("xerj-rg-order", node_job);
    let mut hits = search(flavor, spec)?;
    if !spec.raw {
        // Overlapping path arguments (`rg x engine .`) find a file twice, as rg
        // prints it twice; the compact view shows it once.
        let mut seen = std::collections::HashSet::new();
        hits.retain(|h| seen.insert(h.path.trim_start_matches("./").to_string()));
    }
    let (node, order) = match idx {
        Ok(thread) => thread.join().unwrap_or_default(),
        Err(failed) => failed.job.map(|job| job()).unwrap_or_default(),
    };
    let scorer = LineScorer::new(flavor, spec);
    rank(&mut hits, &order, &scorer);
    let hl = build_pattern(flavor, spec)
        .ok()
        .and_then(|p| compile(&p, case_insensitive(spec), false).ok());
    let with_code = spec.code.unwrap_or(0) > 0
        && !hits.is_empty()
        && !(spec.raw || spec.quiet || spec.count || spec.invert || spec.files_without_match);
    if !with_code {
        return Ok(render(flavor, spec, &hits, args, hl.as_ref()));
    }
    let mut out = if spec.files_with_matches {
        files_with_lines(&hits, hl.as_ref())
    } else {
        render(flavor, spec, &hits, args, hl.as_ref())
    };
    out.text.push_str(&code_around(
        spec,
        &hits,
        &scorer,
        node.as_ref(),
        started + CODE_TIME,
    ));
    Ok(out)
}

/// `-l` with `--code`: every file, and of the first ones the lines that
/// matched. A bare list of names is always followed by one more call.
fn files_with_lines(hits: &[FileHits], hl: Option<&Regex>) -> Rendered {
    const FILES: usize = 12;
    const LINES: usize = 3;
    const NAMES: usize = 60;
    let mut text = String::new();
    for (i, h) in hits.iter().enumerate() {
        let more = h.count.saturating_sub(if i < FILES { LINES } else { 0 });
        let note = match (i < FILES && !h.lines.is_empty(), more) {
            (true, 0) => String::new(),
            (true, n) => format!(" (+{n} more lines)"),
            (false, _) => format!(" ({} lines)", h.count),
        };
        text.push_str(&format!("{}{note}\n", h.path));
        if i < FILES {
            for (n, l) in h.lines.iter().take(LINES) {
                text.push_str(&format!("{n}: {}\n", trim_line(l, hl)));
            }
        }
        if i + 1 == NAMES && hits.len() > NAMES {
            text.push_str(&format!("-- {} more files\n", hits.len() - NAMES));
            break;
        }
    }
    Rendered { text, exit: 0 }
}

/// `--code` of the hooks, and the default when the output is not a terminal.
/// Of 176 searches in Claude Code sessions, 102 were followed by opening a
/// file to read the lines around a match; each such call sends the whole
/// conversation again.
pub const CODE_BYTES: usize = 6000;

/// The time from the start of the call in which files are still parsed for
/// [`code_around`].
const CODE_TIME: std::time::Duration = std::time::Duration::from_millis(2000);

/// The code around the best matches (`--code N`), or nothing.
fn code_around(
    spec: &Spec,
    hits: &[FileHits],
    scorer: &LineScorer,
    node: Option<&Node>,
    until: std::time::Instant,
) -> String {
    let matched: Vec<crate::evidence::around::Matched> = hits
        .iter()
        .filter(|h| !h.binary)
        .map(|h| crate::evidence::around::Matched {
            path: h.path.clone(),
            lines: h.lines.iter().map(|(n, _)| *n).collect(),
        })
        .collect();
    let texts: Vec<&FileHits> = hits.iter().filter(|h| !h.binary).collect();
    let question = spec
        .question
        .clone()
        .or_else(|| crate::search_hints::question_of(spec.session.as_deref()?))
        .unwrap_or_else(|| pattern_words(&spec.patterns).join(" "));
    crate::evidence::around::text(
        &matched,
        &|i| {
            let lines = texts[i].lines.iter().take(40).map(|(_, l)| l.as_str());
            lines.collect::<Vec<_>>().join("\n")
        },
        &scorer.alts,
        &question,
        &|p| std::fs::read_to_string(p).ok(),
        &|names| node.map(|n| n.definitions(names)).unwrap_or_default(),
        spec.code.unwrap_or(0),
        until,
    )
}

/// `xerj rg …` / `xerj grep …`.
pub fn run_cli(flavor: Flavor) -> i32 {
    use std::io::IsTerminal;
    let args: Vec<String> = xerj_common::argv::args_after_subcommand();
    // For a person at a terminal the matches alone are easier to scan.
    let code = if std::io::stdout().is_terminal() {
        0
    } else {
        CODE_BYTES
    };
    match run_to_string(flavor, &args, code) {
        Ok(r) => {
            let mut so = std::io::stdout().lock();
            let _ = so.write_all(r.text.as_bytes());
            let _ = so.flush();
            r.exit
        }
        Err(why) => run_fallback(flavor, &args, &why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn spec(f: Flavor, v: &[&str]) -> Spec {
        match parse_args(f, &a(v)) {
            Parsed::Spec(s) => *s,
            other => panic!("not a spec: {other:?}"),
        }
    }

    #[test]
    fn clusters_and_attached_values_parse_like_rg() {
        let s = spec(
            Flavor::Rg,
            &["-niC2", "foo", "src", "-tрy".replace('р', "p").as_str()],
        );
        assert!(s.ignore_case);
        assert_eq!((s.before, s.after), (2, 2));
        assert_eq!(s.patterns, vec!["foo"]);
        assert_eq!(s.paths, vec!["src"]);
        assert_eq!(s.types, vec!["py"]);
        let s = spec(
            Flavor::Rg,
            &["--glob=*.rs", "-e", "a", "-e", "b", "--max-count=3"],
        );
        assert_eq!(s.globs, vec!["*.rs"]);
        assert_eq!(s.patterns, vec!["a", "b"]);
        assert_eq!(s.max_count, Some(3));
        assert!(s.paths.is_empty());
    }

    #[test]
    fn grep_flags_parse_and_stdin_falls_back() {
        let s = spec(
            Flavor::Grep,
            &[
                "-rnE",
                "a|b",
                "--include=*.rs",
                "--exclude-dir",
                "target",
                ".",
            ],
        );
        assert!(s.recursive && s.ere);
        assert_eq!(s.includes, vec!["*.rs"]);
        assert_eq!(s.exclude_dirs, vec!["target"]);
        assert!(matches!(
            parse_args(Flavor::Grep, &a(&["-n", "foo"])),
            Parsed::Fallback(_)
        ));
        assert!(matches!(
            parse_args(Flavor::Rg, &a(&["-P", "foo"])),
            Parsed::Fallback(_)
        ));
        assert!(matches!(
            parse_args(Flavor::Rg, &a(&["--json", "foo"])),
            Parsed::Fallback(_)
        ));
        // `--` ends flags: a pattern that starts with a dash.
        let s = spec(Flavor::Rg, &["-n", "--", "-foo", "dir"]);
        assert_eq!(s.patterns, vec!["-foo"]);
    }

    #[test]
    fn bre_and_ere_translate_to_rust_regex() {
        assert_eq!(posix_to_rust(r"foo\|bar", false).unwrap(), "foo|bar");
        assert_eq!(posix_to_rust(r"a+b?(c)", false).unwrap(), r"a\+b\?\(c\)");
        assert_eq!(posix_to_rust(r"a+b?(c)", true).unwrap(), "a+b?(c)");
        assert_eq!(posix_to_rust(r"\(x\)\{2\}", false).unwrap(), "(x){2}");
        // POSIX: backslash is literal in a bracket, so `[\]` is a class and `x]` follows.
        assert_eq!(posix_to_rust(r"[\]x]", false).unwrap(), r"[\\]x\]");
        assert_eq!(
            posix_to_rust(r"[[:space:]]+", true).unwrap(),
            "[[:space:]]+"
        );
        assert_eq!(posix_to_rust(r"*star", false).unwrap(), r"\*star");
        assert_eq!(posix_to_rust(r"x*y.z", false).unwrap(), "x*y.z");
        assert_eq!(posix_to_rust(r"a.*b", true).unwrap(), "a.*b");
        assert_eq!(posix_to_rust(r"a^b$c", false).unwrap(), r"a\^b\$c");
        assert_eq!(posix_to_rust(r"^ab$", false).unwrap(), r"^ab$");
        assert!(posix_to_rust(r"\(a\)\1", false).is_none());
        // GNU grep reads `\d` as a stray backslash before `d`.
        assert_eq!(posix_to_rust(r"\d", true).unwrap(), "d");
    }

    #[test]
    fn word_and_smart_case_follow_rg() {
        let s = spec(Flavor::Rg, &["-w", "foo"]);
        let re = compile(&build_pattern(Flavor::Rg, &s).unwrap(), false, false).unwrap();
        assert!(re.is_match(b"a foo b"));
        assert!(!re.is_match(b"foobar"));
        assert!(re.is_match(b"foobar foo"));
        assert!(case_insensitive(&spec(Flavor::Rg, &["-S", "foo"])));
        assert!(!case_insensitive(&spec(Flavor::Rg, &["-S", "Foo"])));
        assert!(case_insensitive(&spec(Flavor::Rg, &["-S", r"\Sfoo"])));
    }

    #[test]
    fn definition_lines_and_path_classes_rank_source_first() {
        assert!(is_definition_line(
            "pub(crate) const HNSW_EF_FLOOR: usize = 800;"
        ));
        assert!(is_definition_line("    async fn handle(&self) {"));
        assert!(is_definition_line("## Running the tests"));
        assert!(!is_definition_line(
            "    let x = foo(HNSW_EF_FLOOR);"
                .replace("let", "call")
                .as_str()
        ));
        assert!(path_class("engine/src/a.rs") > path_class("docs/a.md"));
        assert!(path_class("docs/a.md") > path_class("engine/tests/a.rs"));
        assert!(path_class("engine/tests/a.rs") > path_class("Cargo.lock"));
        let mut hits = vec![
            FileHits {
                path: "engine/tests/t.rs".into(),
                count: 9,
                lines: vec![(1, "use foo;".into())],
                context: None,
                binary: false,
                test_from: None,
            },
            FileHits {
                path: "engine/src/a.rs".into(),
                count: 1,
                lines: vec![(7, "pub fn foo() {}".into())],
                context: None,
                binary: false,
                test_from: None,
            },
            FileHits {
                path: "docs/foo.md".into(),
                count: 2,
                lines: vec![(3, "call foo".into())],
                context: None,
                binary: false,
                test_from: None,
            },
        ];
        rank(&mut hits, &HashMap::new(), &LineScorer::default());
        assert_eq!(hits[0].path, "engine/src/a.rs");
        assert_eq!(hits[1].path, "docs/foo.md");
    }

    #[test]
    fn alternation_splits_at_top_level_and_keeps_inline_flags() {
        assert_eq!(
            split_alternation("a|b(c|d)|[x|y]|e\\|f"),
            vec!["a", "b(c|d)", "[x|y]", "e\\|f"]
        );
        assert_eq!(split_alternation("(?i)foo|bar"), vec!["(?i)foo", "(?i)bar"]);
    }

    #[test]
    fn a_definition_counts_only_when_it_declares_a_matching_name() {
        let sc = LineScorer::new(Flavor::Rg, &spec(Flavor::Rg, &["admin_key|adminKey"]));
        assert!(sc.declares_match("fn check_admin_key(k: &str) -> bool {"));
        assert!(!sc.declares_match("const [origin, adminKey] = process.argv.slice(2);"));
        assert!(!sc.declares_match("let x = admin_key;"));
        let sc = LineScorer::new(Flavor::Rg, &spec(Flavor::Rg, &["HNSW_EF_FLOOR"]));
        assert!(sc.declares_match("const HNSW_EF_FLOOR: usize = 800;"));
        assert!(sc.declares_match("HNSW_EF_FLOOR = 800"));
    }

    #[test]
    fn test_regions_and_side_directories_rank_below_source() {
        let sc = LineScorer::new(Flavor::Rg, &spec(Flavor::Rg, &["foo"]));
        let mut hits = vec![
            FileHits {
                path: "engine/src/a.rs".into(),
                count: 2,
                lines: vec![(900, "fn foo_test() {}".into())],
                test_from: Some(800),
                ..Default::default()
            },
            FileHits {
                path: "engine/src/b.rs".into(),
                count: 1,
                lines: vec![(10, "pub fn foo() {}".into())],
                ..Default::default()
            },
            FileHits {
                path: "docs/x/run.mjs".into(),
                count: 1,
                lines: vec![(1, "function foo() {}".into())],
                ..Default::default()
            },
        ];
        rank(&mut hits, &HashMap::new(), &sc);
        assert_eq!(hits[0].path, "engine/src/b.rs");
        assert_eq!(hits[1].path, "docs/x/run.mjs");
    }

    #[test]
    fn long_lines_are_cut_around_the_match() {
        let line = format!("{}NEEDLE{}", "x".repeat(400), "y".repeat(400));
        let re = Regex::new("NEEDLE").unwrap();
        let t = trim_line(&line, Some(&re));
        assert!(t.contains("NEEDLE"));
        assert!(t.chars().count() <= MAX_LINE_CHARS + 2);
        assert!(t.starts_with('…') && t.ends_with('…'));
    }

    fn fixture() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::create_dir_all(p.join("tests")).unwrap();
        let mut big = String::new();
        for i in 0..200 {
            big.push_str(&format!("let v{i} = needle_{i};\n"));
        }
        std::fs::write(p.join("src/big.rs"), big).unwrap();
        std::fs::write(p.join("src/def.rs"), "// x\npub fn needle_main() {}\n").unwrap();
        std::fs::write(p.join("tests/t.rs"), "needle_main();\n").unwrap();
        std::fs::write(p.join("bin.dat"), b"needle\0binary").unwrap();
        std::fs::write(p.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::create_dir_all(p.join(".git")).unwrap();
        std::fs::write(p.join("ignored.rs"), "needle ignored\n").unwrap();
        d
    }

    fn run_in(dir: &Path, f: Flavor, v: &[&str]) -> Rendered {
        let mut args = a(v);
        args.push("--no-index".into());
        // Paths are relative to the fixture; use absolute roots instead of cwd.
        let mut s = match parse_args(f, &args) {
            Parsed::Spec(s) => *s,
            other => panic!("{other:?}"),
        };
        if s.paths.is_empty() {
            s.paths.push(dir.to_string_lossy().to_string());
        }
        run_spec(f, &s, &args).unwrap()
    }

    #[test]
    fn raw_mode_lists_every_match_and_respects_gitignore() {
        let d = fixture();
        let r = run_in(d.path(), Flavor::Rg, &["--raw", "needle"]);
        let lines: Vec<&str> = r.text.lines().collect();
        assert_eq!(lines.iter().filter(|l| l.contains("big.rs:")).count(), 200);
        assert!(lines.iter().any(|l| l.contains("def.rs:2:")));
        assert!(!r.text.contains("ignored.rs"), "{}", r.text);
        // grep -r does not read .gitignore and skips binary files on stdout.
        let g = run_in(d.path(), Flavor::Grep, &["-r", "--raw", "needle"]);
        assert!(g.text.contains("ignored.rs"));
        assert!(!g.text.contains("bin.dat"));
        assert_eq!(r.exit, 0);
        assert_eq!(run_in(d.path(), Flavor::Rg, &["zzz_nothing"]).exit, 1);
    }

    #[test]
    fn compact_mode_ranks_caps_and_says_how_to_get_more() {
        let d = fixture();
        // Everything fits the default budget: no match is left out.
        let whole = run_in(d.path(), Flavor::Rg, &["needle"]);
        assert!(whole.text.len() <= DEFAULT_BUDGET, "{}", whole.text.len());
        assert!(!whole.text.contains("--budget"), "{}", whole.text);
        assert!(whole.text.lines().count() > 200, "{}", whole.text);
        let r = run_in(d.path(), Flavor::Rg, &["--budget", "1500", "needle"]);
        assert!(r.text.len() <= 1900, "{} bytes", r.text.len());
        let first = r.text.lines().next().unwrap();
        assert!(
            first.ends_with("src/def.rs"),
            "definition file first: {}",
            r.text
        );
        assert!(r.text.contains("+"), "{}", r.text);
        assert!(r.text.contains("--budget 32000"), "{}", r.text);
        let all = run_in(d.path(), Flavor::Rg, &["--all", "needle"]);
        assert!(all.text.lines().count() > 20);
        let l = run_in(d.path(), Flavor::Rg, &["-l", "needle"]);
        assert!(l.text.lines().next().unwrap().ends_with("src/def.rs"));
        let c = run_in(d.path(), Flavor::Rg, &["-c", "needle"]);
        assert!(c.text.contains("big.rs:200"));
    }

    #[test]
    fn keep_top_shows_every_match_of_the_first_files_and_trims_the_rest() {
        let d = fixture();
        // Past the budget src/big.rs (200 matches) is capped.
        let r = run_in(d.path(), Flavor::Rg, &["--budget", "1500", "needle"]);
        assert!(!r.text.contains(" 150: let v149"), "{}", r.text);
        // --keep-top 2: def.rs and big.rs show every matching line, even
        // past the budget; only later files are trimmed.
        let r = run_in(
            d.path(),
            Flavor::Rg,
            &["--budget", "1500", "--keep-top", "2", "-C1", "needle"],
        );
        for i in [0usize, 99, 149, 199] {
            let want = format!(" {}: let v{i} = needle_{i};", i + 1);
            assert!(r.text.contains(&want), "{want} missing:\n{}", r.text);
        }
        assert!(!r.text.contains("big.rs\n +"), "{}", r.text);
        // The flag is not passed to a real rg on fallback.
        assert!(matches!(
            parse_args(Flavor::Rg, &a(&["--keep-top", "3", "x"])),
            Parsed::Spec(s) if s.keep_top == 3
        ));
    }

    #[test]
    fn context_lines_use_rg_separators() {
        let d = fixture();
        let r = run_in(d.path(), Flavor::Rg, &["-C1", "fn needle_main"]);
        assert!(r.text.contains(" 1- // x"), "{}", r.text);
        assert!(r.text.contains(" 2: pub fn needle_main"), "{}", r.text);
    }
}
