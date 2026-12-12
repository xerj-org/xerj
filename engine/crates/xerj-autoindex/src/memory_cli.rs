//! `xerj memory store` — one agent memory, on a node that is already running.
//!
//! A flood-stage write block used to come back as a nested
//! `cluster_block_exception` (#2284). This command prints the plain sentence
//! from [`crate::flood::explain_memory_flood`]: the disk holding the data dir
//! is nearly full, the free space, the path, and what to do.

use serde_json::{json, Value};

use crate::esclient::Es;
use crate::flood::{disk_facts_from_allocation, explain_memory_flood, DiskFacts};

const USAGE: &str = "\
xerj memory — store, recall, list, or forget agent memories on a running XERJ node

USAGE:
    xerj memory store  <namespace> --text <text> [--id <id>] [--url <U>] [--json]
    xerj memory recall <namespace> [--url <U>] [-k <N>] [--mode hybrid|lexical] [--json] <query...>
    xerj memory list   <namespace> [--url <U>] [--size <N>] [--json]
    xerj memory forget <namespace> <id> [--url <U>]

OPTIONS:
    --url <U>       node endpoint (default $XERJ_URL or http://localhost:9200)
    --api-key <K>   API key (or $XERJ_API_KEY; a loopback node falls back to <data-dir>/admin.key)
    --text <text>   the memory to store (for `store`)
    --id <id>       optional explicit id (for `store` / `forget`)
    -k <N>          number of memories to recall (default 8)
    --size <N>      number of memories to list (default 20)
    --mode <M>      `hybrid` (default) or `lexical` (for `recall`)
    --json          print the raw response body on success

A disk flood-stage write block is explained in plain text: free space, the
data-dir path, and whether to free space or restart with --data-dir on
another drive. Other errors are the server's own reason.

EXAMPLE:
    xerj --insecure --data-dir ./xerj-data &
    xerj memory store  agent-ada --text \"the user prefers dark mode\"
    xerj memory recall agent-ada \"dark mode preference\"
    xerj memory list   agent-ada
    xerj memory forget agent-ada <id>
";

/// Entry point for the `memory` subcommand. Returns a process exit code.
pub fn run_memory_cli() -> i32 {
    run_memory_from(&xerj_common::argv::args_after_subcommand())
}

pub fn run_memory_from(args: &[String]) -> i32 {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return 0;
    }
    let Some(verb) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        return 0;
    };
    if !matches!(verb, "store" | "recall" | "list" | "forget") {
        eprintln!("xerj memory: unknown command '{verb}'\n\n{USAGE}");
        return 2;
    }

    let mut url = std::env::var("XERJ_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let mut api_key = std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty());
    let mut namespace: Option<String> = None;
    let mut text: Option<String> = None;
    let mut id: Option<String> = None;
    let mut mode = String::from("hybrid");
    let mut k: u64 = 8;
    let mut size: u64 = 20;
    let mut as_json = false;
    let mut positional: Vec<String> = Vec::new();

    let mut it = args.iter().skip(1).cloned();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--url" => url = it.next().unwrap_or_default(),
            "--api-key" => api_key = it.next(),
            "--text" => text = it.next(),
            "--id" => id = it.next(),
            "-k" => {
                if let Some(v) = it.next() {
                    k = v.parse().unwrap_or(8);
                }
            }
            "--size" => {
                if let Some(v) = it.next() {
                    size = v.parse().unwrap_or(20);
                }
            }
            "--mode" => {
                if let Some(v) = it.next() {
                    mode = v;
                }
            }
            "--json" => as_json = true,
            "--disable-feedback" => {}
            "--" => positional.extend(it.by_ref()),
            other if other.starts_with('-') => {
                eprintln!("xerj memory: unexpected argument '{other}'\n\n{USAGE}");
                return 2;
            }
            other if namespace.is_none() => namespace = Some(other.to_string()),
            other => positional.push(other.to_string()),
        }
    }

    let namespace = match namespace {
        Some(ns) if !ns.trim().is_empty() => ns,
        _ => {
            eprintln!("xerj memory: a namespace is required.\n\n{USAGE}");
            return 2;
        }
    };
    // Validate verb-specific arguments before touching disk or network.
    match verb {
        "store" => {
            if !positional.is_empty() {
                eprintln!(
                    "xerj memory: unexpected argument '{}'\n\n{USAGE}",
                    positional[0]
                );
                return 2;
            }
            if text.as_deref().is_none_or(str::is_empty) {
                eprintln!("xerj memory: --text is required.\n\n{USAGE}");
                return 2;
            }
        }
        "recall" => {
            if positional.join(" ").trim().is_empty() {
                eprintln!("xerj memory recall: a query is required.\n\n{USAGE}");
                return 2;
            }
        }
        "forget" => {
            let has_id = id.as_deref().is_some_and(|s| !s.is_empty())
                || positional.first().is_some_and(|s| !s.is_empty());
            if !has_id {
                eprintln!("xerj memory forget: an id is required.\n\n{USAGE}");
                return 2;
            }
        }
        "list" => {}
        _ => return 2,
    }
    if url.is_empty() {
        url = xerj_common::localnode::default_url();
    }
    if api_key.is_none() && xerj_common::localauth::url_is_loopback(&url) {
        if let Some(found) =
            xerj_common::localauth::discover_local_admin_key_for_url_with_origin(&url)
        {
            eprintln!(
                "xerj memory: no --api-key/XERJ_API_KEY given; using the admin key at {} ({})",
                found.path.display(),
                found.provenance()
            );
            if let Some(warning) = found.foreign_warning("--api-key or XERJ_API_KEY") {
                eprintln!("xerj memory: warning: {warning}");
            }
            api_key = Some(found.key);
        }
    }

    let es = match Es::new(&url, api_key) {
        Ok(es) => es,
        Err(error) => {
            eprintln!("xerj memory: {error}");
            return 1;
        }
    };
    match verb {
        "store" => {
            let text = text.expect("validated non-empty text");
            let mut payload = json!({ "text": text });
            if let Some(id) = id {
                payload["id"] = json!(id);
            }
            let path = format!("/_memory/{namespace}");
            let (status, body) = match es.request_json("POST", &path, Some(&payload)) {
                Ok(pair) => pair,
                Err(error) => {
                    eprintln!("xerj memory: {error}");
                    return 1;
                }
            };
            if (200..300).contains(&status) {
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string(&body).unwrap_or_else(|_| body.to_string())
                    );
                } else if let Some(id) = body.get("id").and_then(Value::as_str) {
                    let created = body
                        .get("created")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    println!("stored {id} created={created}");
                } else {
                    println!(
                        "{}",
                        serde_json::to_string(&body).unwrap_or_else(|_| body.to_string())
                    );
                }
                return 0;
            }
            report_write_failure(&es, status, &body)
        }
        "recall" => {
            let query = positional.join(" ").trim().to_string();
            let mut payload = json!({
                "query": query,
                "k": k,
                "recency_weight": 0.15,
            });
            if mode.eq_ignore_ascii_case("hybrid") {
                payload["hybrid"] = json!(true);
            }
            let path = format!("/_memory/{namespace}/_recall");
            let (status, body) = match es.request_json("POST", &path, Some(&payload)) {
                Ok(pair) => pair,
                Err(error) => {
                    eprintln!("xerj memory recall: {error}");
                    return 1;
                }
            };
            if !(200..300).contains(&status) {
                eprintln!("xerj memory recall: HTTP {status}: {body}");
                return 1;
            }
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(&body).unwrap_or_else(|_| body.to_string())
                );
                return 0;
            }
            let hits = body
                .get("hits")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if hits.is_empty() {
                println!(
                    "NOT FOUND: no matching memories for {:?} in {}",
                    query, namespace
                );
                return 1;
            }
            for (i, h) in hits.iter().enumerate() {
                let id = h.get("id").and_then(Value::as_str).unwrap_or("?");
                let src = h
                    .pointer("/metadata/path")
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                let text = h.get("text").and_then(Value::as_str).unwrap_or("").trim();
                println!("[{}] {src}\n{text}\n", i + 1);
            }
            0
        }
        "list" => {
            let path = format!("/_memory/{namespace}?size={size}");
            let (status, body) = match es.request_json("GET", &path, None) {
                Ok(pair) => pair,
                Err(error) => {
                    eprintln!("xerj memory list: {error}");
                    return 1;
                }
            };
            if !(200..300).contains(&status) {
                eprintln!("xerj memory list: HTTP {status}: {body}");
                return 1;
            }
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(&body).unwrap_or_else(|_| body.to_string())
                );
                return 0;
            }
            let items = body
                .get("entries")
                .or_else(|| body.get("memories"))
                .or_else(|| body.get("hits"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in items {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("?");
                let src = item
                    .pointer("/metadata/path")
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                let line = item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("");
                println!("{id}\t{src}\t{line}");
            }
            0
        }
        "forget" => {
            let target_id = id
                .or_else(|| positional.first().cloned())
                .unwrap_or_default();
            let path = format!("/_memory/{namespace}/{target_id}");
            let (status, body) = match es.request_json("DELETE", &path, None) {
                Ok(pair) => pair,
                Err(error) => {
                    eprintln!("xerj memory forget: {error}");
                    return 1;
                }
            };
            if (200..300).contains(&status) {
                println!("forgot {target_id}");
                return 0;
            }
            eprintln!("xerj memory forget: HTTP {status}: {body}");
            1
        }
        _ => 2,
    }
}

fn report_write_failure(es: &Es, status: u16, body: &Value) -> i32 {
    let facts = allocation_facts(es);
    match explain_memory_flood(body, facts.as_ref()) {
        Some(text) => eprintln!("xerj memory: {text}"),
        None => {
            let reason = body.pointer("/error/reason").and_then(Value::as_str);
            match reason {
                Some(reason) if !reason.is_empty() => eprintln!("xerj memory: {reason}"),
                _ => eprintln!("xerj memory: HTTP {status}: {body}"),
            }
        }
    }
    1
}

/// Allocation is how a client learns free space and `path.data` when the
/// error body is still the raw block (#2077's probe). A stats blip leaves
/// the facts empty; the sentence then says unknown.
fn allocation_facts(es: &Es) -> Option<DiskFacts> {
    let (status, body) = es
        .request_json("GET", "/_cat/allocation?format=json", None)
        .ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    Some(disk_facts_from_allocation(&body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn help_and_usage_do_not_talk_to_a_node() {
        assert_eq!(run_memory_from(&v(&[])), 0);
        assert_eq!(run_memory_from(&v(&["--help"])), 0);
        assert_eq!(run_memory_from(&v(&["store", "--help"])), 0);
        assert_eq!(run_memory_from(&v(&["recall", "ns"])), 2);
        assert_eq!(run_memory_from(&v(&["store"])), 2);
        assert_eq!(run_memory_from(&v(&["store", "ns"])), 2);
        assert_eq!(run_memory_from(&v(&["store", "ns", "--text"])), 2);
        assert_eq!(run_memory_from(&v(&["store", "--bogus", "x"])), 2);
    }
}
