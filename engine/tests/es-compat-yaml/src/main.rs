//! ES-compat YAML test runner for XERJ.
//!
//! Parses Elasticsearch REST API YAML test files and replays them against
//! a running XERJ instance on the ES-compat port (:9200). Reports
//! pass/fail per test case.
//!
//! The YAML format uses `---` to separate test sections. The first section
//! is an optional `setup` block. Each subsequent section is a named test
//! case containing a sequence of `do` (HTTP action) and assertion steps
//! (`match`, `length`, `is_true`, `is_false`, `gte`, `lte`).
//!
//! Usage:
//!   es-yaml-runner --url http://localhost:9200 --dir yaml/search
//!   es-yaml-runner --url http://localhost:9200 --file yaml/bulk/10_basic.yml
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "unit tests may start std threads; the #1122 rule (engine/clippy.toml) guards the shipped node"
    )
)]

use clap::Parser;
use colored::*;
use serde::Deserialize;
use serde_json::Value;
use serde_yaml::Value as YamlValue;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "es-yaml-runner", about = "Run ES YAML REST tests against XERJ")]
struct Cli {
    #[arg(long, default_value = "http://localhost:9200")]
    url: String,

    #[arg(long)]
    dir: Option<PathBuf>,

    #[arg(long)]
    file: Option<PathBuf>,

    #[arg(long, default_value = "false")]
    verbose: bool,
}

struct Stats {
    passed: usize,
    failed: usize,
    skipped: usize,
    /// Every case run, by its `catch_lenient::key`.
    ran: std::collections::BTreeSet<String>,
}

fn main() {
    let cli = Cli::parse();
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("HTTP client");

    let files = collect_files(&cli);
    if files.is_empty() {
        eprintln!("No YAML test files found. Use --dir or --file.");
        std::process::exit(1);
    }

    println!(
        "\n{}",
        format!(
            "ES-COMPAT YAML RUNNER · {} files · {}",
            files.len(),
            cli.url
        )
        .bold()
    );
    println!("{}\n", "=".repeat(60));

    let mut total = Stats {
        passed: 0,
        failed: 0,
        skipped: 0,
        ran: Default::default(),
    };

    for path in &files {
        run_file(&client, &cli.url, path, cli.verbose, &mut total);
    }

    println!("\n{}", "=".repeat(60));
    println!(
        "{} passed · {} failed · {} skipped · {} total",
        format!("{}", total.passed).green().bold(),
        if total.failed > 0 {
            format!("{}", total.failed).red().bold()
        } else {
            format!("{}", total.failed).green().bold()
        },
        format!("{}", total.skipped).yellow(),
        total.passed + total.failed + total.skipped,
    );
    let lenient = catch_lenient::hits();
    if lenient > 0 {
        println!(
            "{} cases ran catch-lenient (an expected error XERJ does not raise yet; see catch-lenient.txt)",
            format!("{lenient}").yellow()
        );
    }
    for k in catch_lenient::stale(&total.ran) {
        println!(
            "{} stale catch-lenient entry, delete it: {k}",
            "NOTE".yellow()
        );
    }
    // CI's "0 failures required" gate consumes this exit code — without it a
    // regressing PR shows a green conformance check (bit us on PR #23, which
    // went 1360→1345 passing with the job still SUCCESS).
    if total.failed > 0 {
        std::process::exit(1);
    }
}

fn collect_files(cli: &Cli) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(f) = &cli.file {
        if f.exists() {
            files.push(f.clone());
        }
    }
    if let Some(d) = &cli.dir {
        for p in glob::glob(&format!("{}/**/*.yml", d.display()))
            .unwrap()
            .flatten()
        {
            files.push(p);
        }
    }
    if files.is_empty() && cli.file.is_none() && cli.dir.is_none() {
        let default = Path::new("yaml");
        if default.exists() {
            for p in glob::glob("yaml/**/*.yml").unwrap().flatten() {
                files.push(p);
            }
        }
    }
    files.sort();
    files
}

// Helper kept for the per-test index-isolation work (wire-up pending); not
// yet called from the runner loop, so silence dead_code under `-D warnings`.
#[allow(dead_code)]
fn extract_setup_indices(steps: &[YamlValue]) -> Vec<String> {
    let mut indices = Vec::new();
    for step in steps {
        if let YamlValue::Mapping(m) = step {
            if let Some(YamlValue::Mapping(action)) = m.get(YamlValue::String("do".into())) {
                for (key, val) in action {
                    let action_name = yaml_to_string(key);
                    if let YamlValue::Mapping(params) = val {
                        if let Some(idx) = params.get(YamlValue::String("index".into())) {
                            let idx_str = yaml_to_string(idx);
                            if !idx_str.is_empty() && !indices.contains(&idx_str) {
                                indices.push(idx_str);
                            }
                        }
                    }
                    // Also check bulk and index actions in test body steps
                    if action_name == "indices.create"
                        || action_name == "bulk"
                        || action_name == "index"
                    {
                        // already handled above
                    }
                }
            }
        }
    }
    indices
}

/// How long the between-case wipe keeps retrying before it gives up and
/// says so. It only runs this long when the server is slow, and a case that
/// starts on a dirty cluster is the bug being avoided.
const WIPE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// What a between-case wipe left behind.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Wipe {
    /// Index names still listed after the deadline (empty when clean).
    leftover: Vec<String>,
    /// `DELETE /_all` attempts made.
    attempts: u32,
}

/// Delete every index and confirm that none is left.
///
/// The wipe used to be fire-and-forget: one `DELETE /_all` whose result was
/// dropped. When that delete outlasted the client's request timeout or
/// answered an error, the indices stayed and the next case's setup ran
/// against them: its `indices.create` got a 400 the runner tolerates, and a
/// later setup step tripped over the stale mapping or documents. Each leaked
/// index also stayed open for the rest of the run. Now the wipe lists what is
/// left and retries until the cluster is empty or [`WIPE_DEADLINE`] passes,
/// and the caller fails a case that would start on a dirty cluster instead of
/// running it.
fn cleanup_indices(client: &reqwest::blocking::Client, base_url: &str) -> Wipe {
    cleanup_indices_until(client, base_url, WIPE_DEADLINE)
}

fn cleanup_indices_until(
    client: &reqwest::blocking::Client,
    base_url: &str,
    deadline: std::time::Duration,
) -> Wipe {
    let started = std::time::Instant::now();
    let mut wipe = Wipe::default();
    loop {
        wipe.attempts += 1;
        delete_all_indices(client, base_url);
        match list_indices(client, base_url) {
            Some(names) if names.is_empty() => {
                wipe.leftover.clear();
                return wipe;
            }
            Some(names) => wipe.leftover = names,
            // A listing that did not answer proves nothing either way.
            None => wipe.leftover = vec!["<_cat/indices did not answer>".into()],
        }
        if started.elapsed() >= deadline {
            return wipe;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Every index the cluster still lists, open or closed; `None` when the
/// listing itself failed. The default expansion is the set `DELETE /_all`
/// covers: it lists closed indices and leaves out the hidden system ones
/// (`.xerj_*`), which the wipe must not touch.
fn list_indices(client: &reqwest::blocking::Client, base_url: &str) -> Option<Vec<String>> {
    let resp = client
        .get(format!("{base_url}/_cat/indices?format=json&h=index"))
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().ok()?;
    Some(index_names(&body))
}

/// Index names from a `_cat/indices?format=json` body.
fn index_names(body: &Value) -> Vec<String> {
    let mut names: Vec<String> = body
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("index").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The case-result line for a wipe that did not finish, or `None` when the
/// cluster is clean.
fn wipe_failure(wipe: &Wipe) -> Option<String> {
    if wipe.leftover.is_empty() {
        return None;
    }
    let shown: Vec<&str> = wipe.leftover.iter().take(5).map(String::as_str).collect();
    let more = if wipe.leftover.len() > shown.len() {
        ", ..."
    } else {
        ""
    };
    Some(format!(
        "cluster not clean before the case: {} index(es) left after {} DELETE /_all attempt(s) ({}{more})",
        wipe.leftover.len(),
        wipe.attempts,
        shown.join(", "),
    ))
}

fn delete_all_indices(client: &reqwest::blocking::Client, base_url: &str) {
    // XERJ defaults `action.destructive_requires_name` to true, matching ES 8,
    // so a bare `DELETE /_all` is a 400 and would leak indices into the next
    // file. The suite wipe is an explicit opt-out: turn the guard off, delete,
    // then put the key back to null so the next file sees the default again.
    // A teardown that left the setting `false` used to leak the same way.
    let off = r#"{"persistent":{"action.destructive_requires_name":false}}"#;
    let clear = r#"{"persistent":{"action.destructive_requires_name":null}}"#;
    let _ = client
        .put(format!("{base_url}/_cluster/settings"))
        .header("content-type", "application/json")
        .body(off)
        .send();
    let _ = client.delete(format!("{base_url}/_all")).send();
    let _ = client
        .put(format!("{base_url}/_cluster/settings"))
        .header("content-type", "application/json")
        .body(clear)
        .send();
}

/// Delete every template between tests, as ES's `ESRestTestCase#wipeCluster`
/// does unless a suite opts out with `preserveTemplatesUponCompletion`. Without
/// it a template one case creates is still there in the next, so a later
/// `create: true` PUT of the same name is (correctly) refused. Composable
/// templates go first because ES refuses to drop a component template one of
/// them still uses. The wildcard is only read, never deleted: names are
/// deleted one at a time. Errors are ignored, as in [`cleanup_indices`].
fn cleanup_templates(client: &reqwest::blocking::Client, base_url: &str) {
    let names = |kind: &str| -> Vec<String> {
        let Ok(resp) = client.get(format!("{base_url}/{kind}/*")).send() else {
            return Vec::new();
        };
        let Ok(body) = resp.json::<Value>() else {
            return Vec::new();
        };
        let listed = match kind {
            "_index_template" => body.get("index_templates"),
            "_component_template" => body.get("component_templates"),
            _ => {
                return body
                    .as_object()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default()
            }
        };
        listed
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    for kind in ["_index_template", "_component_template", "_template"] {
        for name in names(kind) {
            let _ = client.delete(format!("{base_url}/{kind}/{name}")).send();
        }
    }
}

fn run_file(
    client: &reqwest::blocking::Client,
    base_url: &str,
    path: &Path,
    verbose: bool,
    stats: &mut Stats,
) {
    // Checked per case below, where a dirty cluster fails the case.
    let _ = cleanup_indices(client, base_url);
    cleanup_templates(client, base_url);

    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("  {} read error: {}", path.display(), e);
            stats.skipped += 1;
            return;
        }
    };

    let docs: Vec<YamlValue> = match serde_yaml::Deserializer::from_str(&content)
        .map(YamlValue::deserialize)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(d) => d,
        Err(e) => {
            if verbose {
                eprintln!("  {} YAML parse error: {}", path.display(), e);
            }
            stats.skipped += 1;
            return;
        }
    };

    let short_name = path
        .strip_prefix("yaml")
        .unwrap_or(path)
        .display()
        .to_string();

    let mut setup_steps: Vec<YamlValue> = Vec::new();
    let mut teardown_steps: Vec<YamlValue> = Vec::new();
    let mut tests: Vec<(String, Vec<YamlValue>)> = Vec::new();

    for doc in &docs {
        if let YamlValue::Mapping(m) = doc {
            if m.contains_key(YamlValue::String("setup".into())) {
                if let Some(YamlValue::Sequence(steps)) = m.get(YamlValue::String("setup".into())) {
                    setup_steps = steps.clone();
                }
                continue;
            }
            // ES runs `teardown` after every case of the file, pass or fail.
            // It used to be collected as one more test named "teardown",
            // which ran once, before the cases it was meant to clean up
            // after, so a cluster setting a case changed leaked into every
            // later file (`scroll/20_keep_alive.yml` resets
            // `search.max_keep_alive` there).
            if let Some(YamlValue::Sequence(steps)) = m.get(YamlValue::String("teardown".into())) {
                teardown_steps = steps.clone();
                continue;
            }
            for (key, val) in m {
                if let (YamlValue::String(name), YamlValue::Sequence(steps)) = (key, val) {
                    tests.push((name.clone(), steps.clone()));
                }
            }
        }
    }

    for (name, steps) in &tests {
        let wipe = cleanup_indices(client, base_url);
        cleanup_templates(client, base_url);
        let key = catch_lenient::key(path, name);
        stats.ran.insert(key.clone());
        catch_lenient::enter(key);

        if let Some(reason) = wipe_failure(&wipe) {
            println!(
                "  {} {} · {} — {}",
                "FAIL".red().bold(),
                short_name,
                name,
                reason
            );
            stats.failed += 1;
            continue;
        }

        let mut setup_ok = true;
        let mut setup_response: Value = Value::Null;
        let mut setup_vars: HashMap<String, String> = HashMap::new();
        for step in &setup_steps {
            if let Err(e) =
                execute_step(client, base_url, step, &mut setup_response, &mut setup_vars)
            {
                match setup_outcome(&e) {
                    SetupOutcome::Skip => {
                        if verbose {
                            println!(
                                "  {} {} · {} — setup: {}",
                                "SKIP".yellow(),
                                short_name,
                                name,
                                e
                            );
                        }
                        stats.skipped += 1;
                    }
                    SetupOutcome::Fail => {
                        println!(
                            "  {} {} · {} — setup: {}",
                            "FAIL".red().bold(),
                            short_name,
                            name,
                            e
                        );
                        stats.failed += 1;
                    }
                }
                setup_ok = false;
                break;
            }
        }
        if !setup_ok {
            continue;
        }

        let result = run_test_case(client, base_url, &[], steps, verbose);
        run_teardown(
            client,
            base_url,
            &teardown_steps,
            &short_name,
            name,
            verbose,
        );
        match result {
            TestResult::Pass => {
                if verbose {
                    println!("  {} {} · {}", "PASS".green(), short_name, name);
                }
                stats.passed += 1;
            }
            TestResult::Fail(reason) => {
                println!(
                    "  {} {} · {} — {}",
                    "FAIL".red().bold(),
                    short_name,
                    name,
                    reason
                );
                stats.failed += 1;
            }
            TestResult::Skip(reason) => {
                if verbose {
                    println!(
                        "  {} {} · {} — {}",
                        "SKIP".yellow(),
                        short_name,
                        name,
                        reason
                    );
                }
                stats.skipped += 1;
            }
        }
    }
}

/// A teardown step that fails does not change the case's result (the case
/// already ran); it is reported under `--verbose`, and the suite wipe at the
/// start of the next case still runs.
fn run_teardown(
    client: &reqwest::blocking::Client,
    base_url: &str,
    steps: &[YamlValue],
    short_name: &str,
    name: &str,
    verbose: bool,
) {
    let mut response = Value::Null;
    let mut vars: HashMap<String, String> = HashMap::new();
    for step in steps {
        if let Err(e) = execute_step(client, base_url, step, &mut response, &mut vars) {
            if verbose {
                println!(
                    "  {} {} · {} — teardown: {}",
                    "WARN".yellow(),
                    short_name,
                    name,
                    e
                );
            }
        }
    }
}

/// What a setup step that returned an error means for its case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupOutcome {
    /// A `skip:` directive in the setup block: the file asked not to run here.
    Skip,
    /// Anything else: an HTTP error, a 5xx, a refresh that timed out, an
    /// assertion. ES's own runner fails the case when its setup fails.
    Fail,
}

/// Only a `skip:` directive skips a case from setup. Every other setup error
/// used to be counted as a skip and printed only under `--verbose`, so a
/// setup request that failed on a loaded box lowered the pass count without
/// a line of output and without failing the gate.
fn setup_outcome(error: &str) -> SetupOutcome {
    if error.starts_with("skip directive") {
        SetupOutcome::Skip
    } else {
        SetupOutcome::Fail
    }
}

enum TestResult {
    Pass,
    Fail(String),
    Skip(String),
}

fn run_test_case(
    client: &reqwest::blocking::Client,
    base_url: &str,
    setup: &[YamlValue],
    steps: &[YamlValue],
    _verbose: bool,
) -> TestResult {
    let mut last_response: Value = Value::Null;
    let mut vars: HashMap<String, String> = HashMap::new();

    for step in setup {
        match execute_step(client, base_url, step, &mut last_response, &mut vars) {
            Ok(()) => {}
            Err(e) => return TestResult::Skip(format!("setup: {}", e)),
        }
    }

    for step in steps {
        match execute_step(client, base_url, step, &mut last_response, &mut vars) {
            Ok(()) => {}
            Err(e) => {
                // `skip:` directives inside a test body (e.g.
                // `skip: awaits_fix: ...`) mean the upstream project is
                // tracking that test as broken — propagate as Skip, not Fail.
                if e.starts_with("skip directive") {
                    return TestResult::Skip(e);
                }
                return TestResult::Fail(e);
            }
        }
    }

    TestResult::Pass
}

fn execute_step(
    client: &reqwest::blocking::Client,
    base_url: &str,
    step: &YamlValue,
    last_response: &mut Value,
    vars: &mut HashMap<String, String>,
) -> Result<(), String> {
    let map = match step {
        YamlValue::Mapping(m) => m,
        _ => return Ok(()),
    };

    // `set` — store response field into a variable
    if let Some(YamlValue::Mapping(m)) = map.get(YamlValue::String("set".into())) {
        for (path, var_name) in m {
            let path_str = yaml_to_string(path);
            let var_str = yaml_to_string(var_name);
            // `_arbitrary_key_` path segment — ES YAML idiom for "the
            // first key under this object". Replace by walking up to
            // the parent path, fetching its first key, and assigning
            // THAT to the variable.
            if path_str.ends_with("._arbitrary_key_") || path_str == "_arbitrary_key_" {
                let parent_path = path_str.strip_suffix("._arbitrary_key_").unwrap_or("");
                let parent_val = if parent_path.is_empty() {
                    last_response.clone()
                } else {
                    json_path(last_response, parent_path)
                };
                let key_str = parent_val
                    .as_object()
                    .and_then(|o| o.keys().next().cloned())
                    .unwrap_or_default();
                vars.insert(var_str, key_str);
                continue;
            }
            let value = json_path(last_response, &path_str);
            let val_str = match &value {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Null => String::new(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            vars.insert(var_str, val_str);
        }
        return Ok(());
    }

    if let Some(action) = map.get(YamlValue::String("do".into())) {
        return execute_do(client, base_url, action, last_response, vars);
    }

    // `match` — assert response field equals value
    //
    // Special paths: `$body` refers to the entire response body,
    // `""` (empty) also resolves to the whole body.
    if let Some(YamlValue::Mapping(m)) = map.get(YamlValue::String("match".into())) {
        for (path, expected) in m {
            let raw_path_str = yaml_to_string(path);
            let path_str = substitute_vars(&raw_path_str, vars);
            let actual = if path_str == "$body" || path_str.is_empty() {
                last_response.clone()
            } else {
                json_path(last_response, &path_str)
            };
            // Expected value: if it's a `$var` reference, expand to
            // the stashed value. Try parsing as a number first so a
            // stashed numeric score compares as Number, not String.
            let expected_json = match expected {
                YamlValue::String(s) if s.starts_with('$') => {
                    let name = &s[1..];
                    match vars.get(name) {
                        Some(v) => {
                            if let Ok(n) = v.parse::<f64>() {
                                serde_json::Number::from_f64(n)
                                    .map(Value::Number)
                                    .unwrap_or_else(|| Value::String(v.clone()))
                            } else if v == "true" {
                                Value::Bool(true)
                            } else if v == "false" {
                                Value::Bool(false)
                            } else {
                                Value::String(v.clone())
                            }
                        }
                        None => yaml_to_json(expected),
                    }
                }
                _ => yaml_to_json(expected),
            };
            if !values_match(&actual, &expected_json) {
                return Err(format!(
                    "match {}: expected {:?}, got {:?}",
                    path_str, expected_json, actual
                ));
            }
        }
        return Ok(());
    }

    // `contains` — assert path contains a value. For strings, substring
    // match; for arrays, element must appear; for objects, expected must
    // be a subset of the actual map.
    if let Some(YamlValue::Mapping(m)) = map.get(YamlValue::String("contains".into())) {
        for (path, expected) in m {
            let path_str = yaml_to_string(path);
            // Paths that are a bare `$var` reference (a stashed value) resolve
            // to the stashed value directly — the ES YAML runner treats it as
            // the literal source for the `contains` check, not as a
            // lookup into the response.
            let actual = if let Some(name) = path_str.strip_prefix('$') {
                match vars.get(name) {
                    Some(v) => Value::String(v.clone()),
                    None => json_path(last_response, &path_str),
                }
            } else {
                json_path(last_response, &path_str)
            };
            // Expected value: if it's a `$var` reference, expand to the stashed string.
            let expected_json = match expected {
                YamlValue::String(s) if s.starts_with('$') => {
                    let name = &s[1..];
                    match vars.get(name) {
                        Some(v) => Value::String(v.clone()),
                        None => yaml_to_json(expected),
                    }
                }
                _ => yaml_to_json(expected),
            };
            let ok = match (&actual, &expected_json) {
                (Value::String(a), Value::String(e)) => a.contains(e.as_str()),
                (Value::Array(a), e) => a.iter().any(|item| values_match(item, e)),
                (Value::Object(a), Value::Object(e)) => e
                    .iter()
                    .all(|(k, v)| a.get(k).is_some_and(|av| values_match(av, v))),
                _ => values_match(&actual, &expected_json),
            };
            if !ok {
                return Err(format!(
                    "contains {}: expected {:?}, got {:?}",
                    path_str, expected_json, actual
                ));
            }
        }
        return Ok(());
    }

    // `length` — assert array/object length
    if let Some(YamlValue::Mapping(m)) = map.get(YamlValue::String("length".into())) {
        for (path, expected) in m {
            let raw_path_str = yaml_to_string(path);
            let path_str = substitute_vars(&raw_path_str, vars);
            let actual = json_path(last_response, &path_str);
            let expected_len = yaml_to_json(expected)
                .as_u64()
                .ok_or_else(|| format!("length {}: expected number", path_str))?;
            let actual_len = match &actual {
                Value::Array(a) => a.len() as u64,
                Value::Object(o) => o.len() as u64,
                Value::String(s) => s.len() as u64,
                _ => {
                    return Err(format!(
                        "length {}: not array/object, got {:?}",
                        path_str, actual
                    ))
                }
            };
            if actual_len != expected_len {
                return Err(format!(
                    "length {}: expected {}, got {}",
                    path_str, expected_len, actual_len
                ));
            }
        }
        return Ok(());
    }

    // `is_true` — assert field is truthy.
    // ES's Ruby/Java YAML runner treats these as false: null, boolean
    // false, empty string, numeric 0, the string "0". An empty array /
    // empty object counts as truthy in ES's runner (the field exists
    // and is a collection) — so we do too. An object with a single
    // `{value: null}` — a common xerj pipeline-agg placeholder for
    // "no value computed" — is treated as null.
    fn is_truthy(val: &Value) -> bool {
        match val {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty() && s != "0",
            Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
            Value::Array(_) => true,
            Value::Object(o) => {
                if o.len() == 1 {
                    if let Some(v) = o.get("value") {
                        return !v.is_null();
                    }
                }
                true
            }
        }
    }
    if let Some(path) = map.get(YamlValue::String("is_true".into())) {
        let path_str = yaml_to_string(path);
        let resolved_path = substitute_vars(&path_str, vars);
        let val = if resolved_path == "$body" || resolved_path.is_empty() {
            last_response.clone()
        } else {
            json_path(last_response, &resolved_path)
        };
        if !is_truthy(&val) {
            return Err(format!("is_true {}: got {:?}", path_str, val));
        }
        return Ok(());
    }

    // `is_false` — assert field is falsy
    if let Some(path) = map.get(YamlValue::String("is_false".into())) {
        let path_str = yaml_to_string(path);
        let resolved_path = substitute_vars(&path_str, vars);
        let val = if resolved_path == "$body" || resolved_path.is_empty() {
            last_response.clone()
        } else {
            json_path(last_response, &resolved_path)
        };
        if is_truthy(&val) {
            return Err(format!("is_false {}: got {:?}", path_str, val));
        }
        return Ok(());
    }

    // `gte` / `gt` / `lte` / `lt`
    for (op_name, op_fn) in [
        ("gte", (|a: f64, b: f64| a >= b) as fn(f64, f64) -> bool),
        ("gt", |a, b| a > b),
        ("lte", |a, b| a <= b),
        ("lt", |a, b| a < b),
    ] {
        if let Some(YamlValue::Mapping(m)) = map.get(YamlValue::String(op_name.into())) {
            for (path, expected) in m {
                let raw_path_str = yaml_to_string(path);
                let path_str = substitute_vars(&raw_path_str, vars);
                let actual = json_path(last_response, &path_str);
                let a = actual.as_f64().unwrap_or(0.0);
                let b = yaml_to_json(expected).as_f64().unwrap_or(0.0);
                if !op_fn(a, b) {
                    return Err(format!("{} {}: {} vs {}", op_name, path_str, a, b));
                }
            }
            return Ok(());
        }
    }

    // `close_to` — assert floating-point value is within tolerance
    if let Some(YamlValue::Mapping(m)) = map.get(YamlValue::String("close_to".into())) {
        for (path, spec) in m {
            let raw_path_str = yaml_to_string(path);
            let path_str = substitute_vars(&raw_path_str, vars);
            let actual = json_path(last_response, &path_str);
            let actual_f = actual.as_f64().unwrap_or(f64::NAN);
            let spec_json = yaml_to_json(spec);
            // Resolve `value: $var` to the stashed numeric value.
            let expected = match spec_json.get("value") {
                Some(Value::String(s)) if s.starts_with('$') => {
                    let name = &s[1..];
                    vars.get(name)
                        .and_then(|v| v.parse::<f64>().ok())
                        .unwrap_or(0.0)
                }
                Some(v) => v.as_f64().unwrap_or(0.0),
                None => 0.0,
            };
            let error = spec_json
                .get("error")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.001);
            if (actual_f - expected).abs() > error {
                return Err(format!(
                    "close_to {}: expected {:.6} ± {}, got {:.6}",
                    path_str, expected, error, actual_f
                ));
            }
        }
        return Ok(());
    }

    // `skip` — skip test if version doesn't match, or the test is
    // explicitly awaiting a fix in the upstream project.
    // `skip: { features: [...] }` is runner-capability metadata (e.g.,
    // "headers", "allowed_warnings") — not a reason to skip on XERJ.
    if let Some(skip_val) = map.get(YamlValue::String("skip".into())) {
        if let YamlValue::Mapping(skip_map) = skip_val {
            let has_version = skip_map.contains_key(YamlValue::String("version".into()));
            let has_features = skip_map.contains_key(YamlValue::String("features".into()));
            let has_cluster_features =
                skip_map.contains_key(YamlValue::String("cluster_features".into()));
            let has_awaits_fix = skip_map.contains_key(YamlValue::String("awaits_fix".into()));
            // awaits_fix marks a test upstream is tracking as broken — skip.
            if has_awaits_fix {
                return Err("skip directive (awaits_fix)".into());
            }
            // Note: `known_issues` describes upstream ES bugs — we attempt
            // these tests anyway since xerj doesn't inherit ES's bug
            // history. (Skipping them would hide regressions.)
            // `skip.cluster_features: [gte_vX.Y]` means "skip this test on
            // clusters that already have feature X.Y". We report ourselves
            // as an ES-8.x-equivalent cluster, so any `gte_vX.Y` constraint
            // where X<=8 is considered satisfied → skip.
            if has_cluster_features {
                if let Some(YamlValue::Sequence(items)) =
                    skip_map.get(YamlValue::String("cluster_features".into()))
                {
                    for f in items {
                        if let YamlValue::String(s) = f {
                            if cluster_feature_satisfied(s) {
                                return Err("skip directive (cluster_features)".into());
                            }
                        }
                    }
                } else if let Some(YamlValue::String(s)) =
                    skip_map.get(YamlValue::String("cluster_features".into()))
                {
                    if cluster_feature_satisfied(s) {
                        return Err("skip directive (cluster_features)".into());
                    }
                }
            }
            // Version constraint without a features carve-out → skip.
            if has_version && !has_features {
                return Err("skip directive".into());
            }
            // features-only skip: ignore (we accept all features)
        } else {
            return Err("skip directive".into());
        }
    }
    // `requires` — tests may enumerate cluster versions / features they
    // depend on. We permissively attempt every `requires` test (we aim
    // for 100% on the broadest feature set), so this block is a no-op.
    if map.contains_key(YamlValue::String("requires".into())) {
        return Ok(());
    }

    Ok(())
}

/// Check whether a `gte_vX.Y[.Z]` cluster feature predicate is satisfied
/// by this runner. xerj reports ES 8.13.0 wire compatibility, so:
/// - any gte_v<major>.Y with major < 8 is satisfied
/// - gte_v8.0..=8.13 is satisfied
/// - gte_v8.14+ is NOT satisfied (known-issues targeting 8.14 fixes
///   are still outstanding for us)
/// - gte_v9+ is NOT satisfied
fn cluster_feature_satisfied(feature: &str) -> bool {
    let Some(rest) = feature.strip_prefix("gte_v") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    let major: u32 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    const RUNNER_MAJOR: u32 = 8;
    const RUNNER_MINOR: u32 = 13;
    match major.cmp(&RUNNER_MAJOR) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Equal => minor <= RUNNER_MINOR,
        std::cmp::Ordering::Greater => false,
    }
}

fn substitute_vars(text: &str, vars: &HashMap<String, String>) -> String {
    let mut result = text.to_string();
    for (name, val) in vars {
        result = result.replace(&format!("${}", name), val);
    }
    result
}

fn execute_do(
    client: &reqwest::blocking::Client,
    base_url: &str,
    action: &YamlValue,
    last_response: &mut Value,
    vars: &HashMap<String, String>,
) -> Result<(), String> {
    let map = match action {
        YamlValue::Mapping(m) => m,
        _ => return Ok(()),
    };

    // Skip `catch` expectations and `headers` for now
    let mut catch: Option<String> = None;
    if let Some(c) = map.get(YamlValue::String("catch".into())) {
        catch = Some(yaml_to_string(c));
    }

    for (key, val) in map {
        let action_name = yaml_to_string(key);
        if action_name == "catch"
            || action_name == "headers"
            || action_name == "warnings"
            || action_name == "allowed_warnings"
            || action_name == "allowed_warnings_regex"
            || action_name == "node_selector"
        {
            continue;
        }

        let params = match val {
            YamlValue::Mapping(m) => m.clone(),
            _ => serde_yaml::Mapping::new(),
        };

        let (method, path, body) = resolve_action(&action_name, &params);
        let path = substitute_vars(&path, vars);
        let url = format!("{}{}", base_url, path);

        let mut req = match method.as_str() {
            "GET" => client.get(&url),
            "POST" => client.post(&url),
            "PUT" => client.put(&url),
            "DELETE" => client.delete(&url),
            "HEAD" => client.head(&url),
            _ => client.get(&url),
        };

        req = req.header("Content-Type", "application/json");

        if let Some(b) = &body {
            let b = substitute_vars(b, vars);
            if std::env::var("XERJ_DEBUG_REQ").is_ok() {
                eprintln!("--- REQ {} {} ---\n{}\n--- END ---", method, url, b);
            }
            req = req.body(b);
        }

        let resp = req.send().map_err(|e| format!("HTTP error: {}", e))?;
        let status = resp.status();

        let resp_text = resp.text().unwrap_or_default();
        if std::env::var("XERJ_DEBUG_RESP").is_ok() {
            eprintln!(
                "--- RESP {} ---\n{}\n--- END ---",
                status,
                &resp_text[..resp_text.len().min(1000)]
            );
        }
        let mut resp_json: Value = serde_json::from_str(&resp_text).unwrap_or(Value::Null);

        // HEAD responses have no body; ES tests use `is_true: ''` to assert
        // 2xx and `is_false: ''` to assert 404. Synthesize a boolean-ish
        // body so those assertions evaluate against the status code.
        if method == "HEAD" {
            resp_json = Value::Bool(status.is_success());
        }

        if let Some(c) = &catch {
            let code = status.as_u16();
            if let Some(why) = catch_mismatch(c, code, &resp_text) {
                let msg = format!("catch: {c} — {method} {path} → {code}: {why}");
                if !catch_lenient::tolerate(&msg) {
                    return Err(msg);
                }
            }
            *last_response = resp_json;
            return Ok(());
        }

        if !status.is_success() && status.as_u16() != 404 && status.as_u16() != 409 {
            // 404 on delete = idempotent cleanup (OK)
            // 409 on create = index exists from prior test (OK after cleanup)
            if !action_name.contains("delete") && !action_name.contains("create") {
                // Truncate on a char boundary: a multibyte error reason at
                // the 200-byte mark would panic the whole runner here.
                let mut cut = resp_text.len().min(200);
                while !resp_text.is_char_boundary(cut) {
                    cut -= 1;
                }
                return Err(format!(
                    "{} {} → {} {}",
                    method,
                    path,
                    status,
                    &resp_text[..cut]
                ));
            }
        }

        *last_response = resp_json;
        return Ok(());
    }

    Ok(())
}

/// The ratchet for `catch:` expectations XERJ does not meet yet.
///
/// Until this existed the runner ignored `catch:` entirely: an expected
/// error step passed whatever the server answered, so a case asserting
/// "this request must be rejected" passed against a server that accepted it
/// with a 200. Checking every catch at once turned 151 of those vacuous
/// passes into failures, across areas owned by different people, so the
/// cases failing on the day the check landed are listed in
/// `catch-lenient.txt` (one `<path under yaml/> · <test name>` per line).
/// A listed case keeps its old behaviour — the mismatch is tolerated and
/// the case runs on — and is counted in the summary as `catch-lenient`;
/// every other case must now get the error it asks for. Fixing a gap means
/// deleting its line; entries that no longer mismatch are reported as stale.
mod catch_lenient {
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::sync::OnceLock;

    thread_local! {
        static CURRENT: RefCell<String> = const { RefCell::new(String::new()) };
        static HITS: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    }

    fn list() -> &'static BTreeSet<String> {
        static LIST: OnceLock<BTreeSet<String>> = OnceLock::new();
        LIST.get_or_init(|| {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/catch-lenient.txt");
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(String::from)
                .collect()
        })
    }

    /// The key a case is listed under: its path below the `yaml/` root,
    /// so the list is independent of where the runner is invoked from.
    pub fn key(path: &std::path::Path, name: &str) -> String {
        let p = path.to_string_lossy().replace('\\', "/");
        let rel = p.rsplit_once("yaml/").map(|(_, r)| r).unwrap_or(&p);
        format!("{rel} · {name}")
    }

    pub fn enter(key: String) {
        CURRENT.with(|c| *c.borrow_mut() = key);
    }

    /// Should this catch mismatch be tolerated for the case now running?
    pub fn tolerate(msg: &str) -> bool {
        let key = CURRENT.with(|c| c.borrow().clone());
        if list().contains(&key) {
            if std::env::var("XERJ_DEBUG_CATCH").is_ok() {
                eprintln!("  catch-lenient {key}: {msg}");
            }
            HITS.with(|h| h.borrow_mut().insert(key));
            true
        } else {
            false
        }
    }

    /// Cases tolerated so far.
    pub fn hits() -> usize {
        HITS.with(|h| h.borrow().len())
    }

    /// Listed cases among `ran` that never needed tolerating.
    pub fn stale(ran: &BTreeSet<String>) -> Vec<String> {
        HITS.with(|h| {
            let h = h.borrow();
            list()
                .iter()
                .filter(|k| ran.contains(*k) && !h.contains(*k))
                .cloned()
                .collect()
        })
    }
}

/// Java's regex reads `\<` and `\>` as the literal characters (ES YAML
/// patterns escape `>` in paths like `the_terms\>x`); Rust's `regex` reads
/// them as word-boundary assertions, so such a pattern could never match.
/// Rewrite those two escapes to their literal; everything else passes
/// through, an escaped backslash included.
fn java_regex_to_rust(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len());
    let mut chars = pat.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(n @ ('<' | '>')) => out.push(n),
            Some(n) => {
                out.push('\\');
                out.push(n);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Does a response satisfy a YAML `catch:` expectation? `None` when it does,
/// otherwise the reason it does not. Semantics follow the ES REST test spec:
/// a named catch pins the status code, `/regex/` requires an error status
/// whose body matches, and `param` is a client-side validation error the
/// runner cannot observe (accepted as-is).
fn catch_mismatch(catch: &str, code: u16, body: &str) -> Option<String> {
    let want: Option<&[u16]> = match catch {
        "bad_request" => Some(&[400]),
        "unauthorized" => Some(&[401]),
        "forbidden" => Some(&[403]),
        "missing" => Some(&[404]),
        "request_timeout" => Some(&[408]),
        "conflict" => Some(&[409]),
        "unavailable" => Some(&[503]),
        "request" => None,
        "param" => return None,
        _ => None,
    };
    if let Some(codes) = want {
        return (!codes.contains(&code)).then(|| format!("expected status {codes:?}"));
    }
    if code < 400 {
        return Some("expected an error status".into());
    }
    if let Some(pat) = catch.strip_prefix('/').and_then(|s| s.strip_suffix('/')) {
        return match regex::Regex::new(&format!("(?s){}", java_regex_to_rust(pat.trim()))) {
            Ok(re) if re.is_match(body) => None,
            Ok(_) => Some("error body does not match".into()),
            Err(e) => Some(format!("bad catch regex: {e}")),
        };
    }
    None
}

// ES date-math path segments start with `<` and contain `/` or `|` which
// collide with URL path semantics. Percent-encode them so the server sees
// one path segment. Also handle `+` for index name addition syntax.
fn encode_index_seg(s: &str) -> String {
    if !s.contains('<')
        && !s.contains('|')
        && !s.contains('>')
        && !s.contains('{')
        && !s.contains('}')
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'<' => out.push_str("%3C"),
            b'>' => out.push_str("%3E"),
            b'{' => out.push_str("%7B"),
            b'}' => out.push_str("%7D"),
            b'|' => out.push_str("%7C"),
            b'/' => out.push_str("%2F"),
            _ => out.push(b as char),
        }
    }
    out
}

fn resolve_action(action: &str, params: &serde_yaml::Mapping) -> (String, String, Option<String>) {
    let index_raw = get_param_str(params, "index").unwrap_or_default();
    let index = encode_index_seg(&index_raw);
    let id = get_param_str(params, "id").unwrap_or_default();
    let body = get_param_body(params);

    match action {
        // Index operations
        "indices.create" => ("PUT".into(), format!("/{}", index), body),
        "indices.delete" => {
            let mut path = format!("/{}", index);
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "ignore_unavailable") {
                qp.push(format!("ignore_unavailable={}", v));
            }
            if let Some(v) = get_param_str(params, "allow_no_indices") {
                qp.push(format!("allow_no_indices={}", v));
            }
            if let Some(v) = get_param_str(params, "expand_wildcards") {
                qp.push(format!("expand_wildcards={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("DELETE".into(), path, None)
        }
        "indices.analyze" => {
            let path = if index.is_empty() {
                "/_analyze".to_string()
            } else {
                format!("/{}/_analyze", index)
            };
            ("POST".into(), path, body)
        }
        "indices.refresh" => (
            "POST".into(),
            format!("/{}/_refresh", if index.is_empty() { "*" } else { &index }),
            None,
        ),
        "indices.disk_usage" => {
            let mut path = format!("/{}/_disk_usage", index);
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "run_expensive_tasks") {
                qp.push(format!("run_expensive_tasks={}", v));
            }
            if let Some(v) = get_param_str(params, "flush") {
                qp.push(format!("flush={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("POST".into(), path, None)
        }
        "indices.get" => {
            let mut path = format!("/{}", index);
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "human") {
                qp.push(format!("human={}", v));
            }
            if let Some(v) = get_param_str(params, "features") {
                qp.push(format!("features={}", v));
            }
            if let Some(v) = get_param_str(params, "ignore_unavailable") {
                qp.push(format!("ignore_unavailable={}", v));
            }
            if let Some(v) = get_param_str(params, "allow_no_indices") {
                qp.push(format!("allow_no_indices={}", v));
            }
            if let Some(v) = get_param_str(params, "expand_wildcards") {
                qp.push(format!("expand_wildcards={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("GET".into(), path, None)
        }
        "indices.put_mapping" => ("PUT".into(), format!("/{}/_mapping", index), body),
        "indices.put_alias" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            ("PUT".into(), format!("/{}/_alias/{}", index, name), body)
        }
        "indices.put_template" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            let path = format!("/_template/{}{}", name, create_query(params));
            ("PUT".into(), path, body)
        }
        "indices.get_mapping" => {
            let path = if index.is_empty() {
                "/_mapping".to_string()
            } else {
                format!("/{}/_mapping", index)
            };
            ("GET".into(), path, None)
        }
        "indices.get_settings" => {
            let path = if index.is_empty() {
                "/_settings".to_string()
            } else {
                format!("/{}/_settings", index)
            };
            ("GET".into(), path, None)
        }
        "indices.get_alias" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            match (index.is_empty(), name.is_empty()) {
                (true, true) => ("GET".into(), "/_alias".into(), None),
                (true, false) => ("GET".into(), format!("/_alias/{}", name), None),
                (false, true) => ("GET".into(), format!("/{}/_alias", index), None),
                (false, false) => ("GET".into(), format!("/{}/_alias/{}", index, name), None),
            }
        }
        "indices.exists_alias" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            let path = match (index.is_empty(), name.is_empty()) {
                (true, true) => "/_alias".to_string(),
                (true, false) => format!("/_alias/{}", name),
                (false, true) => format!("/{}/_alias", index),
                (false, false) => format!("/{}/_alias/{}", index, name),
            };
            ("HEAD".into(), path, None)
        }
        "indices.delete_alias" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            ("DELETE".into(), format!("/{}/_alias/{}", index, name), None)
        }
        "indices.exists" => ("HEAD".into(), format!("/{}", index), None),
        "indices.flush" => ("POST".into(), format!("/{}/_flush", index), None),
        "indices.forcemerge" => ("POST".into(), format!("/{}/_forcemerge", index), None),
        "indices.close" => ("POST".into(), format!("/{}/_close", index), None),
        "indices.open" => ("POST".into(), format!("/{}/_open", index), None),
        "indices.stats" => ("GET".into(), format!("/{}/_stats", index), None),
        "indices.put_settings" => ("PUT".into(), format!("/{}/_settings", index), body),
        "indices.get_field_mapping" => {
            let fields = get_param_str(params, "fields").unwrap_or_default();
            (
                "GET".into(),
                format!("/{}/_mapping/field/{}", index, fields),
                None,
            )
        }
        "indices.put_index_template" | "indices.put_index_template.json" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            let path = format!("/_index_template/{}{}", name, create_query(params));
            ("PUT".into(), path, body)
        }
        "indices.get_index_template" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            ("GET".into(), template_path("/_index_template", &name), None)
        }
        "indices.delete_index_template" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            (
                "DELETE".into(),
                template_path("/_index_template", &name),
                None,
            )
        }
        "indices.get_template" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            ("GET".into(), template_path("/_template", &name), None)
        }
        "indices.delete_template" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            ("DELETE".into(), template_path("/_template", &name), None)
        }

        // Document operations
        "index" => {
            let mut qp: Vec<String> = Vec::new();
            if let Some(v) = get_param_str(params, "refresh") {
                qp.push(format!("refresh={}", v));
            }
            if let Some(v) = get_param_str(params, "routing") {
                qp.push(format!("routing={}", v));
            }
            if let Some(v) = get_param_str(params, "pipeline") {
                qp.push(format!("pipeline={}", v));
            }
            if let Some(v) = get_param_str(params, "version") {
                qp.push(format!("version={}", v));
            }
            if let Some(v) = get_param_str(params, "version_type") {
                qp.push(format!("version_type={}", v));
            }
            if let Some(v) = get_param_str(params, "op_type") {
                qp.push(format!("op_type={}", v));
            }
            if let Some(v) = get_param_str(params, "if_seq_no") {
                qp.push(format!("if_seq_no={}", v));
            }
            if let Some(v) = get_param_str(params, "if_primary_term") {
                qp.push(format!("if_primary_term={}", v));
            }
            if let Some(v) = get_param_str(params, "timeout") {
                qp.push(format!("timeout={}", v));
            }
            if let Some(v) = get_param_str(params, "require_alias") {
                qp.push(format!("require_alias={}", v));
            }
            let qs = if qp.is_empty() {
                String::new()
            } else {
                format!("?{}", qp.join("&"))
            };
            if id.is_empty() {
                ("POST".into(), format!("/{}/_doc{}", index, qs), body)
            } else {
                ("PUT".into(), format!("/{}/_doc/{}{}", index, id, qs), body)
            }
        }
        "get" => ("GET".into(), format!("/{}/_doc/{}", index, id), None),
        "delete" => ("DELETE".into(), format!("/{}/_doc/{}", index, id), None),
        "update" => {
            let mut qp: Vec<String> = Vec::new();
            if let Some(v) = get_param_str(params, "if_seq_no") {
                qp.push(format!("if_seq_no={}", v));
            }
            if let Some(v) = get_param_str(params, "if_primary_term") {
                qp.push(format!("if_primary_term={}", v));
            }
            let qs = if qp.is_empty() {
                String::new()
            } else {
                format!("?{}", qp.join("&"))
            };
            (
                "POST".into(),
                format!("/{}/_update/{}{}", index, id, qs),
                body,
            )
        }
        "exists" => ("HEAD".into(), format!("/{}/_doc/{}", index, id), None),

        // Search
        "search" => {
            let mut path = if index.is_empty() {
                "/_search".to_string()
            } else {
                format!("/{}/_search", index)
            };
            // Forward query params that ES YAML tests use
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "rest_total_hits_as_int") {
                qp.push(format!("rest_total_hits_as_int={}", v));
            }
            if let Some(v) = get_param_str(params, "terminate_after") {
                qp.push(format!("terminate_after={}", v));
            }
            if let Some(v) = get_param_str(params, "track_total_hits") {
                qp.push(format!("track_total_hits={}", v));
            }
            if let Some(v) = get_param_str(params, "scroll") {
                qp.push(format!("scroll={}", v));
            }
            if let Some(v) = get_param_str(params, "size") {
                qp.push(format!("size={}", v));
            }
            if let Some(v) = get_param_str(params, "from") {
                qp.push(format!("from={}", v));
            }
            if let Some(v) = get_param_str(params, "sort") {
                qp.push(format!("sort={}", v));
            }
            if let Some(v) = get_param_str(params, "_source") {
                qp.push(format!("_source={}", v));
            }
            if let Some(v) = get_param_str(params, "_source_includes") {
                qp.push(format!("_source_includes={}", v));
            }
            if let Some(v) = get_param_str(params, "_source_excludes") {
                qp.push(format!("_source_excludes={}", v));
            }
            if let Some(v) = get_param_str(params, "typed_keys") {
                qp.push(format!("typed_keys={}", v));
            }
            if let Some(v) = get_param_str(params, "docvalue_fields") {
                qp.push(format!("docvalue_fields={}", v));
            }
            if let Some(v) = get_param_str(params, "stored_fields") {
                qp.push(format!("stored_fields={}", v));
            }
            if let Some(v) = get_param_str(params, "q") {
                qp.push(format!("q={}", v));
            }
            if let Some(v) = get_param_str(params, "df") {
                qp.push(format!("df={}", v));
            }
            if let Some(v) = get_param_str(params, "default_operator") {
                qp.push(format!("default_operator={}", v));
            }
            if let Some(v) = get_param_str(params, "pre_filter_shard_size") {
                qp.push(format!("pre_filter_shard_size={}", v));
            }
            if let Some(v) = get_param_str(params, "batched_reduce_size") {
                qp.push(format!("batched_reduce_size={}", v));
            }
            if let Some(v) = get_param_str(params, "ccs_minimize_roundtrips") {
                qp.push(format!("ccs_minimize_roundtrips={}", v));
            }
            if let Some(v) = get_param_str(params, "explain") {
                qp.push(format!("explain={}", v));
            }
            if let Some(v) = get_param_str(params, "ignore_unavailable") {
                qp.push(format!("ignore_unavailable={}", v));
            }
            if let Some(v) = get_param_str(params, "allow_no_indices") {
                qp.push(format!("allow_no_indices={}", v));
            }
            if let Some(v) = get_param_str(params, "expand_wildcards") {
                qp.push(format!("expand_wildcards={}", v));
            }
            if let Some(v) = get_param_str(params, "seq_no_primary_term") {
                qp.push(format!("seq_no_primary_term={}", v));
            }
            if let Some(v) = get_param_str(params, "version") {
                qp.push(format!("version={}", v));
            }
            if let Some(v) = get_param_str(params, "preference") {
                qp.push(format!("preference={}", v));
            }
            if let Some(v) = get_param_str(params, "routing") {
                qp.push(format!("routing={}", v));
            }
            if let Some(v) = get_param_str(params, "search_type") {
                qp.push(format!("search_type={}", v));
            }
            if let Some(v) = get_param_str(params, "request_cache") {
                qp.push(format!("request_cache={}", v));
            }
            if let Some(v) = get_param_str(params, "filter_path") {
                // Commas and `*` are part of filter_path syntax; encode
                // only what reqwest or the server would choke on.
                let e = v
                    .replace(' ', "%20")
                    .replace('#', "%23")
                    .replace('&', "%26");
                qp.push(format!("filter_path={}", e));
            }
            if let Some(v) = get_param_str(params, "allow_partial_search_results") {
                qp.push(format!("allow_partial_search_results={}", v));
            }
            if let Some(v) = get_param_str(params, "include_named_queries_score") {
                qp.push(format!("include_named_queries_score={}", v));
            }
            if let Some(v) = get_param_str(params, "force_synthetic_source") {
                qp.push(format!("force_synthetic_source={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("POST".into(), path, body)
        }
        "count" => {
            let mut path = if index.is_empty() {
                "/_count".to_string()
            } else {
                format!("/{}/_count", index)
            };
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "filter_path") {
                let e = v
                    .replace(' ', "%20")
                    .replace('#', "%23")
                    .replace('&', "%26");
                qp.push(format!("filter_path={}", e));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("POST".into(), path, body)
        }
        "reindex" => ("POST".into(), "/_reindex".into(), body),
        // #1019 — pins the paginated delete-by-query contract (exact total,
        // real batch count, max_docs).
        "delete_by_query" => ("POST".into(), format!("/{}/_delete_by_query", index), body),
        // #1022 — pins the paginated update-by-query contract (exact total,
        // real batch count, max_docs, script applied to every matched doc).
        "update_by_query" => ("POST".into(), format!("/{}/_update_by_query", index), body),
        "scroll" => {
            let mut path = "/_search/scroll".to_string();
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "rest_total_hits_as_int") {
                qp.push(format!("rest_total_hits_as_int={}", v));
            }
            if let Some(v) = get_param_str(params, "scroll_id") {
                qp.push(format!("scroll_id={}", v));
            }
            if let Some(v) = get_param_str(params, "scroll") {
                qp.push(format!("scroll={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("POST".into(), path, body)
        }
        "clear_scroll" => {
            let mut path = "/_search/scroll".to_string();
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "scroll_id") {
                qp.push(format!("scroll_id={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("DELETE".into(), path, body)
        }

        // Bulk
        "bulk" => {
            let mut path = if index.is_empty() {
                "/_bulk".to_string()
            } else {
                format!("/{}/_bulk", index)
            };
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "refresh") {
                qp.push(format!("refresh={}", v));
            }
            if let Some(v) = get_param_str(params, "require_alias") {
                qp.push(format!("require_alias={}", v));
            }
            if let Some(v) = get_param_str(params, "routing") {
                qp.push(format!("routing={}", v));
            }
            if let Some(v) = get_param_str(params, "pipeline") {
                qp.push(format!("pipeline={}", v));
            }
            if let Some(v) = get_param_str(params, "timeout") {
                qp.push(format!("timeout={}", v));
            }
            if let Some(v) = get_param_str(params, "_source") {
                qp.push(format!("_source={}", v));
            }
            if let Some(v) = get_param_str(params, "_source_includes") {
                qp.push(format!("_source_includes={}", v));
            }
            if let Some(v) = get_param_str(params, "_source_excludes") {
                qp.push(format!("_source_excludes={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            let ndjson = get_param_ndjson(params);
            ("POST".into(), path, ndjson)
        }

        // Cluster
        "cluster.health" => {
            let mut path = "/_cluster/health".to_string();
            if !index.is_empty() {
                path = format!("/_cluster/health/{}", index);
            }
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "level") {
                qp.push(format!("level={}", v));
            }
            if let Some(v) = get_param_str(params, "wait_for_status") {
                qp.push(format!("wait_for_status={}", v));
            }
            if let Some(v) = get_param_str(params, "wait_for_no_relocating_shards") {
                qp.push(format!("wait_for_no_relocating_shards={}", v));
            }
            if let Some(v) = get_param_str(params, "wait_for_no_initializing_shards") {
                qp.push(format!("wait_for_no_initializing_shards={}", v));
            }
            if let Some(v) = get_param_str(params, "wait_for_active_shards") {
                qp.push(format!("wait_for_active_shards={}", v));
            }
            if let Some(v) = get_param_str(params, "wait_for_nodes") {
                qp.push(format!("wait_for_nodes={}", v));
            }
            if let Some(v) = get_param_str(params, "expand_wildcards") {
                qp.push(format!("expand_wildcards={}", v));
            }
            if let Some(v) = get_param_str(params, "timeout") {
                qp.push(format!("timeout={}", v));
            }
            if !qp.is_empty() {
                path.push('?');
                path.push_str(&qp.join("&"));
            }
            ("GET".into(), path, None)
        }
        "cluster.state" => ("GET".into(), "/_cluster/state".into(), None),
        "cluster.get_settings" | "cluster.put_settings" => {
            let path = match get_param_str(params, "flat_settings") {
                Some(v) => format!("/_cluster/settings?flat_settings={}", v),
                None => "/_cluster/settings".to_string(),
            };
            if action == "cluster.get_settings" {
                ("GET".into(), path, None)
            } else {
                ("PUT".into(), path, body)
            }
        }

        // Cat
        "cat.indices" => ("GET".into(), "/_cat/indices".into(), None),
        "cat.health" => ("GET".into(), "/_cat/health".into(), None),
        "cat.shards" => ("GET".into(), "/_cat/shards".into(), None),

        // Nodes
        "nodes.stats" => ("GET".into(), "/_nodes/stats".into(), None),

        // Internal cluster APIs
        "_internal.get_desired_balance" => {
            ("GET".into(), "/_internal/desired_balance".into(), None)
        }

        // Ingest
        "ingest.put_pipeline" => {
            let pid = get_param_str(params, "id").unwrap_or_default();
            ("PUT".into(), format!("/_ingest/pipeline/{}", pid), body)
        }
        "ingest.delete_pipeline" => {
            let pid = get_param_str(params, "id").unwrap_or_default();
            ("DELETE".into(), format!("/_ingest/pipeline/{}", pid), None)
        }
        "ingest.simulate" => {
            let pid = get_param_str(params, "id").unwrap_or_default();
            let path = if pid.is_empty() {
                "/_ingest/pipeline/_simulate".to_string()
            } else {
                format!("/_ingest/pipeline/{}/_simulate", pid)
            };
            let mut qp = Vec::new();
            if let Some(v) = get_param_str(params, "verbose") {
                qp.push(format!("verbose={}", v));
            }
            let final_path = if qp.is_empty() {
                path
            } else {
                format!("{}?{}", path, qp.join("&"))
            };
            ("POST".into(), final_path, body)
        }
        "ingest.get_pipeline" => {
            let pid = get_param_str(params, "id").unwrap_or_default();
            if pid.is_empty() {
                ("GET".into(), "/_ingest/pipeline".into(), None)
            } else {
                ("GET".into(), format!("/_ingest/pipeline/{}", pid), None)
            }
        }

        // Multi-search
        "msearch" => {
            let ndjson = get_param_ndjson(params);
            ("POST".into(), "/_msearch".into(), ndjson)
        }

        // Scripts
        "put_script" => {
            let sid = get_param_str(params, "id").unwrap_or_default();
            ("PUT".into(), format!("/_scripts/{}", sid), body)
        }
        "scripts_painless_execute" => ("POST".into(), "/_scripts/painless/_execute".into(), body),

        // Point-in-time
        "open_point_in_time" => {
            let mut path = format!("/{}/_pit", index);
            if let Some(v) = get_param_str(params, "keep_alive") {
                path.push_str(&format!("?keep_alive={}", v));
            }
            // ES's 8.12 PIT open accepts a body with `index_filter`.
            ("POST".into(), path, body)
        }
        "close_point_in_time" => ("DELETE".into(), "/_pit".into(), body),

        // Cross-cluster replication auto-follow patterns
        "ccr.put_auto_follow_pattern" => {
            let name = get_param_str(params, "name").unwrap_or_default();
            ("PUT".into(), format!("/_ccr/auto_follow/{}", name), body)
        }

        // Security — API keys
        "security.create_api_key" => ("POST".into(), "/_security/api_key".into(), body),
        "security.get_api_key" => {
            let mut qs = Vec::new();
            for k in [
                "id",
                "name",
                "username",
                "realm_name",
                "owner",
                "active_only",
            ] {
                if let Some(v) = get_param_str(params, k) {
                    qs.push(format!("{}={}", k, v));
                }
            }
            let path = if qs.is_empty() {
                "/_security/api_key".to_string()
            } else {
                format!("/_security/api_key?{}", qs.join("&"))
            };
            ("GET".into(), path, None)
        }
        "security.invalidate_api_key" => ("DELETE".into(), "/_security/api_key".into(), body),

        // ML — anomaly detectors, datafeeds, results
        "ml.put_job" => {
            let job = get_param_str(params, "job_id").unwrap_or_default();
            (
                "PUT".into(),
                format!("/_ml/anomaly_detectors/{}", job),
                body,
            )
        }
        "ml.delete_job" => {
            let job = get_param_str(params, "job_id").unwrap_or_default();
            (
                "DELETE".into(),
                format!("/_ml/anomaly_detectors/{}", job),
                None,
            )
        }
        "ml.get_records" => {
            let job = get_param_str(params, "job_id").unwrap_or_default();
            (
                "GET".into(),
                format!("/_ml/anomaly_detectors/{}/results/records", job),
                body,
            )
        }
        "ml.put_datafeed" => {
            let feed = get_param_str(params, "datafeed_id").unwrap_or_default();
            ("PUT".into(), format!("/_ml/datafeeds/{}", feed), body)
        }
        "ml.get_datafeeds" | "ml.get_datafeed" => match get_param_str(params, "datafeed_id") {
            Some(feed) if !feed.is_empty() => {
                ("GET".into(), format!("/_ml/datafeeds/{}", feed), None)
            }
            _ => ("GET".into(), "/_ml/datafeeds".into(), None),
        },
        "ml.delete_datafeed" => {
            let feed = get_param_str(params, "datafeed_id").unwrap_or_default();
            ("DELETE".into(), format!("/_ml/datafeeds/{}", feed), None)
        }
        "ml.start_datafeed" => {
            let feed = get_param_str(params, "datafeed_id").unwrap_or_default();
            (
                "POST".into(),
                format!("/_ml/datafeeds/{}/_start", feed),
                None,
            )
        }
        "ml.stop_datafeed" => {
            let feed = get_param_str(params, "datafeed_id").unwrap_or_default();
            (
                "POST".into(),
                format!("/_ml/datafeeds/{}/_stop", feed),
                None,
            )
        }

        // Catch-all
        _ => {
            let path = format!("/{}", action.replace('.', "/"));
            ("GET".into(), path, body)
        }
    }
}

/// `?create=<v>` when the step sets `create`, else nothing. The template
/// PUTs refuse a taken name only when this reaches the server; without it a
/// `create: true` step silently became a plain replace.
fn create_query(params: &serde_yaml::Mapping) -> String {
    get_param_str(params, "create")
        .map(|v| format!("?create={v}"))
        .unwrap_or_default()
}

fn get_param_str(params: &serde_yaml::Mapping, key: &str) -> Option<String> {
    params.get(YamlValue::String(key.into())).map(|v| {
        match v {
            // YAML arrays like [test_1, test_2] → comma-separated "test_1,test_2"
            YamlValue::Sequence(items) => items
                .iter()
                .map(yaml_to_string)
                .collect::<Vec<_>>()
                .join(","),
            _ => yaml_to_string(v),
        }
    })
}

fn get_param_body(params: &serde_yaml::Mapping) -> Option<String> {
    params
        .get(YamlValue::String("body".into()))
        .map(|v| match v {
            // A YAML string that already looks like a JSON object/array is
            // passed through unchanged — ES YAML tests use `body: >  {...}`
            // to embed literal JSON.  Re-encoding it via to_string would
            // double-quote it into a single string value.
            YamlValue::String(s) => {
                let t = s.trim_start();
                if t.starts_with('{') || t.starts_with('[') {
                    s.clone()
                } else {
                    serde_json::to_string(&yaml_to_json(v)).unwrap_or_default()
                }
            }
            _ => serde_json::to_string(&yaml_to_json(v)).unwrap_or_default(),
        })
}

fn get_param_ndjson(params: &serde_yaml::Mapping) -> Option<String> {
    if let Some(YamlValue::Sequence(items)) = params.get(YamlValue::String("body".into())) {
        let mut ndjson = String::new();
        for item in items {
            match item {
                // If the YAML value is already a string that looks like JSON,
                // write it raw — don't wrap in extra quotes. ES YAML tests
                // often use: - '{"index": {}}' which is a YAML string but
                // needs to be sent as raw NDJSON.
                // YAML folded scalars (>-) may include internal newlines
                // that the YAML spec folds into spaces; compact them here
                // so the NDJSON stays line-delimited.
                YamlValue::String(s) if s.trim_start().starts_with('{') => {
                    if s.contains('\n') {
                        // Parse as JSON to re-serialize on one line. If it
                        // doesn't parse, fall back to replacing newlines
                        // with spaces so the JSON remains intact.
                        let compact = match serde_json::from_str::<serde_json::Value>(s) {
                            Ok(v) => {
                                serde_json::to_string(&v).unwrap_or_else(|_| s.replace('\n', " "))
                            }
                            Err(_) => s.replace('\n', " "),
                        };
                        ndjson.push_str(&compact);
                    } else {
                        ndjson.push_str(s);
                    }
                    ndjson.push('\n');
                }
                _ => {
                    let json = yaml_to_json(item);
                    ndjson.push_str(&serde_json::to_string(&json).unwrap_or_default());
                    ndjson.push('\n');
                }
            }
        }
        if std::env::var("XERJ_DEBUG_BULK").is_ok() {
            eprintln!("--- bulk ndjson ---\n{}\n--- end ---", ndjson);
        }
        Some(ndjson)
    } else {
        get_param_body(params)
    }
}

fn yaml_to_string(v: &YamlValue) -> String {
    match v {
        YamlValue::String(s) => s.clone(),
        YamlValue::Number(n) => n.to_string(),
        YamlValue::Bool(b) => b.to_string(),
        YamlValue::Null => String::new(),
        _ => format!("{:?}", v),
    }
}

fn yaml_to_json(v: &YamlValue) -> Value {
    match v {
        YamlValue::Null => Value::Null,
        YamlValue::Bool(b) => Value::Bool(*b),
        YamlValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Number(i.into())
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        YamlValue::String(s) => Value::String(s.clone()),
        YamlValue::Sequence(seq) => Value::Array(seq.iter().map(yaml_to_json).collect()),
        YamlValue::Mapping(m) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in m {
                obj.insert(yaml_to_string(k), yaml_to_json(v));
            }
            Value::Object(obj)
        }
        YamlValue::Tagged(t) => yaml_to_json(&t.value),
    }
}

fn json_path(val: &Value, path: &str) -> Value {
    // ES YAML tests escape literal dots in key names with `\.` (e.g.
    // `aggregations.@time\.stamp.buckets` is a path through three
    // segments: `aggregations`, `@time.stamp`, `buckets`). Split on
    // *unescaped* dots only, then unescape the survivors.
    let mut segments: Vec<String> = Vec::new();
    let mut current_seg = String::new();
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&'.') = chars.peek() {
                current_seg.push('.');
                chars.next();
                continue;
            }
            current_seg.push(c);
        } else if c == '.' {
            segments.push(std::mem::take(&mut current_seg));
        } else {
            current_seg.push(c);
        }
    }
    if !current_seg.is_empty() {
        segments.push(current_seg);
    }

    let mut current = val.clone();
    for part in segments {
        if part.is_empty() {
            continue;
        }
        // Arrays use numeric index; objects always use the exact key
        // name (even when that name is a number like `"1.0"`).
        if matches!(current, Value::Array(_)) {
            if let Ok(idx) = part.parse::<usize>() {
                current = current.get(idx).cloned().unwrap_or(Value::Null);
                continue;
            }
        }
        current = current.get(&part).cloned().unwrap_or(Value::Null);
    }
    current
}

fn values_match(actual: &Value, expected: &Value) -> bool {
    // ES 7+ returns hits.total as {value: N, relation: "eq"} but many
    // YAML tests assert `match: { hits.total: N }` expecting a bare number.
    // Unwrap the object and compare against .value when shapes differ.
    if let (Value::Object(obj), Value::Number(_)) = (actual, expected) {
        if let Some(v) = obj.get("value") {
            return values_match(v, expected);
        }
    }
    // ES's YAML runner treats a missing / null path as `{}` when the
    // expected value is an empty object — tests use this as shorthand
    // for "this section is either absent OR empty".
    if let (Value::Null, Value::Object(obj)) = (actual, expected) {
        if obj.is_empty() {
            return true;
        }
    }
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => {
            let af = a.as_f64().unwrap_or(0.0);
            let bf = b.as_f64().unwrap_or(0.0);
            if af == bf {
                return true;
            }
            // serde_yaml and serde_json disagree by up to 1 ULP on the
            // parse of identical decimal literals (serde_json's parser
            // is not always correctly rounded). Treat numbers that are
            // within a few ULP of each other as equal so exact-match
            // assertions survive that parser quirk, while still catching
            // genuine numeric mismatches.
            if !af.is_finite() || !bf.is_finite() {
                return af.is_nan() == bf.is_nan();
            }
            // If either value is zero, fall back to an absolute epsilon.
            if af == 0.0 || bf == 0.0 {
                return (af - bf).abs() < 1e-12;
            }
            // Relative tolerance tuned to ~4 ULPs at f64 scale.
            let diff = (af - bf).abs();
            let scale = af.abs().max(bf.abs());
            diff <= scale * 1e-14
        }
        // ES YAML tests wrap expected values in `/.../` to signal a regex
        // match. `/pattern/` against an actual string means Perl/Java-flavor
        // regex, with `(?m)` implied so `^`/`$` match line starts/ends.
        (Value::String(a), Value::String(b)) => {
            if b.starts_with('/') && b.ends_with('/') && b.len() >= 2 {
                let pat = &b[1..b.len() - 1];
                match regex::Regex::new(&format!("(?m){}", pat)) {
                    Ok(re) => re.is_match(a),
                    Err(_) => a == b,
                }
            } else {
                a == b
            }
        }
        (Value::String(a), Value::Number(b)) => a.parse::<f64>().ok() == b.as_f64(),
        (Value::Number(a), Value::String(b)) => b.parse::<f64>().ok() == a.as_f64(),
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Null, Value::Null) => true,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| values_match(x, y))
        }
        (Value::Object(a), Value::Object(b)) => b
            .iter()
            .all(|(k, v)| a.get(k).is_some_and(|av| values_match(av, v))),
        _ => actual == expected,
    }
}

/// `{base}/{name}`, or just `{base}` when the case gave no name: the
/// no-name GET is its own route (`GET /_template`), not `GET /_template/`.
fn template_path(base: &str, name: &str) -> String {
    if name.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{name}")
    }
}

#[cfg(test)]
mod catch_regex_tests {
    use super::*;

    /// FAIL-BEFORE: `\>` compiled to an end-of-word assertion, so the
    /// pipeline.yml "incorrect name" pattern never matched ES's message.
    #[test]
    fn java_escaped_angle_brackets_match_literally() {
        let pat = r"/No aggregation \[unknown_aggregation\] found for path \[the_terms\>unknown_aggregation\]\;/";
        let body = "Validation Failed: 1: No aggregation [unknown_aggregation] found for path \
                    [the_terms>unknown_aggregation];";
        assert_eq!(catch_mismatch(pat, 400, body), None);
        assert_eq!(java_regex_to_rust(r"a\\>b \<c"), r"a\\>b <c");
    }
}

#[cfg(test)]
mod hygiene_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// FAIL-BEFORE: every setup error was a skip, so a refresh that timed out
    /// in setup lowered the pass count silently instead of failing the gate.
    #[test]
    fn only_a_skip_directive_skips_a_case_from_setup() {
        assert_eq!(setup_outcome("skip directive"), SetupOutcome::Skip);
        assert_eq!(
            setup_outcome("skip directive (awaits_fix)"),
            SetupOutcome::Skip
        );
        assert_eq!(
            setup_outcome("HTTP error: error sending request: operation timed out"),
            SetupOutcome::Fail
        );
        assert_eq!(
            setup_outcome("POST /test/_refresh → 500 Internal Server Error flush timed out"),
            SetupOutcome::Fail
        );
    }

    #[test]
    fn index_names_reads_the_cat_listing() {
        let body = serde_json::json!([{ "index": "b" }, { "index": "a" }, { "health": "x" }]);
        assert_eq!(index_names(&body), vec!["a".to_string(), "b".to_string()]);
        assert!(index_names(&serde_json::json!([])).is_empty());
        assert!(index_names(&serde_json::json!({ "error": "x" })).is_empty());
    }

    #[test]
    fn a_dirty_wipe_is_a_reported_failure_and_a_clean_one_is_not() {
        assert_eq!(wipe_failure(&Wipe::default()), None);
        let wipe = Wipe {
            leftover: (0..7).map(|i| format!("idx-{i}")).collect(),
            attempts: 3,
        };
        let msg = wipe_failure(&wipe).expect("dirty");
        assert!(msg.contains("7 index(es)"), "{msg}");
        assert!(msg.contains("3 DELETE /_all attempt(s)"), "{msg}");
        assert!(
            msg.contains("idx-0, idx-1, idx-2, idx-3, idx-4, ..."),
            "{msg}"
        );
    }

    /// A one-request-per-connection HTTP stub. `GET /_cat/indices` lists one
    /// index until `DELETE /_all` has been called `deletes_needed` times.
    fn stub(deletes_needed: usize) -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let deletes = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&deletes);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                if reader.read_line(&mut request).is_err() {
                    continue;
                }
                let mut len = 0usize;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    let lower = header.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let reply = if request.starts_with("DELETE /_all") {
                    seen.fetch_add(1, Ordering::SeqCst);
                    r#"{"acknowledged":true}"#
                } else if request.starts_with("GET /_cat/indices") {
                    if seen.load(Ordering::SeqCst) >= deletes_needed {
                        "[]"
                    } else {
                        r#"[{"index":"stuck"}]"#
                    }
                } else {
                    "{}"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (url, deletes)
    }

    /// FAIL-BEFORE: the wipe sent one DELETE and returned, whatever was left.
    #[test]
    fn the_wipe_retries_until_the_listing_is_empty() {
        let client = reqwest::blocking::Client::new();
        let (url, deletes) = stub(3);
        let wipe = cleanup_indices_until(&client, &url, std::time::Duration::from_secs(30));
        assert_eq!(
            wipe,
            Wipe {
                leftover: vec![],
                attempts: 3
            }
        );
        assert_eq!(deletes.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_wipe_that_cannot_finish_reports_what_is_left() {
        let client = reqwest::blocking::Client::new();
        let (url, _) = stub(usize::MAX);
        let wipe = cleanup_indices_until(&client, &url, std::time::Duration::from_millis(600));
        assert_eq!(wipe.leftover, vec!["stuck".to_string()]);
        assert!(wipe.attempts >= 2, "{wipe:?}");
        assert!(wipe_failure(&wipe).is_some());
    }
}
