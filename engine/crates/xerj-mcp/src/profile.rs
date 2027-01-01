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
//! * `xerj mcp --tools def,search,refs` or `XERJ_MCP_TOOLS=def,search,refs`:
//!   only the named tools (full names or short aliases), lean specs.
//! * `xerj mcp --tools all` or `XERJ_MCP_TOOLS=all`: every tool, full specs.
//! * `xerj mcp --profile core`: [`CORE_PROFILE_TOOLS`], lean specs, enforced
//!   on `tools/call`.
//! * `xerj mcp --profile minimal`: [`MINIMAL_PROFILE_TOOLS`], one-sentence
//!   descriptions and required-only schemas (< 1 KB), enforced on `tools/call`.
//!
//! For `--tools`, listing is the only thing that changes: a `tools/call` for a
//! tool or an argument that is not listed still works, so a skill or a cached
//! tool list written against the full catalogue keeps working. `--profile core`
//! and `--profile minimal` additionally enforce their allowlists on `tools/call`.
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

/// Strict three-tool code-lookup profile selected by `--profile minimal` (#4001).
/// Serves one-sentence descriptions and required-only parameter schemas for
/// small local or deferred-tool models, and enforces this allowlist on both
/// `tools/list` and `tools/call`.
pub const MINIMAL_PROFILE_TOOLS: &[&str] = &["xerj_search", "xerj_def", "xerj_references"];

/// Named `--profile` tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    Minimal,
    Core,
    Full,
}

/// Effective tool-listing (and optional `tools/call` enforcement) mode for
/// this process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ToolSelection {
    /// Default lean 10-tool listing; unlisted tools still accept `tools/call`.
    #[default]
    Default,
    /// `--tools all` or `--profile full`: full catalogue with full schemas.
    All,
    /// `--profile core`: 8 lean coding, call-graph and memory tools, enforced on `tools/call`.
    CoreProfile,
    /// `--profile minimal`: 3 code-lookup tools with one-sentence descriptions
    /// and required-only schemas, enforced on `tools/call`.
    MinimalProfile,
    /// `--tools <TOOL,...>` or `XERJ_MCP_TOOLS=<TOOL,...>`: caller-ordered
    /// subset of lean/full specs; unlisted tools still accept `tools/call`.
    Selected(Vec<String>),
}

/// Set by `run` from `--tools` / [`TOOLS_ENV`] / `--profile`. Unset (tests,
/// embedders that call the handlers directly) stays [`ToolSelection::Default`].
static SELECTION: std::sync::RwLock<ToolSelection> = std::sync::RwLock::new(ToolSelection::Default);

pub(crate) fn selection() -> ToolSelection {
    SELECTION
        .read()
        .map(|g| g.clone())
        .unwrap_or(ToolSelection::Default)
}

pub(crate) fn set_selection(sel: ToolSelection) {
    if let Ok(mut g) = SELECTION.write() {
        *g = sel;
    }
}

/// Whether this process lists the full tool catalogue (`--tools all` or `--profile full`).
pub(crate) fn all_tools() -> bool {
    matches!(selection(), ToolSelection::All)
}

/// Parse a `--profile` value: `minimal`, `core` or `full`.
pub(crate) fn parse_profile(value: &str, source: &str) -> Result<Profile, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "minimal" => Ok(Profile::Minimal),
        "core" => Ok(Profile::Core),
        "full" => Ok(Profile::Full),
        other => Err(format!(
            "unknown {source} `{other}` — use `minimal`, `core` or `full`"
        )),
    }
}

/// Enforce the active `--profile` allowlist on a `tools/call`. Returns
/// `Some(err)` when `--profile core` or `--profile minimal` is active and
/// `name` is outside its allowlist.
pub(crate) fn profile_rejection(selection: &ToolSelection, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    match selection {
        ToolSelection::CoreProfile if !CORE_PROFILE_TOOLS.contains(&name) => Some(format!(
            "tool '{name}' is not enabled under --profile core; start `xerj mcp` with `--profile full` (or `--tools all`) to use it"
        )),
        ToolSelection::MinimalProfile if !MINIMAL_PROFILE_TOOLS.contains(&name) => {
            let profile = if CORE_PROFILE_TOOLS.contains(&name) { "core" } else { "full" };
            Some(format!(
                "tool '{name}' is not enabled under --profile minimal; start `xerj mcp` with `--profile {profile}` (or `--tools all`) to use it"
            ))
        }
        _ => None,
    }
}

/// The `--profile core` `tools/list` built from the full catalogue `full`,
/// using the lean projections from [`LEAN`] and [`CORE_EXTRA_LEAN`].
pub fn core_specs(full: &Value) -> Value {
    selected_specs(full, CORE_PROFILE_TOOLS)
}

/// The `--profile minimal` `tools/list` built from the full catalogue `full`:
/// three code-lookup tools with one-sentence descriptions, `_meta`
/// `anthropic/alwaysLoad: true`, and only the single required lookup parameter
/// in `inputSchema` (#4001).
pub fn minimal_specs(full: &Value) -> Value {
    let all = full.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut out = Vec::new();
    for m in MINIMAL {
        let Some(spec) = all.iter().find(|t| t["name"] == m.name) else {
            continue;
        };
        let mut properties = serde_json::Map::new();
        if let Some(Value::Object(prop)) =
            spec.pointer(&format!("/inputSchema/properties/{}", m.required_arg))
        {
            let mut prop = prop.clone();
            prop.insert("description".into(), json!(m.arg_description));
            properties.insert(m.required_arg.to_string(), Value::Object(prop));
        }
        let mut schema = serde_json::Map::new();
        schema.insert("type".into(), json!("object"));
        schema.insert("properties".into(), Value::Object(properties));
        schema.insert("required".into(), json!([m.required_arg]));

        let mut tool = serde_json::Map::new();
        tool.insert("name".into(), json!(m.name));
        tool.insert("description".into(), json!(m.description));
        tool.insert("inputSchema".into(), Value::Object(schema));
        tool.insert("_meta".into(), json!({ "anthropic/alwaysLoad": true }));
        out.push(Value::Object(tool));
    }
    Value::Array(out)
}

/// Build a caller-ordered subset `tools/list` from `full`, preferring lean
/// specs from [`LEAN`] or [`CORE_EXTRA_LEAN`] and falling back to the full spec
/// for tools outside both tables.
pub fn selected_specs<S: AsRef<str>>(full: &Value, names: &[S]) -> Value {
    let all = full.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut out = Vec::new();
    for raw in names {
        let name = raw.as_ref();
        let Some(spec) = all.iter().find(|t| t["name"] == name) else {
            continue;
        };
        if let Some(lean) = LEAN
            .iter()
            .chain(CORE_EXTRA_LEAN.iter())
            .find(|l| l.name == name)
        {
            out.push(build_lean_tool(spec, lean));
        } else {
            out.push(spec.clone());
        }
    }
    Value::Array(out)
}

/// Apply the selection to built-ins and registered recipes together.
pub(crate) fn specs_for(
    selection: &ToolSelection,
    full: Value,
    recipes: &crate::RecipeRegistry,
) -> Value {
    match selection {
        ToolSelection::Default => crate::append_recipes(lean_specs(&full), recipes),
        ToolSelection::All => crate::append_recipes(full, recipes),
        ToolSelection::CoreProfile => core_specs(&full),
        ToolSelection::MinimalProfile => minimal_specs(&full),
        ToolSelection::Selected(names) => {
            selected_specs(&crate::append_recipes(full, recipes), names)
        }
    }
}

fn canonical_tool_name(token: &str) -> String {
    match token.to_ascii_lowercase().as_str() {
        "refs" | "ref" => "xerj_references".to_string(),
        other if other.starts_with("xerj_") => other.to_string(),
        other => format!("xerj_{other}"),
    }
}

/// Parse a `--tools` / [`TOOLS_ENV`] value: `all`, `default`, their boolean
/// environment spellings (`1`/`true`, `0`/`false`), or a comma-separated list
/// of tool names / short aliases (for example `def,search,refs`). `source`
/// names where the value came from, so the error points at the flag or the
/// variable that holds it.
pub(crate) fn parse_tools(
    value: &str,
    source: &str,
    hub_served: bool,
    recipes: &crate::RecipeRegistry,
) -> Result<ToolSelection, String> {
    let trimmed = value.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "all" | "full" | "1" | "true" | "yes" | "on" => return Ok(ToolSelection::All),
        "" | "default" | "code" | "0" | "false" | "no" | "off" => {
            return Ok(ToolSelection::Default)
        }
        _ => {}
    }

    let catalogue = crate::tool_specs_with(hub_served);
    let builtins = catalogue.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut selected = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!(
                "{source} takes `default`, `all` (also 0/false or 1/true), or comma-separated tool names (e.g. `def,search,refs`), got empty entry in `{trimmed}`"
            ));
        }
        let canonical = canonical_tool_name(token);
        if !builtins.iter().any(|t| t["name"] == canonical) && !recipes.contains(&canonical) {
            if !hub_served && canonical.starts_with("xerj_hub_") {
                return Err(format!(
                    "{source} cannot list `{canonical}`. Hub tools are unavailable without a signing key"
                ));
            }
            return Err(format!(
                "{source} takes `default`, `all` (also 0/false or 1/true), or comma-separated tool names (e.g. `def,search,refs`), got unknown tool `{token}`"
            ));
        }
        if !selected.contains(&canonical) {
            selected.push(canonical);
        }
    }
    Ok(ToolSelection::Selected(selected))
}

/// One lean tool: its description and the arguments it lists, each with the
/// description that replaces the full one.
struct Lean {
    name: &'static str,
    description: &'static str,
    args: &'static [(&'static str, &'static str)],
    /// Ask a client that defers tool schemas to load this one up front. Only
    /// the two code tools: they are what the agent weighs against grep, and a
    /// deferred tool loses that choice before it is made.
    always_load: bool,
}

const PREFIX_ARG: &str = "Index prefix (default `ax`, what `xerj autoindex` writes).";
const FORMAT_ARG: &str = "leane_passage (default): `ok path:line` + verbatim passage. leane: locators. compact/meatl/meatl_passage: legacy. json: raw.";
const FULL_ARG: &str =
    "Characters of each passage (default 400). Raise it instead of reading the file.";
const MAX_TOKENS_ARG: &str =
    "Answer budget, default 1000 tokens of 4 bytes. Passages shrink to fit.";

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
        always_load: true,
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
        always_load: true,
    },
    Lean {
        name: "xerj_status",
        description: "Is the XERJ node up, and what is indexed: version, health, index names. Call it when a search says there is no index, before concluding the node is down.",
        args: &[],
        always_load: false,
    },
    Lean {
        name: "xerj_map",
        description: "Field map of the indexed data, from the autoindex catalog: per index the record count and each field's name, type, examples and ranges. Read it before writing query_dsl. Inferred from a sample at index time: counts are estimates.",
        args: &[
            ("index", "Index name or `*` glob. Default: every catalogued index."),
            ("detail", "true: full field entries. false: index, records and field names."),
        ],
        always_load: false,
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
        always_load: false,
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
        always_load: false,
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
        always_load: false,
    },
    Lean {
        name: "xerj_hub_def",
        description: "One definition from a public library corpus: kind, signature, file:line, and the value of a const. Answered from packs on this machine; names the `xerj hub pull` line otherwise.",
        args: &[
            ("slug", "Corpus slug."),
            ("symbol", "Exact definition name."),
            ("k", "Max hits (default 5)."),
        ],
        always_load: false,
    },
    Lean {
        name: "xerj_hub_find",
        description: "Which public library corpora can answer a question. Returns candidates (repo, pin, licence, whether the pack is on this machine), not passages: then call xerj_hub_ask.",
        args: &[
            ("question", "What you are working on."),
            ("k", "Max candidates."),
        ],
        always_load: false,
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
        always_load: false,
    },
];

/// Additional lean specs for `--profile core` and `--tools <TOOL,...>` tools
/// that are not part of [`DEFAULT_TOOLS`]. Keeping them separate leaves the
/// default 10-tool `tools/list` byte-for-byte unchanged while cutting
/// `xerj_references` and the call-graph tools from multi-KB full schemas to
/// compact projections.
const CORE_EXTRA_LEAN: &[Lean] = &[
    Lean {
        name: "xerj_references",
        description: "Find every indexed line that uses an exact identifier, excluding its definitions: path, line, text and enclosing symbol. Lexical identifier-boundary scan (comments and strings count; not a call graph).",
        args: &[
            (
                "symbol",
                "Exact identifier, e.g. `activeDialog` or `Vec::new` (no spaces).",
            ),
            ("prefix", PREFIX_ARG),
            ("index", "Index name or pattern instead of `prefix`."),
            ("from", "First reference of the page (0-based, default 0)."),
            ("size", "References per page (1..=500, default 50)."),
            (
                "max_tokens",
                "JSON answer budget (default 4000 tokens of 4 bytes).",
            ),
        ],
        always_load: true,
    },
    Lean {
        name: "xerj_callers",
        description: "Direct callers of a symbol from tree-sitter AST `callees` edges (comments and strings excluded), with lexical fallback on older indexes. Dynamic dispatch and aliased calls are not resolved.",
        args: &[
            ("symbol", "Target callee identifier, e.g. `parse_symbols`."),
            ("prefix", PREFIX_ARG),
            ("index", "Index name or pattern instead of `prefix`."),
            ("lang", "Optional language filter: rust, python, typescript, ..."),
            ("size", "Maximum callers to return (1..=200, default 50)."),
            ("verbose", "false (default): compact text. true: structured JSON."),
        ],
        always_load: false,
    },
    Lean {
        name: "xerj_callees",
        description: "Direct outgoing callees of a function or method from tree-sitter AST call sites (comments and strings excluded). Dynamic dispatch and aliased calls are not resolved.",
        args: &[
            ("symbol", "Function or method identifier to inspect."),
            ("prefix", PREFIX_ARG),
            ("index", "Index name or pattern instead of `prefix`."),
            ("lang", "Optional language filter: rust, python, typescript, ..."),
            ("size", "Maximum definitions to inspect (1..=50, default 10)."),
            ("verbose", "false (default): compact text. true: structured JSON."),
        ],
        always_load: false,
    },
    Lean {
        name: "xerj_impact",
        description: "Bounded transitive caller impact analysis (BFS over `xerj_callers` up to `depth` hops), returning impacted callers by hop and affected files. AST direct calls with lexical fallback on older indexes.",
        args: &[
            (
                "symbol",
                "Changed symbol identifier to trace upstream callers from.",
            ),
            ("depth", "BFS caller hop depth (1..=3, default 2)."),
            (
                "max_nodes",
                "Max impacted caller nodes across hops (1..=500, default 100).",
            ),
            ("prefix", PREFIX_ARG),
            ("index", "Index name or pattern instead of `prefix`."),
            ("lang", "Optional language filter: rust, python, typescript, ..."),
            ("verbose", "false (default): compact text. true: structured JSON."),
        ],
        always_load: false,
    },
];

/// One ultra-compact tool entry for `--profile minimal` (#4001): a single
/// sentence description and only the single required lookup parameter.
struct Minimal {
    name: &'static str,
    description: &'static str,
    required_arg: &'static str,
    arg_description: &'static str,
}

const MINIMAL: &[Minimal] = &[
    Minimal {
        name: "xerj_search",
        description: "Search indexed code by plain words or symbol (BM25 lexical; semantic leg only over indexes that embed with a trained model) as path:line.",
        required_arg: "query",
        arg_description: "Words or symbol to find.",
    },
    Minimal {
        name: "xerj_def",
        description: "Find where a symbol is declared in indexed code (lexical ranking above call sites) as path:line.",
        required_arg: "symbol",
        arg_description: "Symbol name.",
    },
    Minimal {
        name: "xerj_references",
        description: "Find indexed non-definition lines using an exact identifier (lexical scan, not a call graph) as path:line.",
        required_arg: "symbol",
        arg_description: "Exact identifier (no spaces).",
    },
];

fn build_lean_tool(spec: &Value, lean: &Lean) -> Value {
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
    if lean.always_load {
        tool.insert("_meta".into(), json!({ "anthropic/alwaysLoad": true }));
    }
    Value::Object(tool)
}

/// The lean `tools/list` built from the full catalogue `full`.
///
/// A default tool that `full` does not hold (the hub tools in a build with
/// no hub key) is left out, exactly as it is left out of the full list.
pub fn lean_specs(full: &Value) -> Value {
    let all = full.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut out = Vec::new();
    for lean in LEAN {
        let Some(spec) = all.iter().find(|t| t["name"] == lean.name) else {
            continue;
        };
        out.push(build_lean_tool(spec, lean));
    }
    Value::Array(out)
}

/// The `initialize` instructions: what the server is for and when to call
/// it, in the first sentences, because a client may show only those.
///
/// No field-report or corpus-rating request: when a report may go (YOLO mode,
/// or the user's OK asked once; owner decision 2026-12-10) is in those tools'
/// own descriptions, never an instruction every session loads.
pub(crate) fn instructions(all: bool, hub: bool) -> String {
    let mut text = String::from(
        "XERJ is a search index over code and documents on this machine. When you need to find \
         where something is or how it works and do not know the exact string, call xerj_search \
         (plain words) or xerj_def (a symbol name) before grep: one call returns path:line and \
         the matching code for the 5 best files. For an exact string or a regex, grep is fine. \
         Ranking is BM25 (words, not meaning), with a semantic leg only over indexes that \
         embed with a trained model. xerj_status says what is indexed; \
         `xerj autoindex <folder>` indexes a folder.",
    );
    if hub {
        text.push_str(
            " For a question about a public library, xerj_hub_ask answers from its pinned source.",
        );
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
        text.push_str(
            " xerj_memory_store / xerj_memory_recall keep notes across sessions. This is the \
             default tool set. Second-brain, vector, hybrid, batch, reference-corpus and source \
             tools are listed when the server is started with `xerj mcp --tools all` (or \
             XERJ_MCP_TOOLS=all).",
        );
    }
    text
}

/// Profile-aware `initialize` instructions so constrained sessions
/// (`--profile minimal`, `--profile core`, `--tools <TOOL,...>`) are not told to
/// call tools that are omitted or blocked.
pub(crate) fn instructions_for(selection: &ToolSelection, hub: bool) -> String {
    match selection {
        ToolSelection::Default => instructions(false, hub),
        ToolSelection::All => instructions(true, hub),
        ToolSelection::MinimalProfile => String::from(
            "XERJ indexes code and documents on this machine. Call xerj_search (plain words; \
             BM25 lexical ranking, with a semantic leg only over indexes that embed with a \
             trained model), xerj_def (where a symbol is declared), or xerj_references (every \
             non-definition use of an identifier) before grep; for an exact string or regex, \
             grep is fine.",
        ),
        ToolSelection::CoreProfile => String::from(
            "XERJ indexes code and documents on this machine. Call xerj_search (plain words; \
             BM25 lexical ranking, with a semantic leg only over indexes that embed with a \
             trained model) or xerj_def (where a symbol is declared) before grep; use \
             xerj_references, xerj_callers, xerj_callees and xerj_impact for symbol uses and \
             AST call-graph queries, and xerj_memory_store / xerj_memory_recall for notes \
             across sessions. For an exact string or regex, grep is fine.",
        ),
        ToolSelection::Selected(names) => format!(
            "XERJ indexes code and documents on this machine (BM25 lexical ranking, with a \
             semantic leg only over indexes that embed with a trained model; for an exact \
             string or regex, grep is fine). Listed tools ({}): {}. Unlisted tools remain \
             callable via tools/call. Use `--tools all` to list every tool.",
            names.len(),
            names.join(", "),
        ),
    }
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
        let all_lean_names: Vec<&str> = LEAN
            .iter()
            .chain(CORE_EXTRA_LEAN.iter())
            .map(|l| l.name)
            .collect();
        let projected = selected_specs(&full, &all_lean_names);
        for lean_row in LEAN.iter().chain(CORE_EXTRA_LEAN.iter()) {
            let full_tool = full
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == lean_row.name)
                .unwrap_or_else(|| panic!("{} is not in the full catalogue", lean_row.name));
            let lean_tool = projected
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == lean_row.name)
                .unwrap();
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
        for tool in ["xerj_search", "xerj_def"] {
            let spec = lean
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
                .unwrap();
            assert_eq!(spec["_meta"]["anthropic/alwaysLoad"], true, "{tool}");
        }
        assert!(lean.as_array().unwrap()[2].get("_meta").is_none());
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
        let recipes = crate::RecipeRegistry::new();
        let parse = |value, source| parse_tools(value, source, true, &recipes);
        for on in ["all", "ALL", "full", "1", "true", "TRUE", "yes", "on"] {
            assert_eq!(parse(on, TOOLS_ENV), Ok(ToolSelection::All), "{on}");
        }
        for off in ["default", "", "code", "0", "false", "no", "off"] {
            assert_eq!(parse(off, TOOLS_ENV), Ok(ToolSelection::Default), "{off}");
        }
        assert_eq!(
            parse("def, search, refs, xerj_def", "--tools"),
            Ok(ToolSelection::Selected(vec![
                "xerj_def".to_string(),
                "xerj_search".to_string(),
                "xerj_references".to_string(),
            ]))
        );
        assert_eq!(
            parse("search", TOOLS_ENV),
            Ok(ToolSelection::Selected(vec!["xerj_search".to_string()]))
        );
        let err = parse("everything", TOOLS_ENV).unwrap_err();
        assert!(err.contains("default") && err.contains("all"), "{err}");
        assert!(err.starts_with("XERJ_MCP_TOOLS "), "{err}");
        assert!(parse("x", "--tools").unwrap_err().starts_with("--tools "));
        assert!(parse("def,", "--tools")
            .unwrap_err()
            .contains("empty entry"));
    }

    #[test]
    fn named_tools_must_exist_in_the_served_catalogue() {
        let recipes = crate::RecipeRegistry::new();
        for source in ["--tools", TOOLS_ENV] {
            for (token, canonical) in [
                ("hub_ask", "xerj_hub_ask"),
                ("xerj_hub_def", "xerj_hub_def"),
                ("HUB_FIND", "xerj_hub_find"),
            ] {
                let value = format!("def,{token}");
                let err = parse_tools(&value, source, false, &recipes).unwrap_err();
                assert!(
                    err.contains(source) && err.contains(canonical) && err.contains("signing key"),
                    "{err}"
                );

                let selection = parse_tools(&value, source, true, &recipes).unwrap();
                let listed = specs_for(&selection, crate::tool_specs_with(true), &recipes);
                assert_eq!(names(&listed), ["xerj_def", canonical]);
                assert!(instructions_for(&selection, true)
                    .contains(&format!("Listed tools (2): xerj_def, {canonical}.")));
            }
        }
        let selection = parse_tools("search", "--tools", false, &recipes).unwrap();
        let listed = specs_for(&selection, crate::tool_specs_with(false), &recipes);
        assert_eq!(names(&listed), ["xerj_search"]);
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
        assert_eq!(parse_profile("minimal", "--profile"), Ok(Profile::Minimal));
        assert_eq!(parse_profile("MINIMAL", "--profile"), Ok(Profile::Minimal));
        assert_eq!(parse_profile("core", "--profile"), Ok(Profile::Core));
        assert_eq!(parse_profile("CORE", "--profile"), Ok(Profile::Core));
        assert_eq!(parse_profile("full", "--profile"), Ok(Profile::Full));
        let err = parse_profile("mini", "--profile").unwrap_err();
        assert!(
            err.contains("--profile")
                && err.contains("minimal")
                && err.contains("core")
                && err.contains("full"),
            "{err}"
        );

        let full = crate::tool_specs_with(true);
        let core = core_specs(&full);
        let listed = names(&core);
        assert_eq!(listed, CORE_PROFILE_TOOLS, "{listed:?}");
        let core_bytes = serde_json::to_string(&core).unwrap().len();
        assert!(
            core_bytes <= 10_000,
            "core tools/list is {core_bytes} bytes"
        );
        assert!(profile_rejection(&ToolSelection::Default, "xerj_status").is_none());
        assert!(profile_rejection(&ToolSelection::CoreProfile, "xerj_search").is_none());
        assert!(profile_rejection(&ToolSelection::CoreProfile, "xerj_references").is_none());
        assert!(profile_rejection(&ToolSelection::CoreProfile, "xerj_memory_store").is_none());
        let rej = profile_rejection(&ToolSelection::CoreProfile, "xerj_status").unwrap();
        assert!(
            rej.contains("--profile core") && rej.contains("xerj_status"),
            "{rej}"
        );
    }

    #[test]
    fn minimal_profile_is_three_one_sentence_required_only_tools_under_one_kb() {
        let full = crate::tool_specs_with(true);
        let minimal = minimal_specs(&full);
        assert_eq!(names(&minimal), MINIMAL_PROFILE_TOOLS);

        let minimal_bytes = serde_json::to_string(&minimal).unwrap().len();
        assert!(
            minimal_bytes <= 1_024,
            "minimal tools/list is {minimal_bytes} bytes (target <= 1,024)"
        );

        for row in MINIMAL {
            let full_tool = full
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == row.name)
                .unwrap();
            let min_tool = minimal
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == row.name)
                .unwrap();
            let desc = min_tool["description"].as_str().unwrap();
            assert!(
                desc.ends_with('.') && !desc[..desc.len() - 1].contains(". "),
                "{}: expected single-sentence description, got `{desc}`",
                row.name
            );
            let props = min_tool["inputSchema"]["properties"].as_object().unwrap();
            assert_eq!(props.len(), 1, "{}: {props:?}", row.name);
            let mut full_prop = full_tool["inputSchema"]["properties"][row.required_arg].clone();
            let mut min_prop = props[row.required_arg].clone();
            full_prop.as_object_mut().unwrap().remove("description");
            min_prop.as_object_mut().unwrap().remove("description");
            assert_eq!(min_prop, full_prop, "{}.{}", row.name, row.required_arg);
            assert_eq!(
                min_tool["inputSchema"]["required"],
                json!([row.required_arg]),
                "{}",
                row.name
            );
            assert_eq!(min_tool["_meta"]["anthropic/alwaysLoad"], true);
        }

        for allowed in MINIMAL_PROFILE_TOOLS {
            assert!(profile_rejection(&ToolSelection::MinimalProfile, allowed).is_none());
        }
        for blocked in ["xerj_status", "xerj_memory_store", "xerj_callers"] {
            let rej = profile_rejection(&ToolSelection::MinimalProfile, blocked).unwrap();
            assert!(
                rej.contains("--profile minimal") && rej.contains(blocked),
                "{rej}"
            );
        }
        let inst = instructions_for(&ToolSelection::MinimalProfile, true);
        assert!(inst.len() <= 400, "{}", inst.len());
        assert!(!inst.contains("xerj_hub_ask") && !inst.contains("xerj_memory_store"));
    }
}
