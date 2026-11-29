//! The cluster section of `landing/docs/metrics.html` must not claim that the
//! cluster series detect a stopped primary (review of PR #3749).
//!
//! No series on `/v1/metrics` reports peer liveness: `xerj_cluster_members` is
//! the configured ring size, the `xerj_shard_*` gauges leave the primary out,
//! and `xerj_replication_nacks_total` is raised only on a primary that is up
//! and marking a replica stale. When a primary that is not the Raft leader
//! stops, every one of those series stays flat. The page used to say "If a
//! primary's node stops, these series show it", so an operator could build
//! the documented alerts and believe a dead primary would page them.
//!
//! The test pins both halves: the registry exports no liveness series, and
//! the page says the series do not detect a stopped primary and points at
//! `/_cluster/health`, which probes members (#3753). Adding a liveness series
//! later fails the first assertion until the page is updated. The page must
//! also not deny opt-in primary promotion, which shipped in #3760.

use std::path::PathBuf;

use xerj_common::metrics::Metrics;

fn repo(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The `<h2 id="cluster">` section, up to the next `<h2`.
fn cluster_section(page: &str) -> &str {
    let start = page
        .find(r#"<h2 id="cluster">"#)
        .expect("metrics.html has a cluster section");
    let rest = &page[start + 1..];
    let end = rest.find("<h2").map(|i| i + 1).unwrap_or(rest.len());
    &page[start..start + end]
}

#[test]
fn no_liveness_series_is_exported() {
    let metrics = Metrics::new().expect("metrics registry");
    let names: Vec<String> = metrics
        .gather()
        .iter()
        .map(|family| family.get_name().to_string())
        .collect();
    assert!(
        names.iter().any(|n| n == "xerj_cluster_members"),
        "cluster series are registered: {names:?}"
    );
    let live: Vec<&String> = names
        .iter()
        .filter(|n| n.contains("live") || n.contains("peer_up") || n.contains("node_up"))
        .collect();
    assert!(
        live.is_empty(),
        "a liveness series now exists ({live:?}); update the cluster section of \
         landing/docs/metrics.html, which says no series detects a stopped primary"
    );
}

#[test]
fn metrics_page_does_not_claim_a_stopped_primary_is_visible() {
    let page = repo("landing/docs/metrics.html");
    let section = cluster_section(&page);
    assert!(
        !section.contains("these series show it"),
        "metrics.html claims the cluster series show a stopped primary; \
         nothing on /v1/metrics tracks liveness"
    );
    assert!(
        section.contains("do not detect a stopped primary"),
        "metrics.html must say the cluster series do not detect a stopped primary"
    );
    assert!(
        section.contains("GET /_cluster/health"),
        "metrics.html must point at /_cluster/health, which probes primaries"
    );
    assert!(
        !section.contains("Primary promotion is not implemented yet"),
        "opt-in primary promotion shipped (#3760); metrics.html must not deny it"
    );
    assert!(
        section.contains("primary_failover_timeout_ms"),
        "metrics.html must name the setting that turns promotion on"
    );
}
