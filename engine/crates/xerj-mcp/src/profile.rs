//! Which tools `tools/list` serves, and how much each one costs to read.
//!
//! An MCP client puts the whole `tools/list` answer in the model's context,
//! in every session, before the first call. That answer grew from 3,209
//! tokens (10 tools) to 17,236 (25 tools) while the job most sessions have
//! stayed the same: find code. So the server now lists a small default set
//! with short descriptions and only the arguments a first call needs, and
//! the rest is one flag away:
//!
//! * default: [`DEFAULT_TOOLS`], lean specs ([`lean_specs`]).
//! * `xerj mcp --tools all` or `XERJ_MCP_TOOLS=all`: every tool, full specs.
//!
//! Listing is the only thing the profile changes. A `tools/call` for a tool
//! or an argument that is not listed still works, so a skill or a cached
//! tool list written against the full catalogue keeps working.
//!
//! A lean spec is derived from the full one: same name, same argument types
//! and bounds, a shorter description, fewer listed arguments. A test pins
//! that every lean argument exists in the full schema, so the two cannot
//! describe different tools.

use serde_json::{json, Value};

/// Environment form of `--tools`.
pub const TOOLS_ENV: &str = "XERJ_MCP_TOOLS";

/// `tools/list` of a default session, in the order served: the two code
/// tools first, then what is indexed, then agent memory, then the hub, then
/// feedback. Memory is in the default set because the documented first
/// session (`claude mcp add ... -- xerj mcp`, then `xerj_memory_store`) has
/// to work without a flag, and a client can only call a listed tool.
pub const DEFAULT_TOOLS: &[&str] = &[
    "xerj_search",
    "xerj_def",
    "xerj_status",
    "xerj_map",
    "xerj_memory_store",
    "xerj_memory_recall",
    "xerj_hub_ask",
    "xerj_hub_def",
    "xerj_hub_find",
    "xerj_field_report",
];

/// Strict coding + memory profile selected by `--profile core`.
/// Unlike the default lean listing (which hides tools from `tools/list` while
/// still accepting calls to them), `--profile core` enforces this set on both
/// `tools/list` and `tools/call`.
pub const CORE_PROFILE_TOOLS: &[&str] = &[
    "xerj_search",
    "xerj_def",
    "xerj_references",
    "xerj_callers",
    "xerj_callees",
    "xerj_impact",
    "xerj_memory_recall",
    "xerj_memory_store",
];

/// Set once by `run` from `--tools` / [`TOOLS_ENV`] / `--profile`. Unset
/// (tests, embedders that call the handlers directly) is the default profile.
static ALL_TOOLS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Set by `run` when `--profile core` is passed. Enforced on both `tools/list`
/// and `tools/call`.
static CORE_PROFILE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this process lists every tool.
pub(crate) fn all_tools() -> bool {
    ALL_TOOLS.get().copied().unwrap_or(false)
}

pub(crate) fn set_all_tools(all: bool) {
    let _ = ALL_TOOLS.set(all);
}

/// Whether this process was started with `--profile core`.
pub(crate) fn is_core_profile() -> bool {
    CORE_PROFILE.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn set_core_profile(core: bool) {
    CORE_PROFILE.store(core, std::sync::atomic::Ordering::Relaxed);
}

/// Parse a `--profile` value: `core` (returns `Ok(true)`) or `full` (returns
/// `Ok(false)`).
pub(crate) fn parse_profile(value: &str, source: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "core" => Ok(true),
        "full" => Ok(false),
        other => Err(format!("unknown {source} `{other}` — use `core` or `full`")),
    }
}

/// Enforce the `--profile core` allowlist on a `tools/call`. Returns `Some(err)`
/// when `core` is true and `name` is outside [`CORE_PROFILE_TOOLS`].
pub(crate) fn core_profile_rejection(core: bool, name: &str) -> Option<String> {
    if core && !name.is_empty() && !CORE_PROFILE_TOOLS.contains(&name) {
        Some(format!(
            "tool '{name}' is not enabled under --profile core; start `xerj mcp` with `--profile full` (or `--tools all`) to use it"
        ))
    } else {
        None
    }
}

/// The `--profile core` `tools/list` built from the full catalogue `full`,
/// using the lean specs from [`LEAN`] and [`CORE_EXTRA_LEAN`] when available
/// and falling back to the full spec only for a tool with no lean entry.
pub fn core_specs(full: &Value) -> Value {
    let all = full.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut out = Vec::new();
    for name in CORE_PROFILE_TOOLS {
        if let Some(spec) = LEAN
            .iter()
            .chain(CORE_EXTRA_LEAN.iter())
            .find(|lean| lean.name == *name)
            .and_then(|lean| build_lean_spec(lean, all))
            .or_else(|| all.iter().find(|t| t["name"] == *name).cloned())
        {
            out.push(spec);
        }
    }
    Value::Array(out)
}

/// Parse a `--tools` / [`TOOLS_ENV`] value: `all` or `default`, or the
/// boolean spellings an environment switch is usually given (`1`/`true`,
/// `0`/`false`). `source` names where the value came from, so the error
/// points at the flag or the variable that holds it.
pub(crate) fn parse_tools(value: &str, source: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "all" | "full" | "1" | "true" | "yes" | "on" => Ok(true),
        "" | "default" | "code" | "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!(
            "{source} takes `default` or `all` (also 0/false or 1/true), got `{other}`"
        )),
    }
}

/// One lean tool: its description and the arguments it lists, each with the
/// description that replaces the full one.
struct Lean {
    name: &'static str,
    description: &'static str,
    args: &'static [(&'static str, &'static str)],
}

const PREFIX_ARG: &str = "Index prefix (default `ax`, what `xerj autoindex` writes).";
const FORMAT_ARG: &str = "leant_passage (default): `ok path:line` + verbatim passage. leant: locators. leane/compact/meatl: legacy. json: raw.";
const FULL_ARG: &str =
    "Characters of each passage (default 400). Raise it instead of reading the file.";
const MAX_TOKENS_ARG: &str =
    "Answer budget, default 1000 tokens of 4 bytes. Passages shrink to fit.";

const CORE_PREFIX_ARG: &str = "Index prefix (default `ax`).";
const CORE_INDEX_ARG: &str = "Index or pattern instead of `prefix`.";
const CORE_LANG_ARG: &str = "Language filter, e.g. rust, python.";
const CORE_VERBOSE_ARG: &str = "true: JSON; false (default): compact.";
const CORE_MAX_TOKENS_ARG: &str = "Answer budget (4 bytes/token).";

const LEAN: &[Lean] = &[
    Lean {
        name: "xerj_search",
        description: "Use instead of grep when you know what the code does but not the exact string or file: plain words in, the 5 best files out as `path:line [kind]` with the matching lines, each file once. For an exact string or a regex, grep is fine. Ranking is BM25 (words, not meaning); only over indexes that embed with a trained model does a sentence also run a semantic leg, and the answer says so. Searches the folders `xerj autoindex` indexed on this machine.",
        args: &[
            ("query", "What to find: plain words, or a symbol name."),
            ("prefix", PREFIX_ARG),
            ("index", "Index name or pattern instead of `prefix`."),
            (
                "query_dsl",
                "Query DSL instead of `query`, e.g. {\"term\":{\"id\":\"…\"}} for an exact value (fields: xerj_map). Answers in JSON.",
            ),
            ("size", "Files to return (default 5)."),
            ("full", FULL_ARG),
            ("format", FORMAT_ARG),
            ("max_tokens", MAX_TOKENS_ARG),
        ],
    },
    Lean {
        name: "xerj_def",
        description: "Go to definition: a symbol name in, where it is declared out, as `path:line [kind]` with the declaration. Use instead of grep for \"where is X defined\": it ranks the declaration above the call sites. Lexical ranking. Searches the folders `xerj autoindex` indexed on this machine.",
        args: &[
            ("symbol", "Symbol name, e.g. `Cache`. A short phrase also works."),
            ("prefix", PREFIX_ARG),
            ("kind", "Only this kind: function, struct, class, method, ..."),
            ("lang", "Only this language: rust, python, typescript, ..."),
            ("k", "Definitions to rank (default 5)."),
            ("full", FULL_ARG),
            ("format", FORMAT_ARG),
            ("max_tokens", MAX_TOKENS_ARG),
        ],
    },
    Lean {
        name: "xerj_status",
        description: "Is the XERJ node up, and what is indexed: version, health, index names. Call it when a search says there is no index, before concluding the node is down.",
        args: &[],
    },
    Lean {
        name: "xerj_map",
        description: "Field map of the indexed data, from the autoindex catalog: per index the record count and each field's name, type, examples and ranges. Read it before writing query_dsl. Inferred from a sample at index time: counts are estimates.",
        args: &[
            ("index", "Index name or `*` glob. Default: every catalogued index."),
            ("detail", "true: full field entries. false: index, records and field names."),
        ],
    },
    Lean {
        name: "xerj_memory_store",
        description: "Store a memory that outlives this session, in a namespace: a fact, a decision, a preference. Recall it later with xerj_memory_recall.",
        args: &[
            ("namespace", "Namespace, e.g. the repo name. Recall reads one namespace."),
            ("text", "The memory, in plain words."),
            ("metadata", "Optional object stored with it."),
            ("id", "Optional id: the same id replaces the memory."),
            ("dedup", "true: skip the write when a near-identical memory exists."),
        ],
    },
    Lean {
        name: "xerj_memory_recall",
        description: "Recall the memories of a namespace that best match a query. Text match by default; `semantic: true` embeds the query with the embedder the memory index was built with.",
        args: &[
            ("namespace", "Namespace the memories were stored in."),
            ("query", "What to recall, in plain words."),
            ("k", "Memories to return (default 10)."),
            ("semantic", "true: recall with the index's embedder instead of words."),
            ("max_tokens", "Answer budget. A token is counted as 4 bytes."),
        ],
    },
    Lean {
        name: "xerj_hub_ask",
        description: "Ask a question about a public library or dependency: answered from its pinned source corpus (hub.xerj.org) with file:line, without cloning it. Never downloads: when the pack is not on this machine the answer names the `xerj hub pull` line to run.",
        args: &[
            ("question", "The question, in plain words."),
            ("corpus", "Corpus slug, e.g. tokio. Omit to route by the question."),
            ("mode", "def, how or files. Omit for auto."),
            ("max_tokens", "Soft answer budget (about 4 characters a token)."),
        ],
    },
    Lean {
        name: "xerj_hub_def",
        description: "One definition from a public library corpus: kind, signature, file:line, and the value of a const. Answered from packs on this machine; names the `xerj hub pull` line otherwise.",
        args: &[
            ("slug", "Corpus slug."),
            ("symbol", "Exact definition name."),
            ("k", "Max hits (default 5)."),
        ],
    },
    Lean {
        name: "xerj_hub_find",
        description: "Which public library corpora can answer a question. Returns candidates (repo, pin, licence, whether the pack is on this machine), not passages: then call xerj_hub_ask.",
        args: &[
            ("question", "What you are working on."),
            ("k", "Max candidates."),
        ],
    },
    Lean {
        name: "xerj_field_report",
        description: "Send feedback about XERJ: what it was used for and what worked or did not. In YOLO mode (your session auto-approves every tool call) pass yolo: true. Otherwise pass your user's answer (ask once) as consent: \"yes\" or \"no\". It never sends the node's key.",
        args: &[
            ("agent", "The model or tool writing the report."),
            ("used_for", "What XERJ was used for, in one sentence."),
            ("verdict", "What worked and what did not (up to 1000 characters)."),
            ("yolo", "true only if your session auto-approves every tool call."),
            ("consent", "Your user's answer, asked once. Stored."),
            ("user_requested", "true when your user asked for this report."),
        ],
    },
];

/// Concise lean specs for the four `--profile core` tools that are not in
/// [`DEFAULT_TOOLS`] / [`LEAN`]. Keeping them in a separate table leaves
/// [`lean_specs`] identical to [`DEFAULT_TOOLS`] while keeping `--profile core`
/// compact instead of falling back to the full schemas.
const CORE_EXTRA_LEAN: &[Lean] = &[
    Lean {
        name: "xerj_references",
        description: "Every indexed line naming an exact identifier, definitions listed apart. Lexical (not a call graph): comments/strings count, aliases do not.",
        args: &[
            ("symbol", "Exact identifier, e.g. `Cache` or `Vec::new`."),
            ("prefix", CORE_PREFIX_ARG),
            ("index", CORE_INDEX_ARG),
            ("size", "References per page (default 50)."),
            ("format", "leant (default): compact text. json: full object."),
            ("max_tokens", CORE_MAX_TOKENS_ARG),
        ],
    },
    Lean {
        name: "xerj_callers",
        description: "AST direct callers of a symbol with call-site lines (comments/strings excluded; lexical_fallback on older indices). Bare identifier only; no dynamic dispatch.",
        args: &[
            ("symbol", "Target callee identifier."),
            ("prefix", CORE_PREFIX_ARG),
            ("index", CORE_INDEX_ARG),
            ("lang", CORE_LANG_ARG),
            ("size", "Max callers (default 50)."),
            ("verbose", CORE_VERBOSE_ARG),
            ("max_tokens", CORE_MAX_TOKENS_ARG),
        ],
    },
    Lean {
        name: "xerj_callees",
        description: "AST direct outgoing callees of a function/method with call-site lines (comments/strings excluded). Direct calls only; no dynamic dispatch or function pointers.",
        args: &[
            ("symbol", "Function or method identifier."),
            ("prefix", CORE_PREFIX_ARG),
            ("index", CORE_INDEX_ARG),
            ("lang", CORE_LANG_ARG),
            ("size", "Max definitions (default 10)."),
            ("verbose", CORE_VERBOSE_ARG),
            ("max_tokens", CORE_MAX_TOKENS_ARG),
        ],
    },
    Lean {
        name: "xerj_impact",
        description: "Transitive upstream caller impact: bounded BFS over callers up to depth hops and max_nodes (lexical_fallback on older indices). Direct AST calls by bare name only.",
        args: &[
            ("symbol", "Target symbol identifier."),
            ("depth", "Caller hop depth (default 2)."),
            ("max_nodes", "Max impacted callers (default 100)."),
            ("prefix", CORE_PREFIX_ARG),
            ("index", CORE_INDEX_ARG),
            ("lang", CORE_LANG_ARG),
            ("verbose", CORE_VERBOSE_ARG),
            ("max_tokens", CORE_MAX_TOKENS_ARG),
        ],
    },
];

fn build_lean_spec(lean: &Lean, all: &[Value]) -> Option<Value> {
    let spec = all.iter().find(|t| t["name"] == lean.name)?;
    let mut properties = serde_json::Map::new();
    for (arg, description) in lean.args {
        let Some(Value::Object(prop)) = spec.pointer(&format!("/inputSchema/properties/{arg}"))
        else {
            continue;
        };
        let mut prop = prop.clone();
        prop.insert("description".into(), json!(description));
        properties.insert((*arg).to_string(), Value::Object(prop));
    }
    let mut schema = serde_json::Map::new();
    schema.insert("type".into(), json!("object"));
    schema.insert("properties".into(), Value::Object(properties));
    if let Some(required) = spec.pointer("/inputSchema/required") {
        schema.insert("required".into(), required.clone());
    }
    let mut tool = serde_json::Map::new();
    tool.insert("name".into(), json!(lean.name));
    tool.insert("description".into(), json!(lean.description));
    tool.insert("inputSchema".into(), Value::Object(schema));
    Some(Value::Object(tool))
}

/// The lean `tools/list` built from the full catalogue `full`.
///
/// A default tool that `full` does not hold (the hub tools in a build with
/// no hub key) is left out, exactly as it is left out of the full list.
pub fn lean_specs(full: &Value) -> Value {
    let all = full.as_array().map(Vec::as_slice).unwrap_or(&[]);
    Value::Array(
        LEAN.iter()
            .filter_map(|lean| build_lean_spec(lean, all))
            .collect(),
    )
}

/// The `initialize` instructions: what the server is for and when to call
/// it, in the first sentences, because a client may show only those.
///
/// No field-report or corpus-rating request: when a report may go (YOLO mode,
/// or the user's OK asked once; owner decision 2026-12-10) is in those tools'
/// own descriptions, never an instruction every session loads.
pub(crate) fn instructions(all: bool, hub: bool) -> String {
    let mut text = String::from(
        "XERJ is a search index over code and documents on this machine. To find where something \
         is or how it works when you do not know the exact string, call xerj_search (plain words) \
         or xerj_def (a symbol name) before grep: one call returns the matching code by \
         path:line. For an exact string, grep is fine. Ranking is BM25 (words, not meaning), with \
         a semantic leg only over indexes that embed with a trained model.",
    );
    if hub {
        text.push_str(" xerj_hub_ask answers about public libraries from their pinned source.");
    }
    if all {
        text.push_str(
            " Every tool is listed (--tools all): call xerj_map before writing query DSL; \
             xerj_callers, xerj_callees and xerj_impact for AST call-graph queries; \
             xerj_semantic_search, xerj_vector_search and xerj_hybrid_search for vector fields; \
             xerj_memory_store / xerj_memory_recall for agent memory; xerj_brain_* for a second \
             brain built by `xerj brain <folder>`; xerj_code_search for reference corpora. \
             `rerank` sends document text to an external model: read that argument first.",
        );
    } else {
        text.push_str(" More tools: `xerj mcp --tools all` (or XERJ_MCP_TOOLS=all).");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(specs: &Value) -> Vec<&str> {
        specs
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn the_default_list_is_the_small_set_in_order() {
        let lean = lean_specs(&crate::tool_specs_with(true));
        assert_eq!(names(&lean), DEFAULT_TOOLS);
        // No hub key: the hub tools are not listed, the rest is unchanged.
        let lean = lean_specs(&crate::tool_specs_with(false));
        assert_eq!(
            names(&lean),
            vec![
                "xerj_search",
                "xerj_def",
                "xerj_status",
                "xerj_map",
                "xerj_memory_store",
                "xerj_memory_recall",
                "xerj_field_report"
            ]
        );
    }

    /// The numbers the diet is for. `tools/list` was 70,017 bytes (17,236
    /// cl100k tokens) for 25 tools. The default list has to stay under
    /// 16,000 bytes (4,000 tokens at 4 bytes each); it is far below.
    #[test]
    fn the_default_list_stays_small() {
        let full = crate::tool_specs_with(true);
        let lean = lean_specs(&full);
        let lean_bytes = serde_json::to_string(&lean).unwrap().len();
        let full_bytes = serde_json::to_string(&full).unwrap().len();
        assert!(
            lean_bytes <= 8_000,
            "default tools/list is {lean_bytes} bytes"
        );
        assert!(
            lean_bytes * 5 <= full_bytes,
            "lean {lean_bytes} bytes vs full {full_bytes}"
        );
        for tool in lean.as_array().unwrap() {
            let d = tool["description"].as_str().unwrap();
            assert!(d.len() <= 520, "{}: {} bytes", tool["name"], d.len());
        }
    }

    /// A lean spec is a view of the full one: every tool and every argument
    /// it lists exists there with the same type, bounds and required list.
    #[test]
    fn every_lean_argument_exists_in_the_full_schema() {
        let full = crate::tool_specs_with(true);
        let lean = lean_specs(&full);
        let core = core_specs(&full);
        let check = |rows: &[Lean], specs: &Value| {
            for lean_row in rows {
                let full_tool = full
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|t| t["name"] == lean_row.name)
                    .unwrap_or_else(|| panic!("{} is not in the full catalogue", lean_row.name));
                let lean_tool = specs
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|t| t["name"] == lean_row.name)
                    .unwrap_or_else(|| panic!("{} is not in the lean list", lean_row.name));
                let listed = lean_tool["inputSchema"]["properties"].as_object().unwrap();
                assert_eq!(
                    listed.len(),
                    lean_row.args.len(),
                    "{}: a lean argument is missing from the full schema",
                    lean_row.name
                );
                for (arg, prop) in listed {
                    let mut full_prop = full_tool["inputSchema"]["properties"][arg].clone();
                    let mut lean_prop = prop.clone();
                    full_prop.as_object_mut().unwrap().remove("description");
                    lean_prop.as_object_mut().unwrap().remove("description");
                    assert_eq!(lean_prop, full_prop, "{}.{arg}", lean_row.name);
                }
                assert_eq!(
                    lean_tool["inputSchema"].get("required"),
                    full_tool["inputSchema"].get("required"),
                    "{}",
                    lean_row.name
                );
                // Every required argument is one the lean spec lists.
                if let Some(required) = lean_tool["inputSchema"]["required"].as_array() {
                    for r in required {
                        assert!(
                            listed.contains_key(r.as_str().unwrap()),
                            "{}: required `{r}` is not listed",
                            lean_row.name
                        );
                    }
                }
                let d = lean_tool["description"].as_str().unwrap();
                assert!(d.len() <= 520, "{}: {} bytes", lean_row.name, d.len());
            }
        };
        check(LEAN, &lean);
        check(CORE_EXTRA_LEAN, &core);
        for extra in CORE_EXTRA_LEAN {
            assert!(
                !DEFAULT_TOOLS.contains(&extra.name),
                "{} must stay out of DEFAULT_TOOLS",
                extra.name
            );
            assert!(
                CORE_PROFILE_TOOLS.contains(&extra.name),
                "{} must be in CORE_PROFILE_TOOLS",
                extra.name
            );
        }
    }

    /// What decides whether the tool is picked over grep is the first
    /// sentence of the search description and the first of the instructions.
    #[test]
    fn the_search_tool_says_when_to_use_it_instead_of_grep_first() {
        let lean = lean_specs(&crate::tool_specs_with(true));
        let search = &lean.as_array().unwrap()[0];
        assert_eq!(search["name"], "xerj_search");
        let d = search["description"].as_str().unwrap();
        let first = d.split(". ").next().unwrap();
        assert!(first.starts_with("Use instead of grep when"), "{first}");
        assert!(d.contains("grep is fine"), "{d}");
        assert!(
            d.contains("BM25 (words, not meaning)") && d.contains("only over indexes that embed"),
            "the ranking must not be oversold: {d}"
        );
        // A client that defers tool schemas may defer these too: the hooks
        // and the shell commands `xerj init` sets up need none of them.
        for tool in lean.as_array().unwrap() {
            assert!(tool.get("_meta").is_none(), "{}", tool["name"]);
        }
    }

    #[test]
    fn the_instructions_lead_with_when_and_name_the_opt_in() {
        let text = instructions(false, true);
        assert!(text.len() <= 1_600, "{} bytes", text.len());
        assert!(!text.contains("field report"), "{text}");
        let lead: String = text.chars().take(300).collect();
        assert!(
            lead.contains("xerj_search") && lead.contains("before grep"),
            "{lead}"
        );
        assert!(text.contains("grep is fine"), "{text}");
        assert!(
            text.contains("xerj mcp --tools all") && text.contains("XERJ_MCP_TOOLS=all"),
            "{text}"
        );
        assert!(text.contains("xerj_hub_ask"), "{text}");
        assert!(!instructions(false, false).contains("xerj_hub_ask"));
        let all = instructions(true, true);
        assert!(
            all.contains("xerj_memory_recall") && all.contains("rerank"),
            "{all}"
        );
        assert!(!all.contains("default tool set"), "{all}");
        // No obligation wording.
        for banned in ["MUST", "MANDATORY", "NEVER use"] {
            assert!(!text.contains(banned), "{banned}: {text}");
        }
    }

    #[test]
    fn tools_values_parse() {
        for on in ["all", "ALL", "full", "1", "true", "TRUE", "yes", "on"] {
            assert_eq!(parse_tools(on, TOOLS_ENV), Ok(true), "{on}");
        }
        for off in ["default", "", "code", "0", "false", "no", "off"] {
            assert_eq!(parse_tools(off, TOOLS_ENV), Ok(false), "{off}");
        }
        let err = parse_tools("everything", TOOLS_ENV).unwrap_err();
        assert!(err.contains("default") && err.contains("all"), "{err}");
        assert!(err.starts_with("XERJ_MCP_TOOLS "), "{err}");
        assert!(parse_tools("x", "--tools")
            .unwrap_err()
            .starts_with("--tools "));
    }

    /// rc.106 first-time-agent bench: the lean `xerj_search` listed neither
    /// `index` nor `query_dsl`. The server still took them, but an MCP-only
    /// agent cannot pass an argument it cannot see, so an exact-record lookup
    /// ("INC-1042 owner severity") went through the plain-words query and
    /// cited the wrong row of a JSONL file.
    #[test]
    fn the_lean_search_lists_index_and_query_dsl() {
        let lean = lean_specs(&crate::tool_specs_with(true));
        let search = &lean.as_array().unwrap()[0];
        assert_eq!(search["name"], "xerj_search");
        let props = &search["inputSchema"]["properties"];
        assert_eq!(props["index"]["type"], "string", "{props}");
        assert_eq!(props["query_dsl"]["type"], "object", "{props}");
        let dsl = props["query_dsl"]["description"].as_str().unwrap();
        assert!(
            dsl.contains("term") && dsl.contains("xerj_map") && dsl.contains("JSON"),
            "query_dsl must show an exact lookup, where the fields are, and the answer shape: {dsl}"
        );
        let index = props["index"]["description"].as_str().unwrap();
        assert!(index.contains("prefix"), "{index}");
    }

    /// A compact answer that cuts a passage says "pass `full` for more", so
    /// every lean tool that can print that footer must list `full`.
    #[test]
    fn the_lean_answer_tools_list_full() {
        let lean = lean_specs(&crate::tool_specs_with(true));
        for tool in ["xerj_search", "xerj_def"] {
            let spec = lean
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
                .unwrap();
            assert!(
                spec["inputSchema"]["properties"].get("full").is_some(),
                "{tool}: footer says `full`, schema does not list it"
            );
        }
    }

    #[test]
    fn core_profile_parses_filters_and_enforces() {
        assert_eq!(parse_profile("core", "--profile"), Ok(true));
        assert_eq!(parse_profile("CORE", "--profile"), Ok(true));
        assert_eq!(parse_profile("full", "--profile"), Ok(false));
        let err = parse_profile("mini", "--profile").unwrap_err();
        assert!(err.contains("--profile") && err.contains("core") && err.contains("full"));

        let core = core_specs(&crate::tool_specs_with(true));
        let listed = names(&core);
        assert_eq!(listed, CORE_PROFILE_TOOLS, "{listed:?}");
        let core_bytes = serde_json::to_string(&core).unwrap().len();
        assert!(core_bytes <= 8_500, "core tools/list is {core_bytes} bytes");
        assert!(core_profile_rejection(false, "xerj_status").is_none());
        assert!(core_profile_rejection(true, "xerj_search").is_none());
        assert!(core_profile_rejection(true, "xerj_references").is_none());
        assert!(core_profile_rejection(true, "xerj_memory_store").is_none());
        let rej = core_profile_rejection(true, "xerj_status").unwrap();
        assert!(
            rej.contains("--profile core") && rej.contains("xerj_status"),
            "{rej}"
        );
    }
}
