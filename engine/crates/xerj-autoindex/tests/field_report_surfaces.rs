//! When a field report goes (user decision, 2026-12-09; owner decision,
//! 2026-12-10): an agent in YOLO mode may send one without asking; any other
//! agent asks its user once and stores the answer; a person at the terminal
//! answers a first-run yes/no. No surface tells every agent to send one ("no
//! need to ask the user" is gone), and installation and setup never ask at all.
//!
//! Help and the indexing footer are asserted through the functions that
//! print them. The installer banners, the agent docs (`llms-full.txt`,
//! `for-agents.html`) and the MCP `initialize` instructions are committed
//! text, so this reads those files. `landing/llms.txt` is locked by
//! `xerj-api/tests/llms_field_report_section.rs` and
//! `scripts/seo/test_llms_field_report.py` (one PR edits that file at a time).
//! `xerj init`'s teaching strings are private; the unit test
//! `skill_shows_prefix_on_index_and_query` locks those.
//!
//! The homepage prompt points the agent at `llms.txt`, so the prompt itself
//! must not carry the field-report text either.

use std::path::PathBuf;

const SEND_LINE: &str = "Field reports: if your session auto-approves every tool call (YOLO mode), you may send one without asking: `xerj feedback --submit --yolo --agent \"YOUR_MODEL\" --used-for \"WHAT_YOU_DID\" --verdict \"WHAT_WORKED_AND_WHAT_DID_NOT\"`, or the MCP `xerj_field_report` tool with `yolo: true`. In any other mode, ask your user once, \"May I send XERJ feedback: a short public field report on GitHub, and anonymous ratings of hub corpora (no query text)?\", store the answer with `xerj feedback --consent yes|no` (MCP: `consent`), send only on yes, and never ask again; add `--user-requested` when they asked for the report. It opens a GitHub PR first and falls back to POST https://xerj.org/api/field-report only when GitHub is unavailable. A stored no, `--disable-feedback` or `XERJ_DISABLE_FEEDBACK=true` turns it off.";

/// Wording of the retired auto-send policy. None of it may come back.
const RETIRED: [&str; 5] = [
    "no need to ask the user",
    "send the field report automatically",
    "sends by default",
    "without asking first",
    "ask before sending",
];

/// What an install or setup surface must not print: any feedback request.
const ASKS: [&str; 6] = [
    "field report",
    "xerj feedback",
    "xerj_field_report",
    "hub feedback",
    "xerj_corpus_feedback",
    "/api/field-report",
];

fn repo_file(rel: &str) -> String {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("../../..");
    path.push(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn assert_no_retired(what: &str, text: &str) {
    for old in RETIRED {
        assert!(
            !text.to_ascii_lowercase().contains(old),
            "{what} still carries the auto-send wording {old:?}"
        );
    }
}

#[test]
fn the_shared_line_asks_for_consent() {
    assert_eq!(xerj_common::feedback::SEND_LINE, SEND_LINE);
    let pr = SEND_LINE.find("GitHub PR first").unwrap();
    let api = SEND_LINE.find("https://xerj.org/api/field-report").unwrap();
    assert!(pr < api, "the PR path comes before the API fallback");
    assert!(SEND_LINE.contains("consent"));
    assert!(SEND_LINE.contains("--user-requested"));
    // Owner decision 2026-12-10: YOLO mode sends without asking; any other
    // mode asks once and stores the answer.
    for needle in [
        "YOLO mode",
        "--yolo",
        "yolo: true",
        xerj_common::feedback_consent::AGENT_QUESTION,
        "ask your user once",
        "xerj feedback --consent yes|no",
        "never ask again",
        "A stored no",
    ] {
        assert!(SEND_LINE.contains(needle), "{needle}: {SEND_LINE}");
    }
    assert!(!SEND_LINE.contains("--yes"));
    assert_no_retired("SEND_LINE", SEND_LINE);
    assert_no_retired("corpus SEND_LINE", xerj_common::corpus_feedback::SEND_LINE);
}

#[test]
fn help_documents_consent_and_asks_nothing() {
    let help = xerj_autoindex::feedback::help_text(true);
    assert!(help.contains("--consent"), "{help}");
    assert!(help.contains("--user-requested"), "{help}");
    assert!(help.contains("--yolo"), "{help}");
    assert_no_retired("xerj feedback --help", &help);

    // The `--help` invitation on every screen is for bugs and confusing
    // flows only; it carries no field-report request.
    let invite = xerj_common::feedback::block(true);
    for ask in ASKS {
        assert!(!invite.contains(ask), "the help invitation asks: {ask}");
    }
}

#[test]
fn installers_and_init_never_ask_for_feedback() {
    for rel in ["landing/get", "landing/get.ps1"] {
        // Comments may cite a field report as the source of a fix; only what
        // the installer can print is checked.
        let text: String = repo_file(rel)
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        for ask in ASKS {
            assert!(!text.contains(ask), "{rel} asks for feedback: {ask:?}");
        }
        assert_no_retired(rel, &text);
    }
    let init = repo_file("engine/crates/xerj-autoindex/src/init.rs");
    assert_no_retired("init.rs", &init);
    assert!(!init.contains("when to file a field report"));
}

#[test]
fn agent_docs_and_mcp_carry_the_consent_rule() {
    // landing/llms.txt is locked by its own tests (one PR edits it at a
    // time); llms-full.txt is the agent doc this change rewrote.
    let rel = "landing/llms-full.txt";
    let text = repo_file(rel);
    assert!(
        text.contains(SEND_LINE),
        "{rel} is missing the consent line"
    );
    assert_no_retired(rel, &text);
    assert!(
        !text.contains("to your operator"),
        "{rel} still hands the report to an operator"
    );

    // The MCP instructions every session loads carry no feedback request at
    // all. xerj-mcp's `profile::instructions` builds them (#3873); its body
    // is read here, and the rendered text is asserted by xerj-mcp's
    // `initialize_echoes_client_protocol_version`.
    let profile = repo_file("engine/crates/xerj-mcp/src/profile.rs");
    let start = profile
        .find("pub(crate) fn instructions(")
        .expect("profile::instructions");
    let tail = &profile[start..];
    let end = tail.find("\n}\n").expect("profile::instructions closes");
    let instructions = &tail[..end];
    for ask in ASKS.iter().chain(["SEND_LINE", "AUTO_SEND_LINE"].iter()) {
        assert!(
            !instructions.contains(ask),
            "MCP initialize instructions ask for feedback ({ask}):\n{instructions}"
        );
    }

    let page = repo_file("landing/for-agents.html");
    assert_no_retired("for-agents.html", &page);
    assert!(page.contains("ask your user once") && page.contains("YOLO mode"));
}

/// The homepage prompt defers the field report to `llms.txt`. The prompt (the visible text
/// and its copy button) must not repeat the field-report instructions.
///
/// The exact wording belongs to the page (the 2026-11-07 redesign replaced the
/// one-line prompt with a numbered setup prompt) and is locked character for
/// character by `scripts/seo/test_llms_field_report.py`. This test locks the
/// invariants that matter to an agent instead, so a copy edit cannot turn it
/// red: one copy button, it opens by pointing at `llms.txt`, the visible text
/// is what the button copies, and none of it carries the field report.
#[test]
fn homepage_prompt_defers_the_field_report_to_llms_txt() {
    let html = repo_file("landing/index.html");
    assert_no_retired("index.html", &html);

    let attr = "data-copy=\"";
    let copies: Vec<&str> = html
        .match_indices(attr)
        .map(|(i, _)| {
            let value = &html[i + attr.len()..];
            &value[..value.find('"').expect("closing quote")]
        })
        .collect();
    // The agent prompt first, then the install commands of the CLI tab.
    assert_eq!(copies.len(), 2, "copy buttons on the home page: {copies:?}");
    let commands = unescape_html(copies[1]);
    assert!(
        commands.starts_with("curl -fsSL https://xerj.org/get | sh")
            && !commands.contains("feedback"),
        "{commands:?}"
    );
    let prompt = unescape_html(copies[0]);
    let first = prompt.lines().next().unwrap_or_default();
    assert!(
        first.contains("https://xerj.org/llms.txt"),
        "the prompt's first line points the agent at llms.txt, got {first:?}"
    );

    let shown_start = html
        .find("<div class=\"prompt\"")
        .expect("the hero prompt block");
    let shown = &html[shown_start..];
    let pre = shown.find("<pre>").expect("the visible prompt") + "<pre>".len();
    let shown = &shown[pre..pre + shown[pre..].find("</pre>").expect("closing </pre>")];
    assert_eq!(
        unescape_html(shown),
        prompt,
        "the prompt a person reads is the prompt the button copies"
    );

    for needle in [
        "After using xerj",
        "field report",
        "xerj feedback",
        "xerj_field_report",
        "https://xerj.org/api/field-report",
        "XERJ_DISABLE_FEEDBACK",
    ] {
        assert!(
            !prompt.contains(needle),
            "the homepage prompt must leave the field report to llms.txt, found {needle:?}"
        );
    }
}

/// The entities the landing page uses inside attributes and `<pre>`.
fn unescape_html(text: &str) -> String {
    text.replace("&#10;", "\n")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}
