//! TOML — structured extraction for project manifests and configuration files
//! (`Cargo.toml`, `pyproject.toml`, `rust-toolchain.toml`, `fly.toml`,
//! `wrangler.toml`, …).
//!
//! Emits one structured record per file carrying:
//! - `title`: logical filename (e.g. `Cargo.toml`)
//! - `name`, `version`, `edition`, `description`: top-level / `[package]` /
//!   `[project]` / `[tool.poetry]` metadata when present
//! - `sections`: list of `[table]` and `[[array_of_tables]]` section paths
//! - `dependencies`: sorted, deduplicated dependency names (Cargo & Python)
//! - `defs`: newline-joined searchable section, dependency, and key list
//! - `body`: full readable TOML source (bounded to [`MAX_TOML_BODY_BYTES`])
//! - `start_line`, `end_line`: 1-based source span

use super::{ExtractStats, FieldOrigin, RawRecord, Sink};
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

const TOML_CAP: u64 = 16 << 20;
const MAX_TOML_BODY_BYTES: usize = super::NESTED_JSON_FIELD_MAX;
const MAX_DEFS: usize = 512;
const MAX_DEPS: usize = 512;
const MAX_SECTIONS: usize = 256;

/// Extract a TOML file into a structured, searchable record.
pub fn extract(path: &Path, logical: &Path, gzip: bool, sink: Sink) -> Result<ExtractStats> {
    let mut stats = ExtractStats::default();
    let Some(bytes) = super::read_whole(path, gzip, TOML_CAP)? else {
        stats.junk += 1;
        return Ok(stats);
    };
    let (raw_text, _) = crate::sniff::decode_text(&bytes);
    let clean = raw_text.strip_prefix('\u{feff}').unwrap_or(&raw_text);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        stats.junk += 1;
        return Ok(stats);
    }
    let table: toml::Table = match toml::from_str(clean) {
        Ok(t) => t,
        Err(_) => {
            stats.junk += 1;
            return Ok(stats);
        }
    };

    let title = logical
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml")
        .to_string();

    let mut fields = Map::new();
    fields.insert("title".into(), Value::String(title));

    // Top-level / package / project / poetry metadata.
    extract_metadata(&table, &mut fields);

    // Walk tables, arrays-of-tables, keys, and dependencies.
    let mut sections: Vec<String> = Vec::new();
    let mut defs: Vec<String> = Vec::new();
    let mut deps: BTreeSet<String> = BTreeSet::new();
    let mut seen_sections: BTreeSet<String> = BTreeSet::new();
    let mut seen_defs: BTreeSet<String> = BTreeSet::new();

    walk_table(
        &table,
        "",
        &mut sections,
        &mut seen_sections,
        &mut defs,
        &mut seen_defs,
        &mut deps,
    );

    if !sections.is_empty() {
        fields.insert(
            "sections".into(),
            Value::Array(sections.into_iter().map(Value::String).collect()),
        );
    }

    if !deps.is_empty() {
        let dep_list: Vec<String> = deps.into_iter().take(MAX_DEPS).collect();
        for dep in &dep_list {
            push_def(&mut defs, &mut seen_defs, format!("dep {dep}"));
        }
        fields.insert(
            "dependencies".into(),
            Value::Array(dep_list.into_iter().map(Value::String).collect()),
        );
    }

    if !defs.is_empty() {
        fields.insert("defs".into(), Value::String(defs.join("\n")));
    }

    let leading = &clean[..clean.len() - clean.trim_start().len()];
    let start_line = 1 + leading.bytes().filter(|&b| b == b'\n').count() as u64;
    let line_span = trimmed.lines().count().max(1) as u64;
    fields.insert("start_line".into(), Value::Number(start_line.into()));
    fields.insert(
        "end_line".into(),
        Value::Number((start_line + line_span - 1).into()),
    );
    fields.insert(
        "body".into(),
        Value::String(bound_body(trimmed, MAX_TOML_BODY_BYTES)),
    );

    stats.records += 1;
    sink(RawRecord {
        fields,
        locator: "toml".into(),
        group: None,
        origin: FieldOrigin::Extractor,
    });
    Ok(stats)
}

fn push_def(defs: &mut Vec<String>, seen: &mut BTreeSet<String>, item: String) {
    if defs.len() < MAX_DEFS && seen.insert(item.clone()) {
        defs.push(item);
    }
}

fn push_section(sections: &mut Vec<String>, seen: &mut BTreeSet<String>, name: String) {
    if sections.len() < MAX_SECTIONS && seen.insert(name.clone()) {
        sections.push(name);
    }
}

fn str_in_table<'a>(table: &'a toml::Table, key: &str) -> Option<&'a str> {
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_metadata(root: &toml::Table, fields: &mut Map<String, Value>) {
    let package = root.get("package").and_then(toml::Value::as_table);
    let project = root.get("project").and_then(toml::Value::as_table);
    let poetry = root
        .get("tool")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("poetry"))
        .and_then(toml::Value::as_table);
    let toolchain = root.get("toolchain").and_then(toml::Value::as_table);

    let sources: [Option<&toml::Table>; 4] = [Some(root), package, project, poetry];

    for key in ["name", "version", "edition", "description"] {
        if let Some(val) = sources
            .iter()
            .flatten()
            .find_map(|tbl| str_in_table(tbl, key))
        {
            fields.insert(key.into(), Value::String(val.to_string()));
        }
    }
    // Fly.toml uses top-level `app = "..."` when `name` is absent.
    if !fields.contains_key("name") {
        if let Some(app) = str_in_table(root, "app") {
            fields.insert("name".into(), Value::String(app.to_string()));
        }
    }
    // rust-toolchain.toml carries `[toolchain] channel = "..."`.
    if let Some(channel) = toolchain.and_then(|t| str_in_table(t, "channel")) {
        fields.insert("channel".into(), Value::String(channel.to_string()));
    }
}

fn walk_table(
    table: &toml::Table,
    prefix: &str,
    sections: &mut Vec<String>,
    seen_sections: &mut BTreeSet<String>,
    defs: &mut Vec<String>,
    seen_defs: &mut BTreeSet<String>,
    deps: &mut BTreeSet<String>,
) {
    for (k, v) in table {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };

        match v {
            toml::Value::Table(sub) => {
                // Record `[table]` header.
                push_section(sections, seen_sections, path.clone());
                push_def(defs, seen_defs, format!("table {path}"));

                if is_dep_table_path(&path) {
                    for dep_key in sub.keys() {
                        if dep_key != "python" {
                            deps.insert(dep_key.clone());
                        }
                    }
                    // Still recurse in case of nested sub-tables, without
                    // flooding `defs` with every sub-key of a dependency spec.
                    continue;
                }

                if path == "project.optional-dependencies" {
                    for group_val in sub.values() {
                        collect_pep508_array(group_val, deps);
                    }
                }

                walk_table(sub, &path, sections, seen_sections, defs, seen_defs, deps);
            }
            toml::Value::Array(arr) => {
                let is_aot = !arr.is_empty() && arr.iter().all(toml::Value::is_table);
                if is_aot {
                    // Record `[[array_of_tables]]` section header.
                    push_section(sections, seen_sections, path.clone());
                    push_def(defs, seen_defs, format!("array_table {path}"));
                    for item in arr {
                        if let Some(item_tbl) = item.as_table() {
                            if let Some(name) = str_in_table(item_tbl, "name") {
                                push_def(defs, seen_defs, format!("array_table {path} {name}"));
                            } else if let Some(binding) = str_in_table(item_tbl, "binding") {
                                push_def(defs, seen_defs, format!("array_table {path} {binding}"));
                            }
                            for (ik, iv) in item_tbl {
                                if let toml::Value::Table(nested) = iv {
                                    let nested_path = format!("{path}.{ik}");
                                    push_section(sections, seen_sections, nested_path.clone());
                                    push_def(defs, seen_defs, format!("table {nested_path}"));
                                    walk_table(
                                        nested,
                                        &nested_path,
                                        sections,
                                        seen_sections,
                                        defs,
                                        seen_defs,
                                        deps,
                                    );
                                }
                            }
                        }
                    }
                } else {
                    if path == "project.dependencies" {
                        collect_pep508_array(v, deps);
                    }
                    push_def(defs, seen_defs, format!("key {path}"));
                }
            }
            _ => {
                push_def(defs, seen_defs, format!("key {path}"));
            }
        }
    }
}

/// True when `path` is a dependency map whose keys are dependency names
/// (Cargo `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`,
/// `[workspace.dependencies]`, `[target.<cfg>.dependencies]`, Poetry
/// `[tool.poetry.dependencies]`, `[tool.poetry.group.<g>.dependencies]`).
fn is_dep_table_path(path: &str) -> bool {
    if matches!(
        path,
        "dependencies"
            | "dev-dependencies"
            | "build-dependencies"
            | "workspace.dependencies"
            | "tool.poetry.dependencies"
            | "tool.poetry.dev-dependencies"
    ) {
        return true;
    }
    let last = path.rsplit('.').next().unwrap_or("");
    if !matches!(
        last,
        "dependencies" | "dev-dependencies" | "build-dependencies"
    ) {
        return false;
    }
    path.starts_with("target.") || path.starts_with("tool.poetry.group.")
}

fn collect_pep508_array(val: &toml::Value, deps: &mut BTreeSet<String>) {
    let Some(arr) = val.as_array() else {
        return;
    };
    for item in arr {
        if let Some(spec) = item.as_str() {
            if let Some(name) = pep508_package_name(spec) {
                deps.insert(name.to_string());
            }
        }
    }
}

/// Extract the distribution name from a PEP 508 requirement string
/// (e.g. `"pydantic[email]>=2.7; python_version>='3.10'"` → `"pydantic"`).
fn pep508_package_name(spec: &str) -> Option<&str> {
    let s = spec.trim();
    let end = s
        .find(|c: char| {
            c.is_whitespace() || matches!(c, '[' | '=' | '!' | '<' | '>' | '~' | ';' | '@' | '(')
        })
        .unwrap_or(s.len());
    let name = s[..end].trim();
    (!name.is_empty()).then_some(name)
}

fn bound_body(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 16);
    out.push_str(&text[..end]);
    out.push_str("…[truncated]");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, content: &str) -> (ExtractStats, Vec<RawRecord>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob");
        std::fs::write(&path, content).unwrap();
        let mut records = Vec::new();
        let stats = extract(&path, Path::new(name), false, &mut |r| {
            records.push(r);
            true
        })
        .unwrap();
        (stats, records)
    }

    #[test]
    fn extracts_cargo_toml_metadata_sections_deps_and_bins() {
        let cargo = r#"
[package]
name = "xerj-fts"
version = "0.4.2"
edition = "2021"
description = "Full-text search engine"

[[bin]]
name = "xerj-cli"
path = "src/main.rs"

[dependencies]
serde = { version = "1", features = ["derive"] }
anyhow = "1"

[dev-dependencies]
tempfile = "3"

[target.'cfg(unix)'.dependencies]
libc = "0.2"
"#;
        let (stats, recs) = run("Cargo.toml", cargo);
        assert_eq!(stats.records, 1);
        assert_eq!(stats.junk, 0);
        let r = &recs[0];
        assert_eq!(r.origin, FieldOrigin::Extractor);
        assert_eq!(r.fields["title"], "Cargo.toml");
        assert_eq!(r.fields["name"], "xerj-fts");
        assert_eq!(r.fields["version"], "0.4.2");
        assert_eq!(r.fields["edition"], "2021");
        assert_eq!(r.fields["description"], "Full-text search engine");
        assert_eq!(r.fields["start_line"], 2);

        let sections: Vec<&str> = r.fields["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(sections.contains(&"package"), "{sections:?}");
        assert!(sections.contains(&"dependencies"), "{sections:?}");
        assert!(sections.contains(&"dev-dependencies"), "{sections:?}");
        assert!(sections.contains(&"bin"), "{sections:?}");

        let deps: Vec<&str> = r.fields["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(deps, vec!["anyhow", "libc", "serde", "tempfile"]);

        let defs = r.fields["defs"].as_str().unwrap();
        assert!(defs.contains("table package"), "{defs}");
        assert!(defs.contains("array_table bin xerj-cli"), "{defs}");
        assert!(defs.contains("dep serde"), "{defs}");
        assert!(defs.contains("dep tempfile"), "{defs}");
        assert!(r.fields["body"]
            .as_str()
            .unwrap()
            .contains("name = \"xerj-fts\""));
    }

    #[test]
    fn extracts_pyproject_toml_pep508_and_poetry_deps() {
        let pyproject = r#"
[build-system]
requires = ["hatchling"]
build-backend = "hatchling.build"

[project]
name = "acme-sdk"
version = "2.1.0"
description = "Python client SDK"
dependencies = [
  "httpx>=0.27.0",
  "pydantic[email]~=2.8",
]

[project.optional-dependencies]
dev = ["pytest>=8.0; python_version>='3.10'", "ruff"]

[tool.ruff.lint]
select = ["E", "F"]
"#;
        let (stats, recs) = run("pyproject.toml", pyproject);
        assert_eq!(stats.records, 1);
        let r = &recs[0];
        assert_eq!(r.fields["name"], "acme-sdk");
        assert_eq!(r.fields["version"], "2.1.0");
        let deps: Vec<&str> = r.fields["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(deps, vec!["httpx", "pydantic", "pytest", "ruff"]);
        let defs = r.fields["defs"].as_str().unwrap();
        assert!(defs.contains("table tool.ruff.lint"), "{defs}");
        assert!(defs.contains("dep httpx"), "{defs}");
    }

    #[test]
    fn extracts_fly_and_rust_toolchain_toml() {
        let fly = "app = \"checkout-prod\"\nprimary_region = \"iad\"\n\n[http_service]\ninternal_port = 8080\n";
        let (stats, recs) = run("fly.toml", fly);
        assert_eq!(stats.records, 1);
        assert_eq!(recs[0].fields["name"], "checkout-prod");
        assert!(recs[0].fields["defs"]
            .as_str()
            .unwrap()
            .contains("table http_service"));

        let tc = "[toolchain]\nchannel = \"1.84.0\"\ncomponents = [\"rustfmt\", \"clippy\"]\n";
        let (stats, recs) = run("rust-toolchain.toml", tc);
        assert_eq!(stats.records, 1);
        assert_eq!(recs[0].fields["channel"], "1.84.0");
    }

    #[test]
    fn malformed_toml_is_junked_cleanly() {
        let (stats, recs) = run("broken.toml", "[package\nname = unquoted\n");
        assert_eq!(stats.records, 0);
        assert_eq!(stats.junk, 1);
        assert!(recs.is_empty());
    }
}
