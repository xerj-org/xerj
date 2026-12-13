//! Local `xerj def` adapter. The CLI owns the query and result ordering;
//! this module validates MCP arguments and uses the configured node/auth.
use serde_json::{json, Value};
use xerj_autoindex::def::{definition_query, finalize_definition_response};

use crate::{
    answer, engine_request, fetch_mapping, opt_u64, search_index, token_budget, tool_text, Ctx,
    Method,
};

pub(crate) fn spec() -> Value {
    json!({
        "name": "xerj_def",
        "description": concat!(
            "Go to definition: a symbol name in, where it is declared out, as `path:line [kind]` ",
            "with the declaration, each file once (other lines of that file follow as `also`). ",
            "Use instead of grep for \"where is X defined\": it ranks the declaration above the ",
            "call sites. Searches local autoindexed data, like `xerj def`. ",
            "Lexical ranking, not neural: shares the CLI's mapping-aware query, preferred-kind ",
            "and public-declaration ranking, location deduplication and bounded candidate window. ",
            "The answer is compact text; a stale index adds one `stale index` line with the ",
            "reindex command. `format: \"json\"` returns ES JSON instead, and the rest of this ",
            "description is about that JSON: declarations in hits.hits[]._source.code and locations in ",
            "ax_path/path plus line/start_line (page/cell for documents); older file-level hits ",
            "may carry fields._passage instead. hits.total counts engine matches before deduplication. ",
            "No match is a successful empty hits list. Unlike xerj_hub_def, this queries the ",
            "configured node, not a Hub pack. Optional max_tokens caps the response; see its ",
            "tokenizer and locator-only rule. ",
            "If this prefix was autoindexed from a folder on this machine and a file there is ",
            "newer than the last run, or an indexed file has been removed, the response adds ",
            "`_xerj.hints` code `index_stale` with the last index time and a reindex command, ",
            "the same check as xerj_search. On such a stale prefix, hits whose file changed are ",
            "re-read: a moved declaration gets its current line with `reanchored: true` and ",
            "`indexed_line`, a removed one is dropped, and when no hit is an exact-name ",
            "definition the changed code files are parsed read-only and matches come back with ",
            "`unindexed: true`. A hit that names the symbol only inside a string or list is ",
            "ranked last with `reference: true`."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbol": {"type":"string", "minLength":1,
                    "description":"Symbol name or capability phrase, as in `xerj def Cache`. Must not be blank."},
                "prefix": {"type":"string",
                    "description":"Autoindex prefix: project searches project-*. Trimmed, must not be empty. Cannot be combined with index. Defaults to ax when neither scope is given."},
                "index": {"type":"string",
                    "description":"Explicit index name or pattern instead of prefix, as in xerj_search. Must not be blank."},
                "kind": {"type":"string",
                    "description":"Symbol kind, e.g. function, struct or class. Like the CLI, ignored when no index maps kind or any maps it as numeric."},
                "lang": {"type":"string",
                    "description":"Language, e.g. rust or python. Like the CLI, ignored when no index maps language or any maps it as numeric."},
                "k": {"type":"integer", "minimum":1, "maximum":50, "default":5,
                    "description":"Maximum unique definitions to return (1..=50, default 5)."},
                "full": crate::full_arg_schema(),
                "format": crate::format_arg_schema(" (`xerj def --json`)"),
                "max_tokens": crate::answer_max_tokens_arg_schema()
            },
            "required":["symbol"]
        }
    })
}

fn optional_text<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s)),
        _ => Err(format!("`{key}` must be a non-empty string")),
    }
}

pub(crate) async fn run(ctx: &Ctx, args: &Value) -> Value {
    // Validate all locally knowable inputs before the first mapping request.
    let validated = (|| -> Result<_, String> {
        let symbol = optional_text(args, "symbol")?
            .ok_or("`symbol` is required, for example {\"symbol\":\"Cache\"}")?;
        let index = search_index(args)?;
        let kind = optional_text(args, "kind")?;
        let lang =
            optional_text(args, "lang")?.map(xerj_autoindex::extract::code::lang_filter_value);
        let k = opt_u64(args, "k")?.unwrap_or(5);
        if !(1..=50).contains(&k) {
            return Err("`k` must be an integer from 1 to 50".into());
        }
        let format = answer::opt_format(args, answer::Format::LeanePassage)?;
        let full = answer::opt_full(args)?;
        let budget = if format.is_text() {
            token_budget::opt_max_tokens_or(args, token_budget::DEFAULT_MAX_TOKENS)?
        } else {
            token_budget::opt_max_tokens_or(args, token_budget::DEFAULT_JSON_MAX_TOKENS)?
        };
        Ok((symbol, index, kind, lang, k as usize, budget, format, full))
    })();
    let (symbol, index, kind, lang, files, budget, format, full) = match validated {
        Ok(args) => args,
        Err(error) => return tool_text(error, true),
    };
    // A text answer shows each file once, so it ranks a wider window than
    // the files it prints. JSON keeps `k` definitions.
    let k = if format.is_text() {
        answer::candidate_window(files)
    } else {
        files
    };
    let mapping = fetch_mapping(ctx, &index).await;
    let body = definition_query(symbol, kind, lang.as_deref(), k, mapping.as_ref());
    let result = engine_request(
        ctx,
        Method::Post,
        &format!("/{index}/_search"),
        Some(body),
        None,
        None,
        None,
        true,
    )
    .await;
    if result["isError"] == true {
        return result;
    }
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    let mut response: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return tool_text("XERJ returned invalid JSON for definition lookup", true),
    };
    if !response.pointer("/hits/hits").is_some_and(Value::is_array) {
        return tool_text(
            "XERJ returned a definition response without hits.hits",
            true,
        );
    }
    finalize_definition_response(&mut response, symbol, k);
    let hint = crate::search_staleness(ctx, "xerj_def", args).await;
    if let Some(hint) = hint.clone() {
        let (symbol, kind, lang) = (symbol.to_string(), kind.map(str::to_string), lang.clone());
        // File reads and a bounded walk: off the async runtime.
        let corrected = tokio::task::spawn_blocking(move || {
            let fixed = xerj_autoindex::freshness::correct_definition_response(
                &mut response,
                &hint,
                &symbol,
                kind.as_deref(),
                lang.as_deref(),
                k,
            );
            if !fixed.is_empty() {
                xerj_autoindex::freshness::attach(&mut response, &fixed);
            }
            response
        })
        .await;
        match corrected {
            Ok(value) => response = value,
            Err(_) => return tool_text("definition freshness check failed", true),
        }
    }
    if format.is_text() {
        if let Some(hint) = &hint {
            xerj_autoindex::staleness::attach(&mut response, hint);
        }
        let roots = crate::answer_folder_roots(ctx, args, &response).await;
        let rendered = answer::render(
            &response,
            &answer::AnswerRequest {
                surface: answer::Surface::Def,
                format,
                files,
                full,
                max_tokens: budget,
                pattern: &index,
                query: symbol,
                roots: &roots,
                literal: None,
                ranked: None,
            },
        );
        let mut out = tool_text(rendered.clone(), false);
        if args.get("evidence").is_some() {
            let root = hint.as_ref().map(|h| std::path::PathBuf::from(&h.root));
            if let Some(receipt) = crate::hub::build_local_evidence_receipt(
                "xerj_def",
                &index,
                symbol,
                &rendered,
                &response,
                args,
                root.as_deref(),
            ) {
                out["structuredContent"] = json!({ "evidence_receipt": receipt });
            }
        }
        return out;
    }
    let text = response.to_string();
    let budgeted = token_budget::budget_json_response(&text, budget);
    let mut out = crate::apply_staleness(tool_text(budgeted.clone(), false), hint.clone());
    let root = hint.as_ref().map(|h| std::path::PathBuf::from(&h.root));
    if let Some(receipt) = crate::hub::build_local_evidence_receipt(
        "xerj_def",
        &index,
        symbol,
        &budgeted,
        &response,
        args,
        root.as_deref(),
    ) {
        out["structuredContent"] = json!({ "evidence_receipt": receipt });
    }
    out
}
