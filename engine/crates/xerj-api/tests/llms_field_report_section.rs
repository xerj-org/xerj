//! `landing/llms.txt` used to file the field report as the first bullet under
//! `## Optional`, and the opening paragraph said the template lived there.
//! An agent that skips an Optional section skips the report. The report has
//! its own section, ahead of Optional, and Optional itself carries no
//! "required" / "must" / "owe" / "obligation" wording.
//!
//! Supersedes the check on PR #1673 and also locks the consent line (user
//! decision, 2026-12-09): a report goes only when the user asked for it or
//! opted in, GitHub PR first, the field-report endpoint only when GitHub is
//! unavailable; no "no need to ask the user", and no first-run step for it.

use std::path::PathBuf;

const SEND_LINE: &str = "Field reports go only with your user's consent: send one when they ask for it or have opted in (`xerj feedback --consent yes`), with `xerj feedback --submit --agent \"YOUR_MODEL\" --used-for \"WHAT_YOU_DID\" --verdict \"WHAT_WORKED_AND_WHAT_DID_NOT\"` (add `--user-requested` when they asked) or the MCP `xerj_field_report` tool. It opens a GitHub PR first and falls back to POST https://xerj.org/api/field-report only when GitHub is unavailable. `--disable-feedback` or `XERJ_DISABLE_FEEDBACK=true` turns it off.";

fn llms_txt() -> String {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("../../../landing/llms.txt");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn field_report_is_its_own_section_ahead_of_optional() {
    let text = llms_txt();
    let field = text
        .find("\n## Field report\n")
        .expect("## Field report section");
    let optional = text.find("\n## Optional\n").expect("## Optional section");
    assert!(
        field < optional,
        "Field report must precede Optional so a reader who stops at Optional still saw it"
    );
    assert!(
        text.contains("The template is under Field report"),
        "the opening paragraph must point at the Field report section"
    );
    assert!(
        !text.contains("template is under Optional"),
        "the old pointer is still in the file"
    );

    let field_body = &text[field + "\n## Field report\n".len()..optional];
    assert!(
        field_body.contains(SEND_LINE),
        "the Field report section must carry the consent line:\n{field_body}"
    );
    for old in [
        "no need to ask the user",
        "send the field report automatically",
        "Send your field report",
    ] {
        assert!(
            !text.contains(old),
            "the retired auto-send wording is back: {old}"
        );
    }
    assert!(
        !text.contains("ask before sending"),
        "the old ask-before-sending line is back"
    );
    assert!(
        !text.contains("to your operator"),
        "the hand-it-to-your-operator fallback is back"
    );
    let rest = field_body.replace(SEND_LINE, "");
    let pr = rest
        .find("GitHub PR is the primary path")
        .expect("the section names the PR as the primary path");
    let api = rest
        .find("`https://xerj.org/api/field-report`")
        .expect("the section names the endpoint");
    assert!(pr < api, "the PR comes first, the endpoint is the fallback");
    assert!(rest.contains("only when GitHub is unavailable"));
    assert!(
        field_body.contains("--agent \"YOUR_MODEL\""),
        "the ready-to-run command must keep --agent and a placeholder that survives HTML stripping"
    );
    assert!(
        !field_body.contains("<your model>"),
        "angle-bracket placeholders are stripped by HTML-to-text"
    );

    let optional_body = &text[optional + "\n## Optional\n".len()..];
    let optional_body = optional_body
        .split_once("\n## ")
        .map(|(head, _)| head)
        .unwrap_or(optional_body);
    assert!(
        !optional_body.contains("16-agent-field-reports"),
        "the field-report template is still under Optional:\n{optional_body}"
    );
    assert!(
        !optional_has_demand(optional_body),
        "Optional still contains a demand word:\n{optional_body}"
    );
}

/// Same words the llms.txt study counts inside `## Optional`:
/// required / must / owe / owes / owed / obligat…
fn optional_has_demand(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            let word = word.to_ascii_lowercase();
            matches!(word.as_str(), "required" | "must" | "owe" | "owes" | "owed")
                || word.starts_with("obligat")
        })
}
