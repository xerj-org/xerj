//! Local `xerj def` adapter. The CLI owns the query and result ordering;
//! this module validates MCP arguments and uses the configured node/auth.
use serde_json::{json, Value};
use xerj_autoindex::def::{definition_query, finalize_definition_response};

use crate::{
    engine_request, fetch_mapping, opt_u64, search_index, token_budget, tool_text, Ctx, Method,
};

pub(crate) fn spec() -> Value {
    json!({
        "name": "xerj_def",
        "description": concat!(
            "Find a symbol's definition in autoindexed data, like `xerj def`: lexical ranking ",
            "(not neural) with kind and public-declaration preferences. Default reply: one ",
            "entry per file with `loc` (path:line), `def` (kind name) and the declaration ",
            "lines; `verbose: true` returns the engine JSON. No match is an empty list. If the ",
            "autoindexed folder changed since the last run, hint `index_stale` says so and ",
            "changed files are re-read: a moved declaration carries `reanchored: true`, one ",
            "parsed from an unindexed file `unindexed: true`, and a name found only inside a ",
            "string `reference: true`."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbol": {"type":"string", "minLength":1,
                    "description":"Symbol name or capability phrase, as in `xerj def Cache`. Must not be blank."},
                "prefix": {"type":"string",
                    "description":"Autoindex prefix: project searches project-*. Not with index. Default ax."},
                "index": {"type":"string",
                    "description":"Index name or pattern instead of prefix."},
                "kind": {"type":"string",
                    "description":"Symbol kind, e.g. function, struct, class."},
                "lang": {"type":"string",
                    "description":"Language, e.g. rust, python."},
                "k": {"type":"integer", "minimum":1, "maximum":50, "default":5,
                    "description":"Maximum unique definitions (default 5)."},
                "verbose": crate::compact::verbose_schema(),
                "max_tokens": crate::max_tokens_arg_schema()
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
    let validated = (|| {
        let symbol = optional_text(args, "symbol")?
            .ok_or("`symbol` is required, for example {\"symbol\":\"Cache\"}")?;
        if args
            .get("index")
            .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            return Err("`index` must be a string".to_string());
        }
        let index = search_index(args)?;
        let kind = optional_text(args, "kind")?;
        let lang =
            optional_text(args, "lang")?.map(xerj_autoindex::extract::code::lang_filter_value);
        let k = opt_u64(args, "k")?.unwrap_or(5);
        if !(1..=50).contains(&k) {
            return Err("`k` must be an integer from 1 to 50".into());
        }
        let budget = token_budget::opt_max_tokens(args)?;
        let verbose = crate::compact::opt_verbose(args)?;
        Ok((symbol, index, kind, lang, k as usize, budget, verbose))
    })();
    let (symbol, index, kind, lang, k, budget, verbose) = match validated {
        Ok(args) => args,
        Err(error) => return tool_text(error, true),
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
    if !verbose {
        // rc.106: `loc` + `def` + the declaration lines, one entry per file.
        // Staleness rides on the compact reply's `hints` like xerj_search's.
        let mut response = response;
        if let Some(hint) = &hint {
            let merged =
                xerj_autoindex::staleness::merge_response_json(&response.to_string(), hint);
            if let Ok(v) = serde_json::from_str::<Value>(&merged) {
                response = v;
            }
        }
        let how = crate::compact::Retrieval {
            mode: "definition",
            embedder: None,
            skip_hints: &[],
            vectors: None,
        };
        let value = crate::compact::compact_search(&response, symbol, k, &how);
        return tool_text(
            match budget {
                Some(max_tokens) => crate::compact::budget_compact(value, max_tokens),
                None => value.to_string(),
            },
            false,
        );
    }
    let text = response.to_string();
    crate::apply_staleness(
        tool_text(
            match budget {
                Some(max_tokens) => token_budget::budget_json_response(&text, max_tokens),
                None => text,
            },
            false,
        ),
        hint,
    )
}
