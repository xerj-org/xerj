//! The search hooks `xerj init` sets up (#2642), and what they answer.
//! Host contract: https://code.claude.com/docs/en/hooks (UserPromptSubmit,
//! PreToolUse, PostToolUse). Gemini: https://geminicli.com/docs/hooks/reference/#aftertool (milliseconds).
//!
//! Modes, chosen at setup (`--mode`; Claude default `prefetch,rewrite`, as in
//! the npm installer in packaging/npm/xerj; Gemini: `hint` only):
//! * `prefetch`: UserPromptSubmit adds the `xerj prefetch` page for the prompt:
//!   numbered lines of the files that answer it, <= [`PREFETCH_BYTES`].
//! * `compact`: PostToolUse Grep: the result again from `xerj rg --keep-top 3`
//!   (the same matches from disk, ranked, grouped by file; matches are left out
//!   only past 8000 characters, never from the first three files), with the code
//!   around the best matches (`--code`), ranked with the prompt of the session.
//! * `rewrite`: `compact`, and the same for a Bash command that is only
//!   `rg`/`grep`/`egrep`/`fgrep` searches ([`search_again`]).
//! * `memory`: UserPromptSubmit recalls matching notes via `xerj prefetch --memory`
//!   and PostToolUse `Write|Edit|MultiEdit` captures notes under `notes/` into
//!   `/_memory/{ns}` silently.
//! * `hint`: the original #2642 advisory line on Grep/Glob/3rd Read, and on a
//!   Bash command that runs a search: Claude Code builds without a Grep tool
//!   search through Bash (`rg`, `grep`, `find`), so the Claude matcher
//!   includes Bash and [`bash_searches`] decides, before any file or network
//!   I/O, whether a command is a search at all (#3869).
//!
//! #2642's rule still binds the search modes: they never return a permission
//! decision, never rewrite the agent's input and never exit 2, so the host's
//! permission flow and the tool call the agent chose are unchanged; prefetch
//! adds context, compact and rewrite only re-render a result the agent already
//! got. (Hooks an rc.107 init wrote rewrite the Bash command itself until
//! `xerj init` runs again.) Every failure abstains silently. The one exception is the shell guard
//! (on unless `--no-shell-guard`; Claude only): a Bash wait loop whose
//! `pgrep -f` pattern matches its own shell cannot end, so it is rewritten
//! (updatedInput, no decision) or, when that is impossible, denied
//! (crate::shell_guard). No correct command is touched.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

// Reuse the session hook's bounded, no-symlink, private/atomic file operations.
use crate::session_memory::{atomic, digest, encode, lock, loopback, private_dir, quote, read};
use crate::tinygrep::CODE_BYTES;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Host {
    #[default]
    Claude,
    Gemini,
}

impl Host {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "claude" => Ok(Self::Claude),
            "gemini" => Ok(Self::Gemini),
            _ => anyhow::bail!("unknown search hint host '{value}'; use claude or gemini"),
        }
    }
    const fn directory(self) -> &'static str {
        match self {
            Self::Claude => ".claude/xerj-hints",
            Self::Gemini => ".gemini/xerj-hints",
        }
    }
    const fn settings(self) -> &'static str {
        match self {
            Self::Claude => ".claude/settings.json",
            Self::Gemini => ".gemini/settings.json",
        }
    }
    fn event(self) -> &'static str {
        match self {
            Self::Claude => "PreToolUse",
            Self::Gemini => "AfterTool",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Gemini => "Gemini CLI",
        }
    }
    fn flag(self) -> &'static str {
        match self {
            Self::Claude => "",
            Self::Gemini => " --host gemini",
        }
    }
    fn tool(self, name: &str) -> Option<&'static str> {
        match (self, name) {
            (Self::Claude, "Read") | (Self::Gemini, "read_file") => Some("Read"),
            (Self::Claude, "Grep") | (Self::Gemini, "grep_search" | "search_file_content") => {
                Some("Grep")
            }
            (Self::Claude, "Glob") | (Self::Gemini, "glob") => Some("Glob"),
            _ => None,
        }
    }
}

/// What `xerj init --hooks` installs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Modes {
    hint: bool,
    prefetch: bool,
    compact: bool,
    rewrite: bool,
    memory: bool,
    guard: bool,
}

impl Modes {
    /// The #2642 advisory hint alone: what every version-1 config means.
    pub(crate) const HINT: Self = Self {
        hint: true,
        prefetch: false,
        compact: false,
        rewrite: false,
        memory: false,
        guard: false,
    };

    /// `mode`: a comma list of `prefetch`, `compact`, `rewrite`, `memory`, or
    /// `hint` alone; `None` is the host default. `guard`: the shell guard
    /// (Claude only).
    pub(crate) fn parse(host: Host, mode: Option<&str>, guard: bool) -> Result<Self> {
        let mode = mode.unwrap_or(match host {
            Host::Claude => "prefetch,rewrite",
            Host::Gemini => "hint",
        });
        let mut m = Self {
            guard: guard && host == Host::Claude,
            ..Self::default()
        };
        for part in mode.split(',').filter(|p| !p.is_empty()) {
            match part {
                "hint" => m.hint = true,
                "prefetch" => m.prefetch = true,
                "compact" => m.compact = true,
                "rewrite" => m.rewrite = true,
                "memory" => m.memory = true,
                other => anyhow::bail!(
                    "unknown hook mode '{other}'; use prefetch, compact, rewrite, and/or memory (comma list), or hint"
                ),
            }
        }
        ensure!(
            m.hint || m.prefetch || m.compact || m.rewrite || m.memory,
            "--mode needs prefetch, compact, rewrite, memory or hint"
        );
        ensure!(
            !(m.hint && (m.prefetch || m.compact || m.rewrite || m.memory)),
            "hint does not combine with prefetch/compact/rewrite/memory"
        );
        ensure!(
            host == Host::Claude || m == Self::HINT,
            "Gemini CLI search hooks support --mode hint only"
        );
        Ok(m)
    }

    fn mode(self) -> String {
        [
            (self.hint, "hint"),
            (self.prefetch, "prefetch"),
            (self.compact, "compact"),
            (self.rewrite, "rewrite"),
            (self.memory, "memory"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(",")
    }
}

/// One settings group `xerj init --hooks` owns, and the event array it is in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Owned {
    event: String,
    group: Value,
}

/// True when a Bash command line runs a file-search tool at the head of a
/// pipeline: `rg`, `grep` (`egrep`, `fgrep`), `find`, `fd`, `ag`, `ack`,
/// `git grep`. A `grep` that only filters another command's output
/// (`cargo test | grep FAILED`) is not a search of the folder and does not
/// count. Only command words are read; no argument is kept, sent or stored.
/// Quoting is followed far enough that a `|` inside a pattern does not split.
fn bash_searches(command: &str) -> bool {
    fn head_searches(segment: &str) -> bool {
        let mut words = segment.split_whitespace().skip_while(|w| {
            w.contains('=') || matches!(*w, "command" | "sudo" | "time" | "exec" | "nice")
        });
        let Some(word) = words.next() else {
            return false;
        };
        match word.rsplit('/').next().unwrap_or(word) {
            "rg" | "grep" | "egrep" | "fgrep" | "find" | "fd" | "ag" | "ack" => true,
            "git" => words.find(|w| !w.starts_with('-')) == Some("grep"),
            _ => false,
        }
    }
    let mut segment = String::new();
    let mut piped = false;
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        let next_piped = match c {
            '\'' | '"' => {
                quote = Some(c);
                continue;
            }
            '|' => chars.next_if_eq(&'|').is_none(),
            '&' => {
                chars.next_if_eq(&'&');
                false
            }
            ';' | '\n' | '(' | ')' | '{' | '}' | '`' => false,
            _ => {
                segment.push(c);
                continue;
            }
        };
        if !piped && head_searches(&segment) {
            return true;
        }
        segment.clear();
        piped = next_piped;
    }
    !piped && head_searches(&segment)
}

#[cfg(test)]
const DIRECTORY: &str = Host::Claude.directory();
#[cfg(test)]
const SETTINGS: &str = Host::Claude.settings();
const LIMIT: u64 = 64 * 1024;
/// A hook event: a PostToolUse Grep event carries the whole Grep result.
const INPUT_LIMIT: u64 = 1024 * 1024;
const INTERVAL: u64 = 10;
const MAX_SESSIONS: usize = 64;
/// `xerj prefetch --budget` / `--timeout-ms`, as the npm hook passes them.
/// Claude Code puts at most 10,000 characters of a hook's context in the
/// conversation; over that it saves them to a file and shows the first 2,000.
pub const PREFETCH_BYTES: usize = 9700;
/// Of these, the most a project's saved notes take.
const MEMORY_BYTES: usize = 2500;
/// 4000, not 3000: never-seen prompts took 1-3 s in round 3 and 3 of 10 on
/// the largest corpus hit a 3000 ms budget and injected nothing. The cost is
/// up to a second more wait before the first turn on a slow node. It is also
/// `xerj prefetch`'s own default (`xerj_mcp::prefetch`), so a run without
/// `--timeout-ms` measures what the hooks get.
pub const PREFETCH_MS: u64 = 4000;
/// A Grep result at most this long is left alone. A longer one is grouped by
/// file and loses matches only past `xerj rg`'s own budget
/// ([`crate::tinygrep::DEFAULT_BUDGET`]).
const COMPACT_ABOVE: usize = 1500;
const KEEP_TOP: &str = "3";
const RG_MS: u64 = 3500;

/// Version 1 (the #2642 hint alone) keeps its exact on-disk form, so an older
/// binary can still read and remove it; version 2 owns one group per mode.
#[derive(Serialize, Deserialize)]
struct Config {
    version: u32,
    enabled: bool,
    project: PathBuf,
    url: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    group: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<Owned>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    guard: bool,
}

impl Config {
    fn owned(&self, host: Host) -> Vec<Owned> {
        if self.version == 1 {
            vec![Owned {
                event: host.event().into(),
                group: self.group.clone(),
            }]
        } else {
            self.groups.clone()
        }
    }
    /// Whether the installed hooks replace the result of a Bash search.
    fn replaces_bash_results(&self) -> bool {
        self.groups.iter().any(|g| {
            let matcher = g.group["matcher"].as_str().unwrap_or_default();
            g.event == "PostToolUse" && matcher.split('|').any(|m| m == "Bash")
        })
    }
    fn modes(&self, host: Host) -> Result<Modes> {
        match self.version {
            1 => Ok(Modes::HINT),
            2 => Modes::parse(host, self.mode.as_deref(), self.guard),
            _ => anyhow::bail!("unsupported search hint configuration"),
        }
    }
}

fn command(host: Host, project: &Path, binary: &Path) -> Result<String> {
    let project = project.to_str().context("project path must be UTF-8")?;
    let binary = binary.to_str().context("binary path must be UTF-8")?;
    ensure!(
        !project.chars().chain(binary.chars()).any(char::is_control),
        "control characters in hook paths"
    );
    Ok(format!(
        "{} init hook --project {}{}",
        quote(binary),
        quote(project),
        host.flag()
    ))
}

/// The #2642 hint group. Its matcher includes Bash since #3869; a
/// configuration an older binary wrote keeps the group it stored, so removal
/// still matches what is in the settings file.
fn group(host: Host, project: &Path, binary: &Path) -> Result<Value> {
    let (matcher, timeout) = match host {
        Host::Claude => ("Grep|Glob|Read|Bash", 2),
        // Gemini regex matchers are unanchored by default. Do not match MCP tools.
        Host::Gemini => ("^(grep_search|search_file_content|glob|read_file)$", 2000),
    };
    Ok(json!({"matcher":matcher, "hooks":[{
        "type":"command", "command":command(host, project, binary)?,
        "timeout":timeout
    }]}))
}

/// Every group these modes install, in a fixed order.
fn groups_for(host: Host, modes: Modes, project: &Path, binary: &Path) -> Result<Vec<Owned>> {
    let cmd = command(host, project, binary)?;
    let hook = |timeout: u64| json!([{"type":"command", "command":cmd, "timeout":timeout}]);
    let mut out = Vec::new();
    let mut add = |event: &str, group: Value| {
        out.push(Owned {
            event: event.into(),
            group,
        })
    };
    if modes.hint {
        add(host.event(), group(host, project, binary)?);
    }
    // Seconds: above the binary's own budget (prefetch 4 s, rg 3.5 s) plus a probe.
    if modes.prefetch || modes.memory {
        add("UserPromptSubmit", json!({"hooks": hook(7)}));
    }
    if modes.compact || modes.rewrite {
        let matcher = if modes.rewrite { "Grep|Bash" } else { "Grep" };
        add("PostToolUse", json!({"matcher":matcher, "hooks": hook(6)}));
    }
    if modes.memory {
        add(
            "PostToolUse",
            json!({"matcher":"Write|Edit|MultiEdit", "hooks": hook(5)}),
        );
    }
    if modes.guard {
        add("PreToolUse", json!({"matcher":"Bash", "hooks": hook(2)}));
    }
    Ok(out)
}

/// The #2642 hint alone (the tests' fixture for the version-1 format).
#[cfg(test)]
pub(crate) fn configure(
    host: Host,
    project: &Path,
    url: &str,
    dry: bool,
    remove: bool,
    binary: &Path,
) -> Result<Vec<String>> {
    configure_with(
        host,
        project,
        url,
        (dry, remove),
        binary,
        Modes::HINT,
        atomic,
    )
}

/// `xerj init --hooks [--mode M] [--no-shell-guard] [--remove]`.
pub(crate) fn configure_hooks(
    host: Host,
    project: &Path,
    url: &str,
    (dry, remove): (bool, bool),
    binary: &Path,
    modes: Modes,
) -> Result<Vec<String>> {
    configure_with(host, project, url, (dry, remove), binary, modes, atomic)
}

fn configure_with(
    host: Host,
    project: &Path,
    url: &str,
    action: (bool, bool),
    binary: &Path,
    modes: Modes,
    publish_settings: impl FnOnce(&Path, &[u8]) -> Result<()>,
) -> Result<Vec<String>> {
    let (dry, remove) = action;
    ensure!(
        cfg!(unix),
        "search hint hooks currently support macOS and Linux only"
    );
    let project = project.canonicalize()?;
    loopback(url)?;
    let url = reqwest::Url::parse(url)?.to_string();
    let dir = project.join(host.directory());
    let config_path = dir.join("config.json");
    let path = project.join(host.settings());
    let old = read(&path, 1024 * 1024)?;
    let old_config = read(&config_path, LIMIT)?;
    let previous: Option<Config> = old_config
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?;
    if let Some(p) = &previous {
        ensure!(
            matches!(p.version, 1 | 2) && p.project == project,
            "foreign or unsupported search hint configuration"
        );
    }
    let mut settings: Value = old
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or(json!({}));
    ensure!(
        settings.is_object(),
        "{} settings must be an object; not touching it",
        host.label()
    );
    if host == Host::Gemini && !remove {
        ensure!(settings.pointer("/hooksConfig/enabled") != Some(&json!(false)),
            "Gemini hooks are disabled in this project's settings; enable hooksConfig.enabled before installing search hints");
    }
    if remove && previous.as_ref().is_none_or(|p| !p.enabled) {
        return Ok(vec![
            "search hints already disabled; backups and counters kept".into(),
        ]);
    }
    let wanted = groups_for(host, modes, &project, binary)?;
    let owned: Vec<Owned> = previous
        .as_ref()
        .filter(|p| p.enabled)
        .map(|p| p.owned(host))
        .unwrap_or_default();
    let root = settings.as_object_mut().expect("checked object");
    let hooks = root
        .entry("hooks")
        .or_insert(json!({}))
        .as_object_mut()
        .context("hooks must be an object")?;
    let mut events: Vec<&str> = owned
        .iter()
        .chain(&wanted)
        .map(|o| o.event.as_str())
        .collect();
    events.sort_unstable();
    events.dedup();
    for event in &events {
        if let Some(v) = hooks.get(*event) {
            ensure!(v.is_array(), "{event} must be an array");
        }
    }
    let count = |hooks: &serde_json::Map<String, Value>, o: &Owned| {
        hooks
            .get(&o.event)
            .and_then(Value::as_array)
            .map_or(0, |a| a.iter().filter(|g| **g == o.group).count())
    };
    for o in &owned {
        ensure!(count(hooks, o) == 1,
            "managed search hint was edited or removed; restore its group from config.json before retrying");
    }
    if !remove {
        for w in &wanted {
            ensure!(
                count(hooks, w) == usize::from(owned.contains(w)),
                "matching search hint exists without unique ownership; not touching it"
            );
        }
    }
    for o in &owned {
        if let Some(a) = hooks.get_mut(&o.event).and_then(Value::as_array_mut) {
            a.retain(|g| g != &o.group);
        }
    }
    if !remove {
        for w in &wanted {
            hooks
                .entry(w.event.clone())
                .or_insert(json!([]))
                .as_array_mut()
                .expect("checked array")
                .push(w.group.clone());
        }
    }
    for event in &events {
        if hooks
            .get(*event)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            hooks.remove(*event);
        }
    }
    if hooks.is_empty() {
        root.remove("hooks");
    }
    let mut next = Config {
        version: 1,
        enabled: !remove,
        project: project.clone(),
        url: url.trim_end_matches('/').into(),
        group: Value::Null,
        groups: Vec::new(),
        mode: None,
        guard: false,
    };
    if modes == Modes::HINT {
        next.group = wanted[0].group.clone();
    } else {
        next.version = 2;
        next.mode = Some(modes.mode());
        next.guard = modes.guard;
        next.groups = wanted.clone();
    }
    let bytes = encode(&settings)?;
    let config_bytes = encode(&next)?;
    ensure!(
        bytes.len() <= 1024 * 1024 && config_bytes.len() as u64 <= LIMIT,
        "search hint configuration exceeds its read budget; not touching settings"
    );
    let verb = match (dry, remove) {
        (true, true) => "would disable",
        (true, false) => "would configure",
        (false, true) => "disabled",
        (false, false) => "enabled",
    };
    let mut lines = vec![
        if remove && previous.as_ref().is_some_and(|p| p.version == 2) {
            format!("{verb} {} search hooks (loopback only)", host.label())
        } else if modes == Modes::HINT || remove {
            format!(
                "{verb} {} search hints ({}; loopback only)",
                host.label(),
                host.event()
            )
        } else {
            let what: Vec<&str> = [
                (modes.prefetch, "prefetch (UserPromptSubmit)"),
                (modes.compact, "compact (PostToolUse Grep)"),
                (modes.rewrite, "rewrite (PostToolUse Grep and Bash)"),
                (
                    modes.memory,
                    "memory (UserPromptSubmit + PostToolUse Write|Edit)",
                ),
                (modes.hint, "hint"),
                (modes.guard, "shell guard (PreToolUse Bash)"),
            ]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, s)| *s)
            .collect();
            format!(
                "{verb} {} search hooks: {} (loopback only)",
                host.label(),
                what.join(", ")
            )
        },
    ];
    lines.push(format!(
        "Use xerj init --hooks{} --remove to disable; private backups/counters remain in {}/",
        host.flag(),
        host.directory()
    ));
    if dry {
        return Ok(lines);
    }
    fs::create_dir_all(path.parent().context("missing settings parent")?)?;
    private_dir(&dir)?;
    let _lease = lock(&dir.join("state.lock"))?;
    // Serialise installers and runtime counters; refuse a stale preflight.
    ensure!(
        read(&path, 1024 * 1024)? == old && read(&config_path, LIMIT)? == old_config,
        "search hint settings changed; retry"
    );
    atomic(&dir.join(".gitignore"), b"*\n!.gitignore\n")?;
    if old.as_deref() == Some(&bytes) && old_config.as_deref() == Some(&config_bytes) {
        return Ok(lines);
    }
    if let Some(old) = &old {
        let backup = dir.join(format!("settings-{}.bak", &digest(old)[..16]));
        match read(&backup, 1024 * 1024)? {
            Some(found) => ensure!(found == *old, "search hint backup collision"),
            None => {
                atomic(&backup, old)?;
            }
        }
    }
    atomic(&config_path, &config_bytes)?;
    if let Err(error) = publish_settings(&path, &bytes) {
        match old_config {
            Some(old) => atomic(&config_path, &old)?,
            None => fs::remove_file(&config_path)?,
        }
        return Err(error);
    }
    Ok(lines)
}

#[derive(Default, Serialize, Deserialize)]
struct Counters {
    sessions: Vec<Session>,
}
#[derive(Serialize, Deserialize)]
struct Session {
    id: String,
    calls: u64,
    reads: u64,
    last_hint: Option<u64>,
}
impl Counters {
    fn visit(&mut self, id: &str, tool: &str) -> &mut Session {
        let i = if let Some(i) = self.sessions.iter().position(|s| s.id == id) {
            i
        } else {
            if self.sessions.len() == MAX_SESSIONS {
                self.sessions.remove(0);
            }
            self.sessions.push(Session {
                id: id.into(),
                calls: 0,
                reads: 0,
                last_hint: None,
            });
            self.sessions.len() - 1
        };
        let s = &mut self.sessions[i];
        s.calls = s.calls.saturating_add(1);
        if tool == "Read" {
            s.reads = s.reads.saturating_add(1);
        }
        s
    }
}
impl Session {
    fn eligible(&self, tool: &str) -> bool {
        (tool != "Read" || self.reads >= 3)
            && self
                .last_hint
                .is_none_or(|n| self.calls.saturating_sub(n) >= INTERVAL)
    }
}

// Root is not a mapped catalog field (catalog.rs:660); filter the bounded
// run documents client-side, as search.rs:643 does for legacy prefix fields.
// Only latest cohorts with unambiguous root ownership may supply a prefix.
fn indexed_prefix(value: &Value, project: &Path) -> Option<String> {
    if value["timed_out"].as_bool() == Some(true)
        || value
            .pointer("/_shards/failed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            != 0
    {
        return None;
    }
    let hits = value.pointer("/hits/hits")?.as_array()?;
    if value.pointer("/hits/total/relation")?.as_str()? != "eq"
        || value.pointer("/hits/total/value")?.as_u64()? > hits.len() as u64
    {
        return None;
    }
    let runs: Vec<Value> = hits.iter().map(|h| h["_source"].clone()).collect();
    let root = project.to_str()?;
    let mut prefixes: Vec<&str> = runs
        .iter()
        .filter(|r| {
            r["doc_kind"] == "run"
                && r["root"] == root
                && r["records_total"].as_u64().unwrap_or(0) > 0
        })
        .filter_map(|r| r["prefix"].as_str())
        .filter(|p| valid_prefix(p))
        .collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    prefixes
        .into_iter()
        .find(|p| {
            let latest = runs
                .iter()
                .filter(|r| r["doc_kind"] == "run" && r["prefix"] == *p)
                .filter_map(|r| r["started"].as_str())
                .max();
            latest.is_some()
                && crate::catalog::foreign_prefix_roots(&runs, p, root).is_empty()
                && runs
                    .iter()
                    .filter(|r| {
                        r["doc_kind"] == "run"
                            && r["prefix"] == *p
                            && r["started"].as_str() == latest
                    })
                    .all(|r| r["records_total"].as_u64().unwrap_or(0) > 0)
        })
        .map(str::to_owned)
}
fn valid_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.len() <= 128
        && prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}
fn probe(config: &Config) -> Result<Option<String>> {
    let mut headers = reqwest::header::HeaderMap::new();
    // An explicit runtime key wins; discovery must belong to this node.
    let auth = std::env::var("XERJ_AUTH")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("XERJ_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| format!("ApiKey {s}"))
        })
        .or_else(|| {
            let key =
                xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&config.url)?;
            key.foreign_warning("XERJ_AUTH")
                .is_none()
                .then(|| format!("ApiKey {}", key.key))
        });
    if let Some(auth) = auth {
        headers.insert(reqwest::header::AUTHORIZATION, auth.parse()?);
    }
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(100))
        .timeout(Duration::from_millis(300))
        .default_headers(headers)
        .build()?;
    let response = client
        .post(format!("{}/autoindex-catalog/_search", config.url))
        .json(&json!({
            "size":200, "track_total_hits":true, "query":{"term":{"doc_kind":"run"}},
            "_source":["doc_kind","root","prefix","started","records_total"]
        }))
        .send()?
        .error_for_status()?;
    ensure!(
        response.status().is_success(),
        "catalog did not return success"
    );
    let mut bytes = Vec::new();
    response.take(256 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 256 * 1024, "catalog response over budget");
    Ok(indexed_prefix(
        &serde_json::from_slice(&bytes)?,
        &config.project,
    ))
}

/// This folder's prefix in the catalog of the loopback node at `url`, for the
/// section `xerj init` writes. `None` on any failure (no node, not loopback,
/// not indexed, ambiguous ownership): the same test the hint itself passes.
pub(crate) fn indexed_prefix_of(project: &Path, url: &str) -> Option<String> {
    loopback(url).ok()?;
    let config = Config {
        version: 1,
        enabled: true,
        project: project.canonicalize().ok()?,
        url: reqwest::Url::parse(url)
            .ok()?
            .as_str()
            .trim_end_matches('/')
            .into(),
        group: Value::Null,
        groups: Vec::new(),
        mode: None,
        guard: false,
    };
    probe(&config).ok().flatten()
}

/// Runs the xerj binary itself (`prefetch`, `rg`) and returns its stdout.
type Runner<'a> = &'a dyn Fn(&[String], &Path, Duration, &str) -> Result<String>;

fn handle(host: Host, project: &Path, input: &[u8]) -> Result<Option<Value>> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| "xerj".into());
    handle_full_with_bin(host, project, input, probe, &run_binary, &exe)
}
#[cfg(test)]
fn handle_with(
    host: Host,
    project: &Path,
    input: &[u8],
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
) -> Result<Option<Value>> {
    handle_full(host, project, input, probe, &|_, _, _, _| {
        anyhow::bail!("no binary in this test")
    })
}

/// The enabled configuration of this project, for this host.
fn load(host: Host, project: &Path) -> Result<(Config, Modes)> {
    let dir = project.join(host.directory());
    let config: Config =
        serde_json::from_slice(&read(&dir.join("config.json"), LIMIT)?.context("not configured")?)?;
    ensure!(
        config.enabled && config.project == project,
        "disabled or foreign configuration"
    );
    let modes = config.modes(host)?;
    loopback(&config.url)?;
    Ok((config, modes))
}

#[cfg(test)]
fn handle_full(
    host: Host,
    project: &Path,
    input: &[u8],
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
    run: Runner<'_>,
) -> Result<Option<Value>> {
    handle_full_with_bin(host, project, input, probe, run, "/opt/x/xerj")
}

fn handle_full_with_bin(
    host: Host,
    project: &Path,
    input: &[u8],
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
    run: Runner<'_>,
    xerj_cmd: &str,
) -> Result<Option<Value>> {
    ensure!(
        cfg!(unix) && input.len() as u64 <= INPUT_LIMIT,
        "unsupported hook or oversized input"
    );
    let event: Value = serde_json::from_slice(input)?;
    let name = event["hook_event_name"].as_str().unwrap_or_default();
    let tool_name = event["tool_name"].as_str().unwrap_or_default();
    if host == Host::Claude {
        match (name, tool_name) {
            ("PreToolUse", "Bash") => {
                // The guard first. A command it leaves alone may still be a
                // rewrite target (`--mode rewrite`) or a search the hint
                // answers (#3869), when enabled.
                let guarded = guard(project, &event);
                if let Ok(Some(out)) = guarded {
                    return Ok(Some(out));
                }
                let loaded = project
                    .canonicalize()
                    .ok()
                    .and_then(|p| load(host, &p).ok());
                // Hooks an rc.107 init wrote have no `PostToolUse` for Bash.
                if loaded
                    .as_ref()
                    .is_some_and(|(config, m)| m.rewrite && !config.replaces_bash_results())
                {
                    return rewrite_bash_hook(project, &event, probe, xerj_cmd);
                }
                if !loaded.is_some_and(|(_, m)| m.hint) {
                    return guarded;
                }
            }
            ("UserPromptSubmit", _) => return prefetch(project, &event, probe, run),
            ("PostToolUse", "Grep") => return compact(project, &event, probe, run),
            ("PostToolUse", "Bash") => return search_again(project, &event, probe, run),
            ("PostToolUse", "Write" | "Edit" | "MultiEdit") => {
                return capture_memory(project, &event);
            }
            _ => {}
        }
    }
    hint(host, project, &event, probe)
}

fn guard(project: &Path, event: &Value) -> Result<Option<Value>> {
    let (_, modes) = load(Host::Claude, &project.canonicalize()?)?;
    ensure!(modes.guard, "shell guard off");
    let command = event
        .pointer("/tool_input/command")
        .and_then(Value::as_str)
        .context("missing command")?;
    Ok(crate::shell_guard::check(command).map(|g| match g {
        crate::shell_guard::Guard::Rewrite { command: next, note } => {
            let mut input = event["tool_input"].clone();
            input["command"] = json!(next);
            json!({"hookSpecificOutput":{"hookEventName":"PreToolUse",
                "updatedInput":input, "additionalContext":note}})
        }
        crate::shell_guard::Guard::Deny(why) => json!({"hookSpecificOutput":{
            "hookEventName":"PreToolUse", "permissionDecision":"deny", "permissionDecisionReason":why}}),
    }))
}

// --- rewrite: Bash rg/grep -> xerj rg/grep (matching packaging/npm/xerj/lib/hook.cjs) ---

const REWRITE_MAX_CMD: usize = 4096;

/// Quote a command path only when it holds characters outside safe shell path bytes.
fn shell_quote_minimal(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'/' | b'.' | b':' | b'=' | b'@' | b'%' | b'+' | b',' | b'-'
                )
        })
    {
        s.to_string()
    } else {
        quote(s)
    }
}

/// Split at top-level separators (outside single/double quotes and backslash escapes).
/// Returns `None` on unbalanced quotes so callers fail open.
fn split_top<'a>(cmd: &str, seps: &[&'a str]) -> Option<Vec<(String, &'a str)>> {
    let bytes = cmd.as_bytes();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q: Option<char> = None;
    let mut i = 0;
    while i < bytes.len() {
        let rest = &cmd[i..];
        let c = rest.chars().next()?;
        let clen = c.len_utf8();
        if let Some(quote_char) = q {
            cur.push(c);
            i += clen;
            if c == quote_char {
                q = None;
            } else if c == '\\' && quote_char == '"' && i < bytes.len() {
                let next = cmd[i..].chars().next()?;
                cur.push(next);
                i += next.len_utf8();
            }
            continue;
        }
        if c == '\'' || c == '"' {
            q = Some(c);
            cur.push(c);
            i += clen;
            continue;
        }
        if c == '\\' && i + clen < bytes.len() {
            cur.push(c);
            i += clen;
            let next = cmd[i..].chars().next()?;
            cur.push(next);
            i += next.len_utf8();
            continue;
        }
        if let Some(&sep) = seps.iter().find(|&&s| rest.starts_with(s)) {
            out.push((std::mem::take(&mut cur), sep));
            i += sep.len();
            continue;
        }
        cur.push(c);
        i += clen;
    }
    if q.is_some() {
        return None;
    }
    out.push((cur, ""));
    Some(out)
}

/// True when `seg` contains an unquoted stdout/stdin redirection (`>`, `>>`, `<`, `&>`),
/// allowing benign stderr-only redirects `2>/dev/null` and `2>&1`.
fn has_unsupported_redirect(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    let mut q: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(qc) = q {
            if b == qc {
                q = None;
            } else if b == b'\\' && qc == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            q = Some(b);
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'<' {
            return true;
        }
        if b == b'>' {
            let preceded_by_2 =
                i > 0 && bytes[i - 1] == b'2' && (i == 1 || bytes[i - 2].is_ascii_whitespace());
            let tail = &seg[i + 1..];
            let trimmed = tail.trim_start_matches([' ', '\t']);
            let benign_stderr = preceded_by_2
                && (trimmed.starts_with("/dev/null")
                    && trimmed["/dev/null".len()..]
                        .bytes()
                        .next()
                        .is_none_or(|c| c.is_ascii_whitespace())
                    || tail.starts_with("&1")
                        && tail["&1".len()..]
                            .bytes()
                            .next()
                            .is_none_or(|c| c.is_ascii_whitespace()));
            if !benign_stderr {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// The N of a plain `head` tail (`head`, `head -20`, `head -n 20`).
fn head_lines(tail: &str) -> Option<usize> {
    let digits: String = tail.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return Some(10);
    }
    digits.parse().ok()
}

/// Rewrite one `&&`/`;` segment; `None` when it is not a plain `rg`/`grep`
/// command. `flags`: xerj's own, put before the caller's.
fn rewrite_segment(seg: &str, xerj_cmd: &str, flags: &str) -> Option<String> {
    use std::sync::OnceLock;
    static HEAD_RE: OnceLock<regex::Regex> = OnceLock::new();
    static PROG_RE: OnceLock<regex::Regex> = OnceLock::new();
    static UNSUPPORTED_RE: OnceLock<regex::Regex> = OnceLock::new();
    let head_re = HEAD_RE.get_or_init(|| {
        regex::Regex::new(r"^\s*head(\s+(-n\s*)?-?\d+|\s+-n\d+)?\s*$").expect("head regex")
    });
    let prog_re = PROG_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?s)^(\s*)((?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*)(rg|grep|egrep|fgrep)(?:(\s.*)|())$",
        )
        .expect("prog regex")
    });
    let unsupported_re = UNSUPPORTED_RE.get_or_init(|| {
        regex::Regex::new(
            r"(^|\s)(--files|--json|--type-list|--pre|-f|--file|--null-data|-z|-U|--multiline|-P|--pcre2|-r\S*\s*--replace|--replace|--passthru)(\s|=|$)",
        )
        .expect("unsupported flag regex")
    });

    let pipes = split_top(seg, &["||", "|"])?;
    if pipes.iter().any(|(_, sep)| *sep == "||") {
        return None;
    }
    let head = &pipes[0].0;
    if !pipes[1..].iter().all(|(text, _)| head_re.is_match(text)) {
        return None;
    }
    if has_unsupported_redirect(head) {
        return None;
    }
    let caps = prog_re.captures(head)?;
    let lead = caps.get(1).map_or("", |m| m.as_str());
    let env = caps.get(2).map_or("", |m| m.as_str());
    let prog = caps.get(3).map_or("", |m| m.as_str());
    let rest = caps.get(4).map_or("", |m| m.as_str());
    if unsupported_re.is_match(rest) {
        return None;
    }
    let sub = if prog == "rg" { "rg" } else { "grep" };
    let extra = match prog {
        "egrep" => " -E",
        "fgrep" => " -F",
        _ => "",
    };
    // `| head -N` limits the matching lines; as a flag it does not also cut
    // the code printed after them.
    let limit = match &pipes[1..] {
        [(tail, _)] if !flags.is_empty() => head_lines(tail),
        _ => None,
    };
    let (flags, kept) = match (limit, pipes.len()) {
        (Some(n), _) => (format!("{flags} --lines {n}"), &pipes[..0]),
        (None, 1) => (flags.to_string(), &pipes[..0]),
        (None, _) => (String::new(), &pipes[1..]),
    };
    let rest = match limit {
        Some(_) => rest.trim_end(),
        None => rest,
    };
    let mut out = format!(
        "{lead}{env}{} {sub}{extra}{flags}{rest}",
        shell_quote_minimal(xerj_cmd)
    );
    for (tail, _) in kept {
        out.push('|');
        out.push_str(tail);
    }
    Some(out)
}

/// Rewrite standalone or `&&`/`;`-chained `rg`/`grep` commands in Bash into
/// `<xerj_cmd> rg`/`grep`. Returns `None` when nothing should be rewritten.
/// `session`: add the code around the best matches, ranked by the last
/// question of that session ([`question_of`]).
pub(crate) fn rewrite_bash(cmd: &str, xerj_cmd: &str, session: Option<&str>) -> Option<String> {
    if cmd.trim().is_empty() || cmd.len() > REWRITE_MAX_CMD {
        return None;
    }
    if cmd.contains('`')
        || cmd.contains('\n')
        || cmd.contains("$(")
        || cmd.contains("<<")
        || cmd.contains("<(")
        || cmd.contains(">(")
    {
        return None;
    }
    let quoted_cmd = shell_quote_minimal(xerj_cmd);
    if cmd.contains(&format!("{xerj_cmd} rg"))
        || cmd.contains(&format!("{xerj_cmd} grep"))
        || cmd.contains(&format!("{quoted_cmd} rg"))
        || cmd.contains(&format!("{quoted_cmd} grep"))
        || cmd.contains("xerj rg")
        || cmd.contains("xerj grep")
    {
        return None;
    }
    let segs = split_top(cmd, &["&&", ";"])?;
    let flags = session.map_or(String::new(), |id| {
        let searches = segs
            .iter()
            .filter(|(text, _)| rewrite_segment(text, xerj_cmd, "").is_some())
            .count();
        format!(" --code {} --session {id}", CODE_BYTES / searches.max(1))
    });
    let mut changed = 0usize;
    let mut out = String::with_capacity(cmd.len() + 32);
    for (text, sep) in segs {
        if let Some(rewritten) = rewrite_segment(&text, xerj_cmd, &flags) {
            changed += 1;
            out.push_str(&rewritten);
        } else {
            out.push_str(&text);
        }
        out.push_str(sep);
    }
    (changed > 0).then_some(out)
}

fn rewrite_bash_hook(
    project: &Path,
    event: &Value,
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
    xerj_cmd: &str,
) -> Result<Option<Value>> {
    let (project, _cwd) = same_cwd(project, event)?;
    let (config, modes) = load(Host::Claude, &project)?;
    ensure!(modes.rewrite, "rewrite off");
    let command = event
        .pointer("/tool_input/command")
        .and_then(Value::as_str)
        .context("missing command")?;
    let id = session_key(event);
    let Some(next) = rewrite_bash(command, xerj_cmd, id.as_deref()) else {
        return Ok(None);
    };
    if probe(&config).ok().flatten().is_none() {
        return Ok(None);
    }
    let mut input = event["tool_input"].clone();
    input["command"] = json!(next);
    Ok(Some(json!({"hookSpecificOutput":{
        "hookEventName":"PreToolUse", "updatedInput":input}})))
}

/// The project and event cwd, verified to be the project root or any subdirectory inside it.
fn same_cwd(project: &Path, event: &Value) -> Result<(PathBuf, PathBuf)> {
    let project = project.canonicalize()?;
    let cwd = Path::new(event["cwd"].as_str().context("missing cwd")?).canonicalize()?;
    ensure!(
        cwd == project || cwd.starts_with(&project),
        "different working directory"
    );
    Ok((project, cwd))
}

const MEMORY_DIR: &str = "notes";
const MEMORY_MAX_BYTES: usize = 64 * 1024;

fn memory_ns_for_dir(dir: &Path) -> String {
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    format!("mem-{}", &digest(real.to_string_lossy().as_bytes())[..16])
}

fn capture_memory(project: &Path, event: &Value) -> Result<Option<Value>> {
    let (project, cwd) = same_cwd(project, event)?;
    let (config, modes) = load(Host::Claude, &project)?;
    ensure!(modes.memory, "memory off");
    let raw_path = event
        .pointer("/tool_input/file_path")
        .or_else(|| event.pointer("/tool_input/path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("missing file path")?;
    let notes_dir = project.join(MEMORY_DIR);
    let Ok(notes_real) = notes_dir.canonicalize() else {
        return Ok(None);
    };
    let candidate = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        cwd.join(raw_path)
    };
    let Ok(file_real) = candidate.canonicalize() else {
        return Ok(None);
    };
    if !file_real.starts_with(&notes_real) || !file_real.is_file() {
        return Ok(None);
    }
    let mut buf = Vec::new();
    let f = fs::File::open(&file_real)?;
    let total_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    f.take(MEMORY_MAX_BYTES as u64).read_to_end(&mut buf)?;
    if buf.contains(&0) {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    if text.trim().is_empty() {
        return Ok(None);
    }
    let rel = file_real
        .strip_prefix(&project)
        .unwrap_or(&file_real)
        .to_string_lossy()
        .into_owned();
    let id = format!(
        "file-{}",
        &digest(file_real.to_string_lossy().as_bytes())[..24]
    );
    let ns = memory_ns_for_dir(&notes_real);
    let mut headers = reqwest::header::HeaderMap::new();
    let auth = std::env::var("XERJ_AUTH")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("XERJ_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| format!("ApiKey {s}"))
        })
        .or_else(|| {
            let key =
                xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&config.url)?;
            key.foreign_warning("XERJ_AUTH")
                .is_none()
                .then(|| format!("ApiKey {}", key.key))
        });
    if let Some(auth) = auth {
        headers.insert(reqwest::header::AUTHORIZATION, auth.parse()?);
    }
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(300))
        .timeout(Duration::from_millis(3000))
        .default_headers(headers)
        .build()?;
    let payload = json!({
        "id": id,
        "text": text,
        "metadata": {
            "path": rel,
            "source": "file",
            "truncated": total_len > MEMORY_MAX_BYTES as u64,
        }
    });
    let _ = client
        .post(format!("{}/_memory/{ns}", config.url))
        .json(&payload)
        .send();
    Ok(None)
}

/// A benchmark-style prompt is rules + "QUESTION: ..."; a normal one is the question.
fn prompt_query(prompt: &str) -> String {
    let mut p = prompt;
    for label in ["QUESTION", "TASK", "Question", "Task"] {
        if let Some(i) = p.rfind(&format!("{label}:")) {
            let line_start = i == 0 || p[..i].trim_end_matches([' ', '\t']).ends_with('\n');
            if line_start {
                p = &p[i + label.len() + 1..];
                break;
            }
        }
    }
    let q = p.split_whitespace().collect::<Vec<_>>().join(" ");
    q.chars().take(1200).collect()
}

/// Two words of three letters or more, or one identifier-shaped token.
fn worth_prefetching(q: &str) -> bool {
    let words = q
        .split_whitespace()
        .filter(|w| w.chars().count() > 2)
        .count();
    words >= 2
        || q.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|t| {
                t.len() >= 5
                    && (t.contains('_')
                        || t.as_bytes()
                            .windows(2)
                            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase()))
            })
}

const QUESTIONS: &str = "questions.json";
const MAX_QUESTIONS: usize = 32;

/// What the user asked last, per session: it ranks the code added to that
/// session's search results. Kept in the hooks' own private folder.
#[derive(Default, Serialize, Deserialize)]
struct Questions {
    sessions: Vec<Question>,
}
#[derive(Serialize, Deserialize)]
struct Question {
    /// The start of the session id's digest ([`session_key`]).
    id: String,
    text: String,
}

/// A short name for a session that does not give its id away.
fn session_key(event: &Value) -> Option<String> {
    let sid = event["session_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)?;
    Some(digest(sid.as_bytes())[..12].to_string())
}

fn questions(dir: &Path) -> Questions {
    read(&dir.join(QUESTIONS), LIMIT)
        .ok()
        .flatten()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn remember_question(dir: &Path, event: &Value, text: &str) -> Result<()> {
    let id = session_key(event).context("invalid session id")?;
    private_dir(dir)?;
    let _lease = lock(&dir.join("state.lock"))?;
    let mut all = questions(dir);
    all.sessions.retain(|q| q.id != id);
    while all.sessions.len() >= MAX_QUESTIONS {
        all.sessions.remove(0);
    }
    all.sessions.push(Question {
        id,
        text: text.to_string(),
    });
    atomic(&dir.join(QUESTIONS), &encode(&all)?)
}

fn question_in(dir: &Path, id: &str) -> Option<String> {
    let found = questions(dir).sessions.into_iter().find(|q| q.id == id)?;
    Some(found.text).filter(|t| !t.is_empty())
}

/// The last question of a hook session, for `xerj rg --session`: the hooks'
/// folder is in the working directory or one above it.
pub(crate) fn question_of(id: &str) -> Option<String> {
    let cwd = std::env::current_dir().ok()?.canonicalize().ok()?;
    cwd.ancestors()
        .find_map(|d| question_in(&d.join(Host::Claude.directory()), id))
}

fn prefetch(
    project: &Path,
    event: &Value,
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
    run: Runner<'_>,
) -> Result<Option<Value>> {
    let (project, _cwd) = same_cwd(project, event)?;
    let (config, modes) = load(Host::Claude, &project)?;
    ensure!(modes.prefetch || modes.memory, "prefetch off");
    let q = prompt_query(event["prompt"].as_str().context("missing prompt")?);
    if !worth_prefetching(&q) {
        return Ok(None);
    }
    // A failure costs only the ranking of the code under later searches.
    let _ = remember_question(&project.join(Host::Claude.directory()), event, &q);
    let run_prefetch = |scope: [&str; 2], budget: usize| -> Result<Option<String>> {
        let args: Vec<String> = [
            "prefetch",
            scope[0],
            scope[1],
            "--url",
            &config.url,
            "--budget",
            &budget.to_string(),
            "--timeout-ms",
            &PREFETCH_MS.to_string(),
            "--",
            &q,
        ]
        .map(String::from)
        .to_vec();
        let time = Duration::from_millis(PREFETCH_MS + 700);
        let out = run(&args, &project, time, &config.url)?;
        let text = out.trim();
        Ok((!text.is_empty() && text.len() <= budget).then(|| text.to_string()))
    };
    let mut memory = None;
    let notes_dir = project.join(MEMORY_DIR);
    if modes.memory && notes_dir.is_dir() {
        let ns = memory_ns_for_dir(&notes_dir);
        let room = if modes.prefetch {
            MEMORY_BYTES
        } else {
            PREFETCH_BYTES
        };
        memory = run_prefetch(["--memory", &ns], room).ok().flatten();
    }
    let mut page = None;
    if modes.prefetch {
        if let Some(prefix) = probe(&config).ok().flatten() {
            let room = PREFETCH_BYTES - memory.as_ref().map_or(0, |m| m.len() + 2);
            let found = run_prefetch(["--prefix", &prefix], room);
            page = if modes.memory {
                found.ok().flatten()
            } else {
                found?
            };
        }
    }
    let blocks: Vec<String> = page.into_iter().chain(memory).collect();
    if blocks.is_empty() {
        return Ok(None);
    }
    Ok(Some(json!({"hookSpecificOutput":{
        "hookEventName":"UserPromptSubmit", "additionalContext":blocks.join("\n\n")}})))
}

/// The built-in Grep tool's input as `xerj rg` arguments; None when
/// unsupported. A path inside `cwd` is given relative to it, as the tool's own
/// result prints it.
fn grep_args(input: &Value, cwd: &Path) -> Option<Vec<String>> {
    let pattern = input["pattern"].as_str().filter(|p| !p.is_empty())?;
    if input["multiline"].as_bool() == Some(true) {
        return None;
    }
    let mode = input["output_mode"]
        .as_str()
        .unwrap_or("files_with_matches");
    let mut a: Vec<String> = Vec::new();
    match mode {
        "files_with_matches" => a.push("-l".into()),
        "count" => a.push("-c".into()),
        "content" => {}
        _ => return None,
    }
    if input["-i"].as_bool() == Some(true) {
        a.push("-i".into());
    }
    if mode == "content" {
        for f in ["-A", "-B", "-C"] {
            if let Some(n) = input[f].as_u64().filter(|n| *n > 0) {
                a.push(format!("{f}{n}"));
            }
        }
        if let Some(n) = input["context"].as_u64().filter(|n| *n > 0) {
            a.push(format!("-C{n}"));
        }
    }
    for (key, flag) in [("glob", "-g"), ("type", "-t")] {
        if let Some(v) = input[key].as_str().filter(|v| !v.is_empty()) {
            a.push(flag.into());
            a.push(v.into());
        }
    }
    a.push("-e".into());
    a.push(pattern.into());
    if let Some(p) = input["path"].as_str().filter(|p| !p.is_empty()) {
        let inside = Path::new(p).strip_prefix(cwd).ok().and_then(Path::to_str);
        match inside {
            Some("") => {}
            Some(rel) => a.push(rel.into()),
            None => a.push(p.into()),
        }
    }
    Some(a)
}

/// The words of a command as the shell passes them; `None` when the shell
/// would also expand or redirect something.
fn shell_words(cmd: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut it = cmd.chars().peekable();
    // `$` names a variable only before one of these.
    let expands = |c: Option<&char>| {
        c.is_some_and(|c| c.is_ascii_alphanumeric() || "_{(@*#?$!-'\"".contains(*c))
    };
    while let Some(c) = it.next() {
        match c {
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match it.next()? {
                        '\'' => break,
                        c => w.push(c),
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match it.next()? {
                        '"' => break,
                        '`' => return None,
                        '$' if it.peek() != Some(&'"') && expands(it.peek()) => return None,
                        '\\' => match it.next()? {
                            c @ ('"' | '\\' | '$' | '`') => w.push(c),
                            c => w.extend(['\\', c]),
                        },
                        c => w.push(c),
                    }
                }
            }
            '\\' => word.get_or_insert_with(String::new).push(it.next()?),
            '$' if expands(it.peek()) => return None,
            '`' | '*' | '?' | '[' | '{' | '~' | '<' | '>' | '&' | '|' | ';' | '(' | ')' | '#' => {
                return None
            }
            c if c.is_whitespace() => out.extend(word.take()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    out.extend(word);
    Some(out)
}

/// Searches a command may hold for [`search_again`].
const MOST_AGAIN: usize = 3;

/// The arguments for `xerj`, and the folder, of each search in a command that
/// is only `cd DIR` and plain `rg`/`grep`.
fn searches_of(command: &str, cwd: &Path) -> Option<Vec<(Vec<String>, PathBuf)>> {
    if command.len() > 4096 || command.contains(['\n', '`']) {
        return None;
    }
    let mut at = cwd.to_path_buf();
    let mut out: Vec<(Vec<String>, PathBuf)> = Vec::new();
    for (text, _) in split_top(command, &["&&", ";"])? {
        // Messages about unreadable files are not in the result either way.
        let text = text.replace("2>/dev/null", " ");
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if let Some(dir) = text.strip_prefix("cd ") {
            let [dir] = shell_words(dir)?.try_into().ok()?;
            at = at.join(dir).canonicalize().ok()?;
            continue;
        }
        // A flag of its own (` --code`) turns `| head -N` into `--lines N`.
        let words = shell_words(&rewrite_segment(text, "xerj", " --code CODE")?)?;
        if words.first().map(String::as_str) != Some("xerj") {
            return None; // an assignment before the command
        }
        out.push((words[1..].to_vec(), at.clone()));
    }
    let bytes = (CODE_BYTES / out.len().max(1)).to_string();
    for (words, _) in &mut out {
        words.iter_mut().filter(|w| *w == "CODE").for_each(|w| {
            w.clone_from(&bytes);
        });
    }
    (1..=MOST_AGAIN).contains(&out.len()).then_some(out)
}

/// The result of a shell `rg`/`grep` again from `xerj rg`: the same matches,
/// ranked, with the code around the best. The command itself runs as the
/// agent wrote it: rewritten to `xerj rg` it would meet the user's permission
/// rules as a program they never allowed, and be asked about or denied.
fn search_again(
    project: &Path,
    event: &Value,
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
    run: Runner<'_>,
) -> Result<Option<Value>> {
    let (project, cwd) = same_cwd(project, event)?;
    let (config, modes) = load(Host::Claude, &project)?;
    ensure!(modes.rewrite, "rewrite off");
    let command = event
        .pointer("/tool_input/command")
        .and_then(Value::as_str)
        .context("missing command")?;
    let Some(searches) = searches_of(command, &cwd) else {
        return Ok(None);
    };
    let inside = searches.iter().all(|(_, at)| at.starts_with(&project));
    if !inside || probe(&config).ok().flatten().is_none() {
        return Ok(None);
    }
    let dir = project.join(Host::Claude.directory());
    let question = session_key(event).and_then(|id| question_in(&dir, &id));
    let mut text = String::new();
    for (mut args, at) in searches {
        if let Some(q) = &question {
            args.splice(1..1, ["--question".to_string(), q.clone()]);
        }
        text.push_str(&run(&args, &at, Duration::from_millis(RG_MS), &config.url)?);
    }
    if text.trim().is_empty() {
        return Ok(None);
    }
    let text = text.trim_end();
    // Claude Code takes a replacement only in the shape of the tool's result.
    let output = if event.pointer("/tool_response/stdout").is_some() {
        json!({"stdout":text, "stderr":"", "interrupted":false, "isImage":false})
    } else {
        json!({"content":text})
    };
    Ok(Some(json!({"hookSpecificOutput":{
        "hookEventName":"PostToolUse", "updatedToolOutput":output}})))
}

fn compact(
    project: &Path,
    event: &Value,
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
    run: Runner<'_>,
) -> Result<Option<Value>> {
    let (project, cwd) = same_cwd(project, event)?;
    let (config, modes) = load(Host::Claude, &project)?;
    ensure!(modes.compact || modes.rewrite, "compact off");
    let input = &event["tool_input"];
    // A paged call asks for a later page; a compacted first page would repeat.
    if input["offset"].as_u64().is_some_and(|o| o > 0) {
        return Ok(None);
    }
    let Some(args) = grep_args(input, &cwd) else {
        return Ok(None);
    };
    let resp = event["tool_response"]
        .as_object()
        .context("missing tool response")?;
    let orig = match resp.get("content").and_then(Value::as_str) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => resp
            .get("filenames")
            .and_then(Value::as_array)
            .map(|f| {
                f.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default(),
    };
    let count = input["output_mode"].as_str() == Some("count");
    if orig.is_empty()
        || (count && orig.len() <= COMPACT_ABOVE)
        || probe(&config).ok().flatten().is_none()
    {
        return Ok(None);
    }
    let mut full: Vec<String> = [
        "rg",
        "--budget",
        &crate::tinygrep::DEFAULT_BUDGET.to_string(),
        "--keep-top",
        KEEP_TOP,
        "--code",
        &CODE_BYTES.to_string(),
    ]
    .map(String::from)
    .to_vec();
    let dir = project.join(Host::Claude.directory());
    if let Some(q) = session_key(event).and_then(|id| question_in(&dir, &id)) {
        full.extend(["--question".to_string(), q]);
    }
    full.extend(args);
    let out = run(&full, &cwd, Duration::from_millis(RG_MS), &config.url)?;
    // Without added code, replace only for a real saving (>= 15%): a
    // near-equal swap just reorders.
    let code = out.contains(crate::evidence::around::MARK);
    let saves = orig.len() > COMPACT_ABOVE && out.len() as f64 <= 0.85 * orig.len() as f64;
    if out.trim().is_empty() || !(code || saves) {
        return Ok(None);
    }
    let mut next = resp.clone();
    next.insert("mode".into(), json!("content"));
    next.insert("filenames".into(), json!([]));
    next.insert(
        "content".into(),
        json!(out.strip_suffix('\n').unwrap_or(&out)),
    );
    next.insert("numLines".into(), json!(out.matches('\n').count()));
    Ok(Some(json!({"hookSpecificOutput":{
        "hookEventName":"PostToolUse", "updatedToolOutput":next}})))
}

/// `current_exe() <args>` in `cwd` with a hard deadline; stdout capped at 1 MiB.
fn run_binary(args: &[String], cwd: &Path, timeout: Duration, url: &str) -> Result<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe()?)
        .args(args)
        .current_dir(cwd)
        .env("XERJ_URL", url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Both replies are budgeted (prefetch < 10,000 bytes, rg ~15,000), far
    // under a pipe buffer, so stdout is read after exit with no reader thread;
    // a child that fills the pipe just runs into the deadline and abstains.
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "xerj exited {status}");
            let mut buf = Vec::new();
            child
                .stdout
                .take()
                .context("no stdout")?
                .take(1 << 20)
                .read_to_end(&mut buf)?;
            return Ok(String::from_utf8_lossy(&buf).into_owned());
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("xerj did not answer in time");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn hint(
    host: Host,
    project: &Path,
    event: &Value,
    probe: impl FnOnce(&Config) -> Result<Option<String>>,
) -> Result<Option<Value>> {
    ensure!(event["hook_event_name"] == host.event(), "wrong event");
    let name = event["tool_name"].as_str().context("missing tool")?;
    let tool = if host == Host::Claude && name == "Bash" {
        // Decided from the command word alone, before any file or network I/O:
        // every other Bash call leaves here.
        let command = event
            .pointer("/tool_input/command")
            .and_then(Value::as_str)
            .context("missing command")?;
        ensure!(bash_searches(command), "not a search command");
        "Grep"
    } else {
        host.tool(name).context("unmatched tool")?
    };
    let sid = event["session_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .context("invalid session id")?;
    let (project, _cwd) = same_cwd(project, event)?;
    let dir = project.join(host.directory());
    let (config, modes) = load(host, &project)?;
    ensure!(modes.hint, "hint off");
    private_dir(&dir)?;
    let _lease = lock(&dir.join("state.lock"))?;
    // Recheck under the installer lock, so removal cannot race a late hint.
    let current = read(&dir.join("config.json"), LIMIT)?.context("not configured")?;
    ensure!(current == encode(&config)?, "configuration changed");
    let path = dir.join("counters.json");
    let mut counters: Counters = read(&path, LIMIT)?
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_default();
    ensure!(
        counters.sessions.len() <= MAX_SESSIONS,
        "oversized counters"
    );
    let session = counters.visit(&digest(sid.as_bytes()), tool);
    let prefix = if session.eligible(tool) {
        probe(&config).ok().flatten()
    } else {
        None
    };
    let endpoint = quote(
        reqwest::Url::parse(&config.url)?
            .as_str()
            .trim_end_matches('/'),
    );
    let output = prefix.map(|prefix| {
        session.last_hint = Some(session.calls);
        json!({"hookSpecificOutput":{"hookEventName":host.event(), "additionalContext":format!(
            "This folder is indexed by XERJ. When you do not know the file or the exact name, `xerj search --prefix {prefix} --url {endpoint} \"<2-4 keywords>\"` ranks passages with file:line and `xerj def --prefix {prefix} --url {endpoint} <symbol>` finds a definition; grep is right for an exact string.")}})
    });
    atomic(&path, &encode(&counters)?)?;
    Ok(output)
}

/// Google Antigravity's hook events in the form of Claude Code's, and the
/// answers in the form Antigravity reads (its own `docs/hooks.md`, 1.6.2).
mod agy {
    use super::{json, Value};

    /// `PreInvocation` runs before every model call; only the first of a turn
    /// has a new request. `None`: nothing to do.
    pub(super) fn event(e: &Value) -> Option<Value> {
        let common = |name: &str| {
            json!({
                "hook_event_name": name,
                "session_id": e["conversationId"],
                "cwd": e["cwd"],
            })
        };
        match e["hookEventName"].as_str()? {
            "PreInvocation" if e["invocationNum"].as_u64().unwrap_or(0) == 0 => {
                let mut out = common("UserPromptSubmit");
                out["prompt"] = e["lastUserInput"].clone();
                Some(out)
            }
            "PostToolUse" if e.pointer("/toolCall/name")? == "run_command" => {
                let args = e.pointer("/toolCall/args")?;
                let mut out = common("PostToolUse");
                if let Some(cwd) = args.get("Cwd").filter(|c| c.is_string()) {
                    out["cwd"] = cwd.clone();
                }
                out["tool_name"] = json!("Bash");
                out["tool_input"] = json!({"command": args.get("CommandLine")?});
                Some(out)
            }
            _ => None,
        }
    }

    pub(super) fn answer(out: Option<&Value>) -> Value {
        let text = |p: &str| out.and_then(|o| o.pointer(p)).and_then(Value::as_str);
        if let Some(page) = text("/hookSpecificOutput/additionalContext") {
            return json!({"injectSteps": [{"systemMessage": {"systemMessage": page}}]});
        }
        if let Some(found) = text("/hookSpecificOutput/updatedToolOutput/content") {
            return json!({"overwriteResult":
                format!("Command exited with code 0.\n\nCommand output:\n{found}\n")});
        }
        json!({})
    }
}

/// Internal command, deliberately dispatched before node/runtime setup.
/// Malformed input, unavailable node, lock contention and I/O all abstain silently.
pub fn run(args: &[String]) -> i32 {
    let is_agy = args.get(2..) == Some(&["--host".to_string(), "agy".to_string()]);
    let result = (|| -> Result<Option<Value>> {
        ensure!(
            matches!(args.len(), 2 | 4) && args[0] == "--project",
            "invalid arguments"
        );
        let host = if args.len() == 4 && !is_agy {
            ensure!(args[2] == "--host", "invalid host argument");
            Host::parse(&args[3])?
        } else {
            Host::Claude
        };
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(INPUT_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if is_agy {
            let Some(event) = agy::event(&serde_json::from_slice(&bytes)?) else {
                return Ok(None);
            };
            bytes = serde_json::to_vec(&event)?;
        }
        handle(host, Path::new(&args[1]), &bytes)
    })();
    let out = match result.ok().flatten() {
        found if is_agy => Some(agy::answer(found.as_ref())),
        found => found,
    };
    if let Some(value) = out {
        use std::io::Write;
        let _ = writeln!(std::io::stdout().lock(), "{value}");
    }
    0
}

#[cfg(all(test, unix))]
mod tests;
