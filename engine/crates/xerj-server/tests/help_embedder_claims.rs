//! rc.106 respin: every `--help` page of the binary and the MCP tool list say
//! what the embedder really does.
//!
//! From rc.106 the default `embedding.mode = auto` gives a NEW semantic index
//! the built-in neural model, and an index keeps the embedder it was built
//! with. rc.105's rule, "semantic search embeds with lexical feature hashing
//! unless the node was started with --embed-mode neural", stayed in `xerj code
//! --help` after #3918, because that audit grepped the source for phrases
//! instead of running each help text. The opt-out was also described as
//! keeping rc.105's behaviour, while an index the default built neural does
//! not open under it (503).
//!
//! This test runs the help of every subcommand `main` dispatches and every
//! verb their own dispatchers accept, checks that the help texts name no
//! command this list misses, and reads `tools/list` from `xerj mcp` (default
//! and `--tools all`). It fails on any of the stale phrases below.
//!
//! No node is needed: help pages and `tools/list` answer locally. HOME and the
//! working directory are throwaway, and the environment turns off feedback,
//! node autostart and the neural default, so nothing loads a model.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

/// Every top-level subcommand: `is_top_level_command` in `src/main.rs`, plus
/// `connect`, which `async_main` dispatches without listing it there.
const TOP_LEVEL: &[&str] = &[
    "index",
    "search",
    "bench",
    "pack",
    "tools",
    "prefetch",
    "rg",
    "grep",
    "find",
    "refs",
    "references",
    "batch-search",
    "eval",
    "sessions",
    "def",
    "status",
    "init",
    "gain",
    "autoindex",
    "sources",
    "brain",
    "share",
    "feedback",
    "storage",
    "memory",
    "code",
    "corpus",
    "hub",
    "ask",
    "trace",
    "mcp",
    "service",
    "connect",
];

/// The verbs each command's own dispatcher accepts: `xerj_autoindex::cli::parse`
/// (autoindex), `xerj_autoindex::xc::run_corpus_cli` (corpus),
/// `xerj_hub::cli::run_hub_cli` (hub), `xerj_common::service::run_cli`
/// (service), `storage_cli::run` (storage), `memory_cli` (memory),
/// `sessions::run_cli` (sessions) and the `init hook` branch of `main`
/// (the hook runner: it has no help page and prints nothing, see
/// [`SILENT_PAGES`]).
const NESTED: &[(&str, &[&str])] = &[
    ("autoindex", &["map", "status", "remove"]),
    (
        "corpus",
        &["add", "own", "build", "sign", "keygen", "index", "list"],
    ),
    (
        "hub",
        &[
            "build-pack",
            "build-catalogue",
            "sync",
            "pull",
            "find",
            "feedback",
            "status",
            "stop",
            "config",
        ],
    ),
    ("service", &["install", "uninstall", "status"]),
    ("storage", &["gc"]),
    ("memory", &["store"]),
    ("sessions", &["import"]),
    ("init", &["hook"]),
];

/// Pages that may print nothing and still exit 0: `init hook` is what the
/// installed agent hooks run, and it fails open in silence.
const SILENT_PAGES: &[&[&str]] = &[&["init", "hook", "--help"]];

/// Help pages reached with a flag instead of `--help` after a verb.
const FLAG_PAGES: &[&[&str]] = &[
    &["autoindex", "--help-vector"],
    &["sources", "--types", "--help"],
];

/// rc.105's embedder rule and its opt-out claim. Compared lowercased, with
/// line breaks folded to single spaces.
const RC105_PHRASES: &[&str] = &[
    "unless the node was started with --embed-mode neural",
    "unless the node is started with --embed-mode neural",
    "unless you start the node with --embed-mode neural",
    "embed with lexical feature hashing unless",
    "the default embedding mode is lexical",
    "the default embedder is lexical",
    "default is lexical feature hashing",
    "lexical by default",
    "keeps rc.105's behaviour",
    "keeps rc.105 behaviour",
    "keep rc.105's behaviour",
    "keeps lexical with no load attempt. an existing index keeps",
];

/// rc.105's one-embedder-per-node model, where rc.106 decides per index.
const PER_NODE_PHRASES: &[&str] = &[
    "when the node embeds with a real model",
    "by the node's embedder",
];

fn folded(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Run the binary with a throwaway HOME and working directory. Returns the
/// exit code, stdout and stderr.
fn xerj(home: &Path, args: &[&str], stdin: Option<&str>) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xerj"));
    cmd.args(args)
        .current_dir(home.join("work"))
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XERJ_AUTO_NEURAL", "0")
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .env("XERJ_NO_AUTOSTART", "1")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in [
        "XERJ_URL",
        "XERJ_API_KEY",
        "XERJ_MCP_TOOLS",
        "XERJ_EMBED_MODE",
        "XERJ_CONFIG",
        "XERJ_FACTS_MODEL_DIR",
    ] {
        cmd.env_remove(var);
    }
    let mut child = cmd.spawn().expect("run the xerj binary");
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().expect("stdin pipe");
        pipe.write_all(input.as_bytes()).expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait for xerj");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `xerj <cmd>` words on the indented command lines of the top-level help,
/// including the `xerj rg | grep` alternative. `xerj corpus add|index|list`
/// names `corpus`: its verbs are not top-level commands. A line that starts
/// with a flag (`xerj -d ./data`) starts the server and names no command.
fn commands_named_in(top_help: &str) -> BTreeSet<String> {
    let word = |s: &str| -> String {
        if !s.starts_with(|c: char| c.is_ascii_lowercase()) {
            return String::new();
        }
        s.chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '-')
            .collect()
    };
    let mut found = BTreeSet::new();
    for line in top_help.lines() {
        if !line.starts_with(char::is_whitespace) {
            continue;
        }
        let Some(mut rest) = line.trim_start().strip_prefix("xerj ") else {
            continue;
        };
        loop {
            let w = word(rest);
            if w.is_empty() {
                break;
            }
            let after = &rest[w.len()..];
            // `xerj autoindex ref/sled`: a path follows, the word was the command.
            if !(after.is_empty() || after.starts_with([' ', '\t', '|'])) {
                break;
            }
            found.insert(w);
            let next = after.trim_start_matches(' ');
            match next.strip_prefix('|') {
                Some(alt) if after.len() - next.len() <= 1 => {
                    rest = alt.trim_start_matches(' ');
                }
                _ => break,
            }
        }
    }
    found
}

fn stale_phrases_in(text: &str) -> Vec<&'static str> {
    let flat = folded(text);
    RC105_PHRASES
        .iter()
        .chain(PER_NODE_PHRASES)
        .copied()
        .filter(|p| flat.contains(p))
        .collect()
}

#[test]
fn every_help_page_states_the_rc106_embedder() {
    let home = tempfile::tempdir().expect("temp HOME");
    std::fs::create_dir_all(home.path().join("work")).unwrap();

    let mut pages: Vec<Vec<&str>> = vec![vec!["--help"]];
    for cmd in TOP_LEVEL {
        pages.push(vec![cmd, "--help"]);
    }
    for (cmd, verbs) in NESTED {
        for verb in *verbs {
            pages.push(vec![cmd, verb, "--help"]);
        }
    }
    for page in FLAG_PAGES {
        pages.push(page.to_vec());
    }

    let mut failures = Vec::new();
    let mut top_help = String::new();
    let mut code_help = String::new();
    for args in &pages {
        let (code, stdout, stderr) = xerj(home.path(), args, None);
        let text = format!("{stdout}{stderr}");
        let shown = args.join(" ");
        let silent_ok = SILENT_PAGES.contains(&args.as_slice());
        if code != Some(0) || (stdout.trim().is_empty() && !silent_ok) {
            failures.push(format!(
                "`xerj {shown}` exited {code:?} with {} bytes of stdout:\n{text}",
                stdout.len()
            ));
            continue;
        }
        for phrase in stale_phrases_in(&text) {
            failures.push(format!("`xerj {shown}` says {phrase:?}"));
        }
        match args.as_slice() {
            ["--help"] => top_help = stdout,
            ["code", "--help"] => code_help = stdout,
            _ => {}
        }
    }

    // A command the top-level help names but this test does not run would
    // be an unaudited help page.
    let listed: BTreeSet<String> = TOP_LEVEL.iter().map(|c| c.to_string()).collect();
    for word in commands_named_in(&top_help) {
        if !listed.contains(&word) {
            failures.push(format!(
                "`xerj --help` names `xerj {word}`, which this test does not run"
            ));
        }
    }

    // What rc.106 does, said where an agent reads it first.
    let top = folded(&top_help);
    for needle in [
        "a new semantic_text index gets the neural model",
        "an existing index keeps the embedder it recorded",
        "an index built neural does not open (503) under xerj_auto_neural=0, \
         --embed-mode lexical or rc.105",
    ] {
        if !top.contains(needle) {
            failures.push(format!("`xerj --help` lacks {needle:?}"));
        }
    }
    let code = folded(&code_help);
    for needle in [
        "embed the query with the embedder each corpus index was built with",
        "xerj_auto_neural=0",
    ] {
        if !code.contains(needle) {
            failures.push(format!("`xerj code --help` lacks {needle:?}"));
        }
    }

    assert!(
        failures.is_empty(),
        "{} help problem(s), {} pages run:\n{}",
        failures.len(),
        pages.len(),
        failures.join("\n")
    );
}

#[test]
fn mcp_tool_lists_state_the_rc106_embedder() {
    let home = tempfile::tempdir().expect("temp HOME");
    std::fs::create_dir_all(home.path().join("work")).unwrap();
    let requests = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"help-audit","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        "\n"
    );
    let mut failures = Vec::new();
    for (label, extra) in [("default", None), ("--tools all", Some("all"))] {
        let mut args = vec!["mcp", "--url", "http://127.0.0.1:9", "--disable-feedback"];
        if let Some(tools) = extra {
            args.extend(["--tools", tools]);
        }
        let (_, stdout, stderr) = xerj(home.path(), &args, Some(requests));
        let mut text = String::new();
        let mut tools = 0;
        for line in stdout.lines() {
            let Ok(msg) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match msg.get("id").and_then(Value::as_i64) {
                Some(1) => text.push_str(&msg["result"]["instructions"].to_string()),
                Some(2) => {
                    let list = msg["result"]["tools"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    tools = list.len();
                    // Every description, of the tool and of each argument.
                    text.push_str(&Value::Array(list).to_string());
                }
                _ => {}
            }
        }
        if tools == 0 {
            failures.push(format!(
                "{label}: no tools/list answer\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ));
            continue;
        }
        for phrase in stale_phrases_in(&text) {
            failures.push(format!(
                "{label} tools/list ({tools} tools) says {phrase:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn command_lines_of_the_top_level_help_are_parsed() {
    let help = "USAGE:\n    xerj autoindex <folder> [OPTIONS]   index\n    \
                xerj corpus add|index|list          corpora\n    \
                xerj rg | grep  <args>  matches\n    xerj [OPTIONS]  start\n    \
                xerj autoindex ref/sled  # a folder\n         xerj -d ./data\n";
    let found: Vec<String> = commands_named_in(help).into_iter().collect();
    assert_eq!(found, ["autoindex", "corpus", "grep", "rg"]);
}
