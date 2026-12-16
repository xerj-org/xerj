//! CLI entry point for `xerj refs` and `xerj references` (#3999).
//!
//! Queries `xerj_references` against a running XERJ node, formatting hits as
//! `def  path:line [kind name]  text` and `use  path:line [kind name]  text` (or
//! raw JSON with `--json`). Preserves disk-grep fallback (`tiny::run_refs_cli`)
//! when `xerj refs` is given disk-grep flags (`--budget`, `--all`, extra
//! `[PATH ...]` arguments) or no node is reachable without explicit node flags.

use serde_json::{json, Value};

use crate::{node_http_builder, references, resolve_auth, Ctx, REQUEST_TIMEOUT};

const HELP: &str = "\
xerj refs (alias: xerj references) — every indexed line naming an identifier, definitions first

USAGE:
    xerj refs [OPTIONS] <symbol>
    xerj references [OPTIONS] <symbol>
    xerj refs [--budget CHARS] [--all] <IDENTIFIER> [PATH ...]   (disk fallback)

OPTIONS:
    --url <U>         node endpoint (default $XERJ_URL or http://localhost:9200)
    --prefix <P>      autoindex prefix to search (default \"ax\"); cannot combine with --index
    --index <I>       explicit index name or pattern instead of --prefix
    --api-key <K>     Authorization API key (or $XERJ_API_KEY; --insecure nodes need none)
    --auth <VALUE>    raw Authorization header (or $XERJ_AUTH)
    --from <N>        first reference of the page, 0-based (default 0)
    --size <N>, -k    references per page, 1..=500 (default 50)
    --max-tokens <N>  token budget for --json output
    --code-only       drop hits in comments, doc comments, and Markdown/docs
    --json            print the raw xerj_references JSON result

Lexical, not a call graph: comments and strings count unless --code-only is passed.
When `xerj refs` is called without node flags and no node answers (or with
`--budget`/`--all`/paths), it falls back to the local disk scan.
";

struct RefsCliOptions {
    args: Value,
    url: Option<String>,
    auth: Option<String>,
    has_node_flag: bool,
    as_json: bool,
    code_only: bool,
}

fn normalize_api_key(key: &str) -> String {
    let trimmed = key.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("apikey ") || lower.starts_with("bearer ") {
        trimmed.to_string()
    } else {
        format!("ApiKey {trimmed}")
    }
}

fn takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "--url"
            | "--prefix"
            | "--index"
            | "--api-key"
            | "--auth"
            | "--from"
            | "--size"
            | "-k"
            | "--max-tokens"
            | "--budget"
    )
}

fn is_node_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--url"
            | "--prefix"
            | "--index"
            | "--api-key"
            | "--auth"
            | "--from"
            | "--size"
            | "-k"
            | "--max-tokens"
            | "--json"
            | "--code-only"
    )
}

/// Pure pre-runtime check: whether `xerj refs <args>` should go straight to the
/// offline disk scanner (`xerj_autoindex::tiny::run_refs_cli`) without starting
/// a Tokio runtime.
pub fn refs_should_use_disk(args: &[String]) -> bool {
    let mut has_node_flag = false;
    let mut has_disk_flag = false;
    let mut positional = 0usize;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            positional += it.len();
            break;
        }
        if arg == "-h" || arg == "--help" {
            return false;
        }
        if is_node_flag(arg) {
            has_node_flag = true;
        }
        if matches!(arg.as_str(), "--budget" | "--all") {
            has_disk_flag = true;
        }
        if takes_value(arg) {
            let _ = it.next();
        } else if !arg.starts_with('-') {
            positional += 1;
        }
    }
    !has_node_flag && (has_disk_flag || positional > 1)
}

fn parse_cli_options(args: &[String]) -> Result<RefsCliOptions, String> {
    let mut symbol: Option<String> = None;
    let mut prefix: Option<String> = None;
    let mut index: Option<String> = None;
    let mut from: Option<u64> = None;
    let mut size: Option<u64> = None;
    let mut max_tokens: Option<u64> = None;
    let mut url: Option<String> = None;
    let mut auth: Option<String> = None;
    let mut has_node_flag = false;
    let mut as_json = false;
    let mut code_only = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--url" => {
                has_node_flag = true;
                url = Some(
                    it.next()
                        .ok_or_else(|| "--url requires a value".to_string())?
                        .clone(),
                );
            }
            "--prefix" => {
                has_node_flag = true;
                prefix = Some(
                    it.next()
                        .ok_or_else(|| "--prefix requires a value".to_string())?
                        .clone(),
                );
            }
            "--index" => {
                has_node_flag = true;
                index = Some(
                    it.next()
                        .ok_or_else(|| "--index requires a value".to_string())?
                        .clone(),
                );
            }
            "--api-key" => {
                has_node_flag = true;
                let key = it
                    .next()
                    .ok_or_else(|| "--api-key requires a value".to_string())?;
                if !key.trim().is_empty() {
                    auth = Some(normalize_api_key(key));
                }
            }
            "--auth" => {
                has_node_flag = true;
                let val = it
                    .next()
                    .ok_or_else(|| "--auth requires a value".to_string())?;
                if !val.trim().is_empty() {
                    auth = Some(val.clone());
                }
            }
            "--from" => {
                has_node_flag = true;
                let raw = it
                    .next()
                    .ok_or_else(|| "--from requires a non-negative integer".to_string())?;
                from =
                    Some(raw.parse::<u64>().map_err(|_| {
                        format!("--from requires a non-negative integer, got `{raw}`")
                    })?);
            }
            "--size" | "-k" => {
                has_node_flag = true;
                let raw = it
                    .next()
                    .ok_or_else(|| format!("{arg} requires an integer from 1 to 500"))?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|_| format!("{arg} requires an integer from 1 to 500, got `{raw}`"))?;
                if !(1..=500).contains(&parsed) {
                    return Err(format!(
                        "{arg} must be an integer from 1 to 500, got {parsed}"
                    ));
                }
                size = Some(parsed);
            }
            "--max-tokens" => {
                has_node_flag = true;
                let raw = it
                    .next()
                    .ok_or_else(|| "--max-tokens requires a positive integer".to_string())?;
                max_tokens = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--max-tokens requires a positive integer, got `{raw}`")
                })?);
            }
            "--json" => {
                has_node_flag = true;
                as_json = true;
            }
            "--code-only" => {
                has_node_flag = true;
                code_only = true;
            }
            xerj_common::feedback::DISABLE_FLAG => {}
            "--" => {
                for rest in it.by_ref() {
                    if symbol.is_none() {
                        symbol = Some(rest.clone());
                    } else {
                        return Err(format!(
                            "unexpected extra positional argument `{rest}` (symbol already set)"
                        ));
                    }
                }
                break;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown argument `{other}`; see --help for usage"));
            }
            positional => {
                if symbol.is_some() {
                    return Err(format!(
                        "unexpected extra positional argument `{positional}` (symbol already set)"
                    ));
                }
                symbol = Some(positional.to_string());
            }
        }
    }

    if prefix.is_some() && index.is_some() {
        return Err("pass either --index or --prefix, not both".to_string());
    }
    let symbol = symbol.ok_or_else(|| "missing required <symbol>; see --help".to_string())?;
    let mut map = serde_json::Map::new();
    map.insert("symbol".into(), json!(symbol));
    if let Some(p) = prefix {
        map.insert("prefix".into(), json!(p));
    }
    if let Some(i) = index {
        map.insert("index".into(), json!(i));
    }
    if let Some(f) = from {
        map.insert("from".into(), json!(f));
    }
    if let Some(s) = size {
        map.insert("size".into(), json!(s));
    }
    if let Some(t) = max_tokens {
        map.insert("max_tokens".into(), json!(t));
    }

    Ok(RefsCliOptions {
        args: Value::Object(map),
        url,
        auth,
        has_node_flag,
        as_json,
        code_only,
    })
}

fn has_help_flag(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "-h" || arg == "--help" {
            return true;
        }
    }
    false
}

fn node_reachable(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = u
        .host_str()
        .unwrap_or("127.0.0.1")
        .trim_matches(|c| c == '[' || c == ']')
        .to_string();
    let port = u.port_or_known_default().unwrap_or(9200);
    let Ok(addrs) = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port)) else {
        return false;
    };
    addrs.into_iter().any(|a| {
        std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_millis(120)).is_ok()
    })
}

/// CLI entry point for `xerj refs` and `xerj references` (#3999).
pub async fn run_refs_cli(alias: &str, args: &[String]) -> i32 {
    if has_help_flag(args) {
        print!("{HELP}");
        return 0;
    }
    let opts = match parse_cli_options(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let label = if alias == "references" {
        "xerj references"
    } else {
        "xerj refs"
    };
    let base_url = opts
        .url
        .or_else(|| std::env::var("XERJ_URL").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(xerj_common::localnode::default_url)
        .trim_end_matches('/')
        .to_string();
    xerj_common::localnode::ensure_for_cli(label, &base_url);

    if alias == "refs" && !opts.has_node_flag && !node_reachable(&base_url) {
        return xerj_autoindex::tiny::run_refs_cli();
    }

    let env_auth = std::env::var("XERJ_AUTH")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("XERJ_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|k| normalize_api_key(&k))
        });
    let (auth, found) = resolve_auth(opts.auth, env_auth, &base_url);
    if let Some(found) = found {
        eprintln!(
            "{label}: using local admin key at {} ({})",
            found.path.display(),
            found.provenance()
        );
        if let Some(warning) = found.foreign_warning("--api-key or XERJ_API_KEY") {
            eprintln!("{label}: warning: {warning}");
        }
    }

    let client = match node_http_builder(&base_url)
        .timeout(REQUEST_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let ctx = Ctx {
        client,
        base_url,
        auth,
    };
    let result = references::run_with_options(&ctx, &opts.args, opts.code_only).await;
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if result["isError"] == true {
        eprintln!("error: {text}");
        return 1;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        println!("{text}");
        return 0;
    };
    if opts.as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&parsed).unwrap_or_else(|_| text.to_string())
        );
    } else {
        print!("{}", references::format_cli_output(&parsed, opts.code_only));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn disk_routing_only_triggers_for_disk_flags_or_paths_without_node_flags() {
        assert!(!refs_should_use_disk(&v(&["max_batch"])));
        assert!(!refs_should_use_disk(&v(&[
            "--url",
            "http://127.0.0.1:9300",
            "max_batch"
        ])));
        assert!(!refs_should_use_disk(&v(&["--prefix", "ax", "max_batch"])));
        assert!(!refs_should_use_disk(&v(&["--code-only", "max_batch"])));
        assert!(refs_should_use_disk(&v(&["--budget", "800", "max_batch"])));
        assert!(refs_should_use_disk(&v(&["--all", "max_batch"])));
        assert!(refs_should_use_disk(&v(&["max_batch", "src/"])));
    }

    #[test]
    fn parse_cli_options_matches_def_flags_and_rejects_conflicts() {
        let parsed = parse_cli_options(&v(&[
            "--url",
            "http://localhost:9300",
            "--prefix",
            "ax",
            "--api-key",
            "my-key",
            "--from",
            "10",
            "--size",
            "25",
            "--code-only",
            "--json",
            "max_batch",
        ]))
        .unwrap();
        assert_eq!(parsed.args["symbol"], "max_batch");
        assert_eq!(parsed.args["prefix"], "ax");
        assert_eq!(parsed.args["from"], 10);
        assert_eq!(parsed.args["size"], 25);
        assert_eq!(parsed.url.as_deref(), Some("http://localhost:9300"));
        assert_eq!(parsed.auth.as_deref(), Some("ApiKey my-key"));
        assert!(parsed.has_node_flag);
        assert!(parsed.as_json);
        assert!(parsed.code_only);

        assert!(parse_cli_options(&v(&[])).is_err());
        assert!(parse_cli_options(&v(&["--prefix", "ax", "--index", "ax-0", "foo"])).is_err());
        assert!(parse_cli_options(&v(&["--size", "0", "foo"])).is_err());
        assert!(parse_cli_options(&v(&["--size", "501", "foo"])).is_err());
        assert!(parse_cli_options(&v(&["--unknown", "foo"])).is_err());
    }
}
