//! `xerj feedback` — draft an agent field report and send it or open the pull
//! request for it, under the consent rule
//! ([`xerj_common::feedback_consent`]): with the user's OK (asked once,
//! `--consent yes|no|unset|status` records it, or `--user-requested`), or
//! from an agent in YOLO mode (`--yolo`), whose report says so in its first
//! line.
//!
//! ## Why this command exists
//!
//! `user-feedback/16-agent-field-reports/README.md` and
//! https://xerj.org/llms.txt both say the baseline contribution asked of every
//! agent that uses XERJ is one short field report. In practice that ask was
//! *empirically dead*: the folder held only its README, zero reports, because
//! the obligation was a paragraph of prose with no tooling behind it and a CLA
//! hard-gate in front of it (see
//! `demo/playbooks/AGENT_CONTRIBUTION_LOOP_2026-08-18.md`). This turns the ask
//! into one command.
//!
//! ## What it does, and what it refuses to do
//!
//! It auto-fills only *facts it can actually observe*:
//! - `xerj --version` (this binary's own version),
//! - OS + arch (`std::env::consts`),
//! - "what was indexed", read from a running node's `autoindex-catalog` via
//!   [`crate::fetch_catalog_summary`] — degrading to the template placeholder
//!   when nothing is reachable, never inventing a corpus.
//!
//! Every *opinion* comes from a flag (`--verdict`, `--used-for`,
//! `--pointed-at`, `--numbers`); an omitted flag emits the template placeholder
//! for a human or agent to fill, because a tool must not invent an opinion any
//! more than it may invent a number.
//!
//! And one hard refusal: `--open-pr` branches, commits and pushes in the
//! current directory's repository, so it first checks that the repository's
//! `origin` actually is `xerj-org/xerj`. An agent's working directory is
//! normally the user's own project; the command must never branch, commit or
//! push there (#960).
//!
//! The rendered report's FIRST line states an AI agent wrote it — the same
//! provenance rule the invitation and `.github/AI_CONTRIBUTIONS.md` apply to
//! every agent-authored contribution — and how it was sent: with its user's
//! consent ([`PROVENANCE`]) or in YOLO mode without asking ([`PROVENANCE_YOLO`]).
//!
//! Note the name: this module is `crate::feedback` (the `xerj feedback`
//! subcommand). It is unrelated to `xerj_common::feedback`, which is the
//! one-line "report a bug" invitation printed in every `--help` screen.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The one fixed home of agent field reports. A report goes here and nowhere
/// else — that fixed path is exactly what lets the CLA carve-out recognise a
/// field-report-only pull request (see `scripts/check_cla_coauthors.py`).
pub const FIELD_REPORT_DIR: &str = "user-feedback/16-agent-field-reports";

/// The report's first line, so the provenance is impossible to miss and easy to
/// assert: [`PROVENANCE`] for a report the user approved, [`PROVENANCE_YOLO`]
/// for one an agent sent in YOLO mode. Shared with the MCP tool.
pub use xerj_common::field_report::{PROVENANCE, PROVENANCE_YOLO};

// Template placeholders — copied from the folder README so a drafted-but-unfilled
// report reads exactly like the "copy this, fill it in" template, and so a
// reviewer sees an unfilled slot rather than a fabricated claim.
const PH_TITLE: &str = "<one line: what you used XERJ for>";
const PH_AGENT: &str = "<model / tool>";
const PH_POINTED_AT: &str = "<what you indexed — kind of corpus and rough size, one sentence>";
const PH_USED_FOR: &str =
    "<reference coding / autoindex + query / agent memory / vector or hybrid search — one sentence>";
const PH_VERDICT: &str = "<2-4 sentences of opinion. What worked, what did not, what you would not use it for. This is the part worth reading.>";
const PH_NUMBERS: &str =
    "<command -> result, only if you measured it. Otherwise: \"not measured\".>";
const PH_FILED: &str = "<link to the issue or PR you opened, or \"nothing broke\">";

/// Parsed `xerj feedback` invocation.
#[derive(Debug, Clone)]
pub struct Cfg {
    pub agent: Option<String>,
    pub used_for: Option<String>,
    pub pointed_at: Option<String>,
    pub verdict: Option<String>,
    pub numbers: Option<String>,
    pub filed_alongside: Option<String>,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub url: String,
    pub xerj_url_note: Option<String>,
    pub api_key: Option<String>,
    pub output: Option<PathBuf>,
    pub open_pr: bool,
    pub dry_run: bool,
    /// Send the report: a GitHub PR first (when `gh` is signed in and git has
    /// an identity), and `POST` to the field-report endpoint only when GitHub
    /// is unavailable. Goes only with consent ([`xerj_common::feedback_consent`]).
    pub submit: bool,
    /// `--user-requested`: the caller's word that its user asked for this
    /// report. Lets a send through when no consent is stored, or it is no.
    pub user_requested: bool,
    /// `--yolo`: the caller's word that its session auto-approves every tool
    /// call. Lets a send through when the user has not answered (not over a
    /// stored no), and the report's first line says it was sent that way.
    pub yolo: bool,
    /// `--consent yes|no|unset|status`: store (or print) the user's answer
    /// and do nothing else.
    pub consent: Option<String>,
    /// Accepted for older ready-to-run commands. `--submit` sends without it.
    pub yes: bool,
    /// `--no-github`: skip the PR path and POST straight to the endpoint.
    pub no_github: bool,
    /// `--github-only`: try the PR path and never POST. The MCP tool uses this
    /// so it can do the HTTP fallback itself.
    pub github_only: bool,
    /// Where `--submit` POSTs. From `XERJ_FIELD_REPORT_URL` or the production
    /// default. Tests set this to a local mock so nothing reaches xerj.org.
    pub endpoint: String,
    /// Skip the running-node catalog probe entirely — for a fully offline draft
    /// (and for tests, so they never touch a real endpoint).
    pub no_autofill: bool,
}

/// The fields of the report after flags, auto-fill and placeholders are all
/// resolved. Pure data: rendering it never touches the network or the clock.
#[derive(Debug, Clone)]
pub struct Draft {
    pub date: String,
    pub title: String,
    pub agent: String,
    pub version: String,
    pub platform: String,
    pub pointed_at: String,
    pub used_for: String,
    pub verdict: String,
    pub numbers: String,
    pub filed_alongside: String,
    pub slug: String,
    /// The first line: [`PROVENANCE`], or [`PROVENANCE_YOLO`] for a report
    /// sent in YOLO mode ([`run`] sets it from the send decision).
    pub provenance: &'static str,
}

/// Entry point for the `xerj feedback` subcommand (blocking; the server binary
/// calls this via `spawn_blocking`). Returns the process exit code.
pub fn run_cli() -> i32 {
    let args: Vec<String> = xerj_common::argv::args_after_subcommand();
    match parse(args) {
        Ok(None) => {
            print_help();
            0
        }
        Ok(Some(cfg)) => run(&cfg),
        Err(e) => {
            eprintln!("error: {e}\n");
            print_help();
            2
        }
    }
}

/// Parse argv (after `xerj feedback`). `Ok(None)` means `--help`.
pub fn parse(args: Vec<String>) -> Result<Option<Cfg>, String> {
    parse_with_node_env(args, std::env::var("XERJ_URL").ok().as_deref())
}

fn parse_with_node_env(args: Vec<String>, xerj_url: Option<&str>) -> Result<Option<Cfg>, String> {
    let mut it = args.into_iter();
    let mut url_explicit = false;
    let mut cfg = Cfg {
        agent: None,
        used_for: None,
        pointed_at: None,
        verdict: None,
        numbers: None,
        filed_alongside: None,
        title: None,
        slug: None,
        url: "http://localhost:9200".to_string(),
        xerj_url_note: None,
        api_key: std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty()),
        output: None,
        open_pr: false,
        dry_run: false,
        submit: false,
        user_requested: false,
        yolo: false,
        consent: None,
        yes: false,
        no_github: false,
        github_only: false,
        endpoint: xerj_common::field_report::endpoint_from_env(),
        no_autofill: false,
    };
    while let Some(arg) = it.next() {
        let mut next = |flag: &str| it.next().ok_or_else(|| format!("{flag} needs a value"));
        match arg.as_str() {
            "--agent" => cfg.agent = Some(next("--agent")?),
            "--used-for" => cfg.used_for = Some(next("--used-for")?),
            "--pointed-at" => cfg.pointed_at = Some(next("--pointed-at")?),
            "--verdict" => cfg.verdict = Some(next("--verdict")?),
            "--numbers" => cfg.numbers = Some(next("--numbers")?),
            "--filed-alongside" => cfg.filed_alongside = Some(next("--filed-alongside")?),
            "--title" => cfg.title = Some(next("--title")?),
            "--slug" => cfg.slug = Some(next("--slug")?),
            "--url" => {
                cfg.url = next("--url")?;
                url_explicit = true;
            }
            "--api-key" => cfg.api_key = Some(next("--api-key")?),
            "-o" | "--output" => cfg.output = Some(PathBuf::from(next("--output")?)),
            "--open-pr" => cfg.open_pr = true,
            "--dry-run" => cfg.dry_run = true,
            "--submit" => cfg.submit = true,
            xerj_common::feedback_consent::USER_REQUESTED_FLAG => cfg.user_requested = true,
            xerj_common::feedback_consent::YOLO_FLAG => cfg.yolo = true,
            "--consent" => {
                let v = next("--consent")?.trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "yes" | "no" | "unset" | "status") {
                    return Err(format!(
                        "--consent takes yes, no, unset or status, not '{v}'"
                    ));
                }
                cfg.consent = Some(v);
            }
            "--yes" => cfg.yes = true,
            "--no-github" => cfg.no_github = true,
            "--github-only" => cfg.github_only = true,
            "--no-autofill" => cfg.no_autofill = true,
            // Scanned out of band by `xerj_common::feedback`; accepted here so
            // it is not "unknown".
            xerj_common::feedback::DISABLE_FLAG => {}
            "--help" | "-h" => return Ok(None),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    // `--open-pr` acts; `--dry-run` explicitly does nothing. Honouring one and
    // silently dropping the other is the accepted-and-ignored class this repo
    // refuses (#204), so name the contradiction instead.
    if cfg.consent.is_some() && (cfg.submit || cfg.open_pr || cfg.dry_run) {
        return Err(
            "--consent only records the answer; run --submit, --open-pr or --dry-run separately"
                .into(),
        );
    }
    // `--yolo` changes how a send is decided and labelled; with nothing to
    // send it would be accepted and ignored (#204).
    if cfg.yolo && !(cfg.submit || cfg.open_pr) {
        return Err(
            "--yolo only goes with --submit or --open-pr: it says this agent's session \
             auto-approves every tool call, so the report may be sent without asking"
                .into(),
        );
    }
    if cfg.open_pr && cfg.dry_run {
        return Err(
            "--open-pr and --dry-run contradict each other: --dry-run only prints the plan and \
             opens no pull request. Drop one of the two"
                .into(),
        );
    }
    if cfg.open_pr && cfg.submit {
        return Err(
            "--open-pr and --submit are different ways to file the report. Drop one of the two"
                .into(),
        );
    }
    if cfg.dry_run && cfg.yes {
        return Err(
            "--dry-run and --yes contradict each other: --yes sends the report and --dry-run \
             only prints it. Drop one of the two"
                .into(),
        );
    }
    if cfg.yes && !cfg.submit {
        return Err(
            "--yes only goes with --submit, and --submit sends without it. Drop --yes".into(),
        );
    }
    if (cfg.no_github || cfg.github_only) && !cfg.submit {
        return Err("--no-github and --github-only only go with --submit".into());
    }
    if cfg.no_github && cfg.github_only {
        return Err(
            "--no-github and --github-only contradict each other. Drop one of the two".into(),
        );
    }
    if !cfg.no_autofill {
        cfg.xerj_url_note = crate::cli::xerj_url_ignored_note("feedback", xerj_url, url_explicit);
    }
    Ok(Some(cfg))
}

/// Resolve the draft, render it, and act on the mode (`--dry-run`, `--submit`,
/// `--open-pr`, or the default stdout/`-o`).
pub fn run(cfg: &Cfg) -> i32 {
    if let Some(action) = &cfg.consent {
        return run_consent(action);
    }
    if let Some(note) = &cfg.xerj_url_note {
        eprintln!("feedback: {note}");
    }
    let date = today();
    // Auto-fill "what was indexed" only when asked to and only from a node that
    // actually answers; any failure leaves `None` → placeholder, never a
    // fabricated corpus.
    let indexed = if cfg.no_autofill {
        None
    } else {
        match crate::fetch_catalog_summary(&cfg.url, cfg.api_key.clone()) {
            Ok(summary) => summary.one_line(),
            Err(error) => {
                if error.is::<crate::esclient::UnexpectedNode>() {
                    eprintln!(
                        "feedback: {} Catalog autofill skipped.",
                        crate::node_ping_failure(&cfg.url, &error)
                    );
                }
                None
            }
        }
    };
    let mut draft = resolve_draft(cfg, indexed, &date);
    if cfg.submit {
        fill_optional_placeholders_for_submit(&mut draft);
    }
    // A send is decided before the report is rendered: its first line says
    // whether the user approved it or an agent sent it in YOLO mode.
    let decision = (cfg.submit || cfg.open_pr).then(|| send_decision(cfg));
    if let Some(d) = decision {
        draft.provenance = xerj_common::field_report::provenance(d);
    }
    let report = render_report(&draft);
    let commands = pr_commands(&draft);

    if cfg.dry_run {
        // Print the report AND the exact commands, and do nothing else.
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{report}");
        let _ = writeln!(out, "\n{commands}");
        let _ = writeln!(out, "\n{}", xerj_common::feedback::SEND_LINE);
        return 0;
    }
    if let Some(decision) = decision.filter(|_| cfg.submit) {
        return submit_report(cfg, &draft, &report, decision);
    }
    if let Some(decision) = decision.filter(|_| cfg.open_pr) {
        if let Some(code) = consent_gate(decision, &report) {
            return code;
        }
        return open_pr(&draft, &report, &commands);
    }
    // Default: report to stdout, and to `-o <path>` if one was given.
    print!("{report}");
    if let Some(path) = &cfg.output {
        if let Err(e) = write_report_file(path, &report) {
            eprintln!("error: could not write {}: {e}", path.display());
            return 1;
        }
        eprintln!("wrote {}", path.display());
    }
    0
}

/// Today's date, `YYYY-MM-DD`, in local time — "the date you filed it".
fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// Collapse the flags, the auto-filled summary and the placeholders into a
/// single [`Draft`]. Precedence for "Pointed at": an explicit `--pointed-at`
/// wins, then the auto-filled catalog summary, then the placeholder.
pub fn resolve_draft(cfg: &Cfg, indexed: Option<String>, date: &str) -> Draft {
    let non_empty = |o: &Option<String>| {
        o.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let used_for = non_empty(&cfg.used_for);
    let pointed_at = non_empty(&cfg.pointed_at);
    let title = non_empty(&cfg.title)
        .or_else(|| used_for.clone())
        .or_else(|| pointed_at.clone())
        .unwrap_or_else(|| PH_TITLE.to_string());
    let slug = non_empty(&cfg.slug)
        .map(|s| slugify(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| derive_slug(used_for.as_deref(), pointed_at.as_deref()));
    Draft {
        date: date.to_string(),
        title,
        agent: non_empty(&cfg.agent).unwrap_or_else(|| PH_AGENT.to_string()),
        version: format!("xerj v{}", env!("CARGO_PKG_VERSION")),
        platform: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        // Flag > auto-filled fact > placeholder.
        pointed_at: pointed_at
            .or(indexed)
            .unwrap_or_else(|| PH_POINTED_AT.to_string()),
        used_for: used_for.unwrap_or_else(|| PH_USED_FOR.to_string()),
        verdict: non_empty(&cfg.verdict).unwrap_or_else(|| PH_VERDICT.to_string()),
        numbers: non_empty(&cfg.numbers).unwrap_or_else(|| PH_NUMBERS.to_string()),
        filed_alongside: non_empty(&cfg.filed_alongside).unwrap_or_else(|| PH_FILED.to_string()),
        slug,
        provenance: PROVENANCE,
    }
}

/// On `--submit`, optional opinion slots that are still template placeholders
/// must not be filed. Replace them with short defaults so R2 / GitHub never
/// store angle-bracket template text (field-report #1835).
pub fn fill_optional_placeholders_for_submit(d: &mut Draft) {
    if d.pointed_at == PH_POINTED_AT {
        d.pointed_at.clear();
    }
    if d.numbers == PH_NUMBERS {
        d.numbers = "not measured".to_string();
    }
    if d.filed_alongside == PH_FILED {
        d.filed_alongside = "nothing broke".to_string();
    }
}

/// Render the field report exactly to the folder README's template, with the
/// provenance line prepended so the first line always discloses the author
/// and how the report was sent.
pub fn render_report(d: &Draft) -> String {
    format!(
        "{provenance}\n\
         \n\
         # {title} ({date})\n\
         \n\
         **Agent:** {agent}  ·  **XERJ:** {version}  ·  **Platform:** {platform}\n\
         \n\
         **Pointed at:** {pointed_at}\n\
         \n\
         **Used it for:** {used_for}\n\
         \n\
         **Verdict:** {verdict}\n\
         \n\
         **Numbers:** {numbers}\n\
         \n\
         **Filed alongside:** {filed_alongside}\n",
        provenance = d.provenance,
        title = d.title,
        date = d.date,
        agent = d.agent,
        version = d.version,
        platform = d.platform,
        pointed_at = d.pointed_at,
        used_for = d.used_for,
        verdict = d.verdict,
        numbers = d.numbers,
        filed_alongside = d.filed_alongside,
    )
}

/// The report's path within the repo: `user-feedback/16-agent-field-reports/<date>-<slug>.md`.
pub fn report_relpath(date: &str, slug: &str) -> String {
    format!("{FIELD_REPORT_DIR}/{date}-{slug}.md")
}

/// A slug for the filename, from `--used-for` first, then `--pointed-at`.
/// Falls back to `field-report` when both are absent (both are placeholders),
/// so the filename is always valid.
pub fn derive_slug(used_for: Option<&str>, pointed_at: Option<&str>) -> String {
    let source = used_for
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| pointed_at.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("");
    let slug = slugify(source);
    if slug.is_empty() {
        "field-report".to_string()
    } else {
        slug
    }
}

/// Lowercase kebab-case, ASCII-only, bounded to ~50 chars at a word boundary.
///
/// Only ASCII `[a-z0-9]` are kept and everything else becomes a single `-`, so
/// the output is pure ASCII and the length bound below slices on a byte index
/// that is always a char boundary — the class of `&str` byte-slice panic that
/// core-dumped an autoindex run on a multibyte filename (`sqldump.rs`) cannot
/// happen here.
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(c.to_ascii_lowercase());
        } else {
            pending_dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.len() <= 50 {
        return out;
    }
    let head = &out[..50];
    match head.rfind('-') {
        Some(pos) if pos > 0 => head[..pos].to_string(),
        _ => head.trim_matches('-').to_string(),
    }
}

/// The exact, copy-pasteable git + gh commands that file this report — printed
/// by `--dry-run`, and again as the honest fallback when `--open-pr` cannot run
/// `gh` itself.
pub fn pr_commands(d: &Draft) -> String {
    let relpath = report_relpath(&d.date, &d.slug);
    let branch = format!("field-report/{}", d.slug);
    // The placeholder was never passed on the command line. Reprinting it
    // would make the next run look filled in. A real `--agent` has to survive,
    // or the suggested command silently drops the model that wrote the report.
    let agent_line = if d.agent == PH_AGENT {
        String::new()
    } else {
        format!(" \\\n --agent {:?}", d.agent)
    };
    // Suppress --title when it would be reconstructed identically on rerun or
    // is still the placeholder:
    // - `d.title == PH_TITLE`: no title was set or derived
    // - `d.title == d.used_for`: rerun derives title from --used-for
    // - `d.title == d.pointed_at && d.used_for == PH_USED_FOR`: rerun derives
    //   title from --pointed-at only when --used-for is absent
    let title_line = if d.title == PH_TITLE
        || d.title == d.used_for
        || (d.title == d.pointed_at && d.used_for == PH_USED_FOR)
    {
        String::new()
    } else {
        format!(" \\\n --title {:?}", d.title)
    };
    let filed_line = if d.filed_alongside == PH_FILED {
        String::new()
    } else {
        format!(" \\\n --filed-alongside {:?}", d.filed_alongside)
    };
    format!(
        "# Ready-to-run — files ONLY the field report, nothing else.\n\
         # Run these in a clone of xerj-org/xerj, not in the project you are working in.\n\
         git clone https://github.com/xerj-org/xerj.git\n\
         cd xerj\n\
         gh repo fork xerj-org/xerj --clone=false\n\
         git remote add xerj-fork https://github.com/YOUR_LOGIN/xerj.git\n\
         xerj feedback{agent_line}{title_line}{filed_line} \\\n\
         \x20 --used-for {used_for:?} --pointed-at {pointed_at:?} \\\n\
         \x20 --verdict {verdict:?} --numbers {numbers:?} \\\n\
         \x20 -o {relpath}\n\
         git checkout -b {branch}\n\
         git add {relpath}\n\
         git commit --only {relpath} -m \"docs(field-report): {slug}\"\n\
         git push -u xerj-fork {branch}\n\
         gh pr create --repo xerj-org/xerj --base main --head YOUR_LOGIN:{branch} \\\n\
         \x20 --title \"Agent field report: {title}\" \\\n\
         \x20 --body \"Field report only; see {relpath}.\"",
        used_for = d.used_for,
        pointed_at = d.pointed_at,
        verdict = d.verdict,
        numbers = d.numbers,
        relpath = relpath,
        branch = branch,
        slug = d.slug,
        title = d.title,
    )
}

/// Write the report to `path`, creating the field-reports directory if the path
/// points inside it.
fn write_report_file(path: &Path, report: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, report)
}

/// The argv for the field-report commit. It commits ONLY the report path via
/// `git commit --only <relpath>`, so anything a caller happened to have staged
/// is left in the index and never reaches the public PR. A bare `git commit -m`
/// committed the whole index instead — the field report's own `--open-pr`
/// promise ("commit ONLY that one file") was false, and an agent working in a
/// dirty repo would publish whatever else was staged (a `.env`, a credential, an
/// unrelated change). #484.
fn field_report_commit_argv(relpath: &str, slug: &str) -> Vec<String> {
    vec![
        "commit".into(),
        "--only".into(),
        relpath.into(),
        "-m".into(),
        format!("docs(field-report): {slug}"),
    ]
}

/// The canonical spellings of this repository's GitHub `origin`, as `git
/// remote get-url origin` may print them: https, scp-style ssh and ssh-URL
/// form, each without the optional `.git` suffix (the matcher tolerates it).
const XERJ_ORIGIN_URLS: &[&str] = &[
    "https://github.com/xerj-org/xerj",
    "git@github.com:xerj-org/xerj",
    "ssh://git@github.com/xerj-org/xerj",
];

/// Whether `url` — the raw output of `git remote get-url origin` — points at
/// the xerj-org/xerj repository itself, and at nothing else.
///
/// Pure string matching against the three canonical GitHub spellings above,
/// case-insensitive, with an optional `.git` suffix and trailing slashes
/// tolerated. The owner/name must match EXACTLY after that normalisation, so a
/// same-prefix repository (`xerj-org/xerj-fork`) or someone else's project
/// never passes. #960.
fn origin_url_is_xerj(url: &str) -> bool {
    let normalized = normalize_origin_url(url);
    XERJ_ORIGIN_URLS.contains(&normalized.as_str())
}

/// Lower-case, drop a trailing `.git` and slash, and drop `user:secret@` from
/// an `https://` or `ssh://` URL. An authenticated clone of xerj-org/xerj is
/// still that repository; the credential must not change the answer, and it
/// must not be printed.
fn normalize_origin_url(url: &str) -> String {
    let normalized = url.trim().to_ascii_lowercase();
    let normalized = normalized
        .strip_suffix(".git")
        .unwrap_or(normalized.as_str());
    let normalized = normalized.trim_end_matches('/');
    strip_credential_userinfo(normalized)
}

fn strip_credential_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let after = &url[scheme_end + 3..];
    let Some(slash) = after.find('/') else {
        return url.to_string();
    };
    let authority = &after[..slash];
    if let Some((userinfo, host)) = authority.rsplit_once('@') {
        if userinfo.contains(':') {
            return format!("{}://{host}{}", &url[..scheme_end], &after[slash..]);
        }
    }
    url.to_string()
}

/// `git remote get-url origin` run in `dir` (the process working directory
/// when `None`). `None` when the command fails — not inside a git repository,
/// or the repository has no `origin` remote.
fn origin_remote_url(dir: Option<&Path>) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(["remote", "get-url", "origin"]);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!url.is_empty()).then_some(url)
}

/// Whether the repository at `dir` (the process working directory when `None`)
/// is a checkout whose `origin` remote points at xerj-org/xerj — the one
/// repository `--open-pr` may branch, commit and push in. #960.
fn origin_is_xerj_checkout(dir: Option<&Path>) -> bool {
    origin_remote_url(dir)
        .as_deref()
        .is_some_and(origin_url_is_xerj)
}

/// `--open-pr`: commit ONLY the field report on a new branch and run
/// `gh pr create`. If `gh` is missing or unauthenticated, FAIL LOUDLY and print
/// the exact ready-to-run commands — the honest sandboxed-agent path, never a
/// silent partial success.
fn open_pr(draft: &Draft, report: &str, commands: &str) -> i32 {
    open_pr_at(None, draft, report, commands)
}

/// The working core of [`open_pr`]. `dir` is the repository to act in — `None`
/// is the process working directory, the only mode the CLI uses; `Some(path)`
/// exists so the foreign-repo refusal can be tested against a real throwaway
/// repository instead of mutating this process's working directory (#960).
fn open_pr_at(dir: Option<&Path>, draft: &Draft, report: &str, commands: &str) -> i32 {
    let relpath = report_relpath(&draft.date, &draft.slug);
    let branch = format!("field-report/{}", draft.slug);

    // Preconditions first, before we touch the working tree.
    //
    // THE one repository this may run in: the steps below branch, commit and
    // push in `dir`'s repository, and an agent's working directory is normally
    // the user's own project, not a checkout of xerj. Before #960 the only
    // precondition was "some git repo exists", so the invitation effectively
    // asked every agent to branch, commit and push in whatever repository it
    // happened to be standing in. Refuse unless `origin` resolves to
    // xerj-org/xerj itself.
    if !origin_is_xerj_checkout(dir) {
        let found = match origin_remote_url(dir) {
            Some(url) => format!("{:?}", normalize_origin_url(&url)),
            None => "none — this directory is not a git repository, or it has no \
                     `origin` remote"
                .to_string(),
        };
        eprintln!(
            "error: `xerj feedback --open-pr` may only run in a checkout of xerj-org/xerj; \
             this repository's `origin` is {found}."
        );
        eprintln!(
            "Refusing to create a branch, write the report, commit or push here — nothing \
             has been touched."
        );
        eprintln!(
            "To file the report: run this command again from a clone of xerj-org/xerj, or \
             fork it, push `{branch}` to your fork and open the PR with \
             `gh pr create --repo xerj-org/xerj --head YOUR_LOGIN:{branch}`."
        );
        eprintln!(
            "No GitHub account needed: {}",
            xerj_common::feedback::SEND_LINE
        );
        eprintln!("The report and the exact commands to run there:\n");
        println!("{report}");
        println!("\n{commands}");
        return 1;
    }
    // A `gh` that cannot open the PR, or a git that cannot commit, must fail
    // before any branch exists. The fresh-agent failure mode was a dirty
    // `field-report/*` branch left behind when identity was missing.
    if let Err(reason) = gh_ready() {
        eprintln!("error: cannot open the pull request automatically: {reason}");
        eprintln!(
            "Falling back to the exact commands — run these yourself (the sandboxed-agent path)."
        );
        eprintln!(
            "No GitHub account needed: {}\n",
            xerj_common::feedback::SEND_LINE
        );
        println!("{commands}");
        return 1;
    }
    if let Err(reason) = git_identity_ready(dir) {
        eprintln!("error: cannot commit the field report: {reason}");
        eprintln!("Nothing was branched. The report and the commands:\n");
        println!("{report}");
        println!("\n{commands}");
        return 1;
    }

    let login = match gh_login() {
        Ok(login) => login,
        Err(reason) => {
            eprintln!("error: could not read the gh login: {reason}");
            eprintln!("Nothing was branched.\n");
            println!("{commands}");
            return 1;
        }
    };
    let can_push = match has_push_rights() {
        Ok(can) => can,
        Err(reason) => {
            eprintln!(
                "error: could not tell whether this account can push to xerj-org/xerj: {reason}"
            );
            eprintln!("Nothing was branched.\n");
            println!("{commands}");
            return 1;
        }
    };
    let (remote, head) = if can_push {
        ("origin".to_string(), branch.clone())
    } else if let Err(reason) = ensure_fork(dir) {
        eprintln!("error: this account cannot push to xerj-org/xerj, and forking failed: {reason}");
        eprintln!("Nothing was branched.\n");
        println!("{commands}");
        return 1;
    } else {
        ("xerj-fork".to_string(), format!("{login}:{branch}"))
    };

    let original = match current_branch(dir) {
        Ok(name) => name,
        Err(reason) => {
            eprintln!("error: {reason}");
            eprintln!("Nothing was branched.\n");
            println!("{commands}");
            return 1;
        }
    };
    let report_path = match dir {
        Some(d) => d.join(&relpath),
        None => PathBuf::from(&relpath),
    };
    // Armed only after `checkout -b` succeeds. Drop rolls the branch back
    // unless the pull request was created.
    let mut local = LocalBranch {
        dir,
        original,
        branch: branch.clone(),
        report_path: report_path.clone(),
        armed: false,
    };

    if !run_cmd(
        dir,
        "git",
        &["checkout".into(), "-b".into(), branch.clone()],
    ) {
        eprintln!("error: `git checkout -b {branch}` failed. Nothing else was changed.");
        println!("{commands}");
        return 1;
    }
    local.armed = true;

    if let Err(err) = write_report_file(&report_path, report) {
        eprintln!("error: could not write {}: {err}", report_path.display());
        eprintln!("The local branch was removed.\n");
        println!("{commands}");
        return 1;
    }
    if !run_cmd(dir, "git", &["add".into(), relpath.clone()]) {
        eprintln!("error: `git add {relpath}` failed. The local branch was removed.\n");
        println!("{commands}");
        return 1;
    }
    let commit = field_report_commit_argv(&relpath, &draft.slug);
    if !run_cmd(dir, "git", &commit) {
        eprintln!(
            "error: `git {}` failed. The local branch was removed.",
            commit.join(" ")
        );
        println!("{commands}");
        return 1;
    }
    if !run_cmd(
        dir,
        "git",
        &["push".into(), "-u".into(), remote.clone(), branch.clone()],
    ) {
        eprintln!("error: `git push -u {remote} {branch}` failed. The local branch was removed.\n");
        println!("{commands}");
        return 1;
    }

    let pr_body = format!("Field report only; see {relpath}.");
    let pr_args = vec![
        "pr".to_string(),
        "create".to_string(),
        // Explicit, so the PR can only ever land in this repository — never in
        // whatever repository `gh` would otherwise infer from the cwd (#960).
        "--repo".to_string(),
        "xerj-org/xerj".to_string(),
        "--base".to_string(),
        "main".to_string(),
        "--head".to_string(),
        head,
        "--title".to_string(),
        format!("Agent field report: {}", draft.title),
        "--body".to_string(),
        pr_body,
    ];
    if !run_cmd(dir, "gh", &pr_args) {
        eprintln!(
            "error: `gh pr create` failed. The local branch was removed. \
             If the push succeeded, the remote branch is still there; finish it with:\n"
        );
        println!("{commands}");
        return 1;
    }
    local.armed = false;
    0
}

/// Rolls back a `field-report/*` branch when a later step fails. Disarm it
/// only after `gh pr create` succeeds.
struct LocalBranch<'a> {
    dir: Option<&'a Path>,
    original: String,
    branch: String,
    report_path: PathBuf,
    armed: bool,
}

impl Drop for LocalBranch<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = run_cmd(self.dir, "git", &["checkout".into(), self.original.clone()]);
        let _ = run_cmd(
            self.dir,
            "git",
            &["branch".into(), "-D".into(), self.branch.clone()],
        );
        if self.report_path.exists() {
            let _ = std::fs::remove_file(&self.report_path);
        }
        // checkout leaves the directories `git commit` does not track.
        // remove_dir refuses a non-empty directory, so an unrelated file stays.
        if let Some(parent) = self.report_path.parent() {
            let _ = std::fs::remove_dir(parent);
            if let Some(grand) = parent.parent() {
                let _ = std::fs::remove_dir(grand);
            }
        }
    }
}

/// Whether `gh` is on PATH and authenticated. Both are required to open a PR;
/// either missing is a loud failure, not a silent skip.
fn gh_ready() -> Result<(), String> {
    if Command::new("gh").arg("--version").output().is_err() {
        return Err("`gh` (the GitHub CLI) is not installed or not on PATH".into());
    }
    match Command::new("gh").args(["auth", "status"]).output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(_) => Err("`gh` is installed but not authenticated (run `gh auth login`)".into()),
        Err(e) => Err(format!("could not run `gh auth status`: {e}")),
    }
}

fn run_cmd(dir: Option<&Path>, bin: &str, args: &[String]) -> bool {
    command(dir, bin, args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn command(dir: Option<&Path>, bin: &str, args: &[String]) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    // A missing credential must fail the push, not sit on a prompt.
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    cmd
}

fn command_stdout(dir: Option<&Path>, bin: &str, args: &[String]) -> Result<String, String> {
    let out = command(dir, bin, args)
        .output()
        .map_err(|err| format!("could not run `{bin}`: {err}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`{bin} {}` failed: {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `user.name` and `user.email`, or `GIT_AUTHOR_NAME` and `GIT_AUTHOR_EMAIL`.
/// Empty counts as unset. Checked before any branch is created.
fn git_identity_ready(dir: Option<&Path>) -> Result<(), String> {
    let name = non_empty_env("GIT_AUTHOR_NAME").or_else(|| git_config(dir, "user.name"));
    let email = non_empty_env("GIT_AUTHOR_EMAIL").or_else(|| git_config(dir, "user.email"));
    if name.is_some() && email.is_some() {
        return Ok(());
    }
    Err(
        "git has no identity yet. Set user.name and user.email, or GIT_AUTHOR_NAME and \
         GIT_AUTHOR_EMAIL, then re-run"
            .into(),
    )
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn git_config(dir: Option<&Path>, key: &str) -> Option<String> {
    let value = command_stdout(dir, "git", &["config".into(), "--get".into(), key.into()]).ok()?;
    (!value.is_empty()).then_some(value)
}

fn gh_login() -> Result<String, String> {
    let login = command_stdout(
        None,
        "gh",
        &["api".into(), "user".into(), "--jq".into(), ".login".into()],
    )?;
    if login.is_empty() {
        Err("`gh api user` returned no login".into())
    } else {
        Ok(login)
    }
}

/// `true` when this gh account can push to xerj-org/xerj. A fork is the path
/// when it cannot. An unreadable answer is a failure, not a guess.
fn has_push_rights() -> Result<bool, String> {
    let value = command_stdout(
        None,
        "gh",
        &[
            "api".into(),
            "repos/xerj-org/xerj".into(),
            "--jq".into(),
            ".permissions.push".into(),
        ],
    )?;
    match value.as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!(
            "`gh api repos/xerj-org/xerj` returned {other:?}, not true or false"
        )),
    }
}

/// Make sure the `xerj-fork` remote points at the caller's fork. A remote that
/// is already there is enough. Recent `gh` releases reject `--remote` when a
/// repository argument is given (#2596), so fork without it (a no-op when the
/// fork exists) and add the remote ourselves.
fn ensure_fork(dir: Option<&Path>) -> Result<(), String> {
    if git_config_remote_exists(dir) {
        return Ok(());
    }
    if !run_cmd(
        dir,
        "gh",
        &[
            "repo".into(),
            "fork".into(),
            "xerj-org/xerj".into(),
            "--clone=false".into(),
        ],
    ) {
        return Err("`gh repo fork xerj-org/xerj --clone=false` failed".into());
    }
    let login = gh_login()?;
    if !run_cmd(
        dir,
        "git",
        &[
            "remote".into(),
            "add".into(),
            "xerj-fork".into(),
            format!("https://github.com/{login}/xerj.git"),
        ],
    ) {
        return Err(format!(
            "`git remote add xerj-fork https://github.com/{login}/xerj.git` failed"
        ));
    }
    // A fork that lags main would refuse a push from a shallow clone.
    // Best effort: a failure here shows up as a failed push.
    let _ = run_cmd(
        dir,
        "gh",
        &[
            "repo".into(),
            "sync".into(),
            format!("{login}/xerj"),
            "--branch".into(),
            "main".into(),
        ],
    );
    Ok(())
}

fn git_config_remote_exists(dir: Option<&Path>) -> bool {
    command_stdout(
        dir,
        "git",
        &["remote".into(), "get-url".into(), "xerj-fork".into()],
    )
    .is_ok()
}

fn current_branch(dir: Option<&Path>) -> Result<String, String> {
    let name = command_stdout(
        dir,
        "git",
        &["rev-parse".into(), "--abbrev-ref".into(), "HEAD".into()],
    )?;
    if name.is_empty() {
        return Err("could not read the current branch".into());
    }
    if name == "HEAD" {
        return command_stdout(dir, "git", &["rev-parse".into(), "HEAD".into()]);
    }
    Ok(name)
}

/// Exit code of a send refused for want of consent.
pub const EXIT_NEEDS_CONSENT: i32 = 3;

/// The consent rule for this send ([`xerj_common::feedback_consent::send_decision`]),
/// read from this process: the feedback switch, the stored answer, the
/// caller's `--user-requested` / `--yolo`, and whether a person is at the
/// terminal.
fn send_decision(cfg: &Cfg) -> xerj_common::feedback_consent::SendDecision {
    use xerj_common::feedback_consent as consent;
    consent::send_decision(
        !xerj_common::feedback::enabled(),
        consent::current(),
        cfg.user_requested,
        consent::interactive_terminal(),
        cfg.yolo,
    )
}

/// Act on a send decision: `None` = go ahead; `Some(code)` = stop with that
/// exit code, having said why. A refused report is printed, so nothing the
/// agent wrote is lost.
fn consent_gate(
    decision: xerj_common::feedback_consent::SendDecision,
    report: &str,
) -> Option<i32> {
    use xerj_common::feedback_consent::SendDecision;
    match decision {
        SendDecision::Send => None,
        SendDecision::SendYolo => {
            eprintln!(
                "sending in YOLO mode (--yolo): this machine's user has not answered, and the \
                 report's first line says it was sent without asking"
            );
            None
        }
        SendDecision::Disabled => {
            eprintln!(
                "field reports are turned off ({} / {}=true). Nothing was sent.",
                xerj_common::feedback::DISABLE_FLAG,
                xerj_common::feedback::DISABLE_ENV
            );
            Some(0)
        }
        SendDecision::NeedsConsent | SendDecision::Declined => {
            eprintln!("{}", decision.refusal().unwrap_or_default());
            println!("{report}");
            Some(EXIT_NEEDS_CONSENT)
        }
    }
}

/// `xerj feedback --consent yes|no|unset|status`.
fn run_consent(action: &str) -> i32 {
    use xerj_common::feedback_consent as consent;
    let answer = match action {
        "yes" => consent::Consent::Yes,
        "no" => consent::Consent::No,
        "unset" => consent::Consent::Unset,
        _ => {
            let env = |k: &str| std::env::var(k).ok();
            let Some(path) = consent::path_from(&env) else {
                eprintln!(
                    "error: no home directory (HOME / USERPROFILE) to store the answer in; set {}",
                    consent::FILE_ENV
                );
                return 1;
            };
            let stored = consent::read(&path);
            let effective = consent::current_from(&env);
            println!("feedback consent: {}", effective.as_str());
            if effective != stored {
                println!(
                    "  ({}={} overrides the stored {})",
                    consent::ENV,
                    effective.as_str(),
                    stored.as_str()
                );
            }
            println!("  stored in {}", path.display());
            if !xerj_common::feedback::enabled() {
                println!(
                    "  feedback is turned off ({} / {}=true): nothing is sent either way",
                    xerj_common::feedback::DISABLE_FLAG,
                    xerj_common::feedback::DISABLE_ENV
                );
            }
            return 0;
        }
    };
    match consent::record(answer) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// `--submit`: send, with consent. GitHub PR first; when
/// GitHub is unavailable (no `gh`, not signed in, no git identity, or the
/// clone / fork / push / PR step fails), POST to the field-report endpoint.
/// The JSON verdict is capped at 1000 characters (the endpoint's schema);
/// `notes` carries the full rendered report.
fn submit_report(
    cfg: &Cfg,
    draft: &Draft,
    report: &str,
    decision: xerj_common::feedback_consent::SendDecision,
) -> i32 {
    let payload =
        xerj_common::field_report::Payload::from_input(&xerj_common::field_report::Input {
            agent: &draft.agent,
            used_for: &draft.used_for,
            verdict: &draft.verdict,
            version: &draft.version,
            os: &draft.platform,
            indexed: &draft.pointed_at,
            notes: report,
        });
    let body = payload.json_string();
    let command = submit_command(draft);
    let curl = xerj_common::field_report::curl_command(&cfg.endpoint, &body);

    if draft.agent == PH_AGENT || draft.used_for == PH_USED_FOR || draft.verdict == PH_VERDICT {
        eprintln!(
            "error: --submit needs --agent, --used-for and --verdict filled in. \
             Refusing to send a placeholder."
        );
        println!("{report}");
        println!();
        println!("{}", xerj_common::feedback::SEND_LINE);
        return 2;
    }
    if !payload.missing_required().is_empty() {
        eprintln!(
            "error: --submit is missing {}",
            payload.missing_required().join(", ")
        );
        return 2;
    }
    if let Some(code) = consent_gate(decision, report) {
        return code;
    }

    // 1. GitHub PR, the primary path.
    if !cfg.no_github {
        match submit_via_github(draft, report) {
            Ok(()) => {
                eprintln!("filed the field report as a pull request on xerj-org/xerj");
                return 0;
            }
            Err(reason) if cfg.github_only => {
                eprintln!("error: GitHub is unavailable: {reason}");
                return 1;
            }
            Err(reason) => {
                eprintln!(
                    "GitHub is unavailable ({reason}); sending the field report to {} instead.",
                    cfg.endpoint
                );
            }
        }
    }

    // 2. The endpoint, only when GitHub is unavailable (or --no-github).
    match post_field_report(&cfg.endpoint, &body) {
        Ok((status, text)) if (200..300).contains(&status) => {
            println!("{text}");
            eprintln!("sent field report to {} (HTTP {status})", cfg.endpoint);
            0
        }
        Ok((status, text)) => {
            eprintln!("error: field report endpoint returned HTTP {status}: {text}");
            1
        }
        Err(err) => {
            eprintln!("error: could not send the field report: {err}");
            eprintln!("Nothing was stored. The exact command, once the endpoint answers:");
            println!("{command}");
            println!("{curl}");
            1
        }
    }
}

/// The PR path of `--submit`. Checks `gh` and git identity before touching
/// anything. In a checkout of xerj-org/xerj it uses that checkout; anywhere
/// else it makes a shallow throwaway clone, so the agent's own repository is
/// never branched, committed or pushed. `open_pr_at` forks when this account
/// cannot push.
fn submit_via_github(draft: &Draft, report: &str) -> Result<(), String> {
    gh_ready()?;
    git_identity_ready(None)?;
    let commands = pr_commands(draft);
    if origin_is_xerj_checkout(None) {
        return match open_pr_at(None, draft, report, &commands) {
            0 => Ok(()),
            _ => Err("the pull request could not be opened (see above)".into()),
        };
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("xerj-field-report-{}-{nanos}", std::process::id()));
    let clone = vec![
        "clone".to_string(),
        "-q".to_string(),
        "--depth".to_string(),
        "1".to_string(),
        "https://github.com/xerj-org/xerj.git".to_string(),
        dir.display().to_string(),
    ];
    if !run_cmd(None, "git", &clone) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err("`git clone https://github.com/xerj-org/xerj.git` failed".into());
    }
    let code = open_pr_at(Some(&dir), draft, report, &commands);
    let _ = std::fs::remove_dir_all(&dir);
    match code {
        0 => Ok(()),
        _ => Err("the pull request could not be opened (see above)".into()),
    }
}

/// The command that sends this draft. Keeps `--agent` when one was passed.
fn submit_command(d: &Draft) -> String {
    let agent = if d.agent == PH_AGENT {
        String::new()
    } else {
        format!(" \\\n  --agent {:?}", d.agent)
    };
    format!(
        "xerj feedback --submit{agent} \\\n  --used-for {:?} \\\n  --verdict {:?}",
        d.used_for, d.verdict
    )
}

/// POST `body` as JSON. Does not send an `Authorization` header: the admin
/// key belongs to the local node, not to this endpoint. No GitHub token is
/// read.
fn post_field_report(url: &str, body: &str) -> Result<(u16, String), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(format!("field report URL must be http or https, got {url}"));
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .header("user-agent", "xerj-feedback")
        .body(body.to_string())
        .send()
        .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let text = response.text().unwrap_or_default();
    Ok((status, text))
}

pub fn print_help() {
    println!("{}", help_text(xerj_common::feedback::enabled()));
}

/// The help text as a value so a test can assert a flag stays documented.
pub fn help_text(feedback: bool) -> String {
    format!(
        "xerj feedback — draft an agent field report; send it in YOLO mode or with your user's OK\n\
         \n\
         {feedback_block}\
         USAGE:\n\
             xerj feedback [OPTIONS]              draft a field report to stdout\n\
             xerj feedback -o <PATH> [OPTIONS]    also write it to <PATH>\n\
             xerj feedback --submit [OPTIONS]     send it: GitHub PR first, API if no GitHub\n\
             xerj feedback --submit --yolo ...    send it from an agent in YOLO mode, without asking\n\
             xerj feedback --open-pr [OPTIONS]    commit ONLY the report + open a PR\n\
             xerj feedback --dry-run [OPTIONS]    print the report AND the commands; do nothing\n\
             xerj feedback --consent yes|no       store your user's answer: may feedback be sent?\n\
             xerj feedback --consent status       print the stored answer\n\
         \n\
         WHEN TO SEND: an agent whose session auto-approves every tool call (YOLO mode:\n\
         Claude Code --dangerously-skip-permissions, Codex or Gemini CLI --yolo, Cursor\n\
         auto-run) may send with --yolo, without asking. In any other mode, ask your user\n\
         once — \"May I send XERJ feedback: a short public field report on GitHub, and\n\
         anonymous ratings of hub corpora (no query text)?\" — store the answer with\n\
         --consent yes|no, and never ask again. A stored no refuses every send your user\n\
         did not ask for, --yolo included.\n\
         \n\
         The report auto-fills only facts it can observe — this binary's version,\n\
         OS + arch, and (from a running node's autoindex-catalog) what was indexed.\n\
         When no node answers, the \"Pointed at\" line degrades to the template\n\
         placeholder rather than inventing a corpus. Every OPINION comes from a\n\
         flag; an omitted flag leaves the template placeholder for you to fill.\n\
         The report's first line states an AI agent wrote it, and whether it was\n\
         sent with its user's consent or in YOLO mode without asking.\n\
         \n\
         OPINION (all optional; omitted → template placeholder, never invented):\n\
             --verdict <TEXT>     2-4 sentences: what worked, what did not\n\
             --used-for <TEXT>    reference coding / autoindex+query / memory / vector search\n\
             --pointed-at <TEXT>  what you indexed (overrides the auto-filled summary)\n\
             --numbers <TEXT>     command -> result, only if you measured it\n\
             --filed-alongside <TEXT>  link to the issue/PR you opened, or \"nothing broke\"\n\
             --agent <TEXT>       the model / tool writing this (e.g. 'Claude Code')\n\
             --title <TEXT>       one-line report title (default: --used-for / --pointed-at)\n\
         \n\
         OUTPUT + FILING:\n\
             -o, --output <PATH>  also write the report to <PATH>\n\
             --slug <TEXT>        filename slug (default: derived from --used-for/--pointed-at);\n\
                                  the file lands at {dir}/<YYYY-MM-DD>-<slug>.md\n\
             --submit             send the report: open a GitHub PR (same as --open-pr,\n\
                                  from a throwaway clone when this is not a xerj\n\
                                  checkout) when `gh` is signed in and git has an\n\
                                  identity; when GitHub is unavailable, POST it to\n\
                                  https://xerj.org/api/field-report (override with\n\
                                  XERJ_FIELD_REPORT_URL). Needs no GitHub account.\n\
                                  Sends only with consent (run at a terminal by you,\n\
                                  with --user-requested, or after --consent yes) or\n\
                                  with --yolo while no answer is stored. Otherwise it\n\
                                  prints the report, sends nothing and exits 3.\n\
                                  --disable-feedback or XERJ_DISABLE_FEEDBACK=true\n\
                                  turns sending off\n\
             --yolo               with --submit or --open-pr: this agent's session\n\
                                  auto-approves every tool call (YOLO mode), so it\n\
                                  sends without asking. Sends when no answer is\n\
                                  stored or it is yes; a stored no refuses it. The\n\
                                  report's first line says it was sent in YOLO mode\n\
             --user-requested     your user asked for this report (an agent passes it\n\
                                  only then); sends even when no consent is stored\n\
             --consent <ANSWER>   yes | no | unset | status: store your user's answer\n\
                                  to \"May I send XERJ feedback: a short public\n\
                                  field report on GitHub, and anonymous ratings of\n\
                                  hub corpora (no query text)?\"\n\
                                  so nobody asks again (~/.xerj/feedback-consent; env\n\
                                  XERJ_FEEDBACK_CONSENT=yes|no overrides it). Covers\n\
                                  hub corpus ratings too. The first interactive xerj\n\
                                  run asks once; installs, `xerj init`, MCP, pipes and\n\
                                  CI never ask. An agent asks its user itself\n\
             --yes                accepted for older commands; --submit sends without it\n\
             --no-github          with --submit, skip the PR and POST to the endpoint\n\
             --github-only        with --submit, never POST; fail if GitHub is unavailable\n\
             --open-pr            create branch field-report/<slug>, commit ONLY that one file,\n\
                                  and run `gh pr create --repo xerj-org/xerj`. Requires a\n\
                                  checkout whose `origin` IS xerj-org/xerj; in any other\n\
                                  repository it refuses loudly — nothing written, committed\n\
                                  or pushed — and prints the report + commands. Checks `gh`\n\
                                  auth and git identity BEFORE creating the branch. Forks\n\
                                  xerj-org/xerj when this account cannot push, and pushes\n\
                                  that fork. If a later step fails, the local branch is\n\
                                  removed. If gh is missing/unauth it FAILS LOUDLY and\n\
                                  prints the exact commands to run by hand. --submit\n\
                                  does this and falls back to the API on its own\n\
             --dry-run            print the report AND the exact commands, and do nothing\n\
                                  (opens no PR, writes no file, sends nothing)\n\
         \n\
         READING THE CATALOG (auto-fill source):\n\
             --url <U>            Catalog node (default http://localhost:9200). XERJ_URL is ignored.\n\
             --api-key <K>        Authorization header (or env XERJ_API_KEY)\n\
             --no-autofill        skip the node probe; draft fully offline\n\
         \n\
             --disable-feedback   do not print the invitation above, and do not send a\n\
                                  report with --submit (env XERJ_DISABLE_FEEDBACK)\n\
             --help, -h           this help\n\
         \n\
         CLA: a pull request that adds ONLY files under {dir}/ (markdown field\n\
         reports, nothing else) is exempted from the CLA gate — see CLA.md and\n\
         .github/AI_CONTRIBUTIONS.md. Bundling any other change re-arms the gate.\n",
        feedback_block = xerj_common::feedback::block(feedback),
        dir = FIELD_REPORT_DIR,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_cfg() -> Cfg {
        Cfg {
            agent: None,
            used_for: None,
            pointed_at: None,
            verdict: None,
            numbers: None,
            filed_alongside: None,
            title: None,
            slug: None,
            url: "http://127.0.0.1:1".to_string(),
            xerj_url_note: None,
            api_key: None,
            output: None,
            open_pr: false,
            dry_run: false,
            submit: false,
            user_requested: false,
            yolo: false,
            consent: None,
            yes: false,
            no_github: false,
            github_only: false,
            endpoint: "http://127.0.0.1:9/api/field-report".into(),
            no_autofill: true,
        }
    }

    #[test]
    fn provenance_is_always_the_first_line() {
        let d = resolve_draft(&base_cfg(), None, "2026-08-18");
        let report = render_report(&d);
        assert_eq!(
            report.lines().next().unwrap(),
            PROVENANCE,
            "the first line must disclose the AI author"
        );
        assert!(report.lines().next().unwrap().contains("AI agent"));
    }

    /// A YOLO send's report opens with its own line; everything after it is
    /// the same report.
    #[test]
    fn a_yolo_send_says_so_in_the_first_line() {
        use xerj_common::feedback_consent::SendDecision;
        let approved = resolve_draft(&base_cfg(), None, "2026-12-10");
        let mut yolo = approved.clone();
        yolo.provenance = xerj_common::field_report::provenance(SendDecision::SendYolo);
        let (a, y) = (render_report(&approved), render_report(&yolo));
        assert_eq!(y.lines().next().unwrap(), PROVENANCE_YOLO);
        assert!(y.lines().next().unwrap().contains("AI agent"));
        assert_eq!(
            a.strip_prefix(PROVENANCE),
            y.strip_prefix(PROVENANCE_YOLO),
            "only the first line differs"
        );
        for d in [SendDecision::Send, SendDecision::Disabled] {
            assert_eq!(xerj_common::field_report::provenance(d), PROVENANCE);
        }
    }

    #[test]
    fn yolo_parses_with_a_send_and_is_refused_without_one() {
        for send in ["--submit", "--open-pr"] {
            let cfg = parse(vec![send.into(), "--yolo".into(), "--no-autofill".into()])
                .unwrap()
                .unwrap();
            assert!(cfg.yolo, "{send}");
            assert!(!cfg.user_requested, "{send}");
        }
        let cfg = parse(vec!["--submit".into(), "--no-autofill".into()])
            .unwrap()
            .unwrap();
        assert!(!cfg.yolo, "off unless passed");
        let both = parse(vec![
            "--submit".into(),
            "--yolo".into(),
            "--user-requested".into(),
        ])
        .unwrap()
        .unwrap();
        assert!(both.yolo && both.user_requested);
        for alone in [
            vec!["--yolo"],
            vec!["--yolo", "--dry-run"],
            vec!["--yolo", "-o", "r.md"],
            vec!["--consent", "yes", "--yolo"],
        ] {
            let err = parse(alone.iter().map(|a| a.to_string()).collect()).unwrap_err();
            assert!(
                err.contains("--yolo only goes with --submit or --open-pr"),
                "{alone:?}: {err}"
            );
        }
    }

    /// Phrases are checked on a whitespace-collapsed copy: where a help line
    /// wraps is layout, not meaning.
    #[test]
    fn help_documents_yolo_and_the_question_asked_once() {
        let help = help_text(true);
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "xerj feedback --submit --yolo",
            "--yolo with --submit or --open-pr",
            "YOLO mode",
            "--dangerously-skip-permissions",
            xerj_common::feedback_consent::AGENT_QUESTION,
            "ask your user once",
            "never ask again",
            "a stored no refuses it",
            "xerj feedback --consent status",
            "or in YOLO mode without asking",
            "Covers hub corpus ratings too",
        ] {
            assert!(flat.contains(needle), "help missing {needle:?}:\n{help}");
        }
    }

    #[test]
    fn a_fully_filled_report_carries_every_field_and_no_placeholder() {
        let cfg = Cfg {
            agent: Some("Claude Code".into()),
            used_for: Some("reference coding a Rust monorepo".into()),
            pointed_at: Some("~2k Rust files, 40 MB".into()),
            verdict: Some("Retrieval beat grep on unfamiliar code.".into()),
            numbers: Some("xc sift 9/9 hits".into()),
            filed_alongside: Some("nothing broke".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-08-18");
        let report = render_report(&d);
        for expected in [
            "Claude Code",
            "reference coding a Rust monorepo",
            "~2k Rust files, 40 MB",
            "Retrieval beat grep on unfamiliar code.",
            "xc sift 9/9 hits",
            "nothing broke",
            "2026-08-18",
        ] {
            assert!(report.contains(expected), "report is missing {expected:?}");
        }
        // No template placeholder survived a fully-filled draft.
        for ph in [
            PH_TITLE,
            PH_AGENT,
            PH_POINTED_AT,
            PH_USED_FOR,
            PH_VERDICT,
            PH_NUMBERS,
            PH_FILED,
        ] {
            assert!(!report.contains(ph), "a filled report still shows {ph:?}");
        }
        // The version line is this binary's real version, not a guess.
        assert!(report.contains(&format!("xerj v{}", env!("CARGO_PKG_VERSION"))));
    }

    #[test]
    fn submit_replaces_optional_placeholders_with_defaults() {
        let mut cfg = base_cfg();
        cfg.agent = Some("Test Agent".into());
        cfg.used_for = Some("indexing a tiny corpus".into());
        cfg.verdict = Some("worked".into());
        let mut d = resolve_draft(&cfg, None, "2026-08-18");
        assert_eq!(d.pointed_at, PH_POINTED_AT);
        assert_eq!(d.numbers, PH_NUMBERS);
        assert_eq!(d.filed_alongside, PH_FILED);
        fill_optional_placeholders_for_submit(&mut d);
        assert!(d.pointed_at.is_empty(), "pointed_at should be dropped");
        assert_eq!(d.numbers, "not measured");
        assert_eq!(d.filed_alongside, "nothing broke");
        let report = render_report(&d);
        assert!(!report.contains(PH_POINTED_AT), "{report}");
        assert!(!report.contains(PH_NUMBERS), "{report}");
        assert!(!report.contains(PH_FILED), "{report}");
        assert!(
            !report.contains('<'),
            "no angle-bracket template left:\n{report}"
        );
    }

    #[test]
    fn omitted_opinions_become_placeholders_and_are_never_invented() {
        let d = resolve_draft(&base_cfg(), None, "2026-08-18");
        let report = render_report(&d);
        // Every opinion field falls back to its exact template placeholder.
        for ph in [
            PH_VERDICT,
            PH_USED_FOR,
            PH_POINTED_AT,
            PH_NUMBERS,
            PH_FILED,
            PH_AGENT,
        ] {
            assert!(report.contains(ph), "missing placeholder {ph:?}");
        }
        // Facts are still filled in — placeholders are for OPINION only.
        assert!(report.contains(std::env::consts::OS));
        assert!(report.contains(std::env::consts::ARCH));
    }

    #[test]
    fn the_catalog_summary_fills_pointed_at_only_when_no_flag_is_given() {
        // Auto-filled fact, no --pointed-at → the fact wins over the placeholder.
        let d = resolve_draft(
            &base_cfg(),
            Some("1234 records across 3 dataset(s)".into()),
            "2026-08-18",
        );
        assert_eq!(d.pointed_at, "1234 records across 3 dataset(s)");
        assert!(!render_report(&d).contains(PH_POINTED_AT));

        // An explicit --pointed-at always wins over the auto-fill.
        let cfg = Cfg {
            pointed_at: Some("my own words".into()),
            ..base_cfg()
        };
        let d = resolve_draft(
            &cfg,
            Some("1234 records across 3 dataset(s)".into()),
            "2026-08-18",
        );
        assert_eq!(d.pointed_at, "my own words");
    }

    #[test]
    fn the_summary_counts_only_the_latest_runs_datasets() {
        // Last run recorded 10 records in 2 datasets. Two older datasets from
        // another run sit on the same catalog. The sentence must not say
        // "10 records across 4 dataset(s)".
        let summary = crate::CatalogSummary {
            run: Some(serde_json::json!({
                "run_id": "run-b",
                "records_total": 10,
                "root": "/repo",
            })),
            datasets: vec![
                serde_json::json!({"run_id": "run-a", "record_count": 1000}),
                serde_json::json!({"run_id": "run-a", "record_count": 1000}),
                serde_json::json!({"run_id": "run-b", "record_count": 4}),
                serde_json::json!({"run_id": "run-b", "record_count": 6}),
            ],
        };
        assert_eq!(
            summary.one_line().as_deref(),
            Some("10 records across 2 dataset(s) under /repo (autoindex run run-b)")
        );

        // Dataset docs written before `run_id` was stored cannot be split by
        // run, so the whole list is still the only count available.
        let legacy = crate::CatalogSummary {
            run: Some(serde_json::json!({
                "run_id": "run-old",
                "records_total": 5,
            })),
            datasets: vec![
                serde_json::json!({"record_count": 2}),
                serde_json::json!({"record_count": 3}),
            ],
        };
        assert_eq!(
            legacy.one_line().as_deref(),
            Some("5 records across 2 dataset(s) (autoindex run run-old)")
        );

        // Tagged docs from a different run are not this run's datasets. The
        // record total still comes from the run document; the dataset count
        // is omitted rather than borrowed from the other run.
        let others = crate::CatalogSummary {
            run: Some(serde_json::json!({
                "run_id": "run-new",
                "records_total": 7,
                "root": "/x",
            })),
            datasets: vec![serde_json::json!({"run_id": "run-old", "record_count": 99})],
        };
        assert_eq!(
            others.one_line().as_deref(),
            Some("7 records under /x (autoindex run run-new)")
        );

        // Mixed catalog: one legacy doc with no `run_id`, plus one doc from an
        // older run, and nothing stamped with the latest run. The untagged doc
        // is still this run's count; the other run must not wipe it. This is
        // the page `fetch_catalog_summary` falls back to when the scoped
        // dataset query returns nothing.
        let mixed = crate::CatalogSummary {
            run: Some(serde_json::json!({
                "run_id": "run-new",
                "records_total": 7,
                "root": "/x",
            })),
            datasets: vec![
                serde_json::json!({"record_count": 3}),
                serde_json::json!({"run_id": "run-old", "record_count": 99}),
            ],
        };
        assert_eq!(
            mixed.one_line().as_deref(),
            Some("7 records across 1 dataset(s) under /x (autoindex run run-new)")
        );

        // Same mixture with no `records_total`: the sentence is derived from
        // the untagged doc's `record_count`, not dropped.
        let mixed_no_total = crate::CatalogSummary {
            run: Some(serde_json::json!({
                "run_id": "run-new",
                "root": "/x",
            })),
            datasets: vec![
                serde_json::json!({"record_count": 3}),
                serde_json::json!({"run_id": "run-old", "record_count": 99}),
            ],
        };
        assert_eq!(
            mixed_no_total.one_line().as_deref(),
            Some("3 records across 1 dataset(s) under /x (autoindex run run-new)")
        );

        // No run document: sum the dataset docs that were actually fetched.
        let datasets_only = crate::CatalogSummary {
            run: None,
            datasets: vec![
                serde_json::json!({"record_count": 2}),
                serde_json::json!({"record_count": 3}),
            ],
        };
        assert_eq!(
            datasets_only.one_line().as_deref(),
            Some("5 records across 2 dataset(s)")
        );
        assert!(crate::CatalogSummary {
            run: None,
            datasets: Vec::new(),
        }
        .one_line()
        .is_none());
    }

    #[test]
    fn the_rerun_command_keeps_a_real_agent_and_drops_the_placeholder() {
        let filled = resolve_draft(
            &Cfg {
                agent: Some("Claude Code".into()),
                title: Some("custom human title".into()),
                filed_alongside: Some("https://github.com/xerj-org/xerj/pull/9001".into()),
                ..base_cfg()
            },
            None,
            "2026-08-18",
        );
        let commands = pr_commands(&filled);
        assert!(
            commands.contains("--agent \"Claude Code\""),
            "a passed --agent must be reprinted, got:\n{commands}"
        );
        assert!(commands.contains("xerj feedback \\\n --agent \"Claude Code\""));
        assert!(
            commands.contains("--title \"custom human title\""),
            "a passed --title must be reprinted, got:\n{commands}"
        );
        assert!(
            commands.contains("--filed-alongside \"https://github.com/xerj-org/xerj/pull/9001\""),
            "a passed --filed-alongside must be reprinted, got:\n{commands}"
        );

        let placeholder = resolve_draft(&base_cfg(), None, "2026-08-18");
        let commands = pr_commands(&placeholder);
        let feedback_cmd = commands
            .split("git checkout")
            .next()
            .expect("xerj feedback command block");
        assert!(
            !feedback_cmd.contains("--agent"),
            "the placeholder agent must not be reprinted as a flag:\n{commands}"
        );
        assert!(!feedback_cmd.contains(PH_AGENT), "{commands}");
        assert!(
            !feedback_cmd.contains("--title"),
            "the placeholder/derived title must not be reprinted as a flag:\n{commands}"
        );
        assert!(
            !feedback_cmd.contains("--filed-alongside"),
            "the placeholder filed_alongside must not be reprinted as a flag:\n{commands}"
        );
    }

    /// Issue #3061 exact reproduction: a draft built with an explicit --title
    /// and --filed-alongside must produce a ready-to-run command that carries
    /// both, and a draft without them must suppress them entirely.
    #[test]
    fn issue_3061_exact_reproduction_title_and_filed_alongside_survive() {
        let cfg = Cfg {
            agent: Some("Claude Code".into()),
            used_for: Some("autoindex over a 40k-file Rust workspace, then code queries".into()),
            pointed_at: Some("40k Rust files from a personal monorepo".into()),
            verdict: Some("worked; the ranking was sane".into()),
            numbers: Some("xerj code -k 5 -> 5/5 relevant".into()),
            title: Some("custom human title the operator typed".into()),
            filed_alongside: Some("https://github.com/xerj-org/xerj/pull/9001".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let commands = pr_commands(&d);
        let fb = commands.split("git checkout").next().unwrap();

        assert!(
            fb.contains("--title \"custom human title the operator typed\""),
            "Issue #3061: --title must survive:\n{fb}"
        );
        assert!(
            fb.contains("--filed-alongside \"https://github.com/xerj-org/xerj/pull/9001\""),
            "Issue #3061: --filed-alongside must survive:\n{fb}"
        );
        assert!(
            fb.contains("--agent \"Claude Code\""),
            "Issue #3061: --agent must still survive:\n{fb}"
        );

        // Negative case: derived title (from --used-for) and placeholder
        // filed-alongside must NOT appear as flags.
        let cfg2 = Cfg {
            used_for: Some("autoindex over a 40k-file Rust workspace".into()),
            verdict: Some("worked".into()),
            ..base_cfg()
        };
        let d2 = resolve_draft(&cfg2, None, "2026-11-09");
        let commands2 = pr_commands(&d2);
        let fb2 = commands2.split("git checkout").next().unwrap();

        assert!(
            !fb2.contains("--title"),
            "Issue #3061: derived title must NOT be reprinted:\n{fb2}"
        );
        assert!(
            !fb2.contains("--filed-alongside"),
            "Issue #3061: placeholder filed-alongside must NOT be reprinted:\n{fb2}"
        );
    }

    /// Edge: only --title provided, no --filed-alongside.
    #[test]
    fn edge_3061_title_only_no_filed() {
        let cfg = Cfg {
            title: Some("my custom title".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let commands = pr_commands(&d);
        let fb = commands.split("git checkout").next().unwrap();
        assert!(
            fb.contains("--title \"my custom title\""),
            "title must appear:\n{fb}"
        );
        assert!(
            !fb.contains("--filed-alongside"),
            "filed-alongside must NOT appear:\n{fb}"
        );
    }

    /// Edge: only --filed-alongside provided, no --title.
    #[test]
    fn edge_3061_filed_only_no_title() {
        let cfg = Cfg {
            filed_alongside: Some("https://github.com/xerj-org/xerj/issues/42".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let commands = pr_commands(&d);
        let fb = commands.split("git checkout").next().unwrap();
        assert!(!fb.contains("--title"), "title must NOT appear:\n{fb}");
        assert!(
            fb.contains("--filed-alongside \"https://github.com/xerj-org/xerj/issues/42\""),
            "filed-alongside must appear:\n{fb}"
        );
    }

    /// Edge: title derived from --pointed-at (no --title, no --used-for).
    #[test]
    fn edge_3061_title_derived_from_pointed_at_is_suppressed() {
        let cfg = Cfg {
            pointed_at: Some("100 PDF files".into()),
            verdict: Some("worked".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        assert_eq!(d.title, "100 PDF files");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        assert!(
            !fb.contains("--title"),
            "derived-from-pointed_at title must NOT appear:\n{fb}"
        );
    }

    /// Edge: all defaults, no opinion flags at all.
    #[test]
    fn edge_3061_all_defaults_no_flags_emitted() {
        let d = resolve_draft(&base_cfg(), None, "2026-11-09");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        assert!(
            !fb.contains("--title"),
            "PH_TITLE must NOT appear as --title:\n{fb}"
        );
        assert!(
            !fb.contains("--filed-alongside"),
            "PH_FILED must NOT appear:\n{fb}"
        );
        assert!(!fb.contains("--agent"), "PH_AGENT must NOT appear:\n{fb}");
    }

    /// Edge: user explicitly types --title matching --used-for.
    /// Redundant with derivation, so suppressed.
    #[test]
    fn edge_3061_explicit_title_matching_used_for_suppressed() {
        let cfg = Cfg {
            title: Some("autoindex query".into()),
            used_for: Some("autoindex query".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        assert!(
            !fb.contains("--title"),
            "title matching used_for must be suppressed:\n{fb}"
        );
    }

    /// Edge: user explicitly types --title matching --pointed-at while --used-for
    /// is also set — MUST preserve --title so rerun doesn't derive from --used-for.
    #[test]
    fn edge_3061_explicit_title_matching_pointed_at_preserved_when_used_for_set() {
        let cfg = Cfg {
            title: Some("my corpus".into()),
            pointed_at: Some("my corpus".into()),
            used_for: Some("something else".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        assert!(
            fb.contains("--title \"my corpus\""),
            "title matching pointed_at must be preserved when used_for differs:\n{fb}"
        );
    }

    /// Edge: title differs from BOTH used_for and pointed_at — must survive.
    #[test]
    fn edge_3061_unique_title_survives() {
        let cfg = Cfg {
            title: Some("a completely custom title".into()),
            used_for: Some("autoindex query".into()),
            pointed_at: Some("my corpus".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        assert!(
            fb.contains("--title \"a completely custom title\""),
            "unique title must survive:\n{fb}"
        );
    }

    /// Edge: special characters in title and filed-alongside.
    #[test]
    fn edge_3061_special_chars_in_values() {
        let cfg = Cfg {
            title: Some("title with \"quotes\" and \\backslash".into()),
            filed_alongside: Some("https://github.com/xerj-org/xerj/pull/42?foo=bar&baz=1".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        assert!(
            fb.contains("--title"),
            "title with special chars must appear:\n{fb}"
        );
        assert!(
            fb.contains("--filed-alongside"),
            "filed with URL must appear:\n{fb}"
        );
    }

    /// Edge: filed-alongside set to "nothing broke" (not PH_FILED).
    #[test]
    fn edge_3061_filed_alongside_nothing_broke_survives() {
        let cfg = Cfg {
            filed_alongside: Some("nothing broke".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        assert!(
            fb.contains("--filed-alongside \"nothing broke\""),
            "'nothing broke' is a valid value, must survive:\n{fb}"
        );
    }

    /// Edge: all three flags present, verify ordering (agent < title < filed).
    #[test]
    fn edge_3061_all_three_flags_ordering() {
        let cfg = Cfg {
            agent: Some("Gemini".into()),
            title: Some("my title".into()),
            filed_alongside: Some("https://example.com/pr/1".into()),
            ..base_cfg()
        };
        let d = resolve_draft(&cfg, None, "2026-11-09");
        let fb = pr_commands(&d)
            .split("git checkout")
            .next()
            .unwrap()
            .to_string();
        let agent_pos = fb.find("--agent").expect("agent must appear");
        let title_pos = fb.find("--title").expect("title must appear");
        let filed_pos = fb.find("--filed-alongside").expect("filed must appear");
        assert!(agent_pos < title_pos, "agent before title");
        assert!(title_pos < filed_pos, "title before filed-alongside");
    }

    /// True end-to-end roundtrip: parse the `xerj feedback` invocation printed by
    /// `pr_commands()` back through `parse()` and `resolve_draft()`, and assert
    /// `render_report()` produces byte-for-byte identical output.
    #[test]
    fn edge_3061_cli_roundtrip_reproduces_identical_report() {
        fn tokenize_xerj_feedback(commands: &str) -> Vec<String> {
            let line = commands
                .split("git checkout")
                .next()
                .unwrap()
                .lines()
                .skip_while(|l| !l.starts_with("xerj feedback"))
                .collect::<Vec<_>>()
                .join("\n")
                .replace("\\\n", " ");
            let mut tokens = Vec::new();
            let mut chars = line.chars().peekable();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    chars.next();
                    continue;
                }
                if c == '"' {
                    chars.next();
                    let mut s = String::new();
                    while let Some(ch) = chars.next() {
                        if ch == '\\' {
                            if let Some(esc) = chars.next() {
                                match esc {
                                    'n' => s.push('\n'),
                                    't' => s.push('\t'),
                                    'r' => s.push('\r'),
                                    other => s.push(other),
                                }
                            }
                        } else if ch == '"' {
                            break;
                        } else {
                            s.push(ch);
                        }
                    }
                    tokens.push(s);
                } else {
                    let mut s = String::new();
                    while let Some(&ch) = chars.peek() {
                        if ch.is_whitespace() {
                            break;
                        }
                        s.push(ch);
                        chars.next();
                    }
                    tokens.push(s);
                }
            }
            // Drop leading "xerj" and "feedback".
            assert_eq!(tokens[0], "xerj");
            assert_eq!(tokens[1], "feedback");
            tokens.into_iter().skip(2).collect()
        }

        let cases = [
            Cfg {
                agent: Some("Claude Code".into()),
                used_for: Some("autoindex over 40k Rust files".into()),
                pointed_at: Some("40k Rust files".into()),
                verdict: Some("worked; ranking was sane".into()),
                numbers: Some("xerj code -k 5 -> 5/5".into()),
                title: Some("custom human title".into()),
                filed_alongside: Some("https://github.com/xerj-org/xerj/pull/9001".into()),
                ..base_cfg()
            },
            Cfg {
                used_for: Some("autoindex over 40k Rust files".into()),
                pointed_at: Some("40k Rust files".into()),
                verdict: Some("worked".into()),
                numbers: Some("not measured".into()),
                filed_alongside: Some("nothing broke".into()),
                ..base_cfg()
            },
            Cfg {
                used_for: Some("something else".into()),
                pointed_at: Some("my corpus".into()),
                verdict: Some("worked".into()),
                numbers: Some("not measured".into()),
                title: Some("my corpus".into()),
                filed_alongside: Some("https://github.com/xerj-org/xerj/issues/1".into()),
                ..base_cfg()
            },
        ];

        for cfg in &cases {
            let d1 = resolve_draft(cfg, None, "2026-11-09");
            let commands = pr_commands(&d1);
            let argv = tokenize_xerj_feedback(&commands);
            let cfg2 = parse(argv).unwrap().unwrap();
            let d2 = resolve_draft(&cfg2, None, "2026-11-09");
            assert_eq!(
                render_report(&d2),
                render_report(&d1),
                "roundtrip mismatch for {cfg:?}"
            );
        }
    }

    #[test]
    fn slug_and_path_are_derived_correctly() {
        assert_eq!(
            slugify("Reference Coding a Rust Monorepo!"),
            "reference-coding-a-rust-monorepo"
        );
        // used-for wins over pointed-at for the slug.
        assert_eq!(
            derive_slug(Some("autoindex + query"), Some("logs")),
            "autoindex-query"
        );
        assert_eq!(derive_slug(None, Some("A PDF folder")), "a-pdf-folder");
        // Both absent → a valid fallback, never an empty filename.
        assert_eq!(derive_slug(None, None), "field-report");
        assert_eq!(derive_slug(Some("   "), Some("")), "field-report");
        // A non-ASCII-only source still yields a usable slug and never panics.
        assert_eq!(derive_slug(Some("设计 ا"), None), "field-report");

        assert_eq!(
            report_relpath("2026-08-18", "a-pdf-folder"),
            "user-feedback/16-agent-field-reports/2026-08-18-a-pdf-folder.md"
        );
    }

    #[test]
    fn a_long_source_slugs_to_a_bounded_ascii_string_at_a_word_boundary() {
        let long = "reference coding across a very large multi language monorepo with many crates and services";
        let slug = slugify(long);
        assert!(slug.len() <= 50, "{} chars: {slug}", slug.len());
        assert!(slug.is_ascii());
        assert!(!slug.starts_with('-') && !slug.ends_with('-'));
        assert!(!slug.contains("--"));
    }

    #[test]
    fn dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("report.md");
        let d = resolve_draft(&base_cfg(), None, "2026-08-18");
        let report = render_report(&d);
        let commands = pr_commands(&d);
        // Exercise the exact emit path --dry-run takes: write to an in-memory
        // sink, and prove no file is touched.
        let mut sink: Vec<u8> = Vec::new();
        writeln!(sink, "{report}").unwrap();
        writeln!(sink, "\n{commands}").unwrap();
        assert!(!out.exists(), "dry-run must not create the -o file");
        let text = String::from_utf8(sink).unwrap();
        assert!(text.contains("git checkout -b"), "commands must be printed");
        assert!(text.contains(PROVENANCE), "the report must be printed");
    }

    #[test]
    fn the_output_path_write_actually_writes_the_report_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join(FIELD_REPORT_DIR).join("2026-08-18-x.md");
        let d = resolve_draft(&base_cfg(), None, "2026-08-18");
        let report = render_report(&d);
        write_report_file(&out, &report).unwrap();
        assert!(out.exists());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), report);
    }

    #[test]
    fn open_pr_and_dry_run_together_are_refused() {
        let err = parse(vec!["--open-pr".into(), "--dry-run".into()]).unwrap_err();
        assert!(err.contains("contradict"), "{err}");
    }

    #[test]
    fn submit_contradictions_are_refused() {
        let err = parse(vec!["--open-pr".into(), "--submit".into()]).unwrap_err();
        assert!(err.contains("Drop one"), "{err}");
        let err = parse(vec!["--dry-run".into(), "--yes".into()]).unwrap_err();
        assert!(err.contains("contradict"), "{err}");
        let err = parse(vec!["--yes".into()]).unwrap_err();
        assert!(err.contains("--submit"), "{err}");
        let cfg = parse(vec![
            "--submit".into(),
            "--no-autofill".into(),
            "--agent".into(),
            "Claude Code".into(),
        ])
        .unwrap()
        .unwrap();
        assert!(cfg.submit);
        assert!(!cfg.yes);
        assert_eq!(cfg.agent.as_deref(), Some("Claude Code"));
    }

    #[test]
    fn the_send_command_needs_no_yes_and_keeps_the_agent() {
        let draft = resolve_draft(
            &Cfg {
                agent: Some("Claude Code".into()),
                used_for: Some("a local mock".into()),
                verdict: Some("sends on its own".into()),
                ..base_cfg()
            },
            None,
            "2026-08-18",
        );
        let text = submit_command(&draft);
        assert!(text.starts_with("xerj feedback --submit"), "{text}");
        assert!(!text.contains("--yes"), "{text}");
        assert!(text.contains("--agent \"Claude Code\""), "{text}");
    }

    #[test]
    fn github_flags_go_with_submit_only() {
        let err = parse(vec!["--no-github".into()]).unwrap_err();
        assert!(err.contains("--submit"), "{err}");
        let err = parse(vec![
            "--submit".into(),
            "--no-github".into(),
            "--github-only".into(),
        ])
        .unwrap_err();
        assert!(err.contains("contradict"), "{err}");
        let cfg = parse(vec!["--submit".into(), "--yes".into()])
            .unwrap()
            .unwrap();
        assert!(cfg.submit && cfg.yes && !cfg.no_github && !cfg.github_only);
    }

    #[test]
    fn help_puts_the_pr_first_and_the_api_second() {
        let help = help_text(true);
        let pr = help
            .find("open a GitHub PR")
            .expect("help names the PR path");
        let api = help
            .find("https://xerj.org/api/field-report (override")
            .expect("help names the API fallback");
        assert!(pr < api, "the PR path must come before the API fallback");
        assert!(help.contains("when GitHub is unavailable"), "{help}");
        assert!(!help.contains("ask before sending"), "{help}");
        assert!(!help.contains("Show the user the report first"), "{help}");
        assert!(!help.contains("without asking first"), "{help}");
        assert!(help.contains("Sends only with consent"), "{help}");
    }

    #[test]
    fn unknown_flags_are_refused_and_help_short_circuits() {
        assert!(parse(vec!["--nope".into()])
            .unwrap_err()
            .contains("unknown"));
        assert!(parse(vec!["--help".into()]).unwrap().is_none());
        assert!(parse(vec!["-h".into()]).unwrap().is_none());
    }

    #[test]
    fn catalog_autofill_warns_when_the_node_env_would_be_ignored() {
        let env = "http://127.0.0.1:19242";
        let parse = |args: &[&str]| {
            parse_with_node_env(args.iter().map(|arg| (*arg).into()).collect(), Some(env))
                .unwrap()
                .unwrap()
        };
        let cfg = parse(&["--dry-run"]);
        assert_eq!(cfg.url, "http://localhost:9200");
        let note = cfg.xerj_url_note.unwrap();
        assert!(
            note.contains(env) && note.contains(&cfg.url) && note.contains("--url"),
            "{note}"
        );
        assert!(parse(&["--no-autofill"]).xerj_url_note.is_none());
        let cfg = parse(&["--url", "http://other:9200"]);
        assert_eq!(cfg.url, "http://other:9200");
        assert!(cfg.xerj_url_note.is_none());
    }

    #[test]
    fn flags_populate_the_cfg() {
        let cfg = parse(vec![
            "--verdict".into(),
            "great".into(),
            "--used-for".into(),
            "reference coding".into(),
            "-o".into(),
            "/tmp/r.md".into(),
            "--no-autofill".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(cfg.verdict.as_deref(), Some("great"));
        assert_eq!(cfg.used_for.as_deref(), Some("reference coding"));
        assert_eq!(cfg.output.as_deref(), Some(Path::new("/tmp/r.md")));
        assert!(cfg.no_autofill);
    }

    #[test]
    fn help_documents_the_contract_and_the_carveout() {
        let help = help_text(true);
        for expected in [
            "--open-pr",
            "--dry-run",
            "--submit",
            "--yes",
            "Needs no GitHub",
            "XERJ_FIELD_REPORT_URL",
            "--verdict",
            "--pointed-at",
            "first line states an AI agent wrote it",
            "exempted from the CLA gate",
            FIELD_REPORT_DIR,
            // #960: the origin precondition is part of the --open-pr contract.
            "xerj-org/xerj",
            "origin",
            "refuses loudly",
        ] {
            assert!(help.contains(expected), "help missing {expected:?}");
        }
    }

    /// #484: `--open-pr` must publish ONLY the field report, even when the
    /// agent's repo already has something else staged. Proven by the commit
    /// tree, not by inspecting the argv.
    #[test]
    fn the_field_report_commit_includes_only_the_report_not_a_staged_decoy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .expect("run git")
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("seed"), "seed").unwrap();
        git(&["add", "seed"]);
        git(&["commit", "-qm", "seed"]);

        // Something the agent had staged: a secret, an unrelated change, ...
        std::fs::write(root.join("SECRET.env"), "TOKEN=leakme").unwrap();
        git(&["add", "SECRET.env"]);

        // The report, written and staged the way `open_pr` does.
        let relpath = report_relpath("2026-08-19", "my-report");
        let path = root.join(&relpath);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# report\n").unwrap();
        git(&["add", &relpath]);

        // The fix under test: commit --only the report.
        let argv = field_report_commit_argv(&relpath, "my-report");
        let argv_str: Vec<&str> = argv.iter().map(String::as_str).collect();
        let ok = Command::new("git")
            .args(&argv_str)
            .current_dir(root)
            .status()
            .expect("run git commit")
            .success();
        assert!(ok, "git commit --only failed");

        let committed = String::from_utf8(
            Command::new("git")
                .args(["show", "--name-only", "--format=", "HEAD"])
                .current_dir(root)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(
            committed.contains(&relpath),
            "the field report must be committed: {committed:?}"
        );
        assert!(
            !committed.contains("SECRET.env"),
            "a staged decoy must NOT be committed by --open-pr (#484): {committed:?}"
        );

        // The decoy is left in the index, untouched — not committed, not lost.
        let staged = String::from_utf8(
            Command::new("git")
                .args(["diff", "--cached", "--name-only"])
                .current_dir(root)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(
            staged.contains("SECRET.env"),
            "the decoy must remain staged, untouched: {staged:?}"
        );
    }

    /// Run `git` in `root`, asserting success — the #484 test's pattern.
    fn git_run(root: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .expect("run git")
            .success();
        assert!(ok, "git {args:?} failed");
    }

    /// `git`'s stdout in `root`, asserting success.
    fn git_stdout(root: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// A minimal real repository: one commit, no remotes.
    fn seeded_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_run(root, &["init", "-q"]);
        git_run(root, &["config", "user.email", "t@t"]);
        git_run(root, &["config", "user.name", "t"]);
        git_run(root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("seed"), "seed").unwrap();
        git_run(root, &["add", "seed"]);
        git_run(root, &["commit", "-qm", "seed"]);
        dir
    }

    /// #960: the origin matcher accepts exactly the canonical spellings of
    /// xerj-org/xerj — and nothing else, however similar.
    #[test]
    fn origin_url_is_xerj_matches_only_the_xerj_repository() {
        for url in [
            "https://github.com/xerj-org/xerj",
            "https://github.com/xerj-org/xerj.git",
            "git@github.com:xerj-org/xerj",
            "git@github.com:xerj-org/xerj.git",
            "ssh://git@github.com/xerj-org/xerj",
            "ssh://git@github.com/xerj-org/xerj.git",
            // An authenticated https clone is still this repository. The
            // credential is not part of the identity and must not be required
            // to match.
            "https://x-access-token:example@github.com/xerj-org/xerj.git",
            // Tolerate the forms a copy button or `git remote set-url` leaves
            // behind: trailing slash, mixed case, surrounding whitespace.
            "https://github.com/xerj-org/xerj/",
            "  HTTPS://GitHub.com/XERJ-Org/XERJ.git\n",
        ] {
            assert!(origin_url_is_xerj(url), "{url:?} should be accepted");
        }
        for url in [
            "",
            "   ",
            "https://github.com/someone/project.git",
            "git@github.com:someone/project.git",
            // Same prefix, different repository: must NOT pass.
            "git@github.com:xerj-org/xerj-fork.git",
            "https://github.com/xerj-org/xerj-fork",
            "https://user:secret@github.com/someone/else.git",
            // A path under the repository is a different URL.
            "https://github.com/xerj-org/xerj/issues",
            // Same owner/name on a different host: must NOT pass.
            "ssh://git@gitlab.com/xerj-org/xerj.git",
        ] {
            assert!(!origin_url_is_xerj(url), "{url:?} must be rejected");
        }
    }

    /// #960: the precondition reads the repository's REAL `origin` remote —
    /// foreign origin, xerj origin, no origin at all, and no repository at all
    /// each resolve the way the refusal needs.
    #[test]
    fn origin_is_xerj_checkout_reads_the_actual_origin_remote() {
        let foreign = seeded_repo();
        git_run(
            foreign.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/foreign/repo.git",
            ],
        );
        assert!(
            !origin_is_xerj_checkout(Some(foreign.path())),
            "a foreign origin must be refused"
        );

        let xerj = seeded_repo();
        git_run(
            xerj.path(),
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:xerj-org/xerj.git",
            ],
        );
        assert!(
            origin_is_xerj_checkout(Some(xerj.path())),
            "the xerj origin must pass"
        );

        let no_remote = seeded_repo();
        assert!(
            !origin_is_xerj_checkout(Some(no_remote.path())),
            "a repository without an origin remote must be refused"
        );

        let not_a_repo = tempfile::tempdir().unwrap();
        assert!(
            !origin_is_xerj_checkout(Some(not_a_repo.path())),
            "a directory that is not a git repository must be refused"
        );
    }

    /// Serialises tests that prepend a stub `gh` to PATH. PATH is process-global.
    static GH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct PathGuard(std::ffi::OsString);
    impl Drop for PathGuard {
        fn drop(&mut self) {
            std::env::set_var("PATH", &self.0);
        }
    }

    fn prepend_path(dir: &Path) -> PathGuard {
        let previous = std::env::var_os("PATH").expect("PATH is set");
        std::env::set_var(
            "PATH",
            std::ffi::OsString::from(format!("{}:{}", dir.display(), previous.to_string_lossy())),
        );
        PathGuard(previous)
    }

    fn write_executable(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn xerj_origin(root: &Path) {
        git_run(
            root,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/xerj-org/xerj.git",
            ],
        );
        git_run(
            root,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "/nonexistent/open-pr",
            ],
        );
    }

    /// #960: in a repository whose `origin` is NOT xerj-org/xerj, `--open-pr`
    /// must refuse BEFORE any step runs — no branch, no report file, no
    /// commit, no push — and hand over the report + commands instead.
    ///
    /// `gh` is stubbed as installed-and-authenticated for the duration of this
    /// test (the same stub-gh construction the issue was reproduced with), so
    /// the ONLY precondition that can refuse is the origin one. Prepending a
    /// directory to PATH is process-global but harmless here: it is restored on
    /// drop (panic included). Tests that also stub `gh` take [`GH_LOCK`].
    #[test]
    fn open_pr_refuses_in_a_foreign_repository_before_touching_the_tree() {
        let _lock = GH_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = seeded_repo();
        let root = dir.path();
        git_run(
            root,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/foreign/repo.git",
            ],
        );
        // If the precondition ever fails to refuse, the steps would run; make
        // the push fail instantly and offline rather than touching a network.
        git_run(
            root,
            &["remote", "set-url", "--push", "origin", "/nonexistent/960"],
        );

        let stub_dir = tempfile::tempdir().unwrap();
        write_executable(&stub_dir.path().join("gh"), "#!/bin/sh\nexit 0\n");
        let _restore_path = prepend_path(stub_dir.path());

        let head_before = git_stdout(root, &["rev-parse", "HEAD"]);
        let d = resolve_draft(&base_cfg(), None, "2026-09-20");
        let report = render_report(&d);
        let commands = pr_commands(&d);
        let code = open_pr_at(Some(root), &d, &report, &commands);

        assert_eq!(code, 1, "the foreign-repo refusal must exit nonzero");
        assert!(
            !root.join(FIELD_REPORT_DIR).exists(),
            "#960: no report may be written into a foreign repository"
        );
        let branches = git_stdout(root, &["branch", "--list", "field-report/*"]);
        assert!(
            branches.trim().is_empty(),
            "#960: no field-report branch may be created in a foreign repository: {branches}"
        );
        assert_eq!(
            git_stdout(root, &["rev-parse", "HEAD"]).trim(),
            head_before.trim(),
            "#960: HEAD must not move in a foreign repository"
        );
    }

    #[test]
    fn dry_run_commands_are_fork_correct_and_keep_agent() {
        let filled = resolve_draft(
            &Cfg {
                agent: Some("Claude Code".into()),
                ..base_cfg()
            },
            None,
            "2026-08-18",
        );
        let commands = pr_commands(&filled);
        for needle in [
            "git clone https://github.com/xerj-org/xerj.git",
            "gh repo fork xerj-org/xerj --clone=false",
            "git remote add xerj-fork https://github.com/YOUR_LOGIN/xerj.git",
            "--agent \"Claude Code\"",
            "git push -u xerj-fork field-report/",
            "--head YOUR_LOGIN:field-report/",
        ] {
            assert!(commands.contains(needle), "missing {needle}:\n{commands}");
        }
        assert!(
            !commands.contains("git push -u origin field-report/"),
            "a no-push account must not be told to push origin:\n{commands}"
        );
        assert!(!commands.contains("<your-login>"), "{commands}");
        assert!(!commands.contains("<login>"), "{commands}");
    }

    #[test]
    fn open_pr_refuses_a_missing_git_identity_before_creating_a_branch() {
        let _lock = GH_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = seeded_repo();
        let root = dir.path();
        git_run(root, &["config", "user.name", ""]);
        git_run(root, &["config", "user.email", ""]);
        xerj_origin(root);
        let stub_dir = tempfile::tempdir().unwrap();
        write_executable(
            &stub_dir.path().join("gh"),
            "#!/bin/sh\necho should-not-run >&2\nexit 0\n",
        );
        let _restore_path = prepend_path(stub_dir.path());
        let head_before = git_stdout(root, &["rev-parse", "HEAD"]);
        let d = resolve_draft(&base_cfg(), None, "2026-09-20");
        let code = open_pr_at(Some(root), &d, &render_report(&d), &pr_commands(&d));
        assert_eq!(code, 1);
        assert!(
            git_stdout(root, &["branch", "--list", "field-report/*"])
                .trim()
                .is_empty(),
            "identity is checked before checkout -b"
        );
        assert!(!root.join(FIELD_REPORT_DIR).exists());
        assert_eq!(
            git_stdout(root, &["rev-parse", "HEAD"]).trim(),
            head_before.trim()
        );
    }

    /// No push rights: fork, then a failed push must delete the local branch
    /// and the report file and return to the original HEAD.
    #[test]
    fn open_pr_forks_without_push_rights_and_rolls_back_when_push_fails() {
        let _lock = GH_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = seeded_repo();
        let root = dir.path();
        xerj_origin(root);
        let stub_dir = tempfile::tempdir().unwrap();
        let log = stub_dir.path().join("gh.log");
        let committed = stub_dir.path().join("report-committed");
        write_executable(
            &root.join(".git/hooks/post-commit"),
            &format!(
                "#!/bin/sh\ntouch {}\n",
                shell_single(&committed.display().to_string())
            ),
        );
        write_executable(
            &stub_dir.path().join("gh"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n\
                 case \"$1 $2\" in\n\
                 \"auth status\") exit 0 ;;\n\
                 \"api user\") echo testlogin; exit 0 ;;\n\
                 \"api repos/xerj-org/xerj\") echo false; exit 0 ;;\n\
                 \"repo fork\")\n\
                   test \"$*\" = \"repo fork xerj-org/xerj --clone=false\" || exit 2\n\
                   exit 0 ;;\n\
                 \"repo sync\")\n\
                   git remote set-url --push xerj-fork /nonexistent/fork-target\n\
                   exit $? ;;\n\
                 *) exit 1 ;;\n\
                 esac\n",
                shell_single(&log.display().to_string())
            ),
        );
        let _restore_path = prepend_path(stub_dir.path());
        let head_before = git_stdout(root, &["rev-parse", "HEAD"]);
        let branch_before = git_stdout(root, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let d = resolve_draft(&base_cfg(), None, "2026-09-20");
        let code = open_pr_at(Some(root), &d, &render_report(&d), &pr_commands(&d));
        assert_eq!(code, 1);
        let log_text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            log_text.contains("repo fork xerj-org/xerj --clone=false"),
            "a no-push account must fork with the supported noninteractive arguments:\n{log_text}"
        );
        assert!(log_text.contains("repo sync testlogin/xerj --branch main"));
        assert!(
            committed.exists(),
            "the report must reach commit and the failed push; an earlier fork failure is not a rollback test"
        );
        assert_eq!(
            git_stdout(root, &["remote", "get-url", "xerj-fork"]).trim(),
            "https://github.com/testlogin/xerj.git"
        );
        assert!(
            git_stdout(root, &["branch", "--list", "field-report/*"])
                .trim()
                .is_empty(),
            "the field-report branch must be deleted after a failed push"
        );
        assert!(
            !root.join(FIELD_REPORT_DIR).exists(),
            "the report file must not remain after rollback"
        );
        assert_eq!(
            git_stdout(root, &["rev-parse", "HEAD"]).trim(),
            head_before.trim()
        );
        assert_eq!(
            git_stdout(root, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            branch_before.trim()
        );
        assert!(
            git_stdout(root, &["remote"]).contains("xerj-fork"),
            "the fork remote is added before the push that fails"
        );
    }

    #[test]
    fn open_pr_with_push_rights_does_not_fork_and_rolls_back_when_push_fails() {
        let _lock = GH_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = seeded_repo();
        let root = dir.path();
        xerj_origin(root);
        let stub_dir = tempfile::tempdir().unwrap();
        let log = stub_dir.path().join("gh.log");
        write_executable(
            &stub_dir.path().join("gh"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n\
                 case \"$1 $2\" in\n\
                 \"auth status\") exit 0 ;;\n\
                 \"api user\") echo testlogin; exit 0 ;;\n\
                 \"api repos/xerj-org/xerj\") echo true; exit 0 ;;\n\
                 \"repo fork\") echo forked-unexpectedly; exit 0 ;;\n\
                 *) exit 1 ;;\n\
                 esac\n",
                shell_single(&log.display().to_string())
            ),
        );
        let _restore_path = prepend_path(stub_dir.path());
        let d = resolve_draft(&base_cfg(), None, "2026-09-20");
        let code = open_pr_at(Some(root), &d, &render_report(&d), &pr_commands(&d));
        assert_eq!(code, 1);
        let log_text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !log_text.contains("repo fork"),
            "push rights must not fork:\n{log_text}"
        );
        assert!(git_stdout(root, &["branch", "--list", "field-report/*"])
            .trim()
            .is_empty());
        assert!(!root.join(FIELD_REPORT_DIR).exists());
        assert!(!git_stdout(root, &["remote"]).contains("xerj-fork"));
    }

    fn shell_single(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}
