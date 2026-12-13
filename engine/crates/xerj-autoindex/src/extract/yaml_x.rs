//! YAML — multi-document streams; each doc becomes a record (a top-level
//! sequence of mappings becomes per-element records). 16MB file cap.

use super::{flatten_object, yaml_to_json, ExtractStats, FieldOrigin, RawRecord, Sink};
use anyhow::Result;
use serde_json::{Map, Value};
use std::path::Path;

const YAML_CAP: u64 = 16 << 20;

pub fn extract(path: &Path, gzip: bool, sink: Sink) -> Result<ExtractStats> {
    let mut stats = ExtractStats::default();
    let Some(bytes) = super::read_whole(path, gzip, YAML_CAP)? else {
        stats.junk += 1;
        return Ok(stats);
    };
    let (text, _) = crate::sniff::decode_text(&bytes);
    // #3157: an over-budget stream is junk-filed whole, before any `Value`
    // is built. A stream that does not parse keeps the per-document path
    // below, so the good documents before a bad one still extract.
    if matches!(
        crate::yaml_budget::check_yaml_node_budget(
            &text,
            crate::yaml_budget::yaml_node_budget(&text)
        ),
        crate::yaml_budget::YamlBudgetOutcome::OverBudget
    ) {
        stats.junk += 1;
        return Ok(stats);
    }
    let mut any = false;
    for (d, de) in serde_yaml::Deserializer::from_str(&text).enumerate() {
        let yv: serde_yaml::Value = match serde_yaml::Value::deserialize(de) {
            Ok(v) => v,
            Err(_) => {
                // MUST break, never continue: serde_yaml's multi-document
                // iterator does not advance past a document that fails to
                // parse — `continue` re-yields the same broken document
                // forever (live hang: a markdown task list `- [ ] …` sniffed
                // as YAML spun autoindex phase A indefinitely). Junk-file the
                // rest of the stream instead; the loss is recorded, not
                // hidden.
                stats.junk += 1;
                break;
            }
        };
        any = true;
        let jv = yaml_to_json(yv);
        match jv {
            Value::Array(arr) if arr.iter().all(|e| e.is_object()) && !arr.is_empty() => {
                for (i, el) in arr.into_iter().enumerate() {
                    if let Value::Object(m) = el {
                        stats.records += 1;
                        if !sink(RawRecord {
                            fields: flatten_object(m),
                            locator: format!("d{d}e{i}"),
                            group: None,
                            origin: FieldOrigin::Data,
                        }) {
                            return Ok(stats);
                        }
                    }
                }
            }
            Value::Object(m) => {
                let enrichment = enrich_spec_document(&m);
                let mut fields = flatten_object(m);
                apply_enrichment(&mut fields, enrichment);
                stats.records += 1;
                if !sink(RawRecord {
                    fields,
                    locator: format!("d{d}"),
                    group: None,
                    origin: FieldOrigin::Data,
                }) {
                    return Ok(stats);
                }
            }
            other => {
                let mut m = Map::new();
                m.insert("value".into(), other);
                stats.records += 1;
                if !sink(RawRecord {
                    fields: m,
                    locator: format!("d{d}"),
                    group: None,
                    origin: FieldOrigin::Data,
                }) {
                    return Ok(stats);
                }
            }
        }
    }
    if !any && stats.junk == 0 {
        stats.junk += 1;
    }
    Ok(stats)
}

use serde::Deserialize;

const MAX_SPEC_SYMBOLS: usize = 512;

#[derive(Default)]
struct SpecEnrichment {
    spec_kind: Option<&'static str>,
    defs: Vec<String>,
    symbols: Vec<Value>,
}

impl SpecEnrichment {
    fn push(&mut self, kind: &str, name: &str, def_line: String) {
        if self.symbols.len() >= MAX_SPEC_SYMBOLS {
            return;
        }
        self.defs.push(def_line);
        let mut sym = Map::new();
        sym.insert("kind".into(), Value::String(kind.to_string()));
        sym.insert("name".into(), Value::String(name.to_string()));
        self.symbols.push(Value::Object(sym));
    }
}

fn apply_enrichment(fields: &mut Map<String, Value>, enr: SpecEnrichment) {
    if let Some(kind) = enr.spec_kind {
        fields
            .entry("spec_kind".to_string())
            .or_insert_with(|| Value::String(kind.to_string()));
    }
    if !enr.defs.is_empty() {
        fields
            .entry("defs".to_string())
            .or_insert_with(|| Value::String(enr.defs.join("\n")));
    }
    if !enr.symbols.is_empty() {
        fields
            .entry("symbols".to_string())
            .or_insert_with(|| Value::Array(enr.symbols));
    }
}

/// Detect well-known structured YAML specs (OpenAPI/Swagger, Kubernetes
/// manifests, GitHub Actions workflows) and extract searchable `spec_kind`,
/// `defs`, and `symbols` metadata alongside the flattened YAML fields.
fn enrich_spec_document(m: &Map<String, Value>) -> SpecEnrichment {
    if is_openapi_or_swagger(m) {
        return enrich_openapi(m);
    }
    if is_kubernetes_manifest(m) {
        return enrich_kubernetes(m);
    }
    if is_github_actions_workflow(m) {
        return enrich_github_actions(m);
    }
    SpecEnrichment::default()
}

fn non_empty_str<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    m.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_openapi_or_swagger(m: &Map<String, Value>) -> bool {
    let has_version = m
        .get("openapi")
        .or_else(|| m.get("swagger"))
        .is_some_and(|v| v.is_string() || v.is_number());
    has_version
        && (m.contains_key("paths")
            || m.contains_key("components")
            || m.contains_key("definitions")
            || m.contains_key("info"))
}

fn enrich_openapi(m: &Map<String, Value>) -> SpecEnrichment {
    const HTTP_METHODS: &[&str] = &[
        "get", "put", "post", "delete", "options", "head", "patch", "trace",
    ];
    let mut enr = SpecEnrichment {
        spec_kind: Some(if m.contains_key("openapi") {
            "openapi"
        } else {
            "swagger"
        }),
        ..Default::default()
    };

    if let Some(paths) = m.get("paths").and_then(Value::as_object) {
        for (route, item) in paths {
            let Some(ops) = item.as_object() else {
                continue;
            };
            for (method, op) in ops {
                let ml = method.to_ascii_lowercase();
                if !HTTP_METHODS.contains(&ml.as_str()) {
                    continue;
                }
                let upper = ml.to_ascii_uppercase();
                let endpoint = format!("{upper} {route}");
                let op_id = op.as_object().and_then(|o| non_empty_str(o, "operationId"));
                match op_id {
                    Some(id) => {
                        enr.push("endpoint", &endpoint, format!("endpoint {endpoint} {id}"));
                        enr.push("operation", id, format!("operation {id}"));
                    }
                    None => {
                        enr.push("endpoint", &endpoint, format!("endpoint {endpoint}"));
                    }
                }
            }
        }
    }

    // OpenAPI 3.x: components.schemas.*
    if let Some(schemas) = m
        .get("components")
        .and_then(Value::as_object)
        .and_then(|c| c.get("schemas"))
        .and_then(Value::as_object)
    {
        for name in schemas.keys() {
            enr.push("schema", name, format!("schema {name}"));
        }
    }

    // Swagger 2.0: definitions.*
    if let Some(defs) = m.get("definitions").and_then(Value::as_object) {
        for name in defs.keys() {
            enr.push("schema", name, format!("schema {name}"));
        }
    }

    enr
}

fn is_kubernetes_manifest(m: &Map<String, Value>) -> bool {
    non_empty_str(m, "apiVersion").is_some()
        && non_empty_str(m, "kind").is_some()
        && m.get("metadata")
            .and_then(Value::as_object)
            .and_then(|meta| non_empty_str(meta, "name"))
            .is_some()
}

fn enrich_kubernetes(m: &Map<String, Value>) -> SpecEnrichment {
    let mut enr = SpecEnrichment {
        spec_kind: Some("kubernetes"),
        ..Default::default()
    };
    let kind = non_empty_str(m, "kind").unwrap_or("");
    if let Some(meta) = m.get("metadata").and_then(Value::as_object) {
        if let Some(name) = non_empty_str(meta, "name") {
            enr.push(kind, name, format!("{kind} {name}"));
            if let Some(ns) = non_empty_str(meta, "namespace") {
                enr.push(
                    "namespace",
                    ns,
                    format!("{kind} {ns}/{name}\nnamespace {ns}"),
                );
            }
        }
    }
    enr
}

fn is_github_actions_workflow(m: &Map<String, Value>) -> bool {
    (m.contains_key("on") || m.contains_key("true"))
        && m.get("jobs")
            .and_then(Value::as_object)
            .is_some_and(|j| !j.is_empty())
}

fn enrich_github_actions(m: &Map<String, Value>) -> SpecEnrichment {
    let mut enr = SpecEnrichment {
        spec_kind: Some("github-actions"),
        ..Default::default()
    };
    if let Some(wf_name) = non_empty_str(m, "name") {
        enr.push("workflow", wf_name, format!("workflow {wf_name}"));
    }
    if let Some(jobs) = m.get("jobs").and_then(Value::as_object) {
        for (job_id, job_val) in jobs {
            let display = job_val.as_object().and_then(|o| non_empty_str(o, "name"));
            let def_line = match display {
                Some(n) if n != job_id => format!("job {job_id} ({n})"),
                _ => format!("job {job_id}"),
            };
            enr.push("job", job_id, def_line);
        }
    }
    enr
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_str(text: &str) -> (ExtractStats, usize) {
        let dir = std::env::temp_dir().join(format!(
            "xerj-yamlx-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.yaml");
        std::fs::write(&path, text).unwrap();
        let mut n = 0usize;
        let stats = extract(&path, false, &mut |_r| {
            n += 1;
            true
        })
        .unwrap();
        std::fs::remove_dir_all(&dir).ok();
        (stats, n)
    }

    /// Regression for a live hang: serde_yaml's multi-document iterator does
    /// not advance past a document that fails to parse, so `continue` on the
    /// error re-yielded the same broken document forever. A markdown task
    /// list sniffed as YAML (`- [ ] …` is invalid YAML) spun autoindex phase
    /// A indefinitely. The extractor must terminate and junk-file instead.
    #[test]
    fn broken_document_terminates_as_junk_not_forever() {
        let (stats, n) = extract_str("# Launch checklist\n- [ ] alpha\n- [ ] beta\n");
        assert_eq!(n, 0, "invalid YAML must not fabricate records");
        assert!(stats.junk >= 1, "the unparseable stream is junk-filed");
    }

    #[test]
    fn valid_multi_document_stream_still_yields_records() {
        let (stats, n) = extract_str("a: 1\nb: two\n---\nc: 3\n");
        assert_eq!(n, 2);
        assert_eq!(stats.records, 2);
        assert_eq!(stats.junk, 0);
    }

    /// #3157: the alias-bomb shape must be junk-filed, never materialised.
    /// Before the node-budget gate this test OOM-killed the runner (7,351
    /// bytes expanding to 17.85 GiB RSS through `Value::deserialize`).
    #[test]
    fn yaml_alias_bomb_is_junked_not_materialised() {
        let mut s = String::from("---\nt: t\n---\n");
        for _ in 0..12 {
            s.push_str("# c\n");
        }
        s.push_str("a0: &a0 [");
        s.push_str(&vec!["lol"; 1000].join(","));
        s.push_str("]\n");
        for i in 1..=8usize {
            s.push_str(&format!("a{i}: &a{i} ["));
            s.push_str(&vec![format!("*a{}", i - 1); 100].join(","));
            s.push_str("]\n");
        }
        assert_eq!(s.len(), 7351, "fixture must match the reported repro size");
        let (stats, n) = extract_str(&s);
        assert_eq!(n, 0, "an alias bomb must not fabricate records");
        assert!(stats.junk >= 1, "the over-budget stream is junk-filed");
    }

    /// Review follow-up on #3159: a large ordinary record file must still
    /// extract. 20k list items with 4 fields each (about 1 MB, roughly
    /// 180k nodes) was junked whole by the flat 100,000 node budget; the
    /// budget now scales with the input, so all 20,000 records extract.
    #[test]
    fn large_ordinary_record_file_still_extracts() {
        let mut s = String::with_capacity(1_150_000);
        for i in 0..20_000usize {
            s.push_str(&format!(
                "- id: {i}\n  name: item{i}\n  flag: true\n  score: 1.5\n"
            ));
        }
        assert!(
            (1_000_000..1_500_000).contains(&s.len()),
            "fixture must be about 1 MB, got {} bytes",
            s.len()
        );
        let (stats, n) = extract_str(&s);
        assert_eq!(n, 20_000, "all 20,000 records must extract");
        assert_eq!(stats.records, 20_000);
        assert_eq!(stats.junk, 0, "a large ordinary file must not be junked");
    }

    fn extract_records(text: &str) -> (ExtractStats, Vec<RawRecord>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spec.yaml");
        std::fs::write(&path, text).unwrap();
        let mut recs = Vec::new();
        let stats = extract(&path, false, &mut |r| {
            recs.push(r);
            true
        })
        .unwrap();
        (stats, recs)
    }

    #[test]
    fn enriches_openapi_and_swagger_specs_with_endpoints_operations_and_schemas() {
        let spec = r#"
openapi: "3.0.3"
info:
  title: Orders API
  version: "1.0.0"
paths:
  /v1/orders:
    get:
      operationId: listOrders
      summary: List orders
    post:
      operationId: createOrder
components:
  schemas:
    Order:
      type: object
    LineItem:
      type: object
"#;
        let (stats, recs) = extract_records(spec);
        assert_eq!(stats.records, 1);
        let r = &recs[0];
        assert_eq!(r.fields["spec_kind"], "openapi");
        assert_eq!(r.fields["info_title"], "Orders API");
        let defs = r.fields["defs"].as_str().unwrap();
        assert!(
            defs.contains("endpoint GET /v1/orders listOrders"),
            "{defs}"
        );
        assert!(defs.contains("operation listOrders"), "{defs}");
        assert!(
            defs.contains("endpoint POST /v1/orders createOrder"),
            "{defs}"
        );
        assert!(defs.contains("schema Order"), "{defs}");
        assert!(defs.contains("schema LineItem"), "{defs}");
        let syms = r.fields["symbols"].as_array().unwrap();
        assert!(syms
            .iter()
            .any(|s| s["kind"] == "endpoint" && s["name"] == "GET /v1/orders"));
        assert!(syms
            .iter()
            .any(|s| s["kind"] == "schema" && s["name"] == "Order"));

        let swagger = r#"
swagger: "2.0"
info:
  title: Legacy API
paths:
  /health:
    get:
      operationId: healthCheck
definitions:
  HealthStatus:
    type: object
"#;
        let (_, recs) = extract_records(swagger);
        assert_eq!(recs[0].fields["spec_kind"], "swagger");
        let defs = recs[0].fields["defs"].as_str().unwrap();
        assert!(defs.contains("endpoint GET /health healthCheck"), "{defs}");
        assert!(defs.contains("schema HealthStatus"), "{defs}");
    }

    #[test]
    fn enriches_kubernetes_multi_doc_manifests() {
        let k8s = r#"
apiVersion: apps/v1
kind: Deployment
metadata:
  name: checkout-api
  namespace: production
spec:
  replicas: 3
---
apiVersion: v1
kind: Service
metadata:
  name: checkout-svc
spec:
  type: ClusterIP
"#;
        let (stats, recs) = extract_records(k8s);
        assert_eq!(stats.records, 2);
        assert_eq!(recs[0].fields["spec_kind"], "kubernetes");
        assert_eq!(recs[0].fields["kind"], "Deployment");
        assert_eq!(recs[0].fields["metadata_name"], "checkout-api");
        let d0 = recs[0].fields["defs"].as_str().unwrap();
        assert!(d0.contains("Deployment checkout-api"), "{d0}");
        assert!(d0.contains("Deployment production/checkout-api"), "{d0}");
        assert!(d0.contains("namespace production"), "{d0}");

        assert_eq!(recs[1].fields["spec_kind"], "kubernetes");
        let d1 = recs[1].fields["defs"].as_str().unwrap();
        assert!(d1.contains("Service checkout-svc"), "{d1}");
    }

    #[test]
    fn enriches_github_actions_workflows() {
        let gha = r#"
name: CI Pipeline
on:
  push:
    branches: [main]
  pull_request:
jobs:
  build_and_test:
    name: Build & Test
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
  clippy:
    runs-on: ubuntu-latest
    steps:
      - run: cargo clippy
"#;
        let (stats, recs) = extract_records(gha);
        assert_eq!(stats.records, 1);
        let r = &recs[0];
        assert_eq!(r.fields["spec_kind"], "github-actions");
        let defs = r.fields["defs"].as_str().unwrap();
        assert!(defs.contains("workflow CI Pipeline"), "{defs}");
        assert!(defs.contains("job build_and_test (Build & Test)"), "{defs}");
        assert!(defs.contains("job clippy"), "{defs}");
    }
}
