//! Whether this machine's user has agreed to feedback being sent: field
//! reports (`xerj feedback --submit`, MCP `xerj_field_report`) and hub corpus
//! reviews (`xerj hub feedback`, MCP `xerj_corpus_feedback`, and the automatic
//! weekly review after `xerj hub pull` / `xerj_hub_ask` / `xerj_hub_def`).
//!
//! ## The rule (user decision, 2026-12-09)
//!
//! A field report is a yes/no the *user* answers: once, on the first
//! interactive CLI run, or on request. Installation never asks. An agent never
//! sends one on its own initiative unless the user said yes.
//!
//! - **State** is one of [`Consent::Unset`], [`Consent::Yes`], [`Consent::No`],
//!   persisted as one word in `~/.xerj/feedback-consent` ([`FILE_ENV`]
//!   overrides the path). [`ENV`] (`yes`/`no`) overrides the file for one
//!   process — CI, containers, a harness.
//! - **The question** is asked at most once, and only when [`should_prompt`]
//!   holds: stdin and stdout are terminals, not CI, no `--yes`, not under an
//!   agent (its environment names one), feedback not disabled, nothing stored
//!   and no [`ENV`]. Every non-interactive caller — agents, MCP, pipes, CI —
//!   is never prompted.
//! - **An automatic send** (nobody asked for this particular one) goes out only
//!   when the state is `Yes` ([`automatic_allowed`]).
//! - **An explicit send** goes out when the state is `Yes`, or the user asked
//!   for this one: the command runs at a terminal, or the caller passes
//!   `--user-requested` / `user_requested: true` because its user asked
//!   ([`send_decision`]). A `No` still lets a user-requested send through.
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

/// What an explicit send should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendDecision {
    /// Go ahead.
    Send,
    /// `--disable-feedback` / `XERJ_DISABLE_FEEDBACK=true`: send nothing.
    Disabled,
    /// The user has not said yes and did not ask for this one: send nothing,
    /// say how to ask.
    NeedsConsent,
}

/// The send rule as a pure function. `user_requested` is the caller's word
/// that its user asked for this send; `interactive` is a person at the
/// terminal running the command themselves.
pub fn send_decision(
    disabled: bool,
    consent: Consent,
    user_requested: bool,
    interactive: bool,
) -> SendDecision {
    if disabled {
        SendDecision::Disabled
    } else if consent == Consent::Yes || user_requested || interactive {
        SendDecision::Send
    } else {
        SendDecision::NeedsConsent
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

/// The text the `NeedsConsent` refusal carries, CLI and MCP alike.
pub const NEEDS_CONSENT: &str = "Not sent: this machine's user has not opted in to feedback. Send it only if your user asks for it — then repeat the call with --user-requested (MCP: user_requested: true) — or after they run `xerj feedback --consent yes`.";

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
  - a weekly hub corpus rating after `xerj hub pull` (a 1-5 score, no query
    text) to https://hub.xerj.org/api/corpus-feedback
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

    #[test]
    fn the_send_rule() {
        use SendDecision::*;
        // Disabled wins over everything.
        assert_eq!(send_decision(true, Consent::Yes, true, true), Disabled);
        // Yes: an agent may send on its own.
        assert_eq!(send_decision(false, Consent::Yes, false, false), Send);
        // Unset or No: only on request (flag) or a person at the terminal.
        for c in [Consent::Unset, Consent::No] {
            assert_eq!(send_decision(false, c, false, false), NeedsConsent);
            assert_eq!(send_decision(false, c, true, false), Send);
            assert_eq!(send_decision(false, c, false, true), Send);
        }
    }

    #[test]
    fn automatic_sends_need_a_yes() {
        assert!(automatic_allowed_from(false, Consent::Yes));
        assert!(!automatic_allowed_from(false, Consent::Unset));
        assert!(!automatic_allowed_from(false, Consent::No));
        assert!(!automatic_allowed_from(true, Consent::Yes));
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
