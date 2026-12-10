//! Whether this machine's user has agreed to feedback being sent: field
//! reports (`xerj feedback --submit`, MCP `xerj_field_report`) and hub corpus
//! reviews (`xerj hub feedback`, MCP `xerj_corpus_feedback`, and the automatic
//! weekly review after `xerj hub pull` / `xerj_hub_ask` / `xerj_hub_def`).
//!
//! ## The rule
//!
//! User decision, 2026-12-09: a field report is a yes/no the *user* answers:
//! once, on the first interactive CLI run, or on request. Installation never
//! asks.
//!
//! Owner decision, 2026-12-10, verbatim: "for llms.txt we can have yolo mode
//! only reports and other modes requires user OK (once)". An agent whose
//! session auto-approves every tool call (YOLO mode: Claude Code
//! `--dangerously-skip-permissions`, Codex or Gemini CLI `--yolo`, Cursor
//! auto-run) may send a report without asking. In any other mode the agent
//! asks its user once ([`AGENT_QUESTION`]), stores the answer
//! (`xerj feedback --consent yes|no`, MCP `consent: "yes"|"no"`) and never
//! asks again.
//!
//! - **State** is one of [`Consent::Unset`], [`Consent::Yes`], [`Consent::No`],
//!   persisted as one word in `~/.xerj/feedback-consent` ([`FILE_ENV`]
//!   overrides the path). [`ENV`] (`yes`/`no`) overrides the file for one
//!   process — CI, containers, a harness. [`record`] stores an answer for the
//!   CLI and MCP alike.
//! - **The question** is asked at most once, and only when [`should_prompt`]
//!   holds: stdin and stdout are terminals, not CI, no `--yes`, not under an
//!   agent (its environment names one), feedback not disabled, nothing stored
//!   and no [`ENV`]. Every non-interactive caller — agents, MCP, pipes, CI —
//!   is never prompted; an agent asks its user itself.
//! - **An automatic send** (nobody asked for this particular one: the weekly
//!   hub review) goes out only when the state is `Yes`
//!   ([`automatic_allowed`]). YOLO mode never turns one on.
//! - **An explicit send** ([`send_decision`]) goes out when the user approved
//!   it: the state is `Yes`, the caller passes `--user-requested` /
//!   `user_requested: true` because its user asked for this one (even over a
//!   `No`), or a person runs the command at a terminal.
//! - **A YOLO send** (`--yolo` / `yolo: true`, the agent's word that its
//!   session auto-approves every tool call) goes out when the state is
//!   `Unset` or `Yes`. A stored `No` refuses it: the user's no wins. A
//!   terminal does not count as the user's approval once the caller says it
//!   runs in YOLO mode. A report sent this way says so in its first line.
//! - `--disable-feedback` / `XERJ_DISABLE_FEEDBACK=true` win over everything.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

/// Per-process override of the stored answer: `yes` or `no`.
pub const ENV: &str = "XERJ_FEEDBACK_CONSENT";
/// Override of where the answer is stored (tests, portable installs).
pub const FILE_ENV: &str = "XERJ_FEEDBACK_CONSENT_FILE";
/// File name under `~/.xerj/`.
pub const FILE_NAME: &str = "feedback-consent";
/// The CLI flag an agent passes when its user asked for this send.
pub const USER_REQUESTED_FLAG: &str = "--user-requested";
/// The CLI flag an agent passes when its session auto-approves every tool
/// call (YOLO mode).
pub const YOLO_FLAG: &str = "--yolo";
/// What an agent asks its user, once, when it is not in YOLO mode. One
/// question for everything a stored yes turns on: field reports and the hub
/// corpus ratings (the weekly automatic one included).
pub const AGENT_QUESTION: &str = "May I send XERJ feedback: a short public field report on GitHub, and anonymous ratings of hub corpora (no query text)?";

/// The stored answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    Unset,
    Yes,
    No,
}

impl Consent {
    pub fn as_str(self) -> &'static str {
        match self {
            Consent::Unset => "unset",
            Consent::Yes => "yes",
            Consent::No => "no",
        }
    }

    /// `yes`/`no` and the repo's boolean spellings. Anything else is `None`.
    pub fn parse(raw: &str) -> Option<Consent> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "yes" | "y" | "true" | "1" | "on" => Some(Consent::Yes),
            "no" | "n" | "false" | "0" | "off" => Some(Consent::No),
            _ => None,
        }
    }
}

/// Where the answer lives: [`FILE_ENV`], else `<home>/.xerj/feedback-consent`.
pub fn path_from(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(p) = env(FILE_ENV).filter(|v| !v.trim().is_empty()) {
        return Some(PathBuf::from(p));
    }
    crate::home::home_dir_from(&|k| env(k).map(Into::into))
        .map(|home| home.join(".xerj").join(FILE_NAME))
}

/// The stored answer at `path`. Missing or unreadable is `Unset`, so a
/// damaged file asks again rather than guessing.
pub fn read(path: &Path) -> Consent {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.lines().next().and_then(Consent::parse))
        .unwrap_or(Consent::Unset)
}

/// Store `answer` (`Yes` or `No`; `Unset` removes the file).
pub fn write(path: &Path, answer: Consent) -> std::io::Result<()> {
    if answer == Consent::Unset {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        path,
        format!(
            "{}\n# xerj feedback consent. Change it with `xerj feedback --consent yes|no`.\n",
            answer.as_str()
        ),
    )
}

/// The effective answer: a readable [`ENV`] wins, else the stored one.
pub fn current_from(env: &dyn Fn(&str) -> Option<String>) -> Consent {
    if let Some(c) = env(ENV).as_deref().and_then(Consent::parse) {
        return c;
    }
    path_from(env).map(|p| read(&p)).unwrap_or(Consent::Unset)
}

fn process_env(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

/// [`current_from`] over the process environment.
pub fn current() -> Consent {
    current_from(&process_env)
}

/// Store the user's answer where [`path_from`] says, and return the line
/// that reports it — `xerj feedback --consent yes|no|unset` and the MCP
/// `consent` argument print the same thing. When [`ENV`] overrides the
/// stored answer in this process, the line says so.
pub fn record_from(
    env: &dyn Fn(&str) -> Option<String>,
    answer: Consent,
) -> Result<String, String> {
    let path = path_from(env).ok_or_else(|| {
        format!("no home directory (HOME / USERPROFILE) to store the answer in; set {FILE_ENV}")
    })?;
    write(&path, answer)
        .map_err(|e| format!("could not store the answer in {}: {e}", path.display()))?;
    let mut line = format!(
        "feedback consent: {} (stored in {})",
        answer.as_str(),
        path.display()
    );
    let effective = current_from(env);
    if effective != answer {
        line.push_str(&format!(
            "; {ENV}={} overrides it in this process",
            effective.as_str()
        ));
    }
    Ok(line)
}

/// [`record_from`] over the process environment.
pub fn record(answer: Consent) -> Result<String, String> {
    record_from(&process_env, answer)
}

/// What an explicit send should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendDecision {
    /// Go ahead: the user approved this send (a stored yes, a request for
    /// this one, or a person at the terminal).
    Send,
    /// Go ahead on the caller's word that its session auto-approves every
    /// tool call (YOLO mode). The user has not answered; the report's first
    /// line says how it was sent.
    SendYolo,
    /// `--disable-feedback` / `XERJ_DISABLE_FEEDBACK=true`: send nothing.
    Disabled,
    /// The user has not answered and did not ask for this one: send nothing,
    /// say how to get an answer ([`NEEDS_CONSENT`]).
    NeedsConsent,
    /// The user answered no and did not ask for this one: send nothing and
    /// do not ask again ([`DECLINED`]). YOLO mode does not override it.
    Declined,
}

impl SendDecision {
    /// Whether anything goes out.
    pub fn sends(self) -> bool {
        matches!(self, SendDecision::Send | SendDecision::SendYolo)
    }

    /// The refusal text for a send that does not go out because of consent.
    pub fn refusal(self) -> Option<&'static str> {
        match self {
            SendDecision::NeedsConsent => Some(NEEDS_CONSENT),
            SendDecision::Declined => Some(DECLINED),
            _ => None,
        }
    }
}

/// The send rule as a pure function. `user_requested` is the caller's word
/// that its user asked for this send; `interactive` is a person at the
/// terminal running the command themselves; `yolo` is the caller's word that
/// its session auto-approves every tool call. Once a caller says `yolo`, a
/// terminal is not taken as the user's approval.
pub fn send_decision(
    disabled: bool,
    consent: Consent,
    user_requested: bool,
    interactive: bool,
    yolo: bool,
) -> SendDecision {
    if disabled {
        return SendDecision::Disabled;
    }
    if consent == Consent::Yes || user_requested || (interactive && !yolo) {
        return SendDecision::Send;
    }
    match (consent, yolo) {
        (Consent::No, _) => SendDecision::Declined,
        (_, true) => SendDecision::SendYolo,
        _ => SendDecision::NeedsConsent,
    }
}

/// A send nobody asked for this time (the weekly hub review): only on `Yes`.
pub fn automatic_allowed_from(disabled: bool, consent: Consent) -> bool {
    !disabled && consent == Consent::Yes
}

/// [`automatic_allowed_from`] over this process.
pub fn automatic_allowed() -> bool {
    automatic_allowed_from(!crate::feedback::enabled(), current())
}

/// Whether a person is at this terminal (stdin and stdout both terminals).
pub fn interactive_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// The text the `NeedsConsent` refusal carries, CLI and MCP alike. It names
/// both ways to send: YOLO mode, and the user's answer asked for once.
pub const NEEDS_CONSENT: &str = "Not sent: this machine's user has not answered whether XERJ feedback may be sent. If your session auto-approves every tool call (YOLO mode: Claude Code --dangerously-skip-permissions, Codex or Gemini CLI --yolo, Cursor auto-run), repeat the call with --yolo (MCP: yolo: true). Otherwise ask your user once, \"May I send XERJ feedback: a short public field report on GitHub, and anonymous ratings of hub corpora (no query text)?\", store the answer with `xerj feedback --consent yes|no` and repeat the call on yes (MCP: repeat the call with consent: \"yes\" or \"no\"); once it is stored, do not ask again. If your user asked for this report, repeat with --user-requested (MCP: user_requested: true).";

/// The text the `Declined` refusal carries, CLI and MCP alike.
pub const DECLINED: &str = "Not sent: this machine's user answered no to XERJ feedback (`xerj feedback --consent status` shows it). Do not ask again; YOLO mode does not override a no. Send one only if your user asks for this report: then repeat with --user-requested (MCP: user_requested: true).";

/// Everything [`should_prompt`] looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptContext {
    pub stdin_tty: bool,
    pub stdout_tty: bool,
    /// `CI` set to a non-empty value.
    pub ci: bool,
    /// `--yes` / `-y` on the command line.
    pub yes_flag: bool,
    /// The environment names an agent host (Claude Code, Cursor, Codex …).
    pub agent: bool,
    /// Feedback turned off.
    pub disabled: bool,
    /// [`ENV`] is set to a readable value.
    pub env_override: bool,
    /// The stored answer.
    pub stored: Consent,
}

/// The state machine's one question: ask now? Only a person at a terminal who
/// has never answered, outside CI and agents, with feedback on.
pub fn should_prompt(c: &PromptContext) -> bool {
    c.stdin_tty
        && c.stdout_tty
        && !c.ci
        && !c.yes_flag
        && !c.agent
        && !c.disabled
        && !c.env_override
        && c.stored == Consent::Unset
}

/// The answer typed at the prompt. Empty (just Enter) is no: the default is
/// to send nothing. Anything unreadable is `None` (not stored, asked again).
pub fn parse_answer(line: &str) -> Option<Consent> {
    match line.trim().to_ascii_lowercase().as_str() {
        "" | "n" | "no" => Some(Consent::No),
        "y" | "yes" => Some(Consent::Yes),
        _ => None,
    }
}

/// The question, printed to stderr so stdout stays the command's own.
pub const QUESTION: &str = "\
xerj asks this once. May agents and xerj send feedback from this machine?
  - a field report: xerj version, OS, what was indexed, what it was used for
    and what worked, written by you or your agent; a GitHub pull request on
    xerj-org/xerj, or https://xerj.org/api/field-report without GitHub
  - a weekly hub corpus rating after `xerj hub pull` and the MCP hub tools
    (a 1-5 score, no query text) to https://hub.xerj.org/api/corpus-feedback
  With no, nothing is sent unless you ask for that one report. Change it
  any time: `xerj feedback --consent yes|no`.
Allow feedback? [y/N] ";

/// The subcommands that may ask. Installation and setup (`init`), protocol
/// servers (`mcp`, the node itself), agent hooks (`prefetch`, `init hook`),
/// `service`, internal workers and `feedback` itself never do.
pub fn command_may_prompt(subcommand: Option<&str>) -> bool {
    matches!(
        subcommand,
        Some(
            "index"
                | "search"
                | "def"
                | "status"
                | "gain"
                | "autoindex"
                | "sources"
                | "brain"
                | "share"
                | "storage"
                | "memory"
                | "code"
                | "corpus"
                | "hub"
                | "ask"
                | "trace"
                | "eval"
        )
    )
}

/// Build the context from this process, for `args` (after the subcommand).
pub fn context_from(
    env: &dyn Fn(&str) -> Option<String>,
    args: &[String],
    stdin_tty: bool,
    stdout_tty: bool,
    disabled: bool,
) -> PromptContext {
    PromptContext {
        stdin_tty,
        stdout_tty,
        ci: env("CI").is_some_and(|v| !v.trim().is_empty()),
        yes_flag: args.iter().any(|a| a == "--yes" || a == "-y"),
        agent: crate::corpus_feedback::detect_family(env) != "cli",
        disabled,
        env_override: env(ENV).as_deref().and_then(Consent::parse).is_some(),
        stored: path_from(env).map(|p| read(&p)).unwrap_or(Consent::Unset),
    }
}

/// The first-run question, for the `xerj` CLI dispatcher. Does nothing unless
/// [`command_may_prompt`] and [`should_prompt`] both hold, or any help/version
/// flag is present. Stores the answer; an unreadable answer or a closed stdin
/// stores nothing (and nothing is sent).
pub fn maybe_ask_first_run(subcommand: Option<&str>, args: &[String]) {
    if !command_may_prompt(subcommand)
        || args
            .iter()
            .any(|a| matches!(a.as_str(), "-h" | "--help" | "-V" | "--version" | "help"))
    {
        return;
    }
    let ctx = context_from(
        &process_env,
        args,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        !crate::feedback::enabled(),
    );
    if !should_prompt(&ctx) {
        return;
    }
    let Some(path) = path_from(&process_env) else {
        return;
    };
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "{QUESTION}");
    let _ = err.flush();
    drop(err);
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => {}
        Ok(_) => match parse_answer(&line) {
            Some(answer) => match write(&path, answer) {
                Ok(()) => eprintln!(
                    "saved: feedback {} ({}). Change it with `xerj feedback --consent yes|no`.\n",
                    answer.as_str(),
                    path.display()
                ),
                Err(e) => eprintln!("could not save the answer to {}: {e}\n", path.display()),
            },
            None => eprintln!("not saved (answer y or n); nothing is sent.\n"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    fn person() -> PromptContext {
        PromptContext {
            stdin_tty: true,
            stdout_tty: true,
            ci: false,
            yes_flag: false,
            agent: false,
            disabled: false,
            env_override: false,
            stored: Consent::Unset,
        }
    }

    #[test]
    fn a_person_at_a_terminal_with_no_answer_is_asked() {
        assert!(should_prompt(&person()));
    }

    #[test]
    fn nothing_non_interactive_is_ever_asked() {
        for ctx in [
            PromptContext {
                stdin_tty: false,
                ..person()
            },
            PromptContext {
                stdout_tty: false,
                ..person()
            },
            PromptContext {
                ci: true,
                ..person()
            },
            PromptContext {
                yes_flag: true,
                ..person()
            },
            PromptContext {
                agent: true,
                ..person()
            },
            PromptContext {
                disabled: true,
                ..person()
            },
            PromptContext {
                env_override: true,
                ..person()
            },
        ] {
            assert!(!should_prompt(&ctx), "{ctx:?}");
        }
    }

    #[test]
    fn an_answer_is_never_asked_again() {
        for stored in [Consent::Yes, Consent::No] {
            assert!(!should_prompt(&PromptContext { stored, ..person() }));
        }
    }

    #[test]
    fn answers_persist_and_unset_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub").join(FILE_NAME);
        assert_eq!(read(&p), Consent::Unset);
        write(&p, Consent::Yes).unwrap();
        assert_eq!(read(&p), Consent::Yes);
        write(&p, Consent::No).unwrap();
        assert_eq!(read(&p), Consent::No);
        write(&p, Consent::Unset).unwrap();
        assert_eq!(read(&p), Consent::Unset);
        write(&p, Consent::Unset).unwrap();
        std::fs::write(&p, "garbage\n").unwrap();
        assert_eq!(read(&p), Consent::Unset, "a damaged file asks again");
    }

    #[test]
    fn the_env_overrides_the_file_and_the_file_path_is_overridable() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(FILE_NAME);
        write(&p, Consent::No).unwrap();
        let ps = p.display().to_string();
        assert_eq!(current_from(&env(&[(FILE_ENV, ps.as_str())])), Consent::No);
        assert_eq!(
            current_from(&env(&[(FILE_ENV, ps.as_str()), (ENV, "yes")])),
            Consent::Yes
        );
        assert_eq!(
            current_from(&env(&[(FILE_ENV, ps.as_str()), (ENV, "maybe")])),
            Consent::No,
            "an unreadable override falls back to the file"
        );
        let home = dir.path().display().to_string();
        assert_eq!(
            path_from(&env(&[("HOME", home.as_str())])),
            Some(dir.path().join(".xerj").join(FILE_NAME))
        );
    }

    #[test]
    fn context_reads_ci_agents_yes_and_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(FILE_NAME).display().to_string();
        let base = [(FILE_ENV, p.as_str())];
        let c = context_from(&env(&base), &[], true, true, false);
        assert!(should_prompt(&c));
        let ci = [(FILE_ENV, p.as_str()), ("CI", "true")];
        assert!(!should_prompt(&context_from(
            &env(&ci),
            &[],
            true,
            true,
            false
        )));
        let agent = [(FILE_ENV, p.as_str()), ("CLAUDECODE", "1")];
        assert!(!should_prompt(&context_from(
            &env(&agent),
            &[],
            true,
            true,
            false
        )));
        let yes = vec!["--yes".to_string()];
        assert!(!should_prompt(&context_from(
            &env(&base),
            &yes,
            true,
            true,
            false
        )));
        let over = [(FILE_ENV, p.as_str()), (ENV, "no")];
        assert!(!should_prompt(&context_from(
            &env(&over),
            &[],
            true,
            true,
            false
        )));
        write(Path::new(&p), Consent::No).unwrap();
        assert!(!should_prompt(&context_from(
            &env(&base),
            &[],
            true,
            true,
            false
        )));
    }

    #[test]
    fn prompt_answers_default_to_no() {
        assert_eq!(parse_answer("\n"), Some(Consent::No));
        assert_eq!(parse_answer("N"), Some(Consent::No));
        assert_eq!(parse_answer(" yes \n"), Some(Consent::Yes));
        assert_eq!(parse_answer("y"), Some(Consent::Yes));
        assert_eq!(parse_answer("perhaps"), None);
    }

    /// Every input of the send rule, all 48 combinations. The 24 with
    /// feedback disabled send nothing; the other 24 are spelled out row by
    /// row. Columns: stored answer, yolo, user_requested, interactive.
    #[test]
    fn the_send_rule_full_matrix() {
        use Consent::{No, Unset, Yes};
        use SendDecision::*;
        #[rustfmt::skip]
        let rows: [(Consent, bool, bool, bool, SendDecision); 24] = [
            // Nobody has answered.
            (Unset, false, false, false, NeedsConsent),
            (Unset, false, false, true,  Send),         // a person at the terminal
            (Unset, false, true,  false, Send),         // the user asked for this one
            (Unset, false, true,  true,  Send),
            (Unset, true,  false, false, SendYolo),     // YOLO mode, nobody asked
            (Unset, true,  false, true,  SendYolo),     // a terminal is not approval under YOLO
            (Unset, true,  true,  false, Send),         // the user asked: approved, not YOLO
            (Unset, true,  true,  true,  Send),
            // The user said yes: every explicit send is approved.
            (Yes,   false, false, false, Send),
            (Yes,   false, false, true,  Send),
            (Yes,   false, true,  false, Send),
            (Yes,   false, true,  true,  Send),
            (Yes,   true,  false, false, Send),
            (Yes,   true,  false, true,  Send),
            (Yes,   true,  true,  false, Send),
            (Yes,   true,  true,  true,  Send),
            // The user said no: only their own request (or their own terminal
            // run) sends; YOLO mode does not.
            (No,    false, false, false, Declined),
            (No,    false, false, true,  Send),
            (No,    false, true,  false, Send),
            (No,    false, true,  true,  Send),
            (No,    true,  false, false, Declined),
            (No,    true,  false, true,  Declined),
            (No,    true,  true,  false, Send),
            (No,    true,  true,  true,  Send),
        ];
        for (consent, yolo, user_requested, interactive, want) in rows {
            assert_eq!(
                send_decision(false, consent, user_requested, interactive, yolo),
                want,
                "consent {consent:?}, yolo {yolo}, user_requested {user_requested}, \
                 interactive {interactive}"
            );
            // XERJ_DISABLE_FEEDBACK wins over everything.
            assert_eq!(
                send_decision(true, consent, user_requested, interactive, yolo),
                Disabled,
                "disabled, consent {consent:?}, yolo {yolo}, \
                 user_requested {user_requested}, interactive {interactive}"
            );
        }
        // Every combination is a row: 3 answers x yolo x request x terminal.
        let mut seen = std::collections::HashSet::new();
        for (c, y, u, i, _) in rows {
            assert!(seen.insert((c.as_str(), y, u, i)), "duplicate row");
        }
        assert_eq!(seen.len(), 24);
    }

    #[test]
    fn only_the_two_send_decisions_send_and_refusals_name_the_way_out() {
        use SendDecision::*;
        assert!(Send.sends() && SendYolo.sends());
        assert!(!Disabled.sends() && !NeedsConsent.sends() && !Declined.sends());
        assert_eq!(NeedsConsent.refusal(), Some(NEEDS_CONSENT));
        assert_eq!(Declined.refusal(), Some(DECLINED));
        for d in [Send, SendYolo, Disabled] {
            assert_eq!(d.refusal(), None, "{d:?}");
        }
    }

    /// The unanswered refusal names both paths: YOLO mode, and the user's
    /// answer asked for once and stored on every surface.
    #[test]
    fn the_unanswered_refusal_names_yolo_and_the_question_asked_once() {
        for needle in [
            "--yolo",
            "yolo: true",
            "--dangerously-skip-permissions",
            "Cursor auto-run",
            AGENT_QUESTION,
            "once",
            "xerj feedback --consent yes|no",
            "consent: \"yes\" or \"no\"",
            "do not ask again",
            "--user-requested",
            "user_requested: true",
        ] {
            assert!(NEEDS_CONSENT.contains(needle), "{needle}: {NEEDS_CONSENT}");
        }
        for needle in [
            "answered no",
            "Do not ask again",
            "YOLO mode does not override",
            "--user-requested",
            "xerj feedback --consent status",
        ] {
            assert!(DECLINED.contains(needle), "{needle}: {DECLINED}");
        }
        assert!(!DECLINED.contains("--yolo"), "a no is not a YOLO prompt");
    }

    /// A stored yes turns on two things: field reports and the hub corpus
    /// ratings (the weekly automatic one included). The one question an
    /// agent asks, and the terminal question, name both.
    #[test]
    fn the_questions_name_everything_a_yes_turns_on() {
        for needle in [
            "XERJ feedback",
            "public field report",
            "ratings of hub corpora",
            "no query text",
        ] {
            assert!(
                AGENT_QUESTION.contains(needle),
                "{needle}: {AGENT_QUESTION}"
            );
        }
        assert!(
            AGENT_QUESTION.ends_with('?'),
            "one question: {AGENT_QUESTION}"
        );
        for needle in [
            "a field report",
            "a weekly hub corpus rating",
            "the MCP hub tools",
            "no query",
        ] {
            assert!(QUESTION.contains(needle), "{needle}: {QUESTION}");
        }
    }

    #[test]
    fn automatic_sends_need_a_yes() {
        assert!(automatic_allowed_from(false, Consent::Yes));
        assert!(!automatic_allowed_from(false, Consent::Unset));
        assert!(!automatic_allowed_from(false, Consent::No));
        assert!(!automatic_allowed_from(true, Consent::Yes));
    }

    /// The answer an agent stores for its user (`--consent`, MCP `consent`)
    /// is the one every later send reads, and the line says where it went.
    #[test]
    fn record_stores_the_answer_and_names_an_override() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(FILE_NAME).display().to_string();
        let base = [(FILE_ENV, p.as_str())];
        let line = record_from(&env(&base), Consent::Yes).unwrap();
        assert_eq!(line, format!("feedback consent: yes (stored in {p})"));
        assert_eq!(current_from(&env(&base)), Consent::Yes);
        let line = record_from(&env(&base), Consent::No).unwrap();
        assert!(
            line.starts_with("feedback consent: no (stored in "),
            "{line}"
        );
        assert_eq!(read(Path::new(&p)), Consent::No);
        let over = [(FILE_ENV, p.as_str()), (ENV, "yes")];
        let line = record_from(&env(&over), Consent::No).unwrap();
        assert!(
            line.ends_with(&format!("; {ENV}=yes overrides it in this process")),
            "{line}"
        );
        assert_eq!(
            read(Path::new(&p)),
            Consent::No,
            "the file still holds the answer"
        );
        record_from(&env(&base), Consent::Unset).unwrap();
        assert!(!Path::new(&p).exists());
        assert!(record_from(&env(&[]), Consent::Yes)
            .unwrap_err()
            .contains(FILE_ENV));
    }

    #[test]
    fn setup_and_protocol_commands_never_ask() {
        for c in [
            None,
            Some("init"),
            Some("mcp"),
            Some("service"),
            Some("feedback"),
            Some("prefetch"),
            Some("sessions"),
            Some("batch-search"),
        ] {
            assert!(!command_may_prompt(c), "{c:?}");
        }
        assert!(command_may_prompt(Some("autoindex")));
        assert!(command_may_prompt(Some("search")));
    }

    #[test]
    fn the_question_says_what_and_where() {
        for needle in [
            "once",
            "xerj version",
            "xerj-org/xerj",
            "https://xerj.org/api/field-report",
            "hub.xerj.org",
            "no query",
            "xerj feedback --consent yes|no",
            "[y/N]",
        ] {
            assert!(QUESTION.contains(needle), "{needle}");
        }
    }
}
