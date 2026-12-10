//! Lightweight blocking export dispatch, before the production runtime.
use std::io::Write;
use std::path::PathBuf;
use xerj_autoindex::pack::{self, Format};

const HELP: &str = "xerj pack \"<question>\" [--prefix <index> | --corpus <slug>] [--max-tokens N] [--format md|xml] [-o file]\n\nExport indexed evidence, made with xerj. Estimated tokens = ceil(final UTF-8 bytes / 4).\nDefault budget 8000; range 32..1000000; the document envelope must fit.\n--url U and --api-key K follow search conventions. --corpus reads a restored cached Hub pack only; no downloads or hosted fallback.\nStdout contains only the artifact. -o publishes atomically without overwriting.\nExit 0: artifact; 1: empty/operational failure; 2: usage/insufficient budget.\n";

struct Options {
    question: String,
    prefix: String,
    corpus: Option<String>,
    budget: usize,
    format: Format,
    output: Option<PathBuf>,
    url: String,
    url_selected: bool,
    key: Option<String>,
    date: String,
}
fn parse(args: Vec<String>) -> Result<Options, String> {
    let initial_url = std::env::var("XERJ_URL").unwrap_or_default();
    let mut options = Options {
        question: String::new(),
        date: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        prefix: "ax".into(),
        corpus: None,
        budget: pack::DEFAULT_BUDGET,
        format: Format::Markdown,
        output: None,
        url_selected: !initial_url.is_empty(),
        url: initial_url,
        key: std::env::var("XERJ_API_KEY").ok().filter(|s| !s.is_empty()),
    };
    let mut prefix_set = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--disable-feedback" => {}
            "--prefix" | "--corpus" | "--max-tokens" | "--format" | "-o" | "--url"
            | "--api-key" => {
                let value = args
                    .next()
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                match arg.as_str() {
                    "--prefix" => {
                        options.prefix = value;
                        prefix_set = true;
                    }
                    "--corpus" => options.corpus = Some(value),
                    "--max-tokens" => {
                        options.budget = value.parse().map_err(|_| "invalid token budget")?
                    }
                    "--format" => {
                        options.format = match value.as_str() {
                            "md" => Format::Markdown,
                            "xml" => Format::Xml,
                            _ => return Err("format must be md or xml".into()),
                        }
                    }
                    "-o" => options.output = Some(value.into()),
                    "--url" => {
                        options.url = value;
                        options.url_selected = true;
                    }
                    "--api-key" => options.key = Some(value),
                    _ => unreachable!(),
                }
            }
            _ if !arg.starts_with('-') && options.question.is_empty() => options.question = arg,
            _ => return Err(format!("unexpected argument {arg}")),
        }
    }
    if options.question.trim().is_empty() || options.question.len() > 16_384 {
        return Err("question must contain 1..16384 UTF-8 bytes".into());
    }
    if !(32..=1_000_000).contains(&options.budget) {
        return Err("token budget must be 32..1000000".into());
    }
    if prefix_set && options.corpus.is_some() {
        return Err("--prefix and --corpus are mutually exclusive".into());
    }
    if options.prefix.len() > 128 {
        return Err("prefix exceeds export limit".into());
    }
    options.prefix = xerj_autoindex::search::resolve_prefix(&options.prefix)?.prefix;
    if let Some(slug) = &options.corpus {
        if slug.is_empty()
            || slug.len() > 128
            || !slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("invalid corpus slug".into());
        }
    }
    if options.url.is_empty() {
        options.url = xerj_common::localnode::default_url();
    }
    pack::validate_endpoint(&options.url)
        .map_err(|_| "invalid node URL: require HTTP(S), no credentials, query or fragment")?;
    let scope = options
        .corpus
        .as_ref()
        .map(|slug| format!("Hub {slug}"))
        .unwrap_or_else(|| format!("{}-*", options.prefix));
    pack::validate_request(
        &options.question,
        &scope,
        &options.date,
        options.format,
        options.budget,
    )
    .map_err(|e| e.to_string())?;
    Ok(options)
}

pub fn run() -> i32 {
    let args = xerj_common::argv::args_after_subcommand();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{HELP}");
        return 0;
    }
    let options = match parse(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("xerj pack: {e}\n{HELP}");
            return 2;
        }
    };
    match export(options) {
        Ok(()) => 0,
        Err((code, error)) => {
            eprintln!("xerj pack: {error}");
            code
        }
    }
}
fn export(mut options: Options) -> Result<(), (i32, String)> {
    let operational = |e: anyhow::Error| (1, e.to_string());
    let staged = options
        .output
        .as_deref()
        .map(pack::prepare)
        .transpose()
        .map_err(operational)?;
    if !options.url_selected {
        if let Some(slug) = &options.corpus {
            if let Some(recorded) = xerj_hub::ask::pack_node_url(slug).map_err(operational)? {
                pack::validate_endpoint(&recorded).map_err(operational)?;
                if !xerj_common::localauth::url_is_loopback(&recorded) {
                    return Err((1,"cached pack uses a remote node; select it explicitly with --url or XERJ_URL".into()));
                }
                options.url = recorded;
            }
        }
    }
    if options.key.is_none() && xerj_common::localauth::url_is_loopback(&options.url) {
        options.key = xerj_common::localauth::discover_local_admin_key_for_url_with_origin(
            &options.url,
        )
        .map(|found| {
            eprintln!(
                "xerj pack: using discovered local admin key ({})",
                found.provenance()
            );
            found.key
        });
    }
    let es = xerj_autoindex::esclient::Es::for_export(
        &options.url,
        options.key.clone(),
        pack::RESPONSE_BYTES,
    )
    .map_err(operational)?;
    let (evidence, scope) = if let Some(slug) = options.corpus {
        let (response, scope) = xerj_hub::ask::pack_evidence(
            &pack::ExportHttp(&es),
            &options.url,
            &slug,
            &options.question,
        )
        .map_err(operational)?;
        (
            pack::evidence_for_query(&response, &options.question).map_err(operational)?,
            scope,
        )
    } else {
        let stale = xerj_autoindex::search::spawn_pack_staleness(&es, &options.prefix);
        let evidence =
            pack::retrieve_local(&es, &options.prefix, &options.question).map_err(operational)?;
        let mut scope = format!("{}-*", options.prefix);
        if let Some(hint) = stale.finish() {
            scope.push_str(&format!("; {}", hint.cli_line()));
        }
        (evidence, scope)
    };
    if evidence.is_empty() {
        return Err((1, "empty results: no exportable evidence".into()));
    }
    let text = pack::render(
        &options.question,
        &scope,
        &options.date,
        &evidence,
        options.format,
        options.budget,
    )
    .map_err(|e| {
        (
            if e.is::<pack::InsufficientBudget>() {
                2
            } else {
                1
            },
            e.to_string(),
        )
    })?;
    if let (Some(staged), Some(path)) = (staged, options.output) {
        pack::publish(staged, &path, &text).map_err(operational)?;
    } else {
        std::io::stdout()
            .lock()
            .write_all(text.as_bytes())
            .map_err(|_| (1, "cannot write stdout".into()))?;
    }
    Ok(())
}
