//! Shell guard for the Claude Code PreToolUse Bash hook: a wait loop whose
//! `pgrep -f` / `pkill -f` pattern matches its own shell can never end.
//!
//! Claude Code runs a Bash command as `bash -c "<the whole command>"` (the
//! command sits in an `eval '…'`, each `'` written `'"'"'`), so
//! `while pgrep -f "run.sh --agent" >/dev/null; do sleep 30; done` finds its
//! own shell and loops forever, and `pkill -f PAT; rest` kills its own shell
//! before `rest` runs. On 2026-12-09 one session's agents sent 25 such loops;
//! 21 shells were found still sleeping, for up to 14 hours.
//!
//! The check is text only (no node, no index). Each pattern is compiled as the
//! POSIX extended regex pgrep uses ([`crate::tinygrep::posix_to_rust`]) and
//! tested against the command's own text. A self-matching pattern in a
//! `while`/`until` loop is rewritten to the bracket form (`[r]un.sh`: the same
//! processes, but not this command) or, when brackets cannot help, denied with
//! a one-line reason. A one-shot `pkill -f` or a `$(pgrep -f …)` that feeds
//! `tail --pid` / `kill -0` is rewritten when safe and never denied. Every
//! other command passes untouched.
//!
//! This is a line-for-line port of `shellGuard` in
//! `packaging/npm/xerj/lib/hook.cjs`; both run against the same fixtures
//! (`packaging/npm/xerj/test/fixtures/shell-guard-2026-12-09.json`).
use regex::Regex;
use std::sync::OnceLock;

const MAX: usize = 16 * 1024;
const HINT: &str = "wait on a PID instead: `P=$(pgrep -of '[x]yz'); while kill -0 $P 2>/dev/null; do sleep 10; done`, or `$!` from the command you started";

/// What to do with a Bash command.
#[derive(Debug, PartialEq, Eq)]
pub enum Guard {
    /// Run this command instead; `note` says why.
    Rewrite { command: String, note: String },
    /// Refuse, with this one-line reason.
    Deny(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quote {
    Single,
    Double,
    Plain,
    Mixed,
}

#[derive(Clone, Debug)]
struct Word {
    value: String,
    start: usize,
    end: usize,
    quote: Quote,
    expands: bool,
}

#[derive(Clone, Debug)]
struct Call {
    prog: &'static str,
    at: usize,
    word: Word,
    ci: bool,
    subst: bool,
    looping: bool,
}

/// What the guarded shell's own argv looks like.
fn self_texts(cmd: &str) -> [String; 2] {
    [
        format!("/bin/bash -c {cmd}"),
        format!("eval '{}'", cmd.replace('\'', "'\"'\"'")),
    ]
}

fn ere_test(pattern: &str, text: &str, ci: bool) -> Option<bool> {
    let src = crate::tinygrep::posix_to_rust(pattern, true)?;
    let re = regex::RegexBuilder::new(&src)
        .case_insensitive(ci)
        .size_limit(1 << 20)
        .build()
        .ok()?;
    Some(re.is_match(text))
}

/// One shell word from byte offset `i`: value, raw span and quoting.
fn shell_word(cmd: &[u8], mut i: usize) -> Option<Word> {
    while i < cmd.len() && matches!(cmd[i], b' ' | b'\t') {
        i += 1;
    }
    let start = i;
    let mut value = Vec::new();
    let (mut single, mut double, mut plain, mut expands) = (false, false, false, false);
    while i < cmd.len() {
        let c = cmd[i];
        match c {
            b'\'' => {
                let e = i + 1 + cmd[i + 1..].iter().position(|&b| b == b'\'')?;
                value.extend_from_slice(&cmd[i + 1..e]);
                single = true;
                i = e + 1;
            }
            b'"' => {
                let mut j = i + 1;
                while j < cmd.len() && cmd[j] != b'"' {
                    if cmd[j] == b'\\' && j + 1 < cmd.len() {
                        j += 1;
                        value.push(cmd[j]);
                        expands = true;
                        j += 1;
                        continue;
                    }
                    if matches!(cmd[j], b'$' | b'`') {
                        expands = true;
                    }
                    value.push(cmd[j]);
                    j += 1;
                }
                if j >= cmd.len() {
                    return None;
                }
                double = true;
                i = j + 1;
            }
            b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' => break,
            b'\\' => {
                if let Some(&n) = cmd.get(i + 1) {
                    value.push(n);
                }
                i += 2;
                plain = true;
                expands = true;
            }
            _ => {
                if matches!(c, b'$' | b'`' | b'*' | b'?' | b'[' | b'{' | b'~') {
                    expands = true;
                }
                value.push(c);
                plain = true;
                i += 1;
            }
        }
    }
    if i == start {
        return None;
    }
    let quote = match (single, double, plain) {
        (true, false, false) => Quote::Single,
        (false, true, false) => Quote::Double,
        (false, false, true) => Quote::Plain,
        _ => Quote::Mixed,
    };
    Some(Word {
        value: String::from_utf8_lossy(&value).into_owned(),
        start,
        end: i.min(cmd.len()),
        quote,
        expands,
    })
}

/// Is byte offset `at` inside a quoted string of the top-level command?
fn quoted_at(cmd: &[u8], at: usize) -> bool {
    let mut q: Option<u8> = None;
    let mut i = 0;
    while i < at.min(cmd.len()) {
        let c = cmd[i];
        match q {
            Some(b'\'') => {
                if c == b'\'' {
                    q = None;
                }
            }
            Some(_) => {
                if c == b'\\' {
                    i += 1;
                } else if c == b'"' {
                    q = None;
                }
            }
            None => {
                if c == b'\\' {
                    i += 1;
                } else if c == b'\'' || c == b'"' {
                    q = Some(c);
                }
            }
        }
        i += 1;
    }
    q.is_some()
}

fn pgrep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(^|[\s;&|(){}!`'"$])((?:/[\w./-]*/)?(pgrep|pkill))[ \t]"#).expect("static")
    })
}

fn is_long_arg(v: &str) -> bool {
    matches!(
        v,
        "--delimiter"
            | "--pgroup"
            | "--group"
            | "--parent"
            | "--session"
            | "--terminal"
            | "--euid"
            | "--uid"
            | "--pidfile"
            | "--signal"
            | "--ns"
            | "--nslist"
            | "--runstates"
            | "--older"
            | "--env"
            | "--cgroup"
    )
}

/// Every `pgrep`/`pkill` with `-f`, and its pattern word.
fn pgrep_calls(cmd: &str) -> Vec<Call> {
    let b = cmd.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(m) = pgrep_re().captures_at(cmd, from) {
        let lead = m.get(1).expect("group");
        let prog_m = m.get(2).expect("group");
        let prog = if &m[3] == "pkill" { "pkill" } else { "pgrep" };
        let at = prog_m.start();
        from = prog_m.end();
        let (mut full, mut ci, mut word) = (false, false, None);
        let mut i = prog_m.end();
        for _ in 0..32 {
            let Some(w) = shell_word(b, i) else { break };
            i = w.end;
            let v = w.value.as_str();
            if v == "--" {
                word = shell_word(b, i);
                break;
            }
            if v == "--full" {
                full = true;
                continue;
            }
            if v == "--ignore-case" {
                ci = true;
                continue;
            }
            if v.starts_with("--") {
                if is_long_arg(v) {
                    match shell_word(b, i) {
                        Some(a) => i = a.end,
                        None => break,
                    }
                }
                continue;
            }
            // pkill -9 / -TERM / -SIGKILL
            if v.len() > 1
                && v.starts_with('-')
                && (v[1..]
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                    || v.starts_with("-SIG"))
            {
                continue;
            }
            if v.len() > 1 && v.starts_with('-') {
                let flags: Vec<char> = v[1..].chars().collect();
                for (k, f) in flags.iter().enumerate() {
                    match f {
                        'f' => full = true,
                        'i' => ci = true,
                        'd' | 'g' | 'G' | 'P' | 's' | 't' | 'u' | 'U' | 'F' | 'r' | 'O' => {
                            if k == flags.len() - 1 {
                                if let Some(a) = shell_word(b, i) {
                                    i = a.end;
                                }
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                continue;
            }
            word = Some(w);
            break;
        }
        if let (true, Some(word)) = (full, word) {
            let subst = lead.as_str() == "(" && lead.start() > 0 && b[lead.start() - 1] == b'$';
            out.push(Call {
                prog,
                at,
                word,
                ci,
                subst,
                looping: false,
            });
        }
    }
    out
}

fn loop_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(^|[\s;&|(){}!'"])(while|until|for|select|done)"#).expect("static")
    })
}

/// `[start, end)` byte spans of while/until loops (keyword .. its `done`),
/// quote-blind so a loop inside `timeout 600 sh -c '…'` counts too.
fn loop_spans(cmd: &str) -> Vec<(usize, usize)> {
    let b = cmd.as_bytes();
    let mut stack: Vec<(&str, usize)> = Vec::new();
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(m) = loop_re().captures_at(cmd, from) {
        let kw = m.get(2).expect("group");
        from = kw.end();
        let next_ok = b.get(kw.end()).is_none_or(|c| {
            matches!(
                c,
                b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'(' | b')' | b'\'' | b'"'
            )
        });
        if !next_ok {
            continue;
        }
        if kw.as_str() == "done" {
            if let Some((k, at)) = stack.pop() {
                if k == "while" || k == "until" {
                    spans.push((at, kw.start()));
                }
            }
        } else {
            let k = match kw.as_str() {
                "while" => "while",
                "until" => "until",
                _ => "other",
            };
            stack.push((k, kw.start()));
        }
    }
    spans
}

fn heredoc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"<<(-?)[ \t]*(?:'([A-Za-z_][A-Za-z0-9_]*)'|"([A-Za-z_][A-Za-z0-9_]*)"|([A-Za-z_][A-Za-z0-9_]*))"#)
            .expect("static")
    })
}

/// Heredoc bodies are data, not commands: blank them, keeping every offset.
fn mask_heredocs(cmd: &str) -> String {
    let mut out = cmd.as_bytes().to_vec();
    let mut from = 0;
    while let Some(m) = heredoc_re().captures_at(cmd, from) {
        let all = m.get(0).expect("group");
        let dash = !m[1].is_empty();
        let delim = m
            .get(2)
            .or_else(|| m.get(3))
            .or_else(|| m.get(4))
            .expect("one alternative")
            .as_str();
        let Some(nl) = cmd[all.start()..].find('\n').map(|n| all.start() + n) else {
            break;
        };
        let body = nl + 1;
        let mut end = cmd.len();
        let mut off = body;
        for line in cmd[body..].split('\n') {
            let l = if dash {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if l == delim {
                end = off;
                break;
            }
            off += line.len() + 1;
        }
        for c in &mut out[body..end] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
        from = end.max(all.end());
        if from >= cmd.len() {
            break;
        }
    }
    // Only ASCII bytes were replaced by ASCII, and whole multi-byte
    // sequences inside the body were all replaced, so this stays UTF-8.
    String::from_utf8(out).unwrap_or_else(|_| cmd.to_string())
}

/// `run.sh --agent` -> `[r]un.sh --agent`: the first literal character of
/// each alternative becomes a one-character bracket expression.
/// `{n}`, `{n,}`, `{n,m}` at the start of the rest of a pattern.
fn quantifier_re() -> &'static Regex {
    static Q: OnceLock<Regex> = OnceLock::new();
    Q.get_or_init(|| Regex::new(r"^\{\d*(,\d*)?\}").expect("static"))
}

fn bracket_pattern(p: &str) -> Option<String> {
    let chars: Vec<char> = p.chars().collect();
    let mut out = String::with_capacity(p.len() + 8);
    let (mut want, mut changed) = (true, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            out.push(c);
            if let Some(&n) = chars.get(i + 1) {
                out.push(n);
            }
            i += 2;
            want = false;
            continue;
        }
        if c == '[' {
            let from = if chars.get(i + 1) == Some(&']') {
                i + 2
            } else {
                i + 1
            };
            let j = from + chars.get(from..)?.iter().position(|&d| d == ']')?;
            out.extend(&chars[i..=j]);
            i = j + 1;
            want = false;
            continue;
        }
        if c == '|' {
            out.push(c);
            want = true;
            i += 1;
            continue;
        }
        if c == '{' {
            let rest: String = chars[i..].iter().collect();
            if let Some(m) = quantifier_re().find(&rest) {
                out.push_str(m.as_str());
                i += m.as_str().chars().count();
                continue;
            }
        }
        if want && !".[]()|*+?{}^$\\".contains(c) {
            out.push('[');
            out.push(c);
            out.push(']');
            want = false;
            changed = true;
            i += 1;
            continue;
        }
        if want && c != '(' && c != '^' {
            want = false;
        }
        out.push(c);
        i += 1;
    }
    changed.then_some(out)
}

/// The calls that cannot work (see the module comment).
fn self_matches(cmd: &str) -> Vec<Call> {
    let texts = self_texts(cmd);
    let code = mask_heredocs(cmd);
    let loops = loop_spans(&code);
    static WAITS: OnceLock<Regex> = OnceLock::new();
    let waits = WAITS
        .get_or_init(|| Regex::new(r"--pid[= ]|\bkill -0\b").expect("static"))
        .is_match(&code);
    let mut bad = Vec::new();
    for mut call in pgrep_calls(&code) {
        let pat = call.word.value.as_str();
        if pat.is_empty() || (call.word.expands && call.word.quote != Quote::Single) {
            continue; // `$VAR`, globs: the text is not known
        }
        let looping = loops.iter().any(|&(a, b)| a < call.at && call.at < b);
        let soft = call.prog == "pkill" || (waits && call.subst);
        if !looping && !soft {
            continue; // a one-shot pgrep: allowed
        }
        if !texts
            .iter()
            .any(|t| ere_test(pat, t, call.ci) == Some(true))
        {
            continue;
        }
        call.looping = looping;
        bad.push(call);
    }
    bad
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// `None`: let the command run untouched.
pub fn check(cmd: &str) -> Option<Guard> {
    if cmd.is_empty() || cmd.len() > MAX || !(cmd.contains("pgrep") || cmd.contains("pkill")) {
        return None;
    }
    let bad = self_matches(cmd);
    if bad.is_empty() {
        return None;
    }
    let b = bad.iter().find(|c| c.looping).unwrap_or(&bad[0]);
    let why = if b.looping {
        "the wait loop could never end"
    } else {
        "pkill would kill this shell"
    };
    // Rewrite every offending pattern to its bracket form, back to front.
    let bytes = cmd.as_bytes();
    let mut order: Vec<&Call> = bad.iter().collect();
    order.sort_by_key(|c| std::cmp::Reverse(c.word.start));
    let mut next = Some(cmd.to_string());
    for call in order {
        let w = &call.word;
        let raw = bracket_pattern(&w.value).and_then(|nb| {
            if quoted_at(bytes, call.at) {
                None
            } else if matches!(w.quote, Quote::Single | Quote::Plain) && !nb.contains('\'') {
                Some(format!("'{nb}'"))
            } else if w.quote == Quote::Double && !nb.contains(['$', '`', '"', '\\']) {
                Some(format!("\"{nb}\""))
            } else {
                None
            }
        });
        next = match (next, raw) {
            (Some(n), Some(raw)) => Some(format!("{}{}{}", &n[..w.start], raw, &n[w.end..])),
            _ => None,
        };
    }
    // Accept the rewrite only when nothing in the new command matches itself.
    if let Some(next) = next.filter(|n| self_matches(n).is_empty()) {
        let mut pats: Vec<String> = Vec::new();
        for c in &bad {
            let p = json_str(&c.word.value);
            if !pats.contains(&p) {
                pats.push(p);
            }
        }
        return Some(Guard::Rewrite {
            command: next,
            note: format!(
                "xerj shell guard: {} -f {} matched this command's own shell (Claude Code runs it as bash -c \"<command>\"), so {why}. The pattern now starts with a one-character bracket ([x]yz): same processes, but not this command.",
                b.prog,
                pats.join(", ")
            ),
        });
    }
    if !bad.iter().any(|c| c.looping) {
        return None; // soft cases are never denied
    }
    Some(Guard::Deny(format!(
        "xerj shell guard: `{} -f {}` matches this command's own text (Claude Code runs it as bash -c \"<command>\"), so {why}. Write the pattern as '[x]yz' (first character in brackets), or {HINT}.",
        b.prog,
        json_str(&b.word.value)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn fixtures() -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../packaging/npm/xerj/test/fixtures/shell-guard-2026-12-09.json");
        serde_json::from_slice(&std::fs::read(path).expect("shared fixture")).unwrap()
    }

    fn outcome(g: &Option<Guard>) -> &'static str {
        match g {
            None => "allow",
            Some(Guard::Rewrite { .. }) => "rewrite",
            Some(Guard::Deny(_)) => "deny",
        }
    }

    #[test]
    fn named_stuck_loops_are_rewritten() {
        assert_eq!(
            check(r#"until ! pgrep -f "cargo build --release -p xerj-server" >/dev/null; do sleep 10; done; tail -3 build1.log"#),
            Some(Guard::Rewrite {
                command: r#"until ! pgrep -f "[c]argo build --release -p xerj-server" >/dev/null; do sleep 10; done; tail -3 build1.log"#.into(),
                note: r#"xerj shell guard: pgrep -f "cargo build --release -p xerj-server" matched this command's own shell (Claude Code runs it as bash -c "<command>"), so the wait loop could never end. The pattern now starts with a one-character bracket ([x]yz): same processes, but not this command."#.into(),
            })
        );
        let Some(Guard::Rewrite { command, .. }) =
            check(r#"while pgrep -f "run.sh --agent claude-opus" >/dev/null; do sleep 30; done"#)
        else {
            panic!("not rewritten")
        };
        assert_eq!(
            command,
            r#"while pgrep -f "[r]un.sh --agent claude-opus" >/dev/null; do sleep 30; done"#
        );
    }

    /// Same fixtures, same answers as the Node hook (test/shellguard.test.cjs).
    #[test]
    fn agrees_with_the_node_hook_on_every_recorded_command() {
        let f = fixtures();
        let loops = f["stuck_loops"].as_array().unwrap();
        assert_eq!(loops.len(), 25);
        for (set, deny_ok) in [(loops, true), (f["other"].as_array().unwrap(), false)] {
            for case in set {
                let cmd = case["command"].as_str().unwrap();
                let g = check(cmd);
                assert_eq!(outcome(&g), case["expect"].as_str().unwrap(), "{cmd}");
                if let Some(Guard::Rewrite { command, .. }) = &g {
                    assert_eq!(command, case["rewritten"].as_str().unwrap(), "{cmd}");
                    assert!(self_matches(command).is_empty());
                }
                if let Some(Guard::Deny(why)) = &g {
                    assert!(deny_ok, "{cmd}");
                    assert!(why.contains("kill -0 $P") && !why.contains('\n'));
                }
            }
        }
    }

    #[test]
    fn negatives_pass_untouched() {
        for c in [
            "while pgrep -f '[r]un.sh --agent' >/dev/null; do sleep 30; done",
            "pgrep -f '[r]un.sh'",
            "while kill -0 $P 2>/dev/null; do sleep 5; done",
            "pgrep -af foo | wc -l",
            "while pgrep sleep >/dev/null; do sleep 1; done",
            r#"while pgrep -f "$PAT" >/dev/null; do sleep 1; done"#,
            "python3 - <<'EOF'\nprint('while pgrep -f \"run.sh\"; do sleep 1; done')\nEOF",
            r#"for p in $(pgrep -f "old-job"); do kill $p; done"#,
            "until curl -sf localhost:9200; do sleep 1; done",
            "ls -la",
        ] {
            assert_eq!(check(c), None, "{c}");
        }
    }

    #[test]
    fn alternation_nesting_case_and_pkill() {
        let r = |c: &str| match check(c) {
            Some(Guard::Rewrite { command, .. }) => command,
            other => panic!("{c}: {other:?}"),
        };
        assert_eq!(
            r(r#"while pgrep -f "cargo build -p a|cargo test -p b" >/dev/null; do sleep 10; done"#),
            r#"while pgrep -f "[c]argo build -p a|[c]argo test -p b" >/dev/null; do sleep 10; done"#
        );
        assert!(matches!(
            check(r#"timeout 600 sh -c 'until ! pgrep -f "foo bar"; do sleep 1; done'"#),
            Some(Guard::Deny(_))
        ));
        assert_eq!(
            r(r#"while pgrep -if "RUN.SH" >/dev/null; do sleep 1; done"#),
            r#"while pgrep -if "[R]UN.SH" >/dev/null; do sleep 1; done"#
        );
        assert_eq!(
            r("while pgrep -f sim_fetch.py >/dev/null; do sleep 5; done"),
            "while pgrep -f '[s]im_fetch.py' >/dev/null; do sleep 5; done"
        );
        assert!(matches!(
            check(r#"while pgrep -f "make all" >/dev/null; do sleep 1; done; make all"#),
            Some(Guard::Deny(_))
        ));
        assert_eq!(
            r(r#"pkill -f "my-server --port 1"; sleep 1"#),
            r#"pkill -f "[m]y-server --port 1"; sleep 1"#
        );
        assert_eq!(
            check(r#"pkill -f "my-server --port 1"; my-server --port 1 &"#),
            None
        );
        assert_eq!(
            bracket_pattern("^(cargo|rustc) x").as_deref(),
            Some("^([c]argo|[r]ustc) x")
        );
        assert_eq!(bracket_pattern(".*"), None);
    }
}
